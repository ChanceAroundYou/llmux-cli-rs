use super::*;

/// How the upstream response must be translated back to the client protocol.
/// Shared by the ordinary and aggregate dispatchers so both use the same
/// six-way matrix.
#[derive(Debug, Clone, Copy)]
pub(super) enum Back {
    Passthrough,
    ChatFromResponses,
    ChatFromMessages,
    MessagesFromResponses,
    MessagesFromChat,
    ResponsesFromChat,
    ResponsesFromMessages,
}

/// Both dispatchers select the same converter. Only aggregate streams carry a terminal tracker.
pub(super) struct StreamReply<'a> {
    pub(super) back: Back,
    pub(super) messages: bool,
    pub(super) model: &'a str,
    pub(super) account: &'a adapters::Account,
    pub(super) pool: sqlx::SqlitePool,
    pub(super) start: Instant,
    pub(super) body: &'a Value,
    pub(super) usage_override: Option<i64>,
    pub(super) gemini_model: Option<&'a str>,
    pub(super) custom_tools: &'a ChatToolContract,
    pub(super) tracker: Option<AggregateStreamTracker>,
}

pub(super) async fn stream_reply(resp: UpstreamByteStream, reply: StreamReply<'_>) -> Response {
    let StreamReply { back, messages, model, account, pool, start, body,
        usage_override, gemini_model, custom_tools, tracker } = reply;
    let converter = match back {
        Back::Passthrough if gemini_model.is_some() => {
            let usage_model = gemini_model.unwrap_or(model);
            return gemini_pro_chat_streaming(resp, model, usage_model, account, pool, start, usage_override, tracker).await
        }
        Back::Passthrough => {
            return if messages {
                crate::routes::v1::anthropic::anthropic_streaming_passthrough(resp, model, account, pool, &account.provider_id, start, crate::routes::v1::helpers::diagnostic_body(body), usage_override, tracker).await
            } else {
                openai_streaming_passthrough(resp, model, account, pool, start, crate::routes::v1::helpers::diagnostic_body(body), tracker).await
            }
        }
        Back::ChatFromResponses => Translation::responses_to_chat(model),
        Back::ChatFromMessages => Translation::messages_to_chat(model),
        Back::MessagesFromResponses => return crate::routes::v1::anthropic::responses_to_anthropic_streaming(resp, model, account, pool, &account.provider_id, start, crate::routes::v1::helpers::diagnostic_body(body), usage_override, tracker).await,
        Back::MessagesFromChat => {
            return if gemini_model.is_some() {
                let usage_model = gemini_model.unwrap_or(model);
                crate::routes::v1::anthropic::gemini_to_anthropic_streaming(resp, model, usage_model, account, pool, &account.provider_id, start, crate::routes::v1::helpers::diagnostic_body(body), usage_override, tracker).await
            } else {
                crate::routes::v1::anthropic::anthropic_to_openai_streaming(resp, model, account, pool, &account.provider_id, start, crate::routes::v1::helpers::diagnostic_body(body), usage_override, tracker).await
            }
        }
        Back::ResponsesFromChat => Translation::chat_to_responses(model, custom_tools.clone()),
        Back::ResponsesFromMessages => Translation::messages_to_responses(model),
    };
    translated_stream(resp, converter, model, account, pool, start, tracker)
}

/// Build the forward body and the matching back-conversion for one
/// (ingress, target) pair. Both dispatchers use this so the matrix cannot drift.
pub(super) fn forward_and_back<'a>(
    ingress: Protocol,
    target: Protocol,
    body: &'a Value,
    model: &str,
    add_bp: bool,
) -> Result<(std::borrow::Cow<'a, Value>, Back), String> {
    let (converted, back) = match (ingress, target) {
        (Protocol::Chat, Protocol::Responses) => Ok((chat_to_responses(body, model), Back::ChatFromResponses)),
        (Protocol::Chat, Protocol::Messages) => {
            openai_to_anthropic_request(body, model).map(|b| (b, Back::ChatFromMessages)).map_err(|e| e.to_string())
        }
        (Protocol::Messages, Protocol::Responses) => Ok((anthropic_to_responses(body, model), Back::MessagesFromResponses)),
        (Protocol::Messages, Protocol::Chat) => anthropic_to_openai_request_with(body, model, add_bp)
            .map(|b| (b, Back::MessagesFromChat))
            .map_err(|e| e.to_string()),
        (Protocol::Responses, Protocol::Chat) => Ok((responses_req_to_chat_req(body), Back::ResponsesFromChat)),
        (Protocol::Responses, Protocol::Messages) => Ok((responses_req_to_anthropic_req(body, model), Back::ResponsesFromMessages)),
        (a, b) if a == b => return Ok((std::borrow::Cow::Borrowed(body), Back::Passthrough)),
        _ => Err(format!("Unsupported protocol pair: {:?} -> {:?}", ingress, target)),
    }?;
    crate::routes::v1::media::check_conversion(body, &converted, ingress, target)?;
    Ok((std::borrow::Cow::Owned(converted), back))
}

/// Only a validated body can finish a candidate. The caller owns routing and cooldowns.
pub(super) async fn nonstream_reply(
    response: reqwest::Response, account: &adapters::Account, request: &Value,
    target: Protocol, observed_at: Instant, attempts: &mut Attempts,
    back: Back, gemini: bool, model: &str, custom_tools: &ChatToolContract,
) -> Result<(Value, i64, i64, i64, i64), String> {
    let bytes = response.bytes().await.map_err(|e| format!("Failed to read response: {e}"))?;
    let mut data = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(e) => coerce_nonstreaming_sse(account, &bytes, request, &e).await?,
    };
    if gemini {
        if let Some(reason) = llmux_core::code_assist::failure_reason(&data) {
            return Err(format!("Antigravity upstream failed: {reason}"));
        }
        let raw = llmux_core::code_assist::unwrap_response(&data);
        if raw.get("candidates").is_none() { return Err("Antigravity returned no candidates".into()); }
        data = llmux_core::proxy::gemini_openai::gemini_to_chat(&raw, model);
    }
    if let Some(reason) = llmux_core::proxy::upstream_failure(&data) {
        attempts.classify(200, &data);
        tracing::warn!("🔀 {} 回了 HTTP 200 但响应体是失败：[{}]", account.alias, reason);
        return Err(format!("Upstream reported a failed response: {reason}"));
    }
    attempts.usage = passthrough_usage(&data);
    if !llmux_core::protocol::valid_success(target, &data) {
        return Err(format!("Invalid {target:?} response from upstream"));
    }
    let reply = back_convert_non_streaming(back, data, model, custom_tools);
    if matches!(back, Back::ResponsesFromChat) {
        if let Some(reason) = llmux_core::proxy::responses::responses_failure(&reply.0) {
            return Err(reason);
        }
    }
    llmux_core::protocol::observe_protocol(account, model, target, true, observed_at);
    Ok(reply)
}

/// Read usage before conversion: client shapes may omit upstream cache fields.
pub(super) fn back_convert_non_streaming(back: Back, data: Value, model: &str, custom_tools: &ChatToolContract) -> (Value, i64, i64, i64, i64) {
    let (p, c, r, k) = passthrough_usage(&data);
    let payload = match back {
        Back::Passthrough => data,
        Back::ChatFromResponses => responses_to_chat(&data, model),
        Back::ChatFromMessages => anthropic_to_openai_response(&data, model),
        Back::MessagesFromResponses => responses_to_anthropic(&data, model),
        Back::MessagesFromChat => openai_to_anthropic_response(&data, model),
        Back::ResponsesFromChat => chat_reply_with_contract(&data, model, custom_tools),
        Back::ResponsesFromMessages => anthropic_resp_to_responses_resp(&data, model),
    };
    (payload, p, c, r, k)
}

/// Usage for same-protocol passthrough (no back-conversion): upstream `data`
/// is returned verbatim, so its shape matches the ingress protocol. Detect the
/// shape and extract cache tokens accordingly.
pub(in crate::routes::v1) fn passthrough_usage(data: &Value) -> (i64, i64, i64, i64) {
    let usage = &data["usage"];
    if !usage.is_object() {
        return (0, 0, 0, 0);
    }
    // 4-store-3-display: Anthropic native already orthogonal (has cache_*
    // fields) — trust directly. OpenAI/Responses: fresh = prompt - read,
    // creation always 0 for non-Anthropic.
    if usage.get("cache_read_input_tokens").is_some()
        || usage.get("cache_creation_input_tokens").is_some()
    {
        return (
            usage["input_tokens"].as_i64().unwrap_or(0),
            usage["output_tokens"].as_i64().unwrap_or(0),
            usage["cache_read_input_tokens"].as_i64().unwrap_or(0),
            usage["cache_creation_input_tokens"].as_i64().unwrap_or(0),
        );
    }
    if usage.get("input_tokens").is_some() {
        let raw = usage["input_tokens"].as_i64().unwrap_or(0);
        let out = usage["output_tokens"].as_i64().unwrap_or(0);
        let (read, _) = cache_usage_from_openai(usage);
        let fresh = (raw - read).max(0);
        return (fresh, out, read, 0);
    }
    let (raw_prompt, completion_tokens) = adapters::usage_from_openai_response_body(data);
    let (read, _) = cache_usage_from_openai(usage);
    let fresh = (raw_prompt - read).max(0);
    (fresh, completion_tokens, read, 0)
}

/// A non-streaming Responses collector only accepts a real terminal event.
/// Partial deltas followed by an error event or EOF (no `response.completed` /
/// `response.incomplete`) must not be turned into a synthesized success by
/// `codex_compat::collect_stream`'s fallback path.
fn responses_sse_events_completed(events: &[Value]) -> bool {
    let mut terminal = false;
    for event in events {
        let ty = event.get("type").and_then(Value::as_str).unwrap_or("");
        let response = event.get("response");
        let top_error = event.get("error").is_some_and(|v| !v.is_null());
        let response_error = response
            .and_then(|r| r.get("error"))
            .is_some_and(|v| !v.is_null());
        let response_failed = response
            .and_then(|r| r.get("status"))
            .and_then(Value::as_str)
            == Some("failed");
        if matches!(ty, "error" | "response.failed" | "response.error")
            || top_error
            || response_error
            || response_failed
        {
            return false;
        }
        if matches!(ty, "response.completed" | "response.incomplete") {
            terminal = true;
        }
    }
    terminal
}

/// Codex SSE body → 完整 Responses JSON（`backend.go:collect` 的调用点封装）。
///
/// codex 后端对非流式请求回的也是 SSE（首字节是 `event:` 行），不能直接
/// `serde_json::from_slice`。按行切 `data:`、逐个 `normalize_backend_event`、
/// 最后 `collect_stream` 组装。空流返回 None（调用方记失败换候选）。
async fn collect_codex_response(body: &[u8], request: &Value) -> Option<Value> {
    let text = String::from_utf8_lossy(body);
    let mut events: Vec<Value> = Vec::new();
    let mut current = String::new();
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() {
            if !current.is_empty() {
                if let Some(payload) = sse_data_payload(&current) {
                    if payload != "[DONE]" {
                        if let Ok(mut v) = serde_json::from_str::<Value>(payload) {
                            llmux_core::codex_compat::normalize_backend_event(&mut v);
                            events.push(v);
                        }
                    }
                }
                current.clear();
            }
            continue;
        }
        current.push_str(t);
        current.push('\n');
    }
    if !current.is_empty() {
        if let Some(payload) = sse_data_payload(&current) {
            if payload != "[DONE]" {
                if let Ok(mut v) = serde_json::from_str::<Value>(payload) {
                    llmux_core::codex_compat::normalize_backend_event(&mut v);
                    events.push(v);
                }
            }
        }
    }
    if events.is_empty() || !responses_sse_events_completed(&events) {
        return None;
    }
    Some(llmux_core::codex_compat::collect_stream(&events, request))
}

/// Only native Codex forces SSE for a downstream JSON request.
pub(super) async fn coerce_nonstreaming_sse(
    account: &adapters::Account,
    body_bytes: &[u8],
    request_body: &Value,
    parse_err: &serde_json::Error,
) -> Result<Value, String> {
    if !String::from_utf8_lossy(body_bytes).contains("data:") {
        return Err(format!("Failed to parse response: {parse_err}"));
    }
    if llmux_core::adapters::is_codex_native(account) {
        return collect_codex_response(body_bytes, request_body)
            .await
            .ok_or_else(|| format!("Failed to assemble codex stream: {parse_err}"));
    }
    Err(format!("Failed to parse response: {parse_err}"))
}
