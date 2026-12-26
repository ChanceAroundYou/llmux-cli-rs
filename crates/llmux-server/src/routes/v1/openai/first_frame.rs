use super::*;

/// Runtime state for one adaptive first-frame gate attempt. The deadline
/// covers both waiting for response headers and reading the first valid frame.
#[derive(Clone, Copy)]
pub(super) struct GateRuntime {
    pub(super) started: Instant,
    pub(super) deadline: tokio::time::Instant,
    pub(super) escape: llmux_core::adaptive::EscapeBudget,
    pub(super) uncached_est_tokens: u32,
}

enum SseScan {
    NeedMore,
    Arrived,
    Failed(String),
}

fn trim_ascii(bytes: &[u8]) -> &[u8] {
    let mut start = 0;
    let mut end = bytes.len();
    while start < end && bytes[start].is_ascii_whitespace() {
        start += 1;
    }
    while end > start && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    &bytes[start..end]
}

fn sse_error_reason(value: &Value) -> String {
    if let Some(reason) = llmux_core::proxy::responses::responses_failure(value) {
        return reason;
    }
    let err = value
        .get("error")
        .filter(|v| !v.is_null())
        .or_else(|| value.pointer("/response/error").filter(|v| !v.is_null()));
    if let Some(err) = err {
        if let Some(text) = err.as_str() {
            if !text.is_empty() {
                return text.chars().take(200).collect();
            }
        }
        let code = err.get("code").and_then(Value::as_str);
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| value.get("message").and_then(Value::as_str));
        match (code, message) {
            (Some(code), Some(message)) => format!("{code}: {message}"),
            (None, Some(message)) => message.chars().take(200).collect(),
            (Some(code), None) => code.to_string(),
            (None, None) => err.to_string().chars().take(200).collect(),
        }
    } else {
        value
            .get("message")
            .and_then(Value::as_str)
            .map(|s| s.chars().take(200).collect())
            .unwrap_or_else(|| value.to_string().chars().take(200).collect())
    }
}

fn scan_standard_sse_frame(buf: &[u8]) -> SseScan {
    let mut start = 0usize;
    while let Some(rel) = buf[start..].iter().position(|&b| b == b'\n') {
        let end = start + rel;
        let line = &buf[start..end];
        start = end + 1;
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let trimmed = trim_ascii(line);
        if trimmed.is_empty() || trimmed.starts_with(b":") {
            continue;
        }
        let Some(rest) = trimmed.strip_prefix(b"data:") else {
            continue;
        };
        let payload = trim_ascii(rest);
        if payload.is_empty() {
            continue;
        }
        let payload = String::from_utf8_lossy(payload);
        if payload.trim() == "[DONE]" {
            return SseScan::Failed("upstream sent [DONE] before first valid frame".to_string());
        }
        match serde_json::from_str::<Value>(&payload) {
            Ok(value) => {
                if crate::routes::v1::anthropic::openai_sse_event_failed(&value) {
                    return SseScan::Failed(sse_error_reason(&value));
                }
                return SseScan::Arrived;
            }
            Err(e) => return SseScan::Failed(format!("malformed first SSE frame: {e}")),
        }
    }
    SseScan::NeedMore
}

fn scan_gemini_first_frame(buf: &[u8]) -> SseScan {
    let mut start = 0usize;
    while let Some(rel) = buf[start..].iter().position(|&b| b == b'\n') {
        let end = start + rel;
        let line = &buf[start..end];
        start = end + 1;
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let trimmed = trim_ascii(line);
        if trimmed.is_empty() || trimmed.starts_with(b":") {
            continue;
        }
        let Some(rest) = trimmed.strip_prefix(b"data:") else {
            continue;
        };
        let payload = trim_ascii(rest);
        if payload.is_empty() {
            continue;
        }
        let payload = String::from_utf8_lossy(payload);
        if payload.trim() == "[DONE]" {
            continue;
        }
        match serde_json::from_str::<Value>(&payload) {
            Ok(value) => {
                let value = llmux_core::code_assist::unwrap_stream_chunk(&value);
                if let Some(reason) = llmux_core::code_assist::failure_reason(&value) {
                    return SseScan::Failed(reason);
                }
                return SseScan::Arrived;
            }
            Err(_) => return SseScan::NeedMore,
        }
    }
    // Some Gemini endpoints emit a bare JSON object rather than SSE framing.
    let trimmed = trim_ascii(buf);
    if trimmed.starts_with(b"{") || trimmed.starts_with(b"[") {
        if let Ok(value) = serde_json::from_slice::<Value>(trimmed) {
            let value = llmux_core::code_assist::unwrap_stream_chunk(&value);
            if let Some(reason) = llmux_core::code_assist::failure_reason(&value) {
                return SseScan::Failed(reason);
            }
            return SseScan::Arrived;
        }
    }
    SseScan::NeedMore
}

pub(super) enum FirstFrameRead {
    Arrived {
        prefix: Vec<Bytes>,
        rest: Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>,
    },
    UpstreamError {
        reason: String,
    },
    Eof {
        reason: String,
    },
    ReadError {
        reason: String,
    },
    Timeout,
}

const FIRST_FRAME_MAX_BYTES: usize = 256 * 1024;

pub(super) async fn read_first_stream_frame(
    response: reqwest::Response,
    deadline: tokio::time::Instant,
    gemini: bool,
) -> FirstFrameRead {
    let mut rest: Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>> =
        Box::pin(response.bytes_stream());
    let mut prefix: Vec<Bytes> = Vec::new();
    let mut scan: Vec<u8> = Vec::with_capacity(4096);
    loop {
        match tokio::time::timeout_at(deadline, rest.next()).await {
            Err(_) => return FirstFrameRead::Timeout,
            Ok(None) => {
                return FirstFrameRead::Eof {
                    reason: "upstream stream ended before first valid frame".to_string(),
                };
            }
            Ok(Some(Err(e))) => {
                return FirstFrameRead::ReadError {
                    reason: e.to_string(),
                };
            }
            Ok(Some(Ok(chunk))) => {
                prefix.push(chunk.clone());
                scan.extend_from_slice(&chunk);
                let result = if gemini {
                    scan_gemini_first_frame(&scan)
                } else {
                    scan_standard_sse_frame(&scan)
                };
                match result {
                    SseScan::NeedMore => {
                        if scan.len() > FIRST_FRAME_MAX_BYTES {
                            return FirstFrameRead::UpstreamError {
                                reason: format!(
                                    "first stream frame exceeded {} bytes without a valid data payload",
                                    FIRST_FRAME_MAX_BYTES
                                ),
                            };
                        }
                    }
                    SseScan::Arrived => return FirstFrameRead::Arrived { prefix, rest },
                    SseScan::Failed(reason) => return FirstFrameRead::UpstreamError { reason },
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn handle_stream_escape_timeout(
    state: &AppState,
    alias: &str,
    i: usize,
    active: usize,
    account: &adapters::Account,
    model: &str,
    gate: &GateRuntime,
    trial: &mut Option<llmux_core::adaptive::TrialToken>,
    anchor_attempted: &mut bool,
    last_error: &mut Option<String>,
    failed_candidates: &mut usize,
    next_candidate: Option<usize>,
) {
    let now = Instant::now();
    let elapsed_ms = gate.started.elapsed().as_secs_f64() * 1000.0;
    if let Ok(mut reg) = llmux_core::perf::global().lock() {
        reg.record_first_token_timeout(
            account.id,
            model,
            elapsed_ms,
            gate.uncached_est_tokens,
            now,
        );
    }
    if i == active {
        let admitted = elapsed_ms
            >= gate.escape.effective_base_ms + gate.escape.prefill_allowance_ms
            || trial.is_some();
        if admitted {
            state
                .aggregate_router
                .lock()
                .unwrap()
                .adaptive
                .circuit_mut(account.id, model, now)
                .open_or_extend(now);
            *trial = None;
            tracing::info!(
                "⛔ [agg:{}] 主候选 #{} ({}/{}) 流式首包超时达到排队阈值 → 软断路 Open",
                alias,
                i,
                account.alias,
                model
            );
        }
        *anchor_attempted = false;
    }
    llmux_core::smart_route::note_first_token_escape(
        alias,
        i,
        next_candidate,
        elapsed_ms as u64,
        gate.escape.budget_ms as u64,
    );
    tracing::info!(
        "⏱️ [agg:{}] 候选 #{} ({}/{}) 流式首包超时 ({:.1}s > 预算 {:.1}s, 未缓存≈{:.1}k) → 切换下一候选",
        alias,
        i,
        account.alias,
        model,
        elapsed_ms / 1000.0,
        gate.escape.budget_ms / 1000.0,
        f64::from(gate.uncached_est_tokens) / 1000.0
    );
    *last_error = Some(format!(
        "Candidate {} ({}) streaming first frame timeout after {:.1}s (budget {:.1}s)",
        i,
        account.alias,
        elapsed_ms / 1000.0,
        gate.escape.budget_ms / 1000.0
    ));
    *failed_candidates += 1;
}
