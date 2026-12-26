use super::*;

/// Decode only complete newline-terminated SSE lines from a byte buffer.
/// A multi-byte UTF-8 sequence split across network chunks stays buffered
/// until its line terminator arrives, so it is never run through lossy UTF-8
/// decoding per packet.
pub(in crate::routes::v1::openai) fn drain_complete_utf8_lines(buffer: &mut Vec<u8>) -> Vec<String> {
    let mut lines = Vec::new();
    while let Some(idx) = buffer.iter().position(|&b| b == b'\n') {
        let line_bytes: Vec<u8> = buffer.drain(..=idx).collect();
        lines.push(String::from_utf8_lossy(&line_bytes).into_owned());
    }
    lines
}

/// Antigravity SSE → OpenAI Chat SSE。
///
/// 只用于 `gemini-pro` 账户的 Chat 流式入口：上游每条 `data:` 都裹着
/// `{"response": ...}`，先拆包再转成 OpenAI chunk；结束补 `[DONE]`。
/// 记账口径与 `openai_streaming_passthrough` 一致：失败/截断不得记成功。
///
/// `model` 是客户端请求的名字（响应 chunk 的 `model` 字段用它），
/// `usage_model` 是实际上游模型（effort 选中的变体），只用于 usage_logs。
#[allow(clippy::too_many_arguments)]
pub(in crate::routes::v1::openai) async fn gemini_pro_chat_streaming(
    response: UpstreamByteStream,
    model: &str,
    usage_model: &str,
    account: &adapters::Account,
    pool: sqlx::SqlitePool,
    start: Instant,
    _usage_override: Option<i64>,
    tracker: Option<AggregateStreamTracker>,
) -> Response {
    let model = model.to_string();
    let usage_model = usage_model.to_string();
    let account = account.clone();
    let (tx, rx) = mpsc::channel::<Result<Bytes, axum::Error>>(64);
    let client_ip = crate::routes::v1::helpers::current_client_ip();
    let api_key_id = crate::routes::v1::helpers::current_api_key_id();
    let attribution = UsageAttribution::current();
    tokio::spawn(async move {
        let mut sse = response.bytes_stream();
        let mut acc = StreamAccounting::default();
        // Buffer bytes, not decoded strings: Gemini may split a multi-byte UTF-8
        // character across network chunks (a per-chunk `from_utf8_lossy`
        // permanently turns that character into U+FFFD). Decode only complete
        // SSE lines, after their newline has arrived.
        let mut buffer: Vec<u8> = Vec::new();
        let mut upstream_done = false;
        // Gemini 的 functionCall 与 finishReason 可能分两帧到：先看到过工具调用后，
        // 后续的 STOP 必须改写成 tool_calls，客户端才会继续跑工具。
        let mut saw_tool = false;
        loop {
            let chunk = tokio::select! {
                chunk = sse.next() => chunk,
                _ = tx.closed() => {
                    report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                    return;
                }
            };
            let Some(chunk) = chunk else { break; };
            let chunk = match chunk {
                Ok(c) => c,
                Err(e) => {
                    acc.failed = true;
                    acc.failure_message = Some(format!("Upstream stream read error: {e}"));
                    break;
                }
            };
            buffer.extend_from_slice(&chunk);
            for line in drain_complete_utf8_lines(&mut buffer) {
                let Some(payload) = line.trim().strip_prefix("data:") else {
                    continue;
                };
                let payload = payload.trim();
                if payload.is_empty() || payload == "[DONE]" {
                    upstream_done = true;
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(payload) else {
                    continue;
                };
                let v = llmux_core::code_assist::unwrap_stream_chunk(&v);
                if let Some(reason) = llmux_core::code_assist::failure_reason(&v) {
                    acc.failed = true;
                    acc.failure_message = Some(reason.clone());
                    let line = format!(
                        "data: {}\n\n",
                        serde_json::json!({ "error": { "message": reason } })
                    );
                    if tx.send(Ok(Bytes::from(line))).await.is_err() {
                        report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                        return;
                    }
                    break;
                }
                let mut chunks =
                    llmux_core::proxy::gemini_openai::gemini_chunk_to_openai(&v, &model);
                saw_tool |= chunks.iter().any(|c| {
                    c.pointer("/choices/0/delta/tool_calls").is_some()
                });
                if saw_tool {
                    for c in &mut chunks {
                        if c.pointer("/choices/0/finish_reason").and_then(Value::as_str)
                            == Some("stop")
                        {
                            c["choices"][0]["finish_reason"] = serde_json::json!("tool_calls");
                        }
                    }
                }
                for value in chunks
                {
                    if value
                        .pointer("/choices/0/finish_reason")
                        .and_then(Value::as_str)
                        .is_some()
                    {
                        upstream_done = true;
                    }
                    let line = format!("data: {}\n\n", value);
                    observe_event(&line, &mut acc);
                    if tx.send(Ok(Bytes::from(line))).await.is_err() {
                        report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                        return;
                    }
                    if acc.generated_content && acc.ttft_ms.is_none() {
                        acc.ttft_ms = Some(start.elapsed().as_millis() as i64);
                    }
                }
            }
            if acc.failed {
                break;
            }
        }
        let final_truncated = !acc.failed && !upstream_done;
        if !acc.failed && upstream_done {
            let done = "data: [DONE]\n\n";
            if tx.send(Ok(Bytes::from(done))).await.is_err() {
                report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                return;
            }
        }
        let empty_content = acc.produced_nothing();
        let (prompt_tokens, completion_tokens) = match &acc.last_usage {
            Some(u) => stream_usage_tokens(u),
            None => (0, 0),
        };
        let (cache_read, cache_create) = acc
            .last_usage
            .as_ref()
            .map(|u| cache_usage_from_openai(u))
            .unwrap_or((0, 0));
        let latency_ms = start.elapsed().as_millis() as i64;
        if let Some(tracker) = tracker.as_ref() {
            tracker.note_metrics(
                completion_tokens,
                acc.ttft_ms,
                latency_ms,
                !final_truncated && !acc.failed,
            );
        }
        if acc.failed {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Failed).await;
        } else if final_truncated {
            if tx.is_closed() {
                report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
            } else {
                report_stream_outcome(tracker.as_ref(), StreamOutcome::Truncated).await;
            }
        } else {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Completed).await;
        }
        let account_error = if acc.failed {
            Some(format!(
                "upstream failed: {}",
                acc.failure_message.as_deref().unwrap_or("unknown failure")
            ))
        } else if final_truncated {
            Some(format!(
                "truncated: finish_reason=null chunks={} empty={empty_content}",
                acc.chunks
            ))
        } else {
            None
        };
        if acc.failed || final_truncated {
            tracing::warn!(
                "[openai:{model}] gemini-pro stream not successful: account={} chunks={} empty={} [{}]",
                account.alias,
                acc.chunks,
                empty_content,
                acc.failure_message.as_deref().unwrap_or("truncated")
            );
        }
        spawn_log_usage_ip(
            pool.clone(),
            account.clone(),
            usage_model.clone(),
            account.provider_id.clone(),
            prompt_tokens,
            completion_tokens,
            cache_read,
            cache_create,
            latency_ms,
            !final_truncated && !acc.failed,
            account_error,
            acc.ttft_ms,
            true,
            client_ip,
            api_key_id,
            attribution.clone(),
        )
    });

    let body = Body::from_stream(ReceiverStream::new(rx));
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .header("connection", "keep-alive")
        .body(body)
        .unwrap()
        .into_response()
}
