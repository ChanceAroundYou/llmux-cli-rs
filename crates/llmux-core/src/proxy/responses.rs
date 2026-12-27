//! Chat/Anthropic → Responses translation and back-translation.
//!
//! No model-name hardcoding — upstream_api decides routing.

use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

/// 上游 Responses 实现对 `max_output_tokens < 16` 直接 400
/// (`integer below minimum value. Expected a value >= 16`)。Claude Desktop 的
/// 连通性探测会发 `max_tokens: 1`，原样转发会让整条聚合链路假失败 —— 只是个
/// 上限、不是预留额度，抬到下限不影响语义。同 `probe::PROBE_MAX_TOKENS`。
const MIN_MAX_OUTPUT_TOKENS: i64 = 16;

fn clamp_max_output_tokens(v: &Value) -> Value {
    match v.as_i64() {
        Some(n) if n < MIN_MAX_OUTPUT_TOKENS => json!(MIN_MAX_OUTPUT_TOKENS),
        _ => v.clone(),
    }
}

/// Convert Chat Completions content parts to the Responses input vocabulary.
/// Strings are valid in both APIs; unsupported structured parts become text so
/// a prior tool-result/history turn cannot invalidate the whole request.
fn to_responses_role(role: &str) -> &str {
    match role {
        "user" | "developer" | "system" => role,
        _ => "user",
    }
}

fn to_responses_tools(tools: &Value) -> Value {
    let Some(tools) = tools.as_array() else {
        return tools.clone();
    };
    Value::Array(
        tools
            .iter()
            .filter_map(|tool| match tool.get("type").and_then(Value::as_str) {
                Some("function") if tool.get("function").is_some() => {
                    let function = tool.get("function")?;
                    Some(json!({
                        "type": "function",
                        "name": function.get("name")?,
                        "description": function.get("description").cloned().unwrap_or(Value::Null),
                        "parameters": function.get("parameters").cloned().unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                        "strict": false,
                    }))
                }
                Some("function") => Some(tool.clone()),
                None if tool.get("name").is_some() => Some(json!({
                    "type": "function",
                    "name": tool.get("name")?,
                    "description": tool.get("description").cloned().unwrap_or(Value::Null),
                    "parameters": tool.get("input_schema").cloned().unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                    "strict": false,
                })),
                _ => None,
            })
            .collect(),
    )
}

fn to_responses_tool_choice(tool_choice: &Value) -> Value {
    // Never silently relax a caller constraint for an auto-only upstream.
    match tool_choice.get("type").and_then(Value::as_str) {
        Some("any") => json!("required"),
        Some("none" | "auto") => tool_choice["type"].clone(),
        Some("tool") => json!({"type":"function", "name":tool_choice["name"]}),
        Some("function") if tool_choice["function"]["name"].is_string() =>
            json!({"type":"function", "name":tool_choice["function"]["name"]}),
        _ => tool_choice.clone(),
    }
}

fn function_call_item(call_id: &str, name: &str, arguments: Value) -> Value {
    json!({
        "type": "function_call",
        "call_id": call_id,
        "name": name,
        "arguments": arguments.to_string(),
    })
}

fn function_call_output_item(call_id: &str, output: Value) -> Value {
    let output = match output {
        // A tool result can carry bytes, not just text — an Anthropic
        // `tool_result` with a screenshot, or a Chat tool message holding
        // `image_url` parts. Testing for `type == "image"` alone matched only
        // the Anthropic spelling; the Chat one fell through to
        // `other.to_string()` and reached the model as a blob of JSON markup.
        // Anything the conversion cannot resolve stays as text.
        Value::Array(ref parts) if parts.iter().any(is_media_part) => {
            let converted = to_responses_content(&output);
            match converted {
                Value::Array(ref converted) if !converted.is_empty() => Value::Array(converted.clone()),
                _ => Value::String(tool_output_text(output.clone())),
            }
        }
        Value::String(_) => output,
        other => Value::String(other.to_string()),
    };
    json!({"type": "function_call_output", "call_id": call_id, "output": output})
}

/// Keep ordinary transcript messages out of a batch of pending tool calls.
/// Some Responses providers reject a message inserted after several
/// `function_call` items but before their matching `function_call_output`s.
/// Anthropic histories can contain such interleaving, so defer those messages
/// until every call in the batch has a result.
fn group_responses_tool_history(input: Vec<Value>) -> Vec<Value> {
    let mut ordered = Vec::with_capacity(input.len());
    let mut pending = HashSet::new();
    let mut deferred = Vec::new();

    for item in input {
        match item.get("type").and_then(Value::as_str) {
            Some("function_call") => {
                if let Some(call_id) = item.get("call_id").and_then(Value::as_str) {
                    pending.insert(call_id.to_string());
                }
                ordered.push(item);
            }
            Some("function_call_output") => {
                if let Some(call_id) = item.get("call_id").and_then(Value::as_str) {
                    pending.remove(call_id);
                }
                ordered.push(item);
                if pending.is_empty() {
                    ordered.append(&mut deferred);
                }
            }
            _ if !pending.is_empty() => deferred.push(item),
            _ => ordered.push(item),
        }
    }

    ordered.append(&mut deferred);
    ordered
}

fn to_responses_content(content: &Value) -> Value {
    match content {
        Value::String(_) => content.clone(),
        Value::Array(parts) => {
            let parts: Vec<Value> = parts
                .iter()
                .filter_map(|part| {
                    if part.is_string() {
                        return Some(json!({"type": "input_text", "text": part}));
                    }
                    match part.get("type").and_then(Value::as_str) {
                        Some("text") | Some("input_text") => part
                            .get("text")
                            .map(|text| json!({"type": "input_text", "text": text})),
                        Some("image") => {
                            let src = part.get("source")?;
                            let url = match src.get("type")?.as_str()? {
                                "base64" => format!("data:{};base64,{}", src.get("media_type")?.as_str()?, src.get("data")?.as_str()?),
                                "url" => src.get("url")?.as_str()?.to_owned(),
                                _ => return None,
                            };
                            Some(json!({"type":"input_image", "image_url":url}))
                        }
                        Some("image_url") => {
                            let image = part.get("image_url")?;
                            let url = image.get("url")?;
                            let mut input = json!({"type": "input_image", "image_url": url});
                            if let Some(detail) = image.get("detail") {
                                input["detail"] = detail.clone();
                            }
                            Some(input)
                        }
                        Some("input_image") | Some("input_file") => Some(part.clone()),
                        // A Messages `document` block. Left unhandled it fell to
                        // the catch-all below and arrived as an `input_text`
                        // holding a serialized base64 blob — the model was told
                        // about the file's encoding instead of reading it.
                        Some("document") | Some("file") => {
                            let url = responses_media_url(part)?;
                            let filename = part
                                .get("filename")
                                .and_then(Value::as_str)
                                .or_else(|| part.get("title").and_then(Value::as_str))
                                .unwrap_or("file");
                            Some(json!({"type": "input_file", "filename": filename, "file_data": url}))
                        }
                        _ => serde_json::to_string(part)
                            .ok()
                            .map(|text| json!({"type": "input_text", "text": text})),
                    }
                })
                .collect();
            if parts.is_empty() {
                Value::String(String::new())
            } else {
                Value::Array(parts)
            }
        }
        Value::Null => Value::String(String::new()),
        _ => Value::String(content.to_string()),
    }
}

/// chat/completions body → responses body
pub fn chat_to_responses(chat_body: &Value, resolved_model: &str) -> Value {
    let mut out = Map::new();
    out.insert("model".to_string(), json!(resolved_model));
    // messages → input
    if let Some(msgs) = chat_body.get("messages").and_then(Value::as_array) {
        let mut input = Vec::new();
        for message in msgs {
            let role = message.get("role").and_then(Value::as_str).unwrap_or("user");
            if role == "tool" {
                let call_id = message
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                input.push(function_call_output_item(
                    call_id,
                    message.get("content").cloned().unwrap_or(Value::Null),
                ));
                continue;
            }
            if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    let call_id = call.get("id").and_then(Value::as_str).unwrap_or_default();
                    let name = call
                        .get("function")
                        .and_then(|function| function.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let arguments = call
                        .get("function")
                        .and_then(|function| function.get("arguments"))
                        .and_then(Value::as_str)
                        .and_then(|arguments| serde_json::from_str(arguments).ok())
                        .unwrap_or_else(|| json!({}));
                    input.push(function_call_item(call_id, name, arguments));
                }
            }
            let content = to_responses_content(
                &message.get("content").cloned().unwrap_or(Value::Null),
            );
            if !content.is_null() && !(role == "assistant" && content == Value::String(String::new())) {
                input.push(json!({"role": to_responses_role(role), "content": content}));
            }
        }
        out.insert("input".to_string(), Value::Array(input));
    } else if let Some(inp) = chat_body.get("input") {
        out.insert("input".to_string(), inp.clone());
    }
    if let Some(instr) = chat_body.get("system").or_else(|| chat_body.get("instructions")) {
        out.insert("instructions".to_string(), instr.clone());
    }
    for key in ["temperature", "top_p", "stream", "reasoning"] {
        if let Some(v) = chat_body.get(key) {
            out.insert(key.to_string(), v.clone());
        }
    }
    if let Some(tools) = chat_body.get("tools") {
        out.insert("tools".to_string(), to_responses_tools(tools));
    }
    if let Some(tool_choice) = chat_body.get("tool_choice") {
        out.insert("tool_choice".to_string(), to_responses_tool_choice(tool_choice));
    }
    // max_tokens → max_output_tokens
    if let Some(v) = chat_body
        .get("max_output_tokens")
        .or_else(|| chat_body.get("max_tokens"))
        .or_else(|| chat_body.get("max_completion_tokens"))
    {
        out.insert("max_output_tokens".to_string(), clamp_max_output_tokens(v));
    }
    // stream_options is a chat/completions parameter; the Responses API rejects it
    // outright ("Unknown parameter: 'stream_options.include_usage'") and always
    // reports usage on its response.completed event, so there is nothing to ask for.
    Value::Object(out)
}

/// anthropic messages body → responses body
pub fn anthropic_to_responses(anth_body: &Value, resolved_model: &str) -> Value {
    let mut out = Map::new();
    out.insert("model".to_string(), json!(resolved_model));
    let mut input: Vec<Value> = Vec::new();
    // system → instructions or first system input
    if let Some(sys) = anth_body.get("system") {
        match sys {
            Value::String(s) if !s.is_empty() => {
                out.insert("instructions".to_string(), json!(s));
            }
            Value::Array(arr) => {
                let txt: String = arr
                    .iter()
                    .filter_map(|b| b.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n");
                if !txt.is_empty() {
                    out.insert("instructions".to_string(), json!(txt));
                }
            }
            _ => {}
        }
    }
    if let Some(msgs) = anth_body.get("messages").and_then(Value::as_array) {
        for message in msgs {
            let role = message.get("role").and_then(Value::as_str).unwrap_or("user");
            let content = message.get("content").cloned().unwrap_or(Value::Null);
            let mut content_parts = Vec::new();
            if let Value::Array(blocks) = &content {
                for block in blocks {
                    match block.get("type").and_then(Value::as_str) {
                        Some("tool_use") => {
                            let call_id = block.get("id").and_then(Value::as_str).unwrap_or_default();
                            let name = block.get("name").and_then(Value::as_str).unwrap_or_default();
                            input.push(function_call_item(
                                call_id,
                                name,
                                block.get("input").cloned().unwrap_or_else(|| json!({})),
                            ));
                        }
                        Some("tool_result") => {
                            let call_id = block
                                .get("tool_use_id")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            input.push(function_call_output_item(
                                call_id,
                                block.get("content").cloned().unwrap_or(Value::Null),
                            ));
                        }
                        Some("text") => {
                            if let Some(text) = block.get("text") {
                                content_parts.push(json!({"type": "input_text", "text": text}));
                            }
                        }
                        Some("thinking") => {
                            if let Some(thinking) = block.get("thinking") {
                                content_parts.push(json!({"type": "input_text", "text": thinking}));
                            }
                        }
                        Some("image") => content_parts.push(block.clone()),
                        // `to_responses_content` maps it to `input_file`; dropping
                        // it here meant the upstream never saw the attachment.
                        Some("document") => content_parts.push(block.clone()),
                        _ => {}
                    }
                }
            } else {
                content_parts.push(content);
            }
            if !content_parts.is_empty() {
                let content = if content_parts.len() == 1 && content_parts[0].is_string() {
                    content_parts.remove(0)
                } else {
                    to_responses_content(&Value::Array(content_parts))
                };
                input.push(json!({"role": to_responses_role(role), "content": content}));
            }
        }
    }
    out.insert(
        "input".to_string(),
        Value::Array(group_responses_tool_history(input)),
    );
    for key in ["temperature", "top_p", "stream", "reasoning"] {
        if let Some(v) = anth_body.get(key) {
            out.insert(key.to_string(), v.clone());
        }
    }
    if let Some(tools) = anth_body.get("tools") {
        out.insert("tools".to_string(), to_responses_tools(tools));
    }
    if let Some(tool_choice) = anth_body.get("tool_choice") {
        if tool_choice["disable_parallel_tool_use"] == true {
            out.insert("parallel_tool_calls".into(), json!(false));
        }
        out.insert("tool_choice".to_string(), to_responses_tool_choice(tool_choice));
    }
    if let Some(thinking) = anth_body.get("thinking") {
        // thinking.budget_tokens → reasoning.effort.
        // 只搬 effort：Responses API 不认 budget_tokens（实测
        // `Unknown parameter: 'reasoning.budget_tokens'` → 400），而它认
        // 的 effort 已经 packed 在下面循环的 key 白名单里。
        let disabled = thinking.get("type").and_then(Value::as_str) == Some("disabled");
        if !disabled {
            if let Some(effort) = super::anthropic_openai::effort_from_thinking_budget(thinking) {
                out.insert("reasoning".to_string(), json!({ "effort": effort }));
            }
            // Anthropic 的 max_tokens 不含 thinking 预算，只给 budget 时补上输出上限。
            if anth_body.get("max_tokens").is_none() {
                if let Some(b) = thinking.get("budget_tokens").and_then(Value::as_i64) {
                    out.insert("max_output_tokens".to_string(), json!(b));
                }
            }
        }
    }
    if let Some(v) = anth_body.get("max_tokens") {
        out.insert("max_output_tokens".to_string(), clamp_max_output_tokens(v));
    }
    // Anthropic Messages accepts `stop_sequences`, but the Responses API does
    // not accept the Chat Completions `stop` parameter. Forwarding it causes
    // otherwise valid requests to fail with a generic invalid-parameters 400.
    // stream_options is a chat/completions parameter; the Responses API rejects it
    // outright ("Unknown parameter: 'stream_options.include_usage'") and always
    // reports usage on its response.completed event, so there is nothing to ask for.
    Value::Object(out)
}

pub fn extract_responses_text(resp: &Value) -> String {
    let mut text = String::new();
    if let Some(output) = resp.get("output").and_then(Value::as_array) {
        for item in output {
            if item.get("type").and_then(Value::as_str) == Some("reasoning") { continue; }
            if let Some(content) = item.get("content").and_then(Value::as_array) {
                for c in content {
                    if c.get("type").and_then(Value::as_str) == Some("output_text") {
                        if let Some(t) = c.get("text").and_then(Value::as_str) { text.push_str(t); }
                    }
                }
            }
            // some providers use item.content as string
            if text.is_empty() {
                if let Some(t) = item.get("content").and_then(Value::as_str) { text.push_str(t); }
            }
        }
    }
    if text.is_empty() {
        if let Some(t) = resp.get("output_text").and_then(Value::as_str) { text = t.to_string(); }
        else if let Some(t) = resp.get("choices").and_then(|c| c.get(0)).and_then(|c| c.get("message")).and_then(|m| m.get("content")).and_then(Value::as_str) { text = t.to_string(); }
        else if let Some(v) = resp.get("content") { text = v.as_str().unwrap_or("").to_string(); }
    }
    text
}

pub fn extract_responses_function_calls(resp: &Value) -> Vec<Value> {
    resp.get("output")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("function_call"))
        .filter_map(|item| {
            let call_id = item.get("call_id").and_then(Value::as_str)?;
            let name = item.get("name").and_then(Value::as_str)?;
            let arguments = item.get("arguments").and_then(Value::as_str).unwrap_or("");
            Some(json!({
                "id": call_id,
                "type": "function",
                "function": {"name": name, "arguments": arguments},
            }))
        })
        .collect()
}

pub use super::upstream_failure as responses_failure;

fn token_limit_reached(resp: &Value) -> bool {
    resp["status"] == "incomplete" && resp["incomplete_details"]["reason"] == "max_output_tokens"
}

pub fn responses_to_anthropic(resp: &Value, model: &str) -> Value {
    let text = extract_responses_text(resp);
    let calls = extract_responses_function_calls(resp);
    let mut content = Vec::new();
    if !text.is_empty() {
        content.push(json!({"type": "text", "text": text}));
    }
    for call in &calls {
        let arguments = call["function"]["arguments"].as_str().unwrap_or("");
        content.push(json!({
            "type": "tool_use",
            "id": call["id"],
            "name": call["function"]["name"],
            "input": serde_json::from_str::<Value>(arguments).unwrap_or_else(|_| json!({})),
        }));
    }
    let usage = resp.get("usage").cloned().unwrap_or_else(|| json!({}));
    let raw_input = usage.get("input_tokens").or_else(|| usage.get("prompt_tokens")).and_then(Value::as_i64).unwrap_or(0);
    let output = usage.get("output_tokens").or_else(|| usage.get("completion_tokens")).and_then(Value::as_i64).unwrap_or(0);
    let (cache_read, cache_create) = super::anthropic_openai::cache_usage_from_openai(&usage);
    let input = (raw_input - cache_read).max(0);
    json!({
        "id": resp.get("id").cloned().unwrap_or_else(|| json!(format!("msg_{}", uuid_simple()))),
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": if token_limit_reached(resp) { "max_tokens" } else if calls.is_empty() { "end_turn" } else { "tool_use" },
        "stop_sequence": null,
        "usage": {"input_tokens": input, "output_tokens": output, "cache_read_input_tokens": cache_read, "cache_creation_input_tokens": cache_create},
    })
}

/// responses non-streaming body → chat completions body
pub fn responses_to_chat(resp: &Value, model: &str) -> Value {
    let text = extract_responses_text(resp);
    let tool_calls = extract_responses_function_calls(resp);
    let usage = resp.get("usage").cloned().unwrap_or(json!({}));
    let prompt = usage.get("input_tokens").or_else(|| usage.get("prompt_tokens")).and_then(Value::as_i64).unwrap_or(0);
    let completion = usage.get("output_tokens").or_else(|| usage.get("completion_tokens")).and_then(Value::as_i64).unwrap_or(0);
    let mut message = json!({"role": "assistant", "content": if text.is_empty() { Value::Null } else { Value::String(text) }});
    if !tool_calls.is_empty() {
        message["tool_calls"] = Value::Array(tool_calls);
    }
    json!({
        "id": resp.get("id").cloned().unwrap_or(json!(format!("resp_{}", uuid_simple()))),
        "object": "chat.completion",
        "created": resp.get("created").cloned().unwrap_or(json!(0)),
        "model": model,
        "choices": [{"index": 0, "message": message, "finish_reason": if token_limit_reached(resp) { "length" } else if message.get("tool_calls").is_some() { "tool_calls" } else { "stop" }}],
        "usage": {"prompt_tokens": prompt, "completion_tokens": completion, "total_tokens": prompt + completion}
    })
}
// ---------------------------------------------------------------------------
// /v1/responses ingress conversions — Responses ⇄ Chat/Messages request and
// response directions, used when a Responses-ingress client reaches a
// non-Responses upstream (dispatch_with_conversion).
// ---------------------------------------------------------------------------

/// Flatten responses content parts into a plain string — chat upstreams expect
/// string content on messages.
///
/// Accepts `input_text` (user/system turns) and `output_text` (assistant turns)
/// alongside legacy `text`. Codex sends nothing but `input_text`/`output_text`;
/// filtering on `text` alone dropped every part of its history, turning a
/// 148 KB request into a handful of null-content messages that upstreams reject
/// with `messages.0.content` / `messages[8].role`.
fn flatten_content(v: Value) -> Value {
    let Some(parts) = v.as_array() else { return v; };
    let mut s = String::new();
    for p in parts {
        let kind = p.get("type").and_then(Value::as_str).unwrap_or("text");
        if matches!(kind, "text" | "input_text" | "output_text") {
            if let Some(t) = p.get("text").and_then(Value::as_str) { s.push_str(t); }
        }
    }
    Value::String(s)
}

/// A part that carries bytes rather than text — the kinds `flatten_content`
/// throws away, which is why image turns arrived at the upstream as an empty
/// message instead of a picture.
fn is_media_part(part: &Value) -> bool {
    matches!(
        part.get("type").and_then(Value::as_str),
        Some("input_image") | Some("image") | Some("image_url") | Some("input_file")
            | Some("document") | Some("file")
    )
}

/// True when a content array holds at least one byte-carrying part. Text-only
/// arrays keep the plain-string shape both protocols accept, so an ordinary
/// transcript converts to exactly what it converted to before.
fn has_media_parts(content: &Value) -> bool {
    content.as_array().map(|parts| parts.iter().any(is_media_part)).unwrap_or(false)
}

/// Split a `data:<media_type>;base64,<payload>` URL. `None` when the string is
/// not a base64 data URL (a plain http(s) URL, a stored file id, …).
fn split_data_url(url: &str) -> Option<(String, String)> {
    let (header, payload) = url.strip_prefix("data:")?.split_once(',')?;
    let mut media_type = header.split(';').next()?.trim().to_string();
    if media_type.is_empty() {
        media_type = "application/octet-stream".to_string();
    }
    Some((media_type, payload.to_string()))
}

/// The URL a part carries, across the three spellings: a bare string in the
/// Responses vocabulary (`input_image.image_url`), an object on the Chat side
/// (`image_url.url`), or a split `source` block on the Messages side.
fn responses_media_url(part: &Value) -> Option<String> {
    if let Some(url) = part.get("image_url").or_else(|| part.get("file_url")) {
        if let Some(s) = url.as_str() {
            return Some(s.to_string());
        }
        if let Some(u) = url.get("url").and_then(Value::as_str) {
            return Some(u.to_string());
        }
    }
    if let Some(source) = part.get("source").filter(|s| s.is_object()) {
        match source.get("type").and_then(Value::as_str) {
            Some("url") => return source.get("url").and_then(Value::as_str).map(str::to_string),
            Some("base64") => {
                let media_type = source.get("media_type").and_then(Value::as_str)?;
                let data = source.get("data").and_then(Value::as_str)?;
                return Some(format!("data:{};base64,{}", media_type, data));
            }
            _ => {}
        }
    }
    part.get("file_data").and_then(Value::as_str).map(str::to_string)
}

/// Messages `source` for a URL or data URL. `None` for references we cannot
/// resolve in-band (a stored `file_id`), so the caller drops the part rather
/// than emitting an empty source block the API rejects.
fn anthropic_source(url: &str) -> Option<Value> {
    if let Some((media_type, data)) = split_data_url(url) {
        return Some(json!({"type": "base64", "media_type": media_type, "data": data}));
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        return Some(json!({"type": "url", "url": url}));
    }
    None
}

/// Responses content parts → Messages content blocks. `None` when the array is
/// not one, or carries nothing but text.
fn responses_content_to_anthropic(content: &Value) -> Option<Vec<Value>> {
    let parts = content.as_array()?;
    if !has_media_parts(content) {
        return None;
    }
    let mut blocks: Vec<Value> = Vec::new();
    for part in parts {
        match part.get("type").and_then(Value::as_str) {
            Some("text") | Some("input_text") | Some("output_text") => {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    if !text.is_empty() {
                        blocks.push(json!({"type": "text", "text": text}));
                    }
                }
            }
            Some("input_image") | Some("image") | Some("image_url") => {
                let Some(url) = responses_media_url(part) else { continue };
                if let Some(source) = anthropic_source(&url) {
                    blocks.push(json!({"type": "image", "source": source}));
                }
            }
            Some("input_file") | Some("document") | Some("file") => {
                let Some(url) = responses_media_url(part) else { continue };
                let Some(source) = anthropic_source(&url) else { continue };
                let mut block = json!({"type": "document", "source": source});
                let name = part
                    .get("filename")
                    .and_then(Value::as_str)
                    .or_else(|| part.get("title").and_then(Value::as_str));
                if let Some(name) = name {
                    block["title"] = json!(name);
                }
                blocks.push(block);
            }
            _ => {}
        }
    }
    if blocks.is_empty() { None } else { Some(blocks) }
}

/// Responses content parts → Chat Completions content parts. `None` when the
/// array is not one, or carries nothing but text.
fn responses_content_to_chat(content: &Value) -> Option<Value> {
    let parts = content.as_array()?;
    if !has_media_parts(content) {
        return None;
    }
    let mut out: Vec<Value> = Vec::new();
    for part in parts {
        match part.get("type").and_then(Value::as_str) {
            Some("text") | Some("input_text") | Some("output_text") => {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    out.push(json!({"type": "text", "text": text}));
                }
            }
            Some("input_image") | Some("image") | Some("image_url") => {
                let Some(url) = responses_media_url(part) else { continue };
                let mut image = json!({"url": url});
                if let Some(detail) = part.get("detail") {
                    image["detail"] = detail.clone();
                }
                out.push(json!({"type": "image_url", "image_url": image}));
            }
            Some("input_file") | Some("file") => {
                let Some(url) = responses_media_url(part) else { continue };
                let filename = part.get("filename").and_then(Value::as_str).unwrap_or("file");
                out.push(json!({"type": "file", "file": {"filename": filename, "file_data": url}}));
            }
            _ => {}
        }
    }
    if out.is_empty() { None } else { Some(Value::Array(out)) }
}

/// Tool definitions flattened out of a Responses request for a chat-style
/// upstream, plus the names declared `type:"custom"`.
struct FlattenedTools {
    /// Chat-format `{"type":"function","function":{...}}` entries.
    tools: Vec<Value>,
    contract: ChatToolContract,
}

/// Request-scoped metadata for the Chat return path. Only a JavaScript
/// custom exec opts into the stricter checks, never an ordinary function.
#[derive(Clone, Default)]
pub struct ChatToolContract {
    pub custom_names: HashSet<String>,
    // Chat calls tools by bare name. Codex dispatches non-default namespaces explicitly.
    declared: HashMap<String, Option<String>>,
    js_exec: bool,
}

const UNKNOWN_TOOL: &str = "Chat returned an undeclared tool; call only a declared tool by its exact name";
const JS_INPUT: &str = "exec input must be JavaScript source, not a shell command or a JSON command object";

impl ChatToolContract {
    fn unknown(&self, name: &str) -> bool {
        self.js_exec && !self.declared.contains_key(name)
    }

    fn restore_namespace(&self, mut item: Value) -> Value {
        if let Some(name) = item["name"].as_str() {
            if let Some(Some(namespace)) = self.declared.get(name) {
                item["namespace"] = json!(namespace);
            }
        }
        item
    }

    fn check_custom(&self, name: &str, id: &str, arguments: &str) -> Result<(), &'static str> {
        let args: Value = serde_json::from_str(arguments).map_err(|_| INVALID_CUSTOM_ARGS)?;
        let input = args["input"].as_str().ok_or(INVALID_CUSTOM_ARGS)?;
        if id.is_empty() || args.as_object().map(|o| o.len()) != Some(1) {
            return Err(INVALID_CUSTOM_ARGS);
        }
        if self.js_exec && name == "exec" && obvious_non_js(input) {
            return Err(JS_INPUT);
        }
        Ok(())
    }
}

// Recognize observed mistakes, not arbitrary JS syntax. Never run or wrap input.
fn obvious_non_js(input: &str) -> bool {
    let mut source = input.trim();
    while source.starts_with("//") {
        source = source.split_once('\n').map_or("", |(_, rest)| rest.trim_start());
    }
    if source.starts_with('{') {
        return serde_json::from_str::<Value>(source).is_ok_and(|v|
            v.get("cmd").is_some() || v.get("commands").is_some());
    }
    source.is_empty() || source.starts_with("```") || source.starts_with("#!/bin/sh")
        || ["cd /", "cd ~", "cd ./", "cd ../", "cat /", "cat ~", "cat ./", "git status", "git log", "git diff"]
            .iter().any(|prefix| source.starts_with(prefix))
}

// Chat cannot enforce a Responses grammar. Carry small grammars as guidance,
// without advertising inner tools that the client never provided.
fn js_exec_description(tool: &Value, description: &str) -> String {
    let mut hint = JS_INPUT.to_owned();
    if description.contains("tools.exec_command") {
        hint.push_str(r#". Example input: const result = await tools.exec_command({cmd: "pwd"});"#);
        if description.contains("text(") {
            hint.push_str(" text(result.output);");
        }
    }
    if let Some(grammar) = tool.pointer("/format/definition").and_then(Value::as_str)
        .filter(|g| tool.pointer("/format/type").and_then(Value::as_str) == Some("grammar") && g.len() <= 4096) {
        hint.push_str("\nInput grammar:\n");
        hint.push_str(grammar);
    }
    format!("{hint}\n{description}")
}

/// Flatten one Responses tool entry (optionally inside a namespace) into the
/// chat vocabulary.
///
/// Codex wraps its tools in `additional_tools` items shaped
/// `{"type":"namespace","name":"functions","tools":[...]}`; the model sees and
/// calls them by bare name (`exec`, `wait`, …). Retain the namespace for the reply.
/// `type:"custom"` tools (raw-text tools such as `exec`) become functions that
/// take a single `input` string — the closest chat representation.
fn push_chat_tool(tool: &Value, namespace: Option<&str>, out: &mut FlattenedTools, chat: bool) {
    if tool.get("type").and_then(Value::as_str) == Some("namespace") {
        let namespace = tool["name"].as_str().filter(|n| !n.is_empty() && *n != "functions");
        for child in tool.get("tools").and_then(Value::as_array).into_iter().flatten() {
            push_chat_tool(child, namespace, out, chat);
        }
        return;
    }
    let Some(name) = tool.get("name").and_then(Value::as_str) else { return; };
    if name.is_empty() || out.contract.declared.contains_key(name) {
        return;
    }
    out.contract.declared.insert(name.to_string(), namespace.map(str::to_owned));
    let is_custom = tool.get("type").and_then(Value::as_str) == Some("custom");
    let mut parameters = if is_custom {
        json!({
            "type": "object",
            "properties": {"input": {"type": "string", "description": "Raw tool input as described by the tool. Use only this input field, never cmd or commands."}},
            "required": ["input"],
            "additionalProperties": false,
        })
    } else {
        tool.get("parameters").cloned().unwrap_or(json!({}))
    };
    let mut function = Map::new();
    function.insert("name".into(), json!(name));
    function.insert("description".into(), tool.get("description").cloned().unwrap_or(Value::Null));
    if is_custom && name == "exec" {
        let description = tool.get("description").and_then(Value::as_str).unwrap_or_default();
        let first_line = description.lines().next().unwrap_or_default().trim().to_ascii_lowercase();
        out.contract.js_exec = ["run javascript", "execute javascript", "evaluate javascript"]
            .iter().any(|prefix| first_line.starts_with(prefix));
        if chat && out.contract.js_exec {
            function.insert("description".into(), json!(js_exec_description(tool, description)));
            parameters["properties"]["input"]["description"] = json!(JS_INPUT);
        }
    }
    function.insert("parameters".into(), parameters);
    if let Some(strict) = tool.get("strict") {
        function.insert("strict".into(), strict.clone());
    }
    out.tools.push(json!({"type": "function", "function": Value::Object(function)}));
    if is_custom {
        out.contract.custom_names.insert(name.to_string());
    }
}

/// Collect tools from both the top-level `tools` array and the
/// `additional_tools` input items Codex uses.
fn collect_tools(v: &Value, chat: bool) -> FlattenedTools {
    let mut out = FlattenedTools { tools: Vec::new(), contract: ChatToolContract::default() };
    for tool in v.get("tools").and_then(Value::as_array).into_iter().flatten() {
        push_chat_tool(tool, None, &mut out, chat);
    }
    for item in v.get("input").and_then(Value::as_array).into_iter().flatten() {
        if item.get("type").and_then(Value::as_str) != Some("additional_tools") {
            continue;
        }
        for tool in item.get("tools").and_then(Value::as_array).into_iter().flatten() {
            push_chat_tool(tool, None, &mut out, chat);
        }
    }
    out
}

/// Names the request declared as `type:"custom"`. The response direction needs
/// them to emit `custom_tool_call` instead of `function_call` — Codex's
/// custom-tool handlers (e.g. `exec`) accept only raw-text input and error out
/// on a function-call payload.
pub fn responses_custom_tool_names(v: &Value) -> HashSet<String> {
    chat_tool_contract(v).custom_names
}

pub fn chat_tool_contract(v: &Value) -> ChatToolContract {
    collect_tools(v, false).contract
}

// Codex sends assignments, follow-ups and peer replies without a role.
// Forward their content as unprivileged input, never as system instructions.
fn input_message_role(item: &Value) -> Option<&str> {
    if item["type"] == "agent_message" {
        Some("user")
    } else {
        item.get("role").and_then(Value::as_str)
    }
}

/// Map Responses/Codex roles onto the chat role vocabulary. `developer` carries
/// the same content as a system prompt; most OpenAI-compatible validators
/// (sglang, DeepSeek behind New API) reject it or reject a null-content user
/// message, so anything unknown becomes a user turn.
fn chat_role_for(role: &str) -> &'static str {
    match role {
        "assistant" => "assistant",
        "system" | "developer" => "system",
        "tool" | "function" => "tool",
        _ => "user",
    }
}

/// Append one assistant `tool_calls` entry, merging into the trailing assistant
/// message when there is one (parallel calls in a single turn).
fn push_chat_tool_call(messages: &mut Vec<Value>, call_id: String, name: String, arguments: String) {
    let call = json!({"id": call_id, "type": "function", "function": {"name": name, "arguments": arguments}});
    if let Some(m) = messages.last_mut() {
        if m.get("role").and_then(Value::as_str) == Some("assistant") {
            m["tool_calls"] = match m.get("tool_calls").cloned() {
                Some(Value::Array(mut a)) => { a.push(call); Value::Array(a) }
                _ => json!([call]),
            };
            return;
        }
    }
    messages.push(json!({"role": "assistant", "content": "", "tool_calls": [call]}));
}

/// Tool output → plain text. Codex sends `custom_tool_call_output` as an array
/// of `input_text` parts; JSON-encoding that array would hand the model a blob
/// of markup instead of the result.
fn tool_output_text(v: Value) -> String {
    match flatten_content(v.clone()) {
        Value::String(s) if !s.is_empty() => s,
        _ => stringify_output(v),
    }
}

/// Append a Messages turn, merging into the previous one when the role matches.
/// The Messages API requires alternating user/assistant turns, while a Codex
/// history is a flat item list (several developer/user items in a row, parallel
/// tool results, …). Merging preserves the content without inventing roles.
fn push_anthropic_message(messages: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if blocks.is_empty() {
        return;
    }
    if let Some(last) = messages.last_mut() {
        if last.get("role").and_then(Value::as_str) == Some(role) {
            let mut merged = match last.get("content").cloned() {
                Some(Value::Array(a)) => a,
                Some(Value::String(s)) if !s.is_empty() => vec![json!({"type": "text", "text": s})],
                _ => Vec::new(),
            };
            merged.extend(blocks);
            last["content"] = Value::Array(merged);
            return;
        }
    }
    messages.push(json!({"role": role, "content": blocks}));
}

/// responses tool_choice → chat tool_choice ("auto"/"none"/"required" share
/// their string form; a named choice maps to {"type":"function"}).
fn remap_tool_choice_to_chat(tc: &Value) -> Value {
    match tc {
        Value::String(s) => Value::String(s.clone()),
        Value::Object(_) => {
            let name = tc["name"].as_str().unwrap_or_default();
            if name.is_empty() { json!("auto") } else { json!({"type": "function", "function": {"name": name}}) }
        }
        _ => json!("auto"),
    }
}

/// responses request body → chat completions request body (inverse of
/// `chat_to_responses`). `stream` is preserved: a streaming Responses client
/// must stay streaming across the conversion, so the caller streams the Chat
/// SSE through `ChatToResponsesConverter`.
pub fn responses_req_to_chat_req(v: &Value) -> Value {
    let mut out = Map::new();
    if let Some(m) = v.get("model") { out.insert("model".into(), m.clone()); }
    let mut messages: Vec<Value> = Vec::new();
    if let Some(instr) = v.get("instructions").and_then(Value::as_str) {
        if !instr.is_empty() {
            messages.push(json!({"role": "system", "content": instr}));
        }
    }
    match v.get("input") {
        Some(Value::String(s)) => messages.push(json!({"role": "user", "content": s})),
        Some(Value::Array(items)) => {
            for item in items {
                match item.get("type").and_then(Value::as_str) {
                    Some("function_call") => {
                        let call_id = item.get("call_id").or_else(|| item.get("id")).and_then(Value::as_str).unwrap_or_default().to_string();
                        let name = item.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
                        let args_val = item.get("arguments").cloned().unwrap_or(json!({}));
                        let arguments = match &args_val {
                            Value::String(s) => s.clone(),
                            _ => serde_json::to_string(&args_val).unwrap_or_else(|_| "{}".into()),
                        };
                        push_chat_tool_call(&mut messages, call_id, name, arguments);
                    }
                    Some("custom_tool_call") => {
                        // Raw-text custom call (Codex `exec`): the chat side
                        // models it as a function whose single argument is the
                        // raw input string.
                        let call_id = item.get("call_id").or_else(|| item.get("id")).and_then(Value::as_str).unwrap_or_default().to_string();
                        let name = item.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
                        let input = item.get("input").and_then(Value::as_str).unwrap_or_default();
                        push_chat_tool_call(&mut messages, call_id, name, json!({"input": input}).to_string());
                    }
                    Some("function_call_output") | Some("custom_tool_call_output") => {
                        let call_id = item.get("call_id").and_then(Value::as_str).unwrap_or_default().to_string();
                        let output = tool_output_text(item.get("output").cloned().unwrap_or(Value::Null));
                        messages.push(json!({"role": "tool", "tool_call_id": call_id, "content": output}));
                    }
                    Some("message" | "agent_message") | None => {
                        let Some(role) = input_message_role(item) else { continue; };
                        let content = item.get("content").cloned().unwrap_or(Value::Null);
                        // Byte-carrying parts survive as content parts; a text-only
                        // turn keeps the plain string. `flatten_content` alone
                        // dropped an image turn whole, so the upstream got an
                        // empty message and answered without ever seeing the file.
                        let content = responses_content_to_chat(&content)
                            .unwrap_or_else(|| flatten_content(content));
                        // Empty turns carry nothing forward; emitting
                        // `content: null` makes strict validators reject the
                        // whole request (the original Codex 502).
                        if content.as_str().map(str::is_empty).unwrap_or(false) { continue; }
                        messages.push(json!({"role": chat_role_for(role), "content": content}));
                    }
                    // `reasoning` is encrypted and unforwardable; `additional_tools`
                    // became `tools` above; other Codex-only items (`compaction`,
                    // `tool_search_call`, …) have no chat representation. Skipping
                    // them beats inventing a null-content message.
                    _ => {}
                }
            }
        }
        _ => {}
    }
    if !messages.is_empty() { out.insert("messages".into(), Value::Array(messages)); }
    for key in ["temperature", "top_p", "reasoning"] {
        if let Some(x) = v.get(key) { out.insert(key.into(), x.clone()); }
    }
    if let Some(x) = v.get("max_output_tokens") {
        out.insert("max_tokens".into(), x.clone());
    }
    let collected = collect_tools(v, true);
    if !collected.tools.is_empty() { out.insert("tools".into(), Value::Array(collected.tools)); }
    if let Some(tc) = v.get("tool_choice") {
        out.insert("tool_choice".into(), remap_tool_choice_to_chat(tc));
    }
    // Streaming stays streaming across the conversion. Ask for the usage tail
    // chunk too — the Responses client expects token counts on
    // `response.completed`, and OpenAI-compatible upstreams only send them when
    // `stream_options.include_usage` is set.
    if let Some(stream) = v.get("stream") {
        out.insert("stream".into(), stream.clone());
        if stream.as_bool() == Some(true) {
            out.insert("stream_options".into(), json!({ "include_usage": true }));
        }
    }
    Value::Object(out)
}

fn stringify_output(v: Value) -> String {
    match v {
        Value::String(s) => s,
        other => serde_json::to_string(&other).unwrap_or_default(),
    }
}

const INVALID_CUSTOM_ARGS: &str = "Invalid custom tool call: expected a call id and exactly one string field `input`";

/// Extract the raw input of a custom tool call from the chat-side arguments
/// object (`{"input": "<raw text>"}`). Falls back to the raw arguments string
/// when the upstream did not wrap it — Codex's handlers need the original text,
/// not a JSON envelope.
fn custom_input_from_arguments(arguments: &str) -> String {
    serde_json::from_str::<Value>(arguments)
        .ok()
        .and_then(|v| v.get("input").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| arguments.to_string())
}

/// chat completions body → responses-format response object (inverse of
/// `responses_to_chat`). Text becomes an `output_text` item; chat tool_calls
/// become `function_call` items with their call ids preserved. Names the
/// client declared `type:"custom"` come back as `custom_tool_call` (raw input)
/// — Codex rejects a function-call payload for those tools.
pub fn chat_resp_to_responses_resp(chat: &Value, model: &str, custom_tools: &HashSet<String>) -> Value {
    chat_reply_with_contract(chat, model, &ChatToolContract {
        custom_names: custom_tools.clone(), ..Default::default()
    })
}

pub fn chat_reply_with_contract(chat: &Value, model: &str, contract: &ChatToolContract) -> Value {
    let msg = &chat["choices"][0]["message"];
    let mut output: Vec<Value> = Vec::new();
    if let Some(text) = msg.get("content").and_then(Value::as_str) {
        if !text.is_empty() {
            output.push(json!({
                "type": "message",
                "id": format!("msg_{}", uuid_simple()),
                "role": "assistant",
                "status": "completed",
                "content": [{"type": "output_text", "text": text}],
            }));
        }
    }
    for c in msg.get("tool_calls").and_then(Value::as_array).into_iter().flatten() {
        let call_id = c.get("id").and_then(Value::as_str).unwrap_or_default();
        let name = c["function"]["name"].as_str().unwrap_or_default();
        let arguments = c["function"]["arguments"].as_str().unwrap_or("{}");
        if contract.unknown(name) {
            return json!({"object":"response","status":"failed","model":model,"output":[],
                "error":{"code":"undeclared_tool","message":UNKNOWN_TOOL}});
        }
        if contract.custom_names.contains(name) {
            if let Err(reason) = contract.check_custom(name, call_id, arguments) {
                return json!({"object":"response","status":"failed","model":model,"output":[],
                    "error":{"code":"invalid_tool_arguments","message":reason}});
            }
            let item = json!({
                "type": "custom_tool_call",
                "id": format!("ctc_{}", uuid_simple()),
                "call_id": call_id,
                "name": name,
                "input": custom_input_from_arguments(arguments),
                "status": "completed",
            });
            output.push(contract.restore_namespace(item));
        } else {
            let item = function_call_item(
                call_id,
                name,
                serde_json::from_str(arguments).unwrap_or(json!({})),
            );
            output.push(contract.restore_namespace(item));
        }
    }
    let incomplete = chat["choices"][0]["finish_reason"] == "length";
    if incomplete {
        for item in &mut output { item["status"] = json!("incomplete"); }
    }
    let usage = &chat["usage"];
    let mut response = json!({
        "id": chat.get("id").cloned().unwrap_or_else(|| json!(format!("resp_{}", uuid_simple()))),
        "object": "response",
        "model": model,
        "status": "completed",
        "output": Value::Array(output),
        "usage": {
            "input_tokens": usage["prompt_tokens"].as_i64().unwrap_or(0),
            "output_tokens": usage["completion_tokens"].as_i64().unwrap_or(0),
        },
    });
    if incomplete {
        response["status"] = json!("incomplete");
        response["incomplete_details"] = json!({"reason":"max_output_tokens"});
    }
    response
}

/// responses request body → anthropic messages request body. Anthropic
/// requires max_tokens; defaults to 4096 when the source has none.
pub fn responses_req_to_anthropic_req(v: &Value, resolved_model: &str) -> Value {
    let mut out = Map::new();
    out.insert("model".into(), json!(resolved_model));
    out.insert("max_tokens".into(), v.get("max_output_tokens").cloned().unwrap_or(json!(4096)));
    if let Some(instr) = v.get("instructions") { out.insert("system".into(), instr.clone()); }
    let mut messages: Vec<Value> = Vec::new();
    match v.get("input") {
        Some(Value::String(s)) => messages.push(json!({"role": "user", "content": s})),
        Some(Value::Array(items)) => {
            for item in items {
                match item.get("type").and_then(Value::as_str) {
                    Some("function_call") => {
                        // tool_use blocks attach to a trailing assistant message.
                        let call_id = item.get("call_id").or_else(|| item.get("id")).and_then(Value::as_str).unwrap_or_default();
                        let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
                        let args = item.get("arguments").cloned().unwrap_or(json!({}));
                        let input_val = match &args {
                            Value::String(s) => serde_json::from_str::<Value>(s).unwrap_or(json!({})),
                            other => other.clone(),
                        };
                        let block = json!({"type": "tool_use", "id": call_id, "name": name, "input": input_val});
                        push_anthropic_message(&mut messages, "assistant", vec![block]);
                    }
                    Some("custom_tool_call") => {
                        let call_id = item.get("call_id").or_else(|| item.get("id")).and_then(Value::as_str).unwrap_or_default();
                        let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
                        let input = item.get("input").and_then(Value::as_str).unwrap_or_default();
                        let block = json!({"type": "tool_use", "id": call_id, "name": name, "input": {"input": input}});
                        push_anthropic_message(&mut messages, "assistant", vec![block]);
                    }
                    Some("function_call_output") | Some("custom_tool_call_output") => {
                        let call_id = item.get("call_id").and_then(Value::as_str).unwrap_or_default();
                        let output = item.get("output").cloned().unwrap_or(Value::Null);
                        // A tool result carrying bytes becomes a block array —
                        // Messages `tool_result` content accepts images, and
                        // flattening threw them away.
                        let content = match responses_content_to_anthropic(&output) {
                            Some(blocks) => Value::Array(blocks),
                            None => Value::String(tool_output_text(output)),
                        };
                        let block = json!({"type": "tool_result", "tool_use_id": call_id, "content": content});
                        push_anthropic_message(&mut messages, "user", vec![block]);
                    }
                    Some("message" | "agent_message") | None => {
                        let Some(role) = input_message_role(item) else { continue; };
                        // `developer` is a user-visible instruction block; the
                        // Messages API only knows user/assistant.
                        let role = if role == "assistant" { "assistant" } else { "user" };
                        let content = item.get("content").cloned().unwrap_or(Value::Null);
                        if let Some(blocks) = responses_content_to_anthropic(&content) {
                            push_anthropic_message(&mut messages, role, blocks);
                            continue;
                        }
                        let text = flatten_content(content);
                        let text = text.as_str().unwrap_or_default();
                        if text.is_empty() { continue; }
                        push_anthropic_message(&mut messages, role, vec![json!({"type": "text", "text": text})]);
                    }
                    // Encrypted reasoning, tool-definition carriers and other
                    // Codex-only items have no Messages representation.
                    _ => {}
                }
            }
        }
        _ => {}
    }
    if !messages.is_empty() { out.insert("messages".into(), Value::Array(messages)); }
    let collected = collect_tools(v, false);
    if !collected.tools.is_empty() {
        let mapped: Vec<Value> = collected.tools.iter().filter_map(|t| {
            let f = t.get("function")?;
            let name = f.get("name").and_then(Value::as_str)?;
            Some(json!({
                "name": name,
                "description": f.get("description").cloned().unwrap_or(Value::Null),
                "input_schema": f.get("parameters").cloned().unwrap_or(json!({})),
            }))
        }).collect();
        if !mapped.is_empty() { out.insert("tools".into(), Value::Array(mapped)); }
    }
    if let Some(tc) = v.get("tool_choice") {
        let mapped = match tc {
            Value::String(s) if s == "required" => json!({"type": "any"}),
            Value::String(s) if s == "none" => json!({"type": "none"}),
            Value::String(_) => json!({"type": "auto"}),
            Value::Object(_) => {
                let name = tc["name"].as_str().unwrap_or_default();
                if name.is_empty() { json!({"type": "auto"}) } else { json!({"type": "tool", "name": name}) }
            }
            _ => json!({"type": "auto"}),
        };
        out.insert("tool_choice".into(), mapped);
    }
    // Streaming stays streaming across the conversion: the Anthropic SSE is
    // fed through `AnthropicToResponsesConverter` rather than buffered.
    if let Some(stream) = v.get("stream") {
        out.insert("stream".into(), stream.clone());
    }
    Value::Object(out)
}

/// anthropic messages reply → responses-format response object. `max_tokens`
/// stop reason maps to Responses `incomplete` status with details.
pub fn anthropic_resp_to_responses_resp(anth: &Value, model: &str) -> Value {
    let mut output: Vec<Value> = Vec::new();
    for b in anth["content"].as_array().into_iter().flatten() {
        match b.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(t) = b.get("text").and_then(Value::as_str) {
                    if !t.is_empty() {
                        output.push(json!({
                            "type": "message",
                            "id": format!("msg_{}", uuid_simple()),
                            "role": "assistant",
                            "status": "completed",
                            "content": [{"type": "output_text", "text": t}],
                        }));
                    }
                }
            }
            Some("tool_use") => {
                output.push(function_call_item(
                    b.get("id").and_then(Value::as_str).unwrap_or_default(),
                    b.get("name").and_then(Value::as_str).unwrap_or_default(),
                    b.get("input").cloned().unwrap_or(json!({})),
                ));
            }
            _ => {}
        }
    }
    let incomplete = anth["stop_reason"].as_str() == Some("max_tokens");
    let usage = &anth["usage"];
    let mut resp = json!({
        "id": anth.get("id").cloned().unwrap_or_else(|| json!(format!("resp_{}", uuid_simple()))),
        "object": "response",
        "model": model,
        "status": if incomplete { "incomplete" } else { "completed" },
        "output": Value::Array(output),
        "usage": {
            "input_tokens": usage["input_tokens"].as_i64().unwrap_or(0),
            "output_tokens": usage["output_tokens"].as_i64().unwrap_or(0),
            "input_tokens_details": {
                "cached_tokens": usage["cache_read_input_tokens"].as_i64().unwrap_or(0)
            },
        },
    });
    if incomplete {
        resp["incomplete_details"] = json!({"reason": "max_output_tokens"});
    }
    resp
}

/// Detect if an error body suggests the upstream doesn't support /responses
pub fn is_responses_unsupported(error_body: &str) -> bool {
    let lower = error_body.to_lowercase();
    lower.contains("unknown endpoint")
        || lower.contains("unsupported")
        || lower.contains("not found")
        || (lower.contains("404") && lower.contains("responses"))
        || lower.contains("no such")
        || lower.contains("invalid endpoint")
        || lower.contains("is not a registered")
        || lower.contains("not a registered api route")
}

// ---------------------------------------------------------------------------
// Streaming converters: Responses SSE → Chat SSE / Anthropic SSE
// ---------------------------------------------------------------------------

/// Parse SSE event type and data payload
fn parse_event_type(event_text: &str) -> &str {
    for line in event_text.lines() {
        let t = line.trim();
        if let Some(v) = t.strip_prefix("event:") {
            return v.trim();
        }
    }
    ""
}

/// Resolve an SSE event's type. Prefer the `event:` line; when the upstream omits
/// it and carries the type only inside the JSON payload, fall back to the body's
/// `type` field. The Codex/ChatGPT Responses backend (`chatgpt.com/backend-api/codex`)
/// streams `data:` lines with no `event:` line — without this fallback every
/// branch below is skipped and the reply degrades to an empty message
/// (2026-10-12: `op`/gpt-6-luna streamed no `content_block_delta`).
fn resolve_event_type<'a>(event_text: &'a str, data: &'a Value) -> &'a str {
    let from_line = parse_event_type(event_text);
    if from_line.is_empty() {
        data.get("type").and_then(Value::as_str).unwrap_or("")
    } else {
        from_line
    }
}

fn sse_data(event_text: &str) -> Option<&str> {
    for line in event_text.lines() {
        let t = line.trim();
        if let Some(v) = t.strip_prefix("data:") {
            let p = v.trim();
            if !p.is_empty() {
                return Some(p);
            }
        }
    }
    None
}

#[derive(Clone)]
struct StreamFunctionCall {
    index: usize,
    arguments: String,
    arguments_seen: bool,
    /// The tool was declared `type:"custom"`, so `arguments` holds the tool's
    /// **raw input text** rather than a JSON object.
    custom: bool,
}

/// A `custom_tool_call` carries its payload in `input`, a raw string, not in
/// `arguments`. Reading only `arguments` made every custom call look empty.
fn call_arguments_field(item: &Value) -> Option<&str> {
    item.get("arguments")
        .and_then(Value::as_str)
        .or_else(|| item.get("input").and_then(Value::as_str))
}

fn response_function_call(item: &Value) -> Option<(&str, &str, &str, &str)> {
    // `custom_tool_call` is the same shape with a different type tag and an
    // `input` field instead of `arguments`. Filtering on `function_call` alone
    // dropped every custom call — Codex's `exec` — so the downstream Chat or
    // Messages client saw a completion with no tool call at all. With several
    // custom calls in one turn the reply came back entirely empty.
    match item.get("type").and_then(Value::as_str) {
        Some("function_call") | Some("custom_tool_call") => {}
        _ => return None,
    }
    let item_id = item.get("id").and_then(Value::as_str)?;
    let call_id = item.get("call_id").and_then(Value::as_str).unwrap_or(item_id);
    let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
    // A name-less function_call can't become a tool_use block: the Anthropic
    // SDK rejects the message outright ("tool_calls without a complete id and
    // function name"), so refusing here keeps the rest of the reply usable.
    // Both the streaming and non-streaming responses paths funnel through this
    // one chokepoint.
    if call_id.is_empty() || name.is_empty() {
        tracing::warn!(
            item_id,
            has_call_id = !call_id.is_empty(),
            has_name = !name.is_empty(),
            "responses function_call without a name; dropped"
        );
        return None;
    }
    let arguments = call_arguments_field(item).unwrap_or_default();
    Some((item_id, call_id, name, arguments))
}

/// Whether an output item declares a `type:"custom"` tool.
fn is_custom_call_item(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("custom_tool_call")
}

/// Message from a Responses failure event, accepting both the nested
/// `response.error` shape and the flat `{type:"error",message}` one.
pub fn response_event_error(data: &Value) -> String {
    data.get("error")
        .and_then(|error| error.get("message").or_else(|| error.get("code")))
        .and_then(Value::as_str)
        .or_else(|| data.get("message").and_then(Value::as_str))
        .unwrap_or("Responses upstream terminated without a usable completion")
        .to_string()
}

fn incomplete_reason(data: &Value) -> Option<&str> {
    data.get("response")
        .and_then(|response| response.get("incomplete_details"))
        .or_else(|| data.get("incomplete_details"))
        .and_then(|details| details.get("reason"))
        .and_then(Value::as_str)
}

/// Responses SSE → OpenAI Chat SSE
pub struct ResponsesToChatConverter {
    model: String,
    id: String,
    created: i64,
    last_usage: Option<Value>,
    function_calls: HashMap<String, StreamFunctionCall>,
    next_tool_index: usize,
    role_sent: bool,
    text: String,
    incomplete_max_tokens: bool,
    terminal: bool,
    finished: bool,
    /// 上游明确报了错（`response.failed` / `error` / `response.error`，或
    /// `response.incomplete` 且不是撞 max_tokens）。与 `terminal` 分开：
    /// 错误事件同样要终止流，所以 `terminal=true`，但**不能**因此被当成
    /// 成功记账（否则会写 success=1 并解除账户冷却）。
    failed: bool,
}

impl ResponsesToChatConverter {
    pub fn new(model: &str) -> Self {
        Self {
            model: model.to_string(),
            id: format!("chatcmpl_{}", uuid_simple()),
            created: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64,
            last_usage: None,
            function_calls: HashMap::new(),
            next_tool_index: 0,
            role_sent: false,
            text: String::new(),
            incomplete_max_tokens: false,
            terminal: false,
            finished: false,
            failed: false,
        }
    }

    fn chunk(&self, delta: Value) -> String {
        format!("data: {}\n\n", json!({
            "id": self.id, "object": "chat.completion.chunk", "created": self.created,
            "model": self.model, "choices": [{"index": 0, "delta": delta, "finish_reason": null}]
        }))
    }

    fn send_role(&mut self, out: &mut Vec<String>) {
        if self.role_sent { return; }
        self.role_sent = true;
        out.push(self.chunk(json!({"role":"assistant","content":null})));
    }

    fn open_call(&mut self, item: &Value, out: &mut Vec<String>) {
        let Some((item_id, call_id, name, arguments)) = response_function_call(item) else { return };
        if self.function_calls.contains_key(item_id) { return; }
        let index = self.next_tool_index;
        self.next_tool_index += 1;
        self.send_role(out);
        self.function_calls.insert(item_id.to_string(), StreamFunctionCall {
            index, arguments: String::new(), arguments_seen: false,
            custom: is_custom_call_item(item),
        });
        out.push(self.chunk(json!({"tool_calls":[{
            "index":index, "id":call_id, "type":"function", "function":{"name":name,"arguments":""}
        }]})));
        self.emit_call_arguments(item_id, arguments, out);
    }

    fn emit_call_arguments(&mut self, item_id: &str, arguments: &str, out: &mut Vec<String>) {
        let (index, suffix) = {
            let Some(call) = self.function_calls.get_mut(item_id) else { return };
            let suffix = arguments.strip_prefix(&call.arguments).unwrap_or(arguments).to_string();
            if suffix.is_empty() { return; }
            call.arguments.push_str(&suffix);
            call.arguments_seen = true;
            (call.index, suffix)
        };
        out.push(self.chunk(json!({"tool_calls":[{"index":index,"function":{"arguments":suffix}}]})));
    }

    fn emit_completed_output(&mut self, response: &Value, out: &mut Vec<String>) {
        for item in response.get("output").and_then(Value::as_array).into_iter().flatten() {
            self.open_call(item, out);
            if let Some((item_id, _, _, arguments)) = response_function_call(item) {
                self.emit_call_arguments(item_id, arguments, out);
            }
        }
        let full_text = extract_responses_text(response);
        let suffix = full_text.strip_prefix(&self.text).unwrap_or(&full_text);
        if !suffix.is_empty() {
            self.text.push_str(suffix);
            self.send_role(out);
            out.push(self.chunk(json!({"content":suffix})));
        }
    }

    pub fn is_done(&self) -> bool { self.terminal }

    /// 上游报了错 —— 记账时不能算成功（`is_done()` 只表示「流可以停了」）。
    pub fn is_failed(&self) -> bool { self.failed }

    pub fn usage_tokens(&self) -> (i64, i64) {
        let usage = self.last_usage.as_ref();
        let raw = usage.and_then(|u| u.get("input_tokens").or_else(|| u.get("prompt_tokens"))).and_then(Value::as_i64).unwrap_or(0);
        let (read, _) = self.usage_cache();
        let fresh = (raw - read).max(0);
        (
            fresh,
            usage.and_then(|u| u.get("output_tokens").or_else(|| u.get("completion_tokens"))).and_then(Value::as_i64).unwrap_or(0),
        )
    }

    /// Cache token counts — 4-store-3-display: creation always 0 for /responses.
    pub fn usage_cache(&self) -> (i64, i64) {
        self.last_usage.as_ref().map(super::anthropic_openai::cache_usage_from_openai).unwrap_or((0, 0))
    }

    pub fn feed(&mut self, event_text: &str) -> Vec<String> {
        let mut out = Vec::new();
        let Some(data_str) = sse_data(event_text) else { return out };
        if data_str == "[DONE]" { self.terminal = true; return out; }
        let Ok(mut data) = serde_json::from_str::<Value>(data_str) else { return out };
        // codex 私有后端事件规范化：`response.done` → `response.completed`，
        // 非法 `status` 删掉（否则下游按未知状态走失败分支）。
        crate::codex_compat::normalize_backend_event(&mut data);
        let etype = resolve_event_type(event_text, &data);
        if let Some(usage) = data.get("usage").or_else(|| data.get("response").and_then(|r| r.get("usage"))) {
            if usage.is_object() { self.last_usage = Some(usage.clone()); }
        }
        if etype == "response.output_item.added" {
            self.open_call(&data["item"], &mut out);
        } else if etype == "response.function_call_arguments.delta" {
            if let (Some(item_id), Some(delta)) = (data.get("item_id").and_then(Value::as_str), data.get("delta").and_then(Value::as_str)) {
                self.emit_call_arguments(item_id, &format!("{}{}", self.function_calls.get(item_id).map(|call| call.arguments.as_str()).unwrap_or_default(), delta), &mut out);
            }
        } else if etype == "response.function_call_arguments.done" {
            if let (Some(item_id), Some(arguments)) = (data.get("item_id").and_then(Value::as_str), data.get("arguments").and_then(Value::as_str)) {
                self.emit_call_arguments(item_id, arguments, &mut out);
            }
        } else if etype == "response.custom_tool_call_input.delta" || etype == "response.custom_tool_call_input.done" {
            // A custom tool streams its raw input through these events instead of
            // the `arguments` pair above. Without this branch the input never
            // reached the client, and the tool call arrived with no payload.
            let chunk = data
                .get("delta")
                .and_then(Value::as_str)
                .or_else(|| data.get("input").and_then(Value::as_str));
            if let (Some(item_id), Some(chunk)) = (data.get("item_id").and_then(Value::as_str), chunk) {
                self.emit_call_arguments(item_id, &format!("{}{}", self.function_calls.get(item_id).map(|call| call.arguments.as_str()).unwrap_or_default(), chunk), &mut out);
            }
        } else if etype == "response.output_item.done" {
            self.open_call(&data["item"], &mut out);
            if let Some((item_id, _, _, arguments)) = response_function_call(&data["item"]) {
                self.emit_call_arguments(item_id, arguments, &mut out);
            }
        } else if etype == "response.output_text.delta" {
            if let Some(delta) = data.get("delta").or_else(|| data.get("text")).and_then(Value::as_str) {
                if !delta.is_empty() { self.send_role(&mut out); self.text.push_str(delta); out.push(self.chunk(json!({"content":delta}))); }
            }
        } else if etype == "response.completed" {
            if let Some(response) = data.get("response") { self.emit_completed_output(response, &mut out); }
            self.terminal = true;
        } else if etype == "response.incomplete" {
            self.terminal = true;
            self.incomplete_max_tokens = incomplete_reason(&data) == Some("max_output_tokens");
            if !self.incomplete_max_tokens {
                self.failed = true;
                out.push(format!("data: {}\n\n", json!({"error":{"message":response_event_error(&data),"type":"server_error"}})));
                out.push("data: [DONE]\n\n".to_string());
                self.finished = true;
            }
        } else if etype == "response.failed" || etype == "error" || etype == "response.error" {
            self.terminal = true;
            self.finished = true;
            self.failed = true;
            out.push(format!("data: {}\n\n", json!({"error":{"message":response_event_error(&data),"type":"server_error"}})));
            out.push("data: [DONE]\n\n".to_string());
        }
        out
    }

    pub fn finish(&mut self) -> Vec<String> {
        if self.finished { return Vec::new(); }
        self.finished = true;
        let finish_reason = if self.incomplete_max_tokens { "length" } else if self.function_calls.is_empty() { "stop" } else { "tool_calls" };
        let finish_reason = if self.terminal { finish_reason } else { "length" };
        vec![format!("data: {}\n\n", json!({
            "id":self.id, "object":"chat.completion.chunk", "created":self.created, "model":self.model,
            "choices":[{"index":0,"delta":{},"finish_reason":finish_reason}],
            "usage":self.last_usage.clone().unwrap_or(json!({}))
        })), "data: [DONE]\n\n".to_string()]
    }
}

/// Responses SSE → Anthropic SSE
pub struct ResponsesToAnthropicConverter {
    message_id: String,
    model: String,
    started: bool,
    text_index: Option<usize>,
    text: String,
    next_content_index: usize,
    function_calls: HashMap<String, StreamFunctionCall>,
    last_usage: Option<Value>,
    incomplete_max_tokens: bool,
    terminal: bool,
    finished: bool,
    /// 见 `ResponsesToChatConverter::failed`。
    failed: bool,
}

impl ResponsesToAnthropicConverter {
    pub fn new(model: &str) -> Self {
        Self {
            message_id: format!("msg_{}", uuid_simple()), model: model.to_string(), started: false,
            text_index: None, text: String::new(), next_content_index: 0, function_calls: HashMap::new(),
            last_usage: None, incomplete_max_tokens: false, terminal: false, finished: false, failed: false,
        }
    }

    fn start_message(&mut self, out: &mut Vec<String>) {
        if self.started { return; }
        self.started = true;
        out.push(sse_event("message_start", json!({"type":"message_start","message":{"id":self.message_id,"type":"message","role":"assistant","model":self.model,"content":[],"usage":{"input_tokens":0,"output_tokens":0}}})));
    }

    fn start_text(&mut self, out: &mut Vec<String>) -> usize {
        if let Some(index) = self.text_index { return index; }
        self.start_message(out);
        let index = self.next_content_index;
        self.next_content_index += 1;
        self.text_index = Some(index);
        out.push(sse_event("content_block_start", json!({"type":"content_block_start","index":index,"content_block":{"type":"text","text":""}})));
        index
    }

    fn open_call(&mut self, item: &Value, out: &mut Vec<String>) {
        let Some((item_id, call_id, name, arguments)) = response_function_call(item) else { return };
        if self.function_calls.contains_key(item_id) { return; }
        self.start_message(out);
        let index = self.next_content_index;
        self.next_content_index += 1;
        self.function_calls.insert(item_id.to_string(), StreamFunctionCall { index, arguments: String::new(), arguments_seen: false, custom: is_custom_call_item(item) });
        out.push(sse_event("content_block_start", json!({"type":"content_block_start","index":index,"content_block":{"type":"tool_use","id":call_id,"name":name,"input":{}}})));
        self.emit_call_arguments(item_id, arguments, out);
    }

    fn emit_call_arguments(&mut self, item_id: &str, arguments: &str, out: &mut Vec<String>) {
        let Some(call) = self.function_calls.get_mut(item_id) else { return };
        let suffix = arguments.strip_prefix(&call.arguments).unwrap_or(arguments);
        if suffix.is_empty() { return; }
        call.arguments.push_str(suffix);
        call.arguments_seen = true;
        // A custom call's payload is raw text, and a Messages `tool_use.input`
        // must be an object. `partial_json` only appends, so the wrapper cannot
        // be streamed piece by piece — accumulate and flush once at close.
        if call.custom { return; }
        out.push(sse_event("content_block_delta", json!({"type":"content_block_delta","index":call.index,"delta":{"type":"input_json_delta","partial_json":suffix}})));
    }

    /// Emit the buffered raw input of every custom call as one wrapped object.
    /// Runs before the `content_block_stop` frames so each block still closes
    /// with its input complete.
    fn flush_custom_calls(&mut self, out: &mut Vec<String>) {
        let mut custom = self
            .function_calls
            .iter_mut()
            .filter(|(_, call)| call.custom && !call.arguments.is_empty())
            .collect::<Vec<_>>();
        custom.sort_by_key(|(_, call)| call.index);
        for (_, call) in custom {
            let payload = json!({"input": call.arguments}).to_string();
            call.arguments_seen = true;
            out.push(sse_event("content_block_delta", json!({"type":"content_block_delta","index":call.index,"delta":{"type":"input_json_delta","partial_json":payload}})));
        }
    }

    fn emit_text(&mut self, text: &str, out: &mut Vec<String>) {
        if text.is_empty() { return; }
        let index = self.start_text(out);
        self.text.push_str(text);
        out.push(sse_event("content_block_delta", json!({"type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":text}})));
    }

    fn emit_completed_output(&mut self, response: &Value, out: &mut Vec<String>) {
        for item in response.get("output").and_then(Value::as_array).into_iter().flatten() {
            self.open_call(item, out);
            if let Some((item_id, _, _, arguments)) = response_function_call(item) {
                self.emit_call_arguments(item_id, arguments, out);
            }
        }
        let full_text = extract_responses_text(response);
        let suffix = full_text.strip_prefix(&self.text).unwrap_or(&full_text).to_string();
        self.emit_text(&suffix, out);
    }

    pub fn is_done(&self) -> bool { self.terminal }

    /// 上游报了错 —— 记账时不能算成功（`is_done()` 只表示「流可以停了」）。
    pub fn is_failed(&self) -> bool { self.failed }

    pub fn usage_tokens(&self) -> (i64, i64) {
        let usage = self.last_usage.as_ref();
        let raw = usage.and_then(|u| u.get("input_tokens").or_else(|| u.get("prompt_tokens"))).and_then(Value::as_i64).unwrap_or(0);
        let (read, _) = self.usage_cache();
        let fresh = (raw - read).max(0);
        (
            fresh,
            usage.and_then(|u| u.get("output_tokens").or_else(|| u.get("completion_tokens"))).and_then(Value::as_i64).unwrap_or(0),
        )
    }

    /// Cache token counts — 4-store-3-display: creation always 0 for /responses.
    pub fn usage_cache(&self) -> (i64, i64) {
        self.last_usage.as_ref().map(super::anthropic_openai::cache_usage_from_openai).unwrap_or((0, 0))
    }

    pub fn feed(&mut self, event_text: &str) -> Vec<String> {
        let mut out = Vec::new();
        let Some(data_str) = sse_data(event_text) else { return out };
        if data_str == "[DONE]" { self.terminal = true; return out; }
        let Ok(mut data) = serde_json::from_str::<Value>(data_str) else { return out };
        // codex 私有后端事件规范化：`response.done` → `response.completed`，
        // 非法 `status` 删掉（否则下游按未知状态走失败分支）。
        crate::codex_compat::normalize_backend_event(&mut data);
        let etype = resolve_event_type(event_text, &data);
        if let Some(usage) = data.get("usage").or_else(|| data.get("response").and_then(|r| r.get("usage"))) {
            if usage.is_object() { self.last_usage = Some(usage.clone()); }
        }
        if etype == "response.output_item.added" {
            self.open_call(&data["item"], &mut out);
        } else if etype == "response.function_call_arguments.delta" {
            if let (Some(item_id), Some(delta)) = (data.get("item_id").and_then(Value::as_str), data.get("delta").and_then(Value::as_str)) {
                let arguments = format!("{}{}", self.function_calls.get(item_id).map(|call| call.arguments.as_str()).unwrap_or_default(), delta);
                self.emit_call_arguments(item_id, &arguments, &mut out);
            }
        } else if etype == "response.function_call_arguments.done" {
            if let (Some(item_id), Some(arguments)) = (data.get("item_id").and_then(Value::as_str), data.get("arguments").and_then(Value::as_str)) {
                self.emit_call_arguments(item_id, arguments, &mut out);
            }
        } else if etype == "response.custom_tool_call_input.delta" || etype == "response.custom_tool_call_input.done" {
            // A custom tool streams its raw input through these events instead of
            // the `arguments` pair above. `emit_call_arguments` buffers them and
            // `finish` flushes the wrapped object, so a parallel batch still gets
            // one complete `input` per block.
            let chunk = data
                .get("delta")
                .and_then(Value::as_str)
                .or_else(|| data.get("input").and_then(Value::as_str));
            if let (Some(item_id), Some(chunk)) = (data.get("item_id").and_then(Value::as_str), chunk) {
                self.emit_call_arguments(item_id, &format!("{}{}", self.function_calls.get(item_id).map(|call| call.arguments.as_str()).unwrap_or_default(), chunk), &mut out);
            }
        } else if etype == "response.output_item.done" {
            self.open_call(&data["item"], &mut out);
            if let Some((item_id, _, _, arguments)) = response_function_call(&data["item"]) {
                self.emit_call_arguments(item_id, arguments, &mut out);
            }
        } else if etype == "response.output_text.delta" {
            if let Some(delta) = data.get("delta").or_else(|| data.get("text")).and_then(Value::as_str) { self.emit_text(delta, &mut out); }
        } else if etype == "response.completed" {
            if let Some(response) = data.get("response") { self.emit_completed_output(response, &mut out); }
            self.terminal = true;
        } else if etype == "response.incomplete" {
            self.terminal = true;
            self.incomplete_max_tokens = incomplete_reason(&data) == Some("max_output_tokens");
            if !self.incomplete_max_tokens {
                self.finished = true;
                self.failed = true;
                out.push(sse_event("error", json!({"type":"error","error":{"type":"api_error","message":response_event_error(&data)}})));
            }
        } else if etype == "response.failed" || etype == "error" || etype == "response.error" {
            self.terminal = true;
            self.finished = true;
            self.failed = true;
            out.push(sse_event("error", json!({"type":"error","error":{"type":"api_error","message":response_event_error(&data)}})));
        }
        out
    }

    pub fn finish(&mut self) -> Vec<String> {
        if self.finished { return Vec::new(); }
        self.finished = true;
        let mut out = Vec::new();
        self.start_message(&mut out);
        if let Some(index) = self.text_index { out.push(sse_event("content_block_stop", json!({"type":"content_block_stop","index":index}))); }
        self.flush_custom_calls(&mut out);
        let mut calls = self.function_calls.values().collect::<Vec<_>>();
        calls.sort_by_key(|call| call.index);
        for call in calls { out.push(sse_event("content_block_stop", json!({"type":"content_block_stop","index":call.index}))); }
        let stop_reason = if self.incomplete_max_tokens { "max_tokens" } else if self.function_calls.is_empty() { "end_turn" } else { "tool_use" };
        let usage = self.last_usage.as_ref();
        let raw_input = usage.and_then(|u| u.get("input_tokens").or_else(|| u.get("prompt_tokens"))).and_then(Value::as_i64).unwrap_or(0).max(0);
        let output = usage.and_then(|u| u.get("output_tokens").or_else(|| u.get("completion_tokens"))).and_then(Value::as_i64).unwrap_or(0).max(0);
        let (cache_read, cache_create) = self.usage_cache();
        let fresh_input = (raw_input - cache_read).max(0);
        let canonical_usage = json!({
            "input_tokens": fresh_input,
            "output_tokens": output,
            "cache_read_input_tokens": cache_read,
            "cache_creation_input_tokens": cache_create,
        });
        out.push(sse_event("message_delta", json!({"type":"message_delta","delta":{"stop_reason":stop_reason,"stop_sequence":null},"usage":canonical_usage})));
        out.push(sse_event("message_stop", json!({"type":"message_stop"})));
        out
    }
}

/// OpenAI Chat SSE → Responses SSE. The inverse of `ResponsesToChatConverter`:
/// text deltas become `response.output_text.delta`, Chat `tool_calls` fragments
/// become `function_call` items, and the terminal Chat chunk becomes
/// `response.completed`.
pub struct ChatToResponsesConverter {
    response_id: String,
    model: String,
    created_at: i64,
    started: bool,
    items: Vec<OutputItem>,
    /// chat `tool_calls[].index` → index into `items`.
    tool_items: HashMap<u64, usize>,
    /// chat `tool_calls[].index` → (id, name, arguments-so-far) held until both
    /// id and name are known. Opening the item earlier would emit an
    /// `output_item.added` with an empty `call_id`/`name`, which Responses
    /// clients use to address the call — the same trap `OpenAISseConverter`
    /// documents for tool_use blocks.
    pending_calls: HashMap<u64, (String, String, String)>,
    /// Tool names the client declared `type:"custom"` (Codex `exec`, …).
    /// Their calls must come back as `custom_tool_call`, not `function_call`.
    contract: ChatToolContract,
    last_usage: Option<Value>,
    finish_reason: Option<String>,
    terminal: bool,
    finished: bool,
    failure_reason: Option<&'static str>,
}

impl ChatToResponsesConverter {
    pub fn new(model: &str) -> Self {
        Self {
            response_id: format!("resp_{}", uuid_simple()),
            model: model.to_string(),
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64,
            started: false,
            items: Vec::new(),
            tool_items: HashMap::new(),
            pending_calls: HashMap::new(),
            contract: ChatToolContract::default(),
            last_usage: None,
            finish_reason: None,
            terminal: false,
            finished: false,
            failure_reason: None,
        }
    }

    /// Mark which tool names are `type:"custom"` in the client's request.
    /// Must be called before feeding chunks; only affects how tool calls are
    /// shaped on the way back.
    pub fn set_custom_tools(&mut self, names: HashSet<String>) {
        self.contract = ChatToolContract { custom_names: names, ..Default::default() };
    }

    pub fn set_tool_contract(&mut self, contract: ChatToolContract) {
        self.contract = contract;
    }

    fn start(&mut self, out: &mut Vec<String>) {
        if self.started {
            return;
        }
        self.started = true;
        out.push(sse_event(
            "response.created",
            json!({
                "type": "response.created",
                "response": {
                    "id": self.response_id,
                    "object": "response",
                    "created_at": self.created_at,
                    "status": "in_progress",
                    "model": self.model,
                    "output": [],
                }
            }),
        ));
    }

    fn push_item(&mut self, kind: OutputItemKind, out: &mut Vec<String>) -> usize {
        self.start(out);
        let output_index = self.items.len();
        let (id, call_id, name) = match kind {
            OutputItemKind::Message => (format!("msg_{}", uuid_simple()), String::new(), String::new()),
            OutputItemKind::FunctionCall => (format!("fc_{}", uuid_simple()), String::new(), String::new()),
            OutputItemKind::CustomToolCall => (format!("ctc_{}", uuid_simple()), String::new(), String::new()),
            OutputItemKind::Reasoning => (format!("rs_{}", uuid_simple()), String::new(), String::new()),
        };
        let item = OutputItem { id, kind, output_index, text: String::new(), call_id, name, arguments: String::new(), args_emitted: false, closed: false };
        let added = item.added();
        let item_id = item.id.clone();
        self.items.push(item);
        out.push(sse_event(
            "response.output_item.added",
            json!({"type": "response.output_item.added", "output_index": output_index, "item": added}),
        ));
        if kind == OutputItemKind::Message {
            out.push(sse_event(
                "response.content_part.added",
                json!({
                    "type": "response.content_part.added",
                    "item_id": item_id,
                    "output_index": output_index,
                    "content_index": 0,
                    "part": {"type": "output_text", "text": ""},
                }),
            ));
        }
        output_index
    }

    fn emit_text(&mut self, text: &str, out: &mut Vec<String>) {
        if text.is_empty() {
            return;
        }
        let index = self
            .items
            .last()
            .filter(|item| item.kind == OutputItemKind::Message && !item.closed)
            .map(|item| item.output_index);
        let index = match index {
            Some(index) => index,
            None => self.push_item(OutputItemKind::Message, out),
        };
        let item = &mut self.items[index];
        item.text.push_str(text);
        let item_id = item.id.clone();
        out.push(sse_event(
            "response.output_text.delta",
            json!({
                "type": "response.output_text.delta",
                "item_id": item_id,
                "output_index": index,
                "content_index": 0,
                "delta": text,
            }),
        ));
    }

    fn emit_reasoning(&mut self, text: &str, out: &mut Vec<String>) {
        if text.is_empty() {
            return;
        }
        let index = self
            .items
            .iter()
            .find(|item| item.kind == OutputItemKind::Reasoning && !item.closed)
            .map(|item| item.output_index);
        let index = match index {
            Some(index) => index,
            None => self.push_item(OutputItemKind::Reasoning, out),
        };
        let item = &mut self.items[index];
        item.text.push_str(text);
        let item_id = item.id.clone();
        out.push(sse_event(
            "response.reasoning_summary_text.delta",
            json!({
                "type": "response.reasoning_summary_text.delta",
                "item_id": item_id,
                "output_index": index,
                "summary_index": 0,
                "delta": text,
            }),
        ));
    }

    /// One Chat `tool_calls` fragment. Identity (`id`, `function.name`) may
    /// arrive on the first fragment only; the item is opened once both are
    /// known, and everything buffered so far is emitted as one delta.
    fn emit_tool_delta(&mut self, fragment: &Value, out: &mut Vec<String>) {
        let chat_index = fragment.get("index").and_then(Value::as_u64).unwrap_or(0);
        let call_id = fragment.get("id").and_then(Value::as_str).unwrap_or_default();
        let name = fragment
            .get("function")
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let arguments = fragment
            .get("function")
            .and_then(|f| f.get("arguments"))
            .and_then(Value::as_str)
            .unwrap_or_default();

        if let Some(&item_index) = self.tool_items.get(&chat_index) {
            let item = &mut self.items[item_index];
            item.arguments.push_str(arguments);
            // Custom tools stream their raw input as one block at close time
            // (`response.custom_tool_call_input.delta`); JSON argument deltas
            // would expose the `{"input": …}` envelope instead of the text.
            if !arguments.is_empty() && item.kind == OutputItemKind::FunctionCall {
                let item_id = item.id.clone();
                let output_index = item.output_index;
                out.push(sse_event(
                    "response.function_call_arguments.delta",
                    json!({
                        "type": "response.function_call_arguments.delta",
                        "item_id": item_id,
                        "output_index": output_index,
                        "delta": arguments,
                    }),
                ));
            }
            return;
        }

        let pending = self.pending_calls.entry(chat_index).or_default();
        if !call_id.is_empty() {
            pending.0 = call_id.to_string();
        }
        if !name.is_empty() {
            pending.1 = name.to_string();
        }
        pending.2.push_str(arguments);
        if pending.0.is_empty() || pending.1.is_empty() {
            return;
        }
        let (call_id, name, buffered) = self
            .pending_calls
            .remove(&chat_index)
            .unwrap_or_default();
        if self.contract.unknown(&name) {
            self.fail(UNKNOWN_TOOL, None, out);
            return;
        }
        let index = self.push_tool_item(&call_id, &name, out);
        self.tool_items.insert(chat_index, index);
        let item_id = self.items[index].id.clone();
        let output_index = self.items[index].output_index;
        self.items[index].arguments = buffered.clone();
        let is_function_call = self.items[index].kind == OutputItemKind::FunctionCall;
        if !buffered.is_empty() {
            self.items[index].args_emitted = true;
            if is_function_call {
                out.push(sse_event(
                    "response.function_call_arguments.delta",
                    json!({
                        "type": "response.function_call_arguments.delta",
                        "item_id": item_id,
                        "output_index": output_index,
                        "delta": buffered,
                    }),
                ));
            }
        }
    }

    /// Open a `function_call` item whose identity is already known, so the
    /// `output_item.added` event is addressable from the very first frame.
    fn push_tool_item(&mut self, call_id: &str, name: &str, out: &mut Vec<String>) -> usize {
        self.start(out);
        let output_index = self.items.len();
        let kind = if self.contract.custom_names.contains(name) {
            OutputItemKind::CustomToolCall
        } else {
            OutputItemKind::FunctionCall
        };
        let id = if kind == OutputItemKind::CustomToolCall {
            format!("ctc_{}", uuid_simple())
        } else {
            format!("fc_{}", uuid_simple())
        };
        let item = OutputItem {
            id,
            kind,
            output_index,
            text: String::new(),
            call_id: call_id.to_string(),
            name: name.to_string(),
            arguments: String::new(),
            args_emitted: false,
            closed: false,
        };
        let added = self.contract.restore_namespace(item.added());
        self.items.push(item);
        out.push(sse_event(
            "response.output_item.added",
            json!({"type": "response.output_item.added", "output_index": output_index, "item": added}),
        ));
        output_index
    }

    pub fn is_done(&self) -> bool {
        self.terminal
    }

    pub fn is_failed(&self) -> bool {
        self.failure_reason.is_some()
    }

    /// Safe for usage logs. Upstream error messages may contain request data.
    pub fn failure_reason(&self) -> Option<&'static str> {
        self.failure_reason
    }

    pub fn produced_output(&self) -> bool {
        self.items.iter().any(|item| !item.text.is_empty() || !item.arguments.is_empty())
    }

    pub fn usage_tokens(&self) -> (i64, i64) {
        let usage = self.last_usage.as_ref();
        let raw = usage
            .and_then(|u| u.get("prompt_tokens").or_else(|| u.get("input_tokens")))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let (read, _) = self.usage_cache();
        let fresh = (raw - read).max(0);
        (
            fresh,
            usage
                .and_then(|u| u.get("completion_tokens").or_else(|| u.get("output_tokens")))
                .and_then(Value::as_i64)
                .unwrap_or(0),
        )
    }

    pub fn usage_cache(&self) -> (i64, i64) {
        self.last_usage
            .as_ref()
            .map(super::anthropic_openai::cache_usage_from_openai)
            .unwrap_or((0, 0))
    }

    /// `[DONE]` is not JSON, so the route layer reports it here.
    pub fn mark_done(&mut self) {
        self.terminal = true;
    }

    pub fn feed(&mut self, chunk: &Value) -> Vec<String> {
        if self.finished {
            return Vec::new();
        }
        let mut out = Vec::new();
        if let Some(error) = chunk.get("error") {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Chat upstream reported an error");
            self.fail("Chat upstream reported an error event", Some(message), &mut out);
            return out;
        }
        if let Some(usage) = chunk.get("usage") {
            if usage.is_object() {
                self.last_usage = Some(usage.clone());
            }
        }
        let Some(choice) = chunk
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
        else {
            return out;
        };
        if let Some(delta) = choice.get("delta") {
            if let Some(text) = delta.get("content").and_then(Value::as_str) {
                self.emit_text(text, &mut out);
            }
            if let Some(text) = delta.get("reasoning_content").and_then(Value::as_str) {
                self.emit_reasoning(text, &mut out);
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    self.emit_tool_delta(call, &mut out);
                    if self.is_failed() { return out; }
                }
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            if !reason.is_empty() {
                self.finish_reason = Some(reason.to_string());
            }
        }
        out
    }

    fn fail(&mut self, reason: &'static str, upstream_message: Option<&str>, out: &mut Vec<String>) {
        let message = upstream_message.unwrap_or(reason);
        self.start(out);
        self.failure_reason = Some(reason);
        self.terminal = true;
        self.finished = true;
        out.push(sse_event(
            "response.failed",
            json!({
                "type": "response.failed",
                "response": {
                    "id": self.response_id,
                    "object": "response",
                    "created_at": self.created_at,
                    "status": "failed",
                    "model": self.model,
                    "output": [],
                    "error": {"code": "server_error", "message": message},
                }
            }),
        ));
        out.push("data: [DONE]\n\n".to_string());
    }

    fn close_item(&mut self, index: usize, out: &mut Vec<String>) {
        let item = &mut self.items[index];
        if item.closed {
            return;
        }
        item.closed = true;
        let output_index = item.output_index;
        let done = self.contract.restore_namespace(item.done());
        match item.kind {
            OutputItemKind::Message => {
                let item_id = item.id.clone();
                let text = item.text.clone();
                out.push(sse_event(
                    "response.output_text.done",
                    json!({
                        "type": "response.output_text.done",
                        "item_id": item_id,
                        "output_index": output_index,
                        "content_index": 0,
                        "text": text,
                    }),
                ));
                out.push(sse_event(
                    "response.content_part.done",
                    json!({
                        "type": "response.content_part.done",
                        "item_id": item_id,
                        "output_index": output_index,
                        "content_index": 0,
                        "part": {"type": "output_text", "text": text},
                    }),
                ));
            }
            OutputItemKind::FunctionCall => {
                let item_id = item.id.clone();
                let arguments = item.arguments.clone();
                out.push(sse_event(
                    "response.function_call_arguments.done",
                    json!({
                        "type": "response.function_call_arguments.done",
                        "item_id": item_id,
                        "output_index": output_index,
                        "arguments": arguments,
                    }),
                ));
            }
            OutputItemKind::CustomToolCall => {
                let item_id = item.id.clone();
                let input = custom_input_from_arguments(&item.arguments);
                if !input.is_empty() {
                    out.push(sse_event(
                        "response.custom_tool_call_input.delta",
                        json!({
                            "type": "response.custom_tool_call_input.delta",
                            "item_id": item_id,
                            "output_index": output_index,
                            "delta": input,
                        }),
                    ));
                }
                out.push(sse_event(
                    "response.custom_tool_call_input.done",
                    json!({
                        "type": "response.custom_tool_call_input.done",
                        "item_id": item_id,
                        "output_index": output_index,
                        "input": input,
                    }),
                ));
            }
            OutputItemKind::Reasoning => {
                let item_id = item.id.clone();
                let text = item.text.clone();
                out.push(sse_event(
                    "response.reasoning_summary_text.done",
                    json!({
                        "type": "response.reasoning_summary_text.done",
                        "item_id": item_id,
                        "output_index": output_index,
                        "summary_index": 0,
                        "text": text,
                    }),
                ));
            }
        }
        out.push(sse_event(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": output_index,
                "item": done,
            }),
        ));
    }

    pub fn finish(&mut self) -> Vec<String> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        let mut out = Vec::new();
        self.start(&mut out);
        // Validate the entire batch before any custom input delta or done item.
        for item in self.items.iter().filter(|i| i.kind == OutputItemKind::CustomToolCall) {
            if let Err(reason) = self.contract.check_custom(&item.name, &item.call_id, &item.arguments) {
                self.fail(reason, None, &mut out);
                return out;
            }
        }
        if self.pending_calls.values().any(|(_, name, _)| self.contract.custom_names.contains(name)) {
            self.fail(INVALID_CUSTOM_ARGS, None, &mut out);
            return out;
        }
        // Drop incomplete tool identities: a function_call without id/name is
        // not addressable downstream (same rule as the other converters).
        let dropped: Vec<usize> = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                matches!(item.kind, OutputItemKind::FunctionCall | OutputItemKind::CustomToolCall)
                    && (item.call_id.is_empty() || item.name.is_empty())
                    && !item.closed
            })
            .map(|(index, _)| index)
            .collect();
        for index in dropped {
            tracing::warn!(
                output_index = self.items[index].output_index,
                "chat tool_calls without a complete id/name; dropped"
            );
            self.items[index].closed = true;
        }
        for index in 0..self.items.len() {
            if !self.items[index].closed {
                self.close_item(index, &mut out);
            }
        }
        let incomplete = matches!(self.finish_reason.as_deref(), Some("length"))
            || (self.finish_reason.is_none() && !self.terminal);
        let output: Vec<Value> = self
            .items
            .iter()
            .filter(|item| !(matches!(item.kind, OutputItemKind::FunctionCall | OutputItemKind::CustomToolCall) && (item.call_id.is_empty() || item.name.is_empty())))
            .map(|item| self.contract.restore_namespace(item.done()))
            .collect();
        let status = if incomplete { "incomplete" } else { "completed" };
        let response = json!({
            "id": self.response_id,
            "object": "response",
            "created_at": self.created_at,
            "status": status,
            "model": self.model,
            "output": output,
            "usage": response_usage_from_chat(self.last_usage.as_ref()),
            "incomplete_details": if incomplete {
                json!({"reason": "max_output_tokens"})
            } else {
                Value::Null
            },
        });
        let event_type = if incomplete { "response.incomplete" } else { "response.completed" };
        out.push(sse_event(
            event_type,
            json!({"type": event_type, "response": response}),
        ));
        out.push("data: [DONE]\n\n".to_string());
        out
    }
}

/// Anthropic Messages SSE → Responses SSE. The inverse of
/// `ResponsesToAnthropicConverter`: `text_delta` becomes
/// `response.output_text.delta`, `thinking_delta` becomes reasoning summary
/// deltas, `tool_use` blocks become `function_call` items, and `message_stop`
/// becomes `response.completed`.
pub struct AnthropicToResponsesConverter {
    response_id: String,
    model: String,
    created_at: i64,
    started: bool,
    items: Vec<OutputItem>,
    /// Anthropic content block index → index into `items`.
    blocks: HashMap<i64, usize>,
    last_usage: Option<Value>,
    stop_reason: Option<String>,
    terminal: bool,
    finished: bool,
    failed: bool,
}

impl AnthropicToResponsesConverter {
    pub fn new(model: &str) -> Self {
        Self {
            response_id: format!("resp_{}", uuid_simple()),
            model: model.to_string(),
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64,
            started: false,
            items: Vec::new(),
            blocks: HashMap::new(),
            last_usage: None,
            stop_reason: None,
            terminal: false,
            finished: false,
            failed: false,
        }
    }

    fn start(&mut self, out: &mut Vec<String>) {
        if self.started {
            return;
        }
        self.started = true;
        out.push(sse_event(
            "response.created",
            json!({
                "type": "response.created",
                "response": {
                    "id": self.response_id,
                    "object": "response",
                    "created_at": self.created_at,
                    "status": "in_progress",
                    "model": self.model,
                    "output": [],
                }
            }),
        ));
    }

    fn merge_usage(&mut self, usage: &Value) {
        if !usage.is_object() {
            return;
        }
        let existing = self.last_usage.get_or_insert_with(|| json!({}));
        if let (Some(existing), Some(incoming)) = (existing.as_object_mut(), usage.as_object()) {
            for (key, value) in incoming {
                existing.insert(key.clone(), value.clone());
            }
        }
    }

    fn push_item(&mut self, kind: OutputItemKind, out: &mut Vec<String>) -> usize {
        self.start(out);
        let output_index = self.items.len();
        let id = match kind {
            OutputItemKind::Message => format!("msg_{}", uuid_simple()),
            OutputItemKind::FunctionCall => format!("fc_{}", uuid_simple()),
            OutputItemKind::CustomToolCall => format!("ctc_{}", uuid_simple()),
            OutputItemKind::Reasoning => format!("rs_{}", uuid_simple()),
        };
        let item = OutputItem {
            id,
            kind,
            output_index,
            text: String::new(),
            call_id: String::new(),
            name: String::new(),
            arguments: String::new(),
            args_emitted: false,
            closed: false,
        };
        let added = item.added();
        let item_id = item.id.clone();
        self.items.push(item);
        out.push(sse_event(
            "response.output_item.added",
            json!({"type": "response.output_item.added", "output_index": output_index, "item": added}),
        ));
        if kind == OutputItemKind::Message {
            out.push(sse_event(
                "response.content_part.added",
                json!({
                    "type": "response.content_part.added",
                    "item_id": item_id,
                    "output_index": output_index,
                    "content_index": 0,
                    "part": {"type": "output_text", "text": ""},
                }),
            ));
        }
        output_index
    }

    fn item_for_block(&mut self, block_index: i64, kind: OutputItemKind, out: &mut Vec<String>) -> usize {
        if let Some(index) = self.blocks.get(&block_index) {
            return *index;
        }
        let index = self.push_item(kind, out);
        self.blocks.insert(block_index, index);
        index
    }

    fn emit_text(&mut self, block_index: i64, text: &str, out: &mut Vec<String>) {
        if text.is_empty() {
            return;
        }
        let index = self.item_for_block(block_index, OutputItemKind::Message, out);
        let item = &mut self.items[index];
        item.text.push_str(text);
        let item_id = item.id.clone();
        out.push(sse_event(
            "response.output_text.delta",
            json!({
                "type": "response.output_text.delta",
                "item_id": item_id,
                "output_index": index,
                "content_index": 0,
                "delta": text,
            }),
        ));
    }

    fn emit_reasoning(&mut self, block_index: i64, text: &str, out: &mut Vec<String>) {
        if text.is_empty() {
            return;
        }
        let index = self.item_for_block(block_index, OutputItemKind::Reasoning, out);
        let item = &mut self.items[index];
        item.text.push_str(text);
        let item_id = item.id.clone();
        out.push(sse_event(
            "response.reasoning_summary_text.delta",
            json!({
                "type": "response.reasoning_summary_text.delta",
                "item_id": item_id,
                "output_index": index,
                "summary_index": 0,
                "delta": text,
            }),
        ));
    }

    fn open_tool_use(&mut self, block_index: i64, block: &Value, out: &mut Vec<String>) {
        let call_id = block.get("id").and_then(Value::as_str).unwrap_or_default();
        let name = block.get("name").and_then(Value::as_str).unwrap_or_default();
        // An id/name the upstream didn't send can't be papered over with "": the
        // Responses consumer keys tool calls by call_id and dispatches on name,
        // so an empty pair is worse than no call at all. Drop it before it is
        // ever announced (`output_item.added` must be addressable).
        if call_id.is_empty() || name.is_empty() {
            tracing::warn!(
                block_index,
                has_id = !call_id.is_empty(),
                has_name = !name.is_empty(),
                "anthropic tool_use without id/name; dropped"
            );
            return;
        }
        let index = match self.blocks.get(&block_index) {
            Some(&index) => index,
            None => {
                self.start(out);
                let output_index = self.items.len();
                let item = OutputItem {
                    id: format!("fc_{}", uuid_simple()),
                    kind: OutputItemKind::FunctionCall,
                    output_index,
                    text: String::new(),
                    call_id: call_id.to_string(),
                    name: name.to_string(),
                    arguments: String::new(),
                    args_emitted: false,
                    closed: false,
                };
                let added = item.added();
                self.items.push(item);
                out.push(sse_event(
                    "response.output_item.added",
                    json!({"type": "response.output_item.added", "output_index": output_index, "item": added}),
                ));
                self.blocks.insert(block_index, output_index);
                output_index
            }
        };
        let item = &mut self.items[index];
        item.call_id = call_id.to_string();
        item.name = name.to_string();
        if let Some(input) = block.get("input").filter(|v| v.as_object().is_some_and(|o| !o.is_empty())) {
            item.arguments = serde_json::to_string(input).unwrap_or_default();
        }
        if item.arguments.is_empty() {
            return;
        }
        item.args_emitted = true;
        let item_id = item.id.clone();
        let output_index = item.output_index;
        let delta = item.arguments.clone();
        out.push(sse_event(
            "response.function_call_arguments.delta",
            json!({
                "type": "response.function_call_arguments.delta",
                "item_id": item_id,
                "output_index": output_index,
                "delta": delta,
            }),
        ));
    }

    fn emit_arguments(&mut self, block_index: i64, delta: &str, out: &mut Vec<String>) {
        let Some(&index) = self.blocks.get(&block_index) else {
            return;
        };
        let item = &mut self.items[index];
        if item.call_id.is_empty() || item.name.is_empty() {
            return;
        }
        item.arguments.push_str(delta);
        if delta.is_empty() {
            return;
        }
        item.args_emitted = true;
        let item_id = item.id.clone();
        let output_index = item.output_index;
        out.push(sse_event(
            "response.function_call_arguments.delta",
            json!({
                "type": "response.function_call_arguments.delta",
                "item_id": item_id,
                "output_index": output_index,
                "delta": delta,
            }),
        ));
    }

    fn close_item(&mut self, index: usize, out: &mut Vec<String>) {
        let item = &mut self.items[index];
        if item.closed {
            return;
        }
        item.closed = true;
        let output_index = item.output_index;
        let done = item.done();
        match item.kind {
            OutputItemKind::Message => {
                let item_id = item.id.clone();
                let text = item.text.clone();
                out.push(sse_event(
                    "response.output_text.done",
                    json!({
                        "type": "response.output_text.done",
                        "item_id": item_id,
                        "output_index": output_index,
                        "content_index": 0,
                        "text": text,
                    }),
                ));
                out.push(sse_event(
                    "response.content_part.done",
                    json!({
                        "type": "response.content_part.done",
                        "item_id": item_id,
                        "output_index": output_index,
                        "content_index": 0,
                        "part": {"type": "output_text", "text": text},
                    }),
                ));
            }
            OutputItemKind::FunctionCall => {
                let item_id = item.id.clone();
                let arguments = item.arguments.clone();
                out.push(sse_event(
                    "response.function_call_arguments.done",
                    json!({
                        "type": "response.function_call_arguments.done",
                        "item_id": item_id,
                        "output_index": output_index,
                        "arguments": arguments,
                    }),
                ));
            }
            OutputItemKind::CustomToolCall => {
                let item_id = item.id.clone();
                let input = custom_input_from_arguments(&item.arguments);
                if !input.is_empty() {
                    out.push(sse_event(
                        "response.custom_tool_call_input.delta",
                        json!({
                            "type": "response.custom_tool_call_input.delta",
                            "item_id": item_id,
                            "output_index": output_index,
                            "delta": input,
                        }),
                    ));
                }
                out.push(sse_event(
                    "response.custom_tool_call_input.done",
                    json!({
                        "type": "response.custom_tool_call_input.done",
                        "item_id": item_id,
                        "output_index": output_index,
                        "input": input,
                    }),
                ));
            }
            OutputItemKind::Reasoning => {
                let item_id = item.id.clone();
                let text = item.text.clone();
                out.push(sse_event(
                    "response.reasoning_summary_text.done",
                    json!({
                        "type": "response.reasoning_summary_text.done",
                        "item_id": item_id,
                        "output_index": output_index,
                        "summary_index": 0,
                        "text": text,
                    }),
                ));
            }
        }
        out.push(sse_event(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": output_index,
                "item": done,
            }),
        ));
    }

    pub fn is_done(&self) -> bool {
        self.terminal
    }

    pub fn is_failed(&self) -> bool {
        self.failed
    }

    pub fn produced_output(&self) -> bool {
        self.items.iter().any(|item| !item.text.is_empty() || !item.arguments.is_empty())
    }

    pub fn usage_tokens(&self) -> (i64, i64) {
        let usage = self.last_usage.as_ref();
        let raw = usage
            .and_then(|u| u.get("input_tokens"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let (read, _) = self.usage_cache();
        let fresh = (raw - read).max(0);
        (
            fresh,
            usage
                .and_then(|u| u.get("output_tokens"))
                .and_then(Value::as_i64)
                .unwrap_or(0),
        )
    }

    pub fn usage_cache(&self) -> (i64, i64) {
        let usage = self.last_usage.as_ref();
        (
            usage
                .and_then(|u| u.get("cache_read_input_tokens"))
                .and_then(Value::as_i64)
                .unwrap_or(0),
            usage
                .and_then(|u| u.get("cache_creation_input_tokens"))
                .and_then(Value::as_i64)
                .unwrap_or(0),
        )
    }

    pub fn feed(&mut self, event: &Value) -> Vec<String> {
        if self.finished {
            return Vec::new();
        }
        let mut out = Vec::new();
        let Some(etype) = event.get("type").and_then(Value::as_str) else {
            return out;
        };
        match etype {
            "message_start" => {
                self.start(&mut out);
                if let Some(usage) = event.get("message").and_then(|m| m.get("usage")) {
                    self.merge_usage(usage);
                }
            }
            "content_block_start" => {
                let block_index = event.get("index").and_then(Value::as_i64).unwrap_or(0);
                let block = event.get("content_block").cloned().unwrap_or(Value::Null);
                match block.get("type").and_then(Value::as_str) {
                    // Text/thinking blocks are opened lazily on their first
                    // delta so an empty block does not create an empty item.
                    Some("tool_use") => self.open_tool_use(block_index, &block, &mut out),
                    _ => {}
                }
            }
            "content_block_delta" => {
                let block_index = event.get("index").and_then(Value::as_i64).unwrap_or(0);
                let delta = event.get("delta").unwrap_or(&Value::Null);
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        if let Some(text) = delta.get("text").and_then(Value::as_str) {
                            self.emit_text(block_index, text, &mut out);
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(text) = delta.get("thinking").and_then(Value::as_str) {
                            self.emit_reasoning(block_index, text, &mut out);
                        }
                    }
                    Some("input_json_delta") => {
                        if let Some(partial) = delta.get("partial_json").and_then(Value::as_str) {
                            self.emit_arguments(block_index, partial, &mut out);
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let block_index = event.get("index").and_then(Value::as_i64).unwrap_or(0);
                if let Some(index) = self.blocks.remove(&block_index) {
                    self.close_item(index, &mut out);
                }
            }
            "message_delta" => {
                if let Some(reason) = event.get("delta").and_then(|d| d.get("stop_reason")).and_then(Value::as_str) {
                    self.stop_reason = Some(reason.to_string());
                }
                if let Some(usage) = event.get("usage") {
                    self.merge_usage(usage);
                }
            }
            "message_stop" => {
                self.terminal = true;
                self.emit_completion(true, &mut out);
            }
            "error" => {
                let message = event
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("Anthropic upstream reported an error");
                self.start(&mut out);
                self.failed = true;
                self.terminal = true;
                self.finished = true;
                out.push(sse_event(
                    "response.failed",
                    json!({
                        "type": "response.failed",
                        "response": {
                            "id": self.response_id,
                            "object": "response",
                            "created_at": self.created_at,
                            "status": "failed",
                            "model": self.model,
                            "output": [],
                            "error": {"code": "server_error", "message": message},
                        }
                    }),
                ));
                out.push("data: [DONE]\n\n".to_string());
            }
            _ => {}
        }
        out
    }

    fn emit_completion(&mut self, terminal: bool, out: &mut Vec<String>) {
        self.start(out);
        // Drop tool items that never carried a usable identity; they are not
        // addressable downstream (same rule as the other converters).
        for (index, item) in self.items.iter_mut().enumerate() {
            if item.kind == OutputItemKind::FunctionCall
                && (item.call_id.is_empty() || item.name.is_empty())
                && !item.closed
            {
                tracing::warn!(output_index = index, "anthropic tool_use without id/name; dropped");
                item.closed = true;
            }
        }
        for index in 0..self.items.len() {
            if !self.items[index].closed {
                self.close_item(index, out);
            }
        }
        let incomplete = !terminal
            || matches!(self.stop_reason.as_deref(), Some("max_tokens"))
            || (self.stop_reason.is_none() && !self.terminal);
        let output: Vec<Value> = self
            .items
            .iter()
            .filter(|item| !(matches!(item.kind, OutputItemKind::FunctionCall | OutputItemKind::CustomToolCall) && (item.call_id.is_empty() || item.name.is_empty())))
            .map(OutputItem::done)
            .collect();
        let status = if incomplete { "incomplete" } else { "completed" };
        let response = json!({
            "id": self.response_id,
            "object": "response",
            "created_at": self.created_at,
            "status": status,
            "model": self.model,
            "output": output,
            "usage": response_usage_from_anthropic(self.last_usage.as_ref()),
            "incomplete_details": if incomplete {
                json!({"reason": "max_output_tokens"})
            } else {
                Value::Null
            },
        });
        let event_type = if incomplete { "response.incomplete" } else { "response.completed" };
        out.push(sse_event(
            event_type,
            json!({"type": event_type, "response": response}),
        ));
        out.push("data: [DONE]\n\n".to_string());
        self.finished = true;
    }

    pub fn finish(&mut self) -> Vec<String> {
        if self.finished {
            return Vec::new();
        }
        let mut out = Vec::new();
        self.emit_completion(self.terminal, &mut out);
        out
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OutputItemKind {
    Message,
    FunctionCall,
    CustomToolCall,
    Reasoning,
}

/// One item in a Responses `output` array, kept mutable until the stream ends
/// so `response.completed` can carry the full final shape (the same object the
/// non-streaming converters produce).
struct OutputItem {
    id: String,
    kind: OutputItemKind,
    output_index: usize,
    text: String,
    call_id: String,
    name: String,
    arguments: String,
    args_emitted: bool,
    closed: bool,
}

impl OutputItem {
    fn added(&self) -> Value {
        match self.kind {
            OutputItemKind::Message => json!({
                "id": self.id, "type": "message", "status": "in_progress",
                "role": "assistant", "content": [],
            }),
            OutputItemKind::FunctionCall => json!({
                "id": self.id, "type": "function_call", "status": "in_progress",
                "call_id": self.call_id, "name": self.name, "arguments": "",
            }),
            OutputItemKind::CustomToolCall => json!({
                "id": self.id, "type": "custom_tool_call", "status": "in_progress",
                "call_id": self.call_id, "name": self.name, "input": "",
            }),
            OutputItemKind::Reasoning => json!({
                "id": self.id, "type": "reasoning", "summary": [],
            }),
        }
    }

    fn done(&self) -> Value {
        match self.kind {
            OutputItemKind::Message => json!({
                "id": self.id, "type": "message", "status": "completed",
                "role": "assistant",
                "content": [{"type": "output_text", "text": self.text}],
            }),
            OutputItemKind::FunctionCall => json!({
                "id": self.id, "type": "function_call", "status": "completed",
                "call_id": self.call_id, "name": self.name, "arguments": self.arguments,
            }),
            OutputItemKind::CustomToolCall => json!({
                "id": self.id, "type": "custom_tool_call", "status": "completed",
                "call_id": self.call_id, "name": self.name,
                "input": custom_input_from_arguments(&self.arguments),
            }),
            OutputItemKind::Reasoning => json!({
                "id": self.id, "type": "reasoning",
                "summary": [{"type": "summary_text", "text": self.text}],
            }),
        }
    }
}

fn response_usage_from_chat(usage: Option<&Value>) -> Value {
    let usage = usage.unwrap_or(&Value::Null);
    let raw_input = usage
        .get("input_tokens")
        .or_else(|| usage.get("prompt_tokens"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let output = usage
        .get("output_tokens")
        .or_else(|| usage.get("completion_tokens"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let (cache_read, _) = super::anthropic_openai::cache_usage_from_openai(usage);
    json!({
        "input_tokens": raw_input,
        "input_tokens_details": { "cached_tokens": cache_read },
        "output_tokens": output,
        "total_tokens": raw_input + output,
    })
}

fn response_usage_from_anthropic(usage: Option<&Value>) -> Value {
    let usage = usage.unwrap_or(&Value::Null);
    let raw_input = usage.get("input_tokens").and_then(Value::as_i64).unwrap_or(0);
    let output = usage.get("output_tokens").and_then(Value::as_i64).unwrap_or(0);
    let cache_read = usage
        .get("cache_read_input_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    json!({
        "input_tokens": raw_input,
        "input_tokens_details": { "cached_tokens": cache_read },
        "output_tokens": output,
        "total_tokens": raw_input + output,
    })
}

fn sse_event(event_type: &str, data: Value) -> String {
    format!("event: {}\ndata: {}\n\n", event_type, data)
}

/// OpenAI chat SSE chunk 流 → 完整 chat.completion 对象。zen 免费档强制上游
/// `stream:true`，非流式下游在这里收成 JSON（spec §5：上游永远 SSE，下流要
/// 流式直通、要非流式本地聚合）。调用方保证传的是**已解析的 data JSON 数组**
///（SSE 切分由调用方做，`[DONE]` 不必预先剔除）；纯函数，不管 IO。
///
/// 组装规则：`choices[0].delta.content` 按序拼；`delta.tool_calls[]` 按 index
/// 归并（`function.arguments` 是分片 JSON 字符串，到齐再拼）；首个 chunk 的
/// `id`/`created` 留作响应头；`usage` 尾片保留；空流 → None（调用方记失败）。
pub fn collect_chat_stream(events: &[Value]) -> Option<Value> {
    struct Call {
        id: String,
        name: String,
        args: String,
    }
    let mut resp_id: Option<String> = None;
    let mut created: Option<Value> = None;
    let mut model: Option<String> = None;
    let mut content = String::new();
    let mut calls: HashMap<usize, Call> = HashMap::new();
    let mut finish: Option<String> = None;
    let mut usage: Option<Value> = None;
    let mut seen = false;

    for event in events {
        // Never synthesize a successful completion from a partial stream that
        // carried an upstream error or ended without a real finish_reason.
        if event.get("error").is_some_and(|e| !e.is_null())
            || matches!(
                event.get("type").and_then(Value::as_str),
                Some("error" | "response.failed" | "response.error")
            )
        {
            return None;
        }
        if event.get("object").and_then(Value::as_str) != Some("chat.completion.chunk") {
            continue;
        }
        seen = true;
        if resp_id.is_none() {
            resp_id = event.get("id").and_then(Value::as_str).map(str::to_string);
        }
        if created.is_none() {
            created = event.get("created").cloned();
        }
        if model.is_none() {
            model = event.get("model").and_then(Value::as_str).map(str::to_string);
        }
        if let Some(u) = event.get("usage") {
            if !u.is_null() {
                usage = Some(u.clone());
            }
        }
        let Some(choice) = event.get("choices").and_then(|c| c.as_array()).and_then(|a| a.first()) else {
            continue;
        };
        if let Some(fr) = choice.get("finish_reason").and_then(Value::as_str) {
            if !fr.is_empty() && fr != "null" {
                if fr.eq_ignore_ascii_case("error") {
                    return None;
                }
                finish = Some(fr.to_string());
            }
        }
        let delta = choice.get("delta").unwrap_or(&Value::Null);
        if let Some(t) = delta.get("content").and_then(Value::as_str) {
            content.push_str(t);
        }
        if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
            for tc in tcs {
                let idx = tc.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let call = calls.entry(idx).or_insert(Call {
                    id: String::new(),
                    name: String::new(),
                    args: String::new(),
                });
                if let Some(id) = tc.get("id").and_then(Value::as_str) {
                    if !id.is_empty() {
                        call.id = id.to_string();
                    }
                }
                if let Some(name) = tc.get("function").and_then(|f| f.get("name")).and_then(Value::as_str) {
                    if !name.is_empty() {
                        call.name = name.to_string();
                    }
                }
                if let Some(args) = tc.get("function").and_then(|f| f.get("arguments")).and_then(Value::as_str) {
                    call.args.push_str(args);
                }
            }
        }
    }

    if !seen {
        return None;
    }
    // Unexpected EOF: partial content/tool deltas without any terminal
    // finish_reason is not a completed chat.completion. Caller must treat the
    // coercion as failed instead of fabricating a successful `stop` turn.
    let finish_reason = finish?;
    let mut order: Vec<usize> = calls.keys().cloned().collect();
    order.sort_unstable();
    let mut tool_calls = Vec::new();
    for idx in order {
        let call = &calls[&idx];
        tool_calls.push(json!({
            "id": call.id,
            "type": "function",
            "index": idx,
            "function": {"name": call.name, "arguments": call.args},
        }));
    }
    let has_tools = !tool_calls.is_empty();
    let mut message = Map::new();
    message.insert("role".to_string(), json!("assistant"));
    message.insert(
        "content".to_string(),
        if content.is_empty() { Value::Null } else { json!(content) },
    );
    if has_tools {
        message.insert("tool_calls".to_string(), Value::Array(tool_calls));
    }
    let model_name = model.unwrap_or_default();
    json!({
        "id": resp_id.map(Value::String).unwrap_or_else(|| json!(format!("chatcmpl-{}", uuid_simple()))),
        "object": "chat.completion",
        "created": created.unwrap_or(json!(0)),
        "model": model_name,
        "choices": [{"index": 0, "message": Value::Object(message), "finish_reason": finish_reason}],
        "usage": usage.unwrap_or(json!({"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0})),
    })
    .into()
}

fn uuid_simple() -> String {
    use uuid::Uuid;
    Uuid::new_v4().simple().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_failure_detects_codex_overload_body() {
        // 2026-11-27 实测：codex 对 gpt-6.2-astra 的容量错误走 HTTP 200 + failed。
        let body = json!({
            "object": "response",
            "status": "failed",
            "output": [],
            "error": {
                "code": "server_is_overloaded",
                "message": "Our servers are currently overloaded. Please try again later.",
                "type": "service_unavailable_error"
            }
        });
        let msg = responses_failure(&body).expect("failed status must be detected");
        assert!(msg.contains("server_is_overloaded"), "{msg}");
        assert!(msg.contains("currently overloaded"), "{msg}");
    }

    #[test]
    fn responses_failure_accepts_null_error_on_completed_turns() {
        // 正常完成的 Responses 体恒带 `"error": null` —— 不能当失败。
        for body in [
            json!({"status": "completed", "error": null, "output": []}),
            json!({"status": "incomplete", "error": null,
                   "incomplete_details": {"reason": "max_output_tokens"}}),
            json!({"object": "response", "output": []}),
        ] {
            assert_eq!(responses_failure(&body), None, "{body}");
        }
    }

    #[test]
    fn responses_failure_treats_non_null_error_as_failure() {
        let body = json!({"status": "completed", "error": {"message": "boom"}});
        assert_eq!(responses_failure(&body).as_deref(), Some("boom"));
        let stringy = json!({"error": "rate limit"});
        assert_eq!(responses_failure(&stringy).as_deref(), Some("rate limit"));
    }

    /// spec §6：3 片 content + 2 片 tool_call arguments → 单 JSON；usage 尾片保留。
    #[test]
    fn collect_chat_stream_assembles_content_tool_calls_and_usage() {
        let events: Vec<Value> = [
            json!({"id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 7, "model": "m",
                   "choices": [{"index": 0, "delta": {"role": "assistant", "content": "hel"}, "finish_reason": null}]}),
            json!({"id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 7, "model": "m",
                   "choices": [{"index": 0, "delta": {"content": "lo "}, "finish_reason": null}]}),
            json!({"id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 7, "model": "m",
                   "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "call-1", "type": "function",
                       "function": {"name": "bash", "arguments": "{\"comm"}}]}, "finish_reason": null}]}),
            json!({"id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 7, "model": "m",
                   "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0,
                       "function": {"arguments": "and\": \"ls\"}"}}]}, "finish_reason": null}]}),
            json!({"id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 7, "model": "m",
                   "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
                   "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}}),
        ]
        .into_iter()
        .collect();
        let out = collect_chat_stream(&events).expect("non-empty stream must assemble");
        assert_eq!(out["id"], json!("chatcmpl-1"));
        assert_eq!(out["object"], json!("chat.completion"));
        assert_eq!(out["model"], json!("m"));
        assert_eq!(out["choices"][0]["message"]["content"], json!("hello "));
        let tc = &out["choices"][0]["message"]["tool_calls"][0];
        assert_eq!(tc["id"], json!("call-1"));
        assert_eq!(tc["function"]["name"], json!("bash"));
        assert_eq!(tc["function"]["arguments"], json!("{\"command\": \"ls\"}"));
        assert_eq!(out["choices"][0]["finish_reason"], json!("tool_calls"));
        assert_eq!(out["usage"]["prompt_tokens"], json!(10));
        assert_eq!(out["usage"]["completion_tokens"], json!(5));
    }

    /// spec §6：空流 → None（调用方记失败，不 panic）。
    #[test]
    fn collect_chat_stream_returns_none_for_empty_stream() {
        assert!(collect_chat_stream(&[]).is_none());
        let junk = vec![json!({"object": "not-a-chat-chunk"})];
        assert!(collect_chat_stream(&junk).is_none());
    }

    /// spec §6：纯文本流 → content 有值、无 tool_calls、finish stop。
    #[test]
    fn collect_chat_stream_text_only_has_no_tool_calls() {
        let events = vec![
            json!({"id": "c1", "object": "chat.completion.chunk", "created": 1, "model": "m",
                   "choices": [{"index": 0, "delta": {"content": "hi"}, "finish_reason": null}]}),
            json!({"id": "c1", "object": "chat.completion.chunk", "created": 1, "model": "m",
                   "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
        ];
        let out = collect_chat_stream(&events).expect("must assemble");
        assert_eq!(out["choices"][0]["message"]["content"], json!("hi"));
        assert!(out["choices"][0]["message"].get("tool_calls").is_none());
        assert_eq!(out["choices"][0]["finish_reason"], json!("stop"));
    }

    #[test]
    fn collect_chat_stream_rejects_partial_stream_followed_by_error() {
        let events = vec![
            json!({"id": "c1", "object": "chat.completion.chunk", "created": 1, "model": "m",
                   "choices": [{"index": 0, "delta": {"content": "partial"}, "finish_reason": null}]}),
            json!({"error": {"message": "boom"}}),
        ];
        assert!(collect_chat_stream(&events).is_none());
    }

    #[test]
    fn collect_chat_stream_rejects_unexpected_eof_without_finish_reason() {
        let events = vec![json!({
            "id": "c1", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{"index": 0, "delta": {"content": "partial"}, "finish_reason": null}]
        })];
        assert!(collect_chat_stream(&events).is_none());
    }

    #[test]
    fn chat_content_parts_use_responses_vocabulary() {
        let body = json!({
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "describe this"},
                {"type": "image_url", "image_url": {"url": "https://example.com/a.png", "detail": "auto"}}
            ]}]
        });

        let translated = chat_to_responses(&body, "muse");
        let content = &translated["input"][0]["content"];
        assert_eq!(content[0], json!({"type": "input_text", "text": "describe this"}));
        assert_eq!(content[1], json!({
            "type": "input_image",
            "image_url": "https://example.com/a.png",
            "detail": "auto",
        }));
    }

    #[test]
    fn historical_tool_blocks_use_function_call_outputs() {
        let body = json!({
            "messages": [
                {"role": "user", "content": "hello"},
                {"role": "tool", "tool_call_id": "call_1", "content": "ok"}
            ]
        });

        let translated = chat_to_responses(&body, "muse");
        assert_eq!(translated["input"][1], json!({
            "type": "function_call_output", "call_id": "call_1", "output": "ok"
        }));
    }

    #[test]
    fn anthropic_structured_parts_preserve_tool_results() {
        let body = json!({
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "call the tool"},
                {"type": "tool_result", "tool_use_id": "call_1", "content": "ok"}
            ]}]
        });

        let translated = anthropic_to_responses(&body, "muse");
        assert_eq!(translated["input"][0], json!({
            "type": "function_call_output", "call_id": "call_1", "output": "ok"
        }));
        assert_eq!(translated["input"][1]["content"][0], json!({"type": "input_text", "text": "call the tool"}));
    }

    #[test]
    fn anthropic_parallel_tool_results_precede_intervening_messages() {
        let body = json!({
            "messages": [
                {"role": "user", "content": "inspect this"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "call_1", "name": "Read", "input": {"path": "a"}},
                    {"type": "tool_use", "id": "call_2", "name": "Read", "input": {"path": "b"}}
                ]},
                {"role": "user", "content": "tool progress"},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_2", "content": "b contents"},
                    {"type": "tool_result", "tool_use_id": "call_1", "content": "a contents"}
                ]},
                {"role": "user", "content": "continue"}
            ]
        });

        let translated = anthropic_to_responses(&body, "muse");
        let input = translated["input"].as_array().unwrap();
        assert_eq!(input[1]["type"], "function_call");
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[3], json!({
            "type": "function_call_output", "call_id": "call_2", "output": "b contents"
        }));
        assert_eq!(input[4], json!({
            "type": "function_call_output", "call_id": "call_1", "output": "a contents"
        }));
        assert_eq!(input[5]["content"], "tool progress");
        assert_eq!(input[6]["content"], "continue");
    }

    /// Claude Desktop 的连通性探测发 `max_tokens: 1`；上游 Responses 实现对该
    /// 字段 < 16 直接 400，原样转发会让整条聚合链路假失败。
    #[test]
    fn max_output_tokens_is_clamped_to_the_upstream_minimum() {
        let anth = json!({
            "max_tokens": 1,
            "messages": [{"role": "user", "content": "hi"}]
        });
        assert_eq!(anthropic_to_responses(&anth, "muse")["max_output_tokens"], json!(16));

        let chat = json!({
            "max_tokens": 1,
            "messages": [{"role": "user", "content": "hi"}]
        });
        assert_eq!(chat_to_responses(&chat, "muse")["max_output_tokens"], json!(16));

        // 正常值原样透传
        let anth = json!({
            "max_tokens": 4096,
            "messages": [{"role": "user", "content": "hi"}]
        });
        assert_eq!(anthropic_to_responses(&anth, "muse")["max_output_tokens"], json!(4096));
    }

    #[test]
    fn anthropic_stop_sequences_are_not_sent_as_responses_stop() {
        let body = json!({
            "max_tokens": 128,
            "stop_sequences": ["\n\nHuman:"],
            "messages": [{"role": "user", "content": "hi"}]
        });

        let translated = anthropic_to_responses(&body, "muse");
        assert!(translated.get("stop").is_none());
        assert!(translated.get("stop_sequences").is_none());
    }

    #[test]
    fn chat_tools_use_responses_schema() {
        let body = json!({
            "messages": [{"role": "user", "content": "Calculate 2+2."}],
            "tools": [{"type": "function", "function": {
                "name": "calculator", "description": "Calculates", "parameters": {"type": "object"}
            }}],
            "tool_choice": {"type": "function", "function": {"name": "calculator"}}
        });

        let translated = chat_to_responses(&body, "muse");
        assert_eq!(translated["tools"][0]["type"], "function");
        assert_eq!(translated["tools"][0]["name"], "calculator");
        assert_eq!(translated["tools"][0]["strict"], false);
        assert!(translated["tools"][0].get("function").is_none());
        assert_eq!(translated["tool_choice"], json!({"type":"function","name":"calculator"}));
    }

    #[test]
    fn anthropic_tools_use_responses_schema() {
        let body = json!({
            "messages": [{"role": "user", "content": "Calculate 2+2."}],
            "tools": [{"name": "calculator", "description": "Calculates", "input_schema": {"type": "object"}}],
            "tool_choice": {"type": "tool", "name": "calculator"}
        });

        let translated = anthropic_to_responses(&body, "muse");
        assert_eq!(translated["tools"][0]["type"], "function");
        assert_eq!(translated["tools"][0]["name"], "calculator");
        assert_eq!(translated["tools"][0]["parameters"], json!({"type": "object"}));
        assert_eq!(translated["tools"][0]["strict"], false);
        assert_eq!(translated["tool_choice"], json!({"type":"function","name":"calculator"}));
    }

    #[test]
    fn chat_string_content_is_preserved() {
        let body = json!({"messages": [{"role": "user", "content": "hello"}]});
        let translated = chat_to_responses(&body, "muse");
        assert_eq!(translated["input"][0]["content"], "hello");
    }

    #[test]
    fn anthropic_tool_history_uses_native_responses_items() {
        let body = json!({
            "messages": [
                {"role": "user", "content": "weather in Paris?"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_abc", "name": "weather", "input": {"city": "Paris"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_abc", "content": "18C"}]}
            ]
        });

        let translated = anthropic_to_responses(&body, "muse");
        assert_eq!(translated["input"][1], json!({
            "type": "function_call", "call_id": "toolu_abc", "name": "weather", "arguments": "{\"city\":\"Paris\"}"
        }));
        assert_eq!(translated["input"][2], json!({
            "type": "function_call_output", "call_id": "toolu_abc", "output": "18C"
        }));
    }

    #[test]
    fn responses_function_call_becomes_chat_tool_call() {
        let response = json!({
            "id": "resp_123",
            "output": [{"type": "function_call", "id": "item_1", "call_id": "call_xyz", "name": "weather", "arguments": "{\"city\":\"Paris\"}"}],
            "usage": {"input_tokens": 10, "output_tokens": 5}
        });

        let chat = responses_to_chat(&response, "muse");
        assert_eq!(chat["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(chat["choices"][0]["message"]["content"], Value::Null);
        assert_eq!(chat["choices"][0]["message"]["tool_calls"][0], json!({
            "id": "call_xyz", "type": "function", "function": {"name": "weather", "arguments": "{\"city\":\"Paris\"}"}
        }));
    }

    #[test]
    fn responses_function_call_becomes_anthropic_tool_use() {
        let response = json!({
            "id": "resp_123",
            "output": [{"type": "function_call", "id": "item_1", "call_id": "call_xyz", "name": "weather", "arguments": "{\"city\":\"Paris\"}"}],
            "usage": {"input_tokens": 10, "output_tokens": 5}
        });

        let anthropic = responses_to_anthropic(&response, "muse");
        assert_eq!(anthropic["stop_reason"], "tool_use");
        assert_eq!(anthropic["content"][0], json!({
            "type": "tool_use", "id": "call_xyz", "name": "weather", "input": {"city": "Paris"}
        }));
    }

    #[test]
    fn responses_stream_function_call_becomes_anthropic_tool_use() {
        let mut converter = ResponsesToAnthropicConverter::new("muse");
        let frames = [
            "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"id\":\"item_1\",\"call_id\":\"call_xyz\",\"name\":\"weather\",\"arguments\":\"\"}}\n\n",
            "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"item_1\",\"delta\":\"{\\\"city\\\":\"}\n\n",
            "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"item_1\",\"delta\":\"\\\"Paris\\\"}\"}\n\n",
        ];
        let output = frames.into_iter().flat_map(|frame| converter.feed(frame)).collect::<String>() + &converter.finish().concat();
        assert!(output.contains("\"type\":\"tool_use\""));
        assert!(output.contains("\"id\":\"call_xyz\""));
        assert!(output.contains("\"name\":\"weather\""));
        assert!(output.contains("\"type\":\"input_json_delta\""));
        assert!(output.contains("city"));
        assert!(output.contains("\"stop_reason\":\"tool_use\""));
    }

    #[test]
    fn responses_stream_function_call_becomes_chat_tool_call() {
        let mut converter = ResponsesToChatConverter::new("muse");
        let added = "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"id\":\"item_1\",\"call_id\":\"call_xyz\",\"name\":\"weather\",\"arguments\":\"\"}}\n\n";
        let delta = "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"item_1\",\"delta\":\"{\\\"city\\\":\\\"Paris\\\"}\"}\n\n";
        let completed = "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n\n";
        let output = [added, delta, completed].into_iter().flat_map(|frame| converter.feed(frame)).collect::<String>() + &converter.finish().concat();
        assert!(output.contains("\"id\":\"call_xyz\""));
        assert!(output.contains("\"arguments\":\"{\\\"city\\\":\\\"Paris\\\"}\""));
        assert!(output.contains("\"finish_reason\":\"tool_calls\""));
        assert_eq!(output.matches("data: [DONE]").count(), 1);
    }

    #[test]
    fn argument_done_is_not_visible_text_and_flushes_once() {
        let mut converter = ResponsesToAnthropicConverter::new("muse");
        let added = "event: response.output_item.added\ndata: {\"item\":{\"type\":\"function_call\",\"id\":\"item_1\",\"call_id\":\"call_xyz\",\"name\":\"weather\",\"arguments\":\"\"}}\n\n";
        let done = "event: response.function_call_arguments.done\ndata: {\"item_id\":\"item_1\",\"arguments\":\"{\\\"city\\\":\\\"Paris\\\"}\"}\n\n";
        let completed = "event: response.completed\ndata: {\"response\":{\"output\":[{\"type\":\"function_call\",\"id\":\"item_1\",\"call_id\":\"call_xyz\",\"name\":\"weather\",\"arguments\":\"{\\\"city\\\":\\\"Paris\\\"}\"}]}}\n\n";
        let output = [added, done, completed].into_iter().flat_map(|frame| converter.feed(frame)).collect::<String>() + &converter.finish().concat();
        assert_eq!(output.matches("input_json_delta").count(), 1);
        assert!(!output.contains("\"type\":\"text_delta\""));
    }

    #[test]
    fn completed_output_fills_missing_tool_call_and_uses_unique_block_indexes() {
        let mut converter = ResponsesToAnthropicConverter::new("muse");
        let text = "event: response.output_text.delta\ndata: {\"delta\":\"Preamble.\"}\n\n";
        let completed = "event: response.completed\ndata: {\"response\":{\"output\":[{\"type\":\"function_call\",\"id\":\"item_1\",\"call_id\":\"call_xyz\",\"name\":\"weather\",\"arguments\":\"{\\\"city\\\":\\\"Paris\\\"}\"}]}}\n\n";
        let output = [text, completed].into_iter().flat_map(|frame| converter.feed(frame)).collect::<String>() + &converter.finish().concat();
        assert!(output.contains("\"type\":\"tool_use\""));
        assert!(output.contains("\"index\":0"));
        assert!(output.contains("\"index\":1"));
        assert!(output.contains("\"type\":\"text\""));
        assert!(output.contains("\"type\":\"tool_use\""));
    }

    #[test]
    fn incomplete_output_maps_to_anthropic_max_tokens() {
        let mut converter = ResponsesToAnthropicConverter::new("muse");
        let incomplete = "event: response.incomplete\ndata: {\"response\":{\"incomplete_details\":{\"reason\":\"max_output_tokens\"}}}\n\n";
        let output = converter.feed(incomplete).into_iter().chain(converter.finish()).collect::<String>();
        assert!(output.contains("\"stop_reason\":\"max_tokens\""));
    }

    #[test]
    fn text_only_chat_stream_sends_assistant_role() {
        let mut converter = ResponsesToChatConverter::new("muse");
        let delta = "event: response.output_text.delta\ndata: {\"delta\":\"hello\"}\n\n";
        let output = converter.feed(delta).concat();
        assert!(output.contains("\"role\":\"assistant\""));
    }

    #[test]
    fn responses_text_stream_closes_the_opened_anthropic_block() {
        let mut converter = ResponsesToAnthropicConverter::new("muse");
        let delta = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hello\"}\n\n";
        let output = converter.feed(delta).into_iter().chain(converter.finish()).collect::<String>();

        assert!(output.contains("event: message_start"));
        assert!(output.contains("event: content_block_start"));
        assert!(output.contains("event: content_block_stop"));
        assert!(output.contains("event: message_stop"));
    }

    // 上游可能不发 `event:` 行，类型只在 JSON 体的 `type` 字段里（Codex/ChatGPT 的
    // Responses 后端就是这样）。此时正文/收尾都必须照常，否则整条流退化成空消息
    // —— 2026-10-12 实测的 op(gpt-6-luna) 事故：客户端只收到空 assistant 消息。
    #[test]
    fn data_only_frame_without_event_line_still_emits_text() {
        let delta = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hello\"}\n\n";

        let mut anth = ResponsesToAnthropicConverter::new("muse");
        let output = anth.feed(delta).into_iter().chain(anth.finish()).collect::<String>();
        assert!(output.contains("event: content_block_delta"), "got {output}");
        assert!(output.contains("hello"), "got {output}");

        let mut chat = ResponsesToChatConverter::new("muse");
        let out = chat.feed(delta).concat();
        assert!(out.contains("hello"), "got {out}");
    }

    #[test]
    fn data_only_completed_frame_terminates_stream() {
        let mut anth = ResponsesToAnthropicConverter::new("muse");
        let _ = anth.feed("data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n");
        assert!(anth.is_done(), "无 event: 行的 response.completed 也要终止流");
        assert!(!anth.is_failed());
    }

    #[test]
    fn completed_anthropic_stream_starts_before_final_text_block() {
        let mut converter = ResponsesToAnthropicConverter::new("muse");
        let completed = "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"hello\"}]}]}}\n\n";
        let output = converter.feed(completed).into_iter().chain(converter.finish()).collect::<String>();

        assert!(output.starts_with("event: message_start"));
        assert!(output.contains("event: content_block_start"));
        assert!(output.contains("event: content_block_stop"));
    }

    // 错误事件同样要终止流（is_done），但**不能**被当成成功记账（is_failed）。
    // 曾经只设 terminal，调用侧用 is_done() 写 success=1 并解除账户冷却。

    #[test]
    fn chat_converter_marks_response_failed_as_failed_and_done() {
        let mut converter = ResponsesToChatConverter::new("muse");
        let failed = "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"boom\"}}}\n\n";
        let _ = converter.feed(failed);

        assert!(converter.is_done(), "错误事件应终止流");
        assert!(converter.is_failed(), "response.failed 必须判为失败");
    }

    macro_rules! assert_converter_failed_on_event {
        ($converter:expr, $frame:expr) => {{
            let mut converter = $converter;
            let _ = converter.feed($frame);
            assert!(converter.is_done());
            assert!(converter.is_failed());
        }};
    }

    #[test]
    fn chat_converter_marks_error_event_as_failed() {
        assert_converter_failed_on_event!(
            ResponsesToChatConverter::new("muse"),
            "event: error\ndata: {\"type\":\"error\",\"message\":\"boom\"}\n\n"
        );
    }

    #[test]
    fn anthropic_converter_marks_error_event_as_failed() {
        assert_converter_failed_on_event!(
            ResponsesToAnthropicConverter::new("muse"),
            "event: error\ndata: {\"type\":\"error\",\"message\":\"boom\"}\n\n"
        );
    }

    #[test]
    fn anthropic_converter_marks_response_failed_as_failed_and_done() {
        let mut converter = ResponsesToAnthropicConverter::new("muse");
        let failed = "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"boom\"}}}\n\n";
        let _ = converter.feed(failed);

        assert!(converter.is_done());
        assert!(converter.is_failed());
    }

    #[test]
    fn completed_stream_is_not_marked_failed() {
        let mut chat = ResponsesToChatConverter::new("muse");
        let _ = chat.feed("event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n");
        assert!(chat.is_done());
        assert!(!chat.is_failed(), "正常完成不该算失败");

        let mut anth = ResponsesToAnthropicConverter::new("muse");
        let _ = anth.feed("event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n");
        assert!(anth.is_done());
        assert!(!anth.is_failed());
    }

    #[test]
    fn max_token_incomplete_is_not_marked_failed() {
        // 撞 max_tokens 是正常收尾，不该记成失败。
        let mut converter = ResponsesToChatConverter::new("muse");
        let _ = converter.feed("event: response.incomplete\ndata: {\"type\":\"response.incomplete\",\"response\":{\"incomplete_details\":{\"reason\":\"max_output_tokens\"}}}\n\n");

        assert!(converter.is_done());
        assert!(!converter.is_failed(), "max_output_tokens 收尾不该算失败");
    }

    #[test]
    fn non_token_incomplete_is_marked_failed() {
        let mut converter = ResponsesToChatConverter::new("muse");
        let _ = converter.feed("event: response.incomplete\ndata: {\"type\":\"response.incomplete\",\"response\":{\"incomplete_details\":{\"reason\":\"content_filter\"}}}\n\n");

        assert!(converter.is_failed(), "非 token 上限的 incomplete 是真失败");
    }

    fn event_payloads(events: &[String]) -> Vec<Value> {
        events
            .iter()
            .filter_map(|event| sse_data(event))
            .filter(|data| *data != "[DONE]")
            .filter_map(|data| serde_json::from_str::<Value>(data).ok())
            .collect()
    }

    #[test]
    fn responses_chat_request_keeps_stream_and_asks_for_usage() {
        let body = json!({
            "model": "m",
            "input": "hi",
            "stream": true,
            "max_output_tokens": 64,
        });
        let out = responses_req_to_chat_req(&body);
        assert_eq!(out["stream"], json!(true));
        assert_eq!(out["stream_options"]["include_usage"], json!(true));
        assert_eq!(out["max_tokens"], json!(64));
    }

    #[test]
    fn responses_anthropic_request_keeps_stream() {
        let body = json!({
            "model": "m",
            "input": "hi",
            "stream": true,
            "max_output_tokens": 64,
        });
        let out = responses_req_to_anthropic_req(&body, "m");
        assert_eq!(out["stream"], json!(true));
        assert_eq!(out["max_tokens"], json!(64));
    }

    /// The exact shape Codex 0.5x sends: `additional_tools` namespaces with a
    /// `custom` tool, `input_text`/`output_text` parts, encrypted reasoning and
    /// custom tool call/output pairs.
    fn codex_responses_body() -> Value {
        json!({
            "model": "gpt-6-luna",
            "instructions": "be helpful",
            "input": [
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "You are Codex."}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "ok"}]},
                {"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "gAAAA"},
                {"type": "additional_tools", "id": "at_1", "role": "developer", "tools": [
                    {"type": "namespace", "name": "functions", "description": "", "tools": [
                        {"type": "custom", "name": "exec", "description": "run js", "format": {"type": "grammar"}},
                        {"type": "function", "name": "wait", "description": "wait", "strict": false,
                         "parameters": {"type": "object", "properties": {"ms": {"type": "integer"}}}}
                    ]}
                ]},
                {"type": "custom_tool_call", "call_id": "call-1", "name": "exec", "input": "const r = 1;"},
                {"type": "custom_tool_call_output", "call_id": "call-1", "output": [{"type": "input_text", "text": "done\n"}]}
            ]
        })
    }

    #[test]
    fn codex_history_keeps_text_roles_and_tools() {
        let out = responses_req_to_chat_req(&codex_responses_body());
        let msgs = out["messages"].as_array().expect("messages");

        // Every turn survives, in order, with its text intact. Before the fix
        // `input_text` parts were dropped and this was a list of empty turns.
        assert_eq!(msgs[0], json!({"role": "system", "content": "be helpful"}));
        assert_eq!(msgs[1], json!({"role": "system", "content": "You are Codex."}));
        assert_eq!(msgs[2], json!({"role": "user", "content": "ok"}));
        // No message may carry null content — strict validators reject the
        // whole request (`messages.0.content`, `messages[8].role`).
        assert!(msgs.iter().all(|m| m["content"].is_string()), "null content leaked: {msgs:?}");

        let call = msgs.iter().find(|m| m["tool_calls"].is_array()).expect("assistant tool_calls");
        assert_eq!(call["tool_calls"][0]["id"], json!("call-1"));
        assert_eq!(call["tool_calls"][0]["function"]["name"], json!("exec"));
        assert_eq!(call["tool_calls"][0]["function"]["arguments"], json!("{\"input\":\"const r = 1;\"}"));

        let tool = msgs.iter().find(|m| m["role"] == json!("tool")).expect("tool result");
        assert_eq!(tool["content"], json!("done\n"));

        // Tools declared inside `additional_tools` reach the upstream.
        let tools = out["tools"].as_array().expect("tools");
        assert_eq!(tools.len(), 2, "{tools:?}");
        let exec = tools.iter().find(|t| t["function"]["name"] == json!("exec")).expect("exec");
        assert_eq!(exec["function"]["parameters"]["required"], json!(["input"]));
        let wait = tools.iter().find(|t| t["function"]["name"] == json!("wait")).expect("wait");
        assert_eq!(wait["function"]["parameters"]["properties"]["ms"]["type"], json!("integer"));
    }

    #[test]
    fn codex_tool_namespaces_survive_chat_round_trip() {
        let request = json!({"input":[{"type":"additional_tools","tools":[
            {"type":"namespace","name":"collaboration","tools":[{"type":"function","name":"wait_agent"}]},
            {"type":"namespace","name":"functions","tools":[{"type":"function","name":"wait"}]}
        ]}]});
        let contract = chat_tool_contract(&request);
        let calls = json!([
            {"index":0,"id":"a","function":{"name":"wait_agent","arguments":"{}"}},
            {"index":1,"id":"b","function":{"name":"wait","arguments":"{}"}}
        ]);
        let chat = json!({"choices":[{"message":{"tool_calls":calls}}]});
        let result = chat_reply_with_contract(&chat, "m", &contract);
        assert_eq!(result["output"][0]["namespace"], "collaboration");
        assert!(result["output"][1].get("namespace").is_none());

        let mut converter = ChatToResponsesConverter::new("m");
        converter.set_tool_contract(contract);
        let mut events = converter.feed(&json!({"choices":[{"delta":{"tool_calls":calls},"finish_reason":"tool_calls"}]}));
        events.extend(converter.finish());
        let frames = event_payloads(&events);
        for kind in ["response.output_item.added", "response.output_item.done"] {
            let frame = frames.iter().find(|e| e["type"] == kind && e["output_index"] == 0).unwrap();
            assert_eq!(frame["item"]["namespace"], "collaboration");
        }
        let output = &frames.last().unwrap()["response"]["output"];
        assert_eq!(output[0]["namespace"], "collaboration");
        assert!(output[1].get("namespace").is_none());
    }

    #[test]
    fn codex_custom_tool_names_are_collected() {
        let names = responses_custom_tool_names(&codex_responses_body());
        assert!(names.contains("exec"), "{names:?}");
        assert!(!names.contains("wait"), "function tools are not custom: {names:?}");
    }

    #[test]
    fn custom_tool_call_non_streaming_round_trip() {
        let chat = json!({"choices": [{"message": {"content": null, "tool_calls": [
            {"id": "call-1", "function": {"name": "exec", "arguments": "{\"input\":\"console.log(1)\"}"}},
            {"id": "call-2", "function": {"name": "wait", "arguments": "{\"ms\":5}"}}
        ]}}]});
        let custom: HashSet<String> = ["exec".to_string()].into_iter().collect();
        let resp = chat_resp_to_responses_resp(&chat, "m", &custom);
        let output = resp["output"].as_array().expect("output");
        assert_eq!(output[0]["type"], json!("custom_tool_call"));
        assert_eq!(output[0]["call_id"], json!("call-1"));
        assert_eq!(output[0]["input"], json!("console.log(1)"));
        assert_eq!(output[1]["type"], json!("function_call"));
        assert_eq!(output[1]["arguments"], json!("{\"ms\":5}"));
    }

    #[test]
    fn custom_envelope_is_scoped_to_the_declared_kind() {
        let custom = responses_custom_tool_names(&codex_responses_body());
        let ordinary = responses_custom_tool_names(&json!({"tools":[{"type":"function","name":"exec"}]}));
        for args in [r#"{"cmd":"x"}"#, r#"{"input":12}"#, r#"{"input":"x","cmd":"y"}"#, "raw"] {
            let chat = json!({"choices":[{"message":{"tool_calls":[{"id":"c","function":{
                "name":"exec","arguments":args
            }}]}}]});
            let failed = chat_resp_to_responses_resp(&chat, "m", &custom);
            assert!(responses_failure(&failed).is_some());
            assert_eq!(failed["output"], json!([]));
            let plain = chat_resp_to_responses_resp(&chat, "m", &ordinary);
            assert_eq!(plain["output"][0]["type"], "function_call");
        }
    }

    #[test]
    fn custom_tool_call_streaming_round_trip() {
        let mut converter = ChatToResponsesConverter::new("m");
        converter.set_custom_tools(["exec".to_string()].into_iter().collect());
        let mut events = Vec::new();
        events.extend(converter.feed(&json!({
            "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "call-1", "function": {"name": "exec", "arguments": "{\"input\":\"const "}}]}, "finish_reason": null}]
        })));
        events.extend(converter.feed(&json!({
            "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "function": {"arguments": "r = 1;\"}"}}]}, "finish_reason": "tool_calls"}]
        })));
        converter.mark_done();
        events.extend(converter.finish());

        let payloads = event_payloads(&events);
        let added = payloads
            .iter()
            .find(|e| e["type"] == json!("response.output_item.added"))
            .expect("item added");
        assert_eq!(added["item"]["type"], json!("custom_tool_call"));
        assert_eq!(added["item"]["call_id"], json!("call-1"));
        assert_eq!(added["item"]["name"], json!("exec"));
        assert!(
            !payloads.iter().any(|e| e["type"] == json!("response.function_call_arguments.delta")),
            "custom tools must not stream JSON argument deltas"
        );
        let input_done = payloads
            .iter()
            .find(|e| e["type"] == json!("response.custom_tool_call_input.done"))
            .expect("custom input done");
        assert_eq!(input_done["input"], json!("const r = 1;"));

        let completed = payloads.iter().find(|e| e["type"] == json!("response.completed")).expect("completed");
        let item = completed["response"]["output"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["type"] == json!("custom_tool_call"))
            .expect("custom_tool_call item");
        assert_eq!(item["input"], json!("const r = 1;"));
        assert_eq!(item["call_id"], json!("call-1"));
    }

    #[test]
    fn codex_history_to_anthropic_never_emits_invalid_messages() {
        let out = responses_req_to_anthropic_req(&codex_responses_body(), "m");
        let msgs = out["messages"].as_array().expect("messages");
        for m in msgs {
            assert!(m["role"] == json!("user") || m["role"] == json!("assistant"), "{m}");
            assert!(m["content"].is_array(), "null content leaked: {m}");
        }
        // developer + user merge into one user turn; text survives.
        let texts: Vec<&str> = msgs[0]["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect();
        assert_eq!(texts, vec!["You are Codex.", "ok"]);

        let tool_use = msgs
            .iter()
            .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
            .find(|b| b["type"] == json!("tool_use"))
            .expect("tool_use block");
        assert_eq!(tool_use["name"], json!("exec"));
        assert_eq!(tool_use["input"], json!({"input": "const r = 1;"}));

        let tool_result = msgs
            .iter()
            .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
            .find(|b| b["type"] == json!("tool_result"))
            .expect("tool_result block");
        assert_eq!(tool_result["content"], json!("done\n"));

        let tools = out["tools"].as_array().expect("tools");
        let exec = tools.iter().find(|t| t["name"] == json!("exec")).expect("exec");
        assert_eq!(exec["input_schema"]["required"], json!(["input"]));
    }

    #[test]
    fn chat_stream_becomes_responses_events() {
        let mut converter = ChatToResponsesConverter::new("muse");
        let mut events = Vec::new();
        events.extend(converter.feed(&json!({
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": "hel"}, "finish_reason": null}]
        })));
        events.extend(converter.feed(&json!({
            "choices": [{"index": 0, "delta": {"content": "lo"}, "finish_reason": null}]
        })));
        events.extend(converter.feed(&json!({
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        })));
        converter.mark_done();
        events.extend(converter.finish());

        let payloads = event_payloads(&events);
        assert_eq!(payloads[0]["type"], json!("response.created"));
        assert!(payloads.iter().any(|e| e["type"] == json!("response.output_text.delta") && e["delta"] == json!("hel")));
        let done = payloads.iter().find(|e| e["type"] == json!("response.output_text.done")).expect("text done event");
        assert_eq!(done["text"], json!("hello"));
        let completed = payloads.iter().find(|e| e["type"] == json!("response.completed")).expect("completed event");
        assert_eq!(completed["response"]["status"], json!("completed"));
        assert_eq!(completed["response"]["output"][0]["content"][0]["text"], json!("hello"));
        assert_eq!(completed["response"]["usage"]["input_tokens"], json!(10));
        assert_eq!(completed["response"]["usage"]["output_tokens"], json!(5));
        assert!(events.last().is_some_and(|e| e == "data: [DONE]\n\n"));
    }

    #[test]
    fn chat_stream_tool_fragments_become_function_call_item() {
        let mut converter = ChatToResponsesConverter::new("muse");
        let mut events = Vec::new();
        // Identity and arguments arrive split across fragments, then the
        // remainder only carries arguments — the converter must buffer until
        // the call is addressable and still emit every byte exactly once.
        events.extend(converter.feed(&json!({
            "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "function": {"arguments": "{\"cmd\":"}}]}, "finish_reason": null}]
        })));
        events.extend(converter.feed(&json!({
            "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "call-1", "type": "function", "function": {"name": "bash"}}]}, "finish_reason": null}]
        })));
        events.extend(converter.feed(&json!({
            "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "function": {"arguments": "\"ls\"}"}}]}, "finish_reason": null}]
        })));
        events.extend(converter.feed(&json!({
            "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
        })));
        converter.mark_done();
        events.extend(converter.finish());

        let payloads = event_payloads(&events);
        let deltas: String = payloads
            .iter()
            .filter(|e| e["type"] == json!("response.function_call_arguments.delta"))
            .filter_map(|e| e["delta"].as_str())
            .collect();
        assert_eq!(deltas, "{\"cmd\":\"ls\"}");
        let added = payloads
            .iter()
            .find(|e| e["type"] == json!("response.output_item.added") && e["item"]["type"] == json!("function_call"))
            .expect("function_call added event");
        assert_eq!(added["item"]["call_id"], json!("call-1"), "added must be addressable");
        assert_eq!(added["item"]["name"], json!("bash"), "added must carry the tool name");
        let completed = payloads.iter().find(|e| e["type"] == json!("response.completed")).expect("completed event");
        let call = completed["response"]["output"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == json!("function_call"))
            .expect("function_call item");
        assert_eq!(call["call_id"], json!("call-1"));
        assert_eq!(call["name"], json!("bash"));
        assert_eq!(call["arguments"], json!("{\"cmd\":\"ls\"}"));
    }

    #[test]
    fn chat_stream_error_marks_converter_failed() {
        let mut converter = ChatToResponsesConverter::new("muse");
        let events = converter.feed(&json!({"error": {"message": "boom"}}));
        let payloads = event_payloads(&events);
        let failed = payloads.iter().find(|e| e["type"] == json!("response.failed")).expect("failed event");
        assert_eq!(failed["response"]["error"]["message"], json!("boom"));
        assert_eq!(converter.failure_reason(), Some("Chat upstream reported an error event"));
        assert!(events.last().is_some_and(|e| e == "data: [DONE]\n\n"));
        assert!(converter.is_done());
        assert!(converter.is_failed());
    }

    #[test]
    fn anthropic_stream_becomes_responses_events() {
        let mut converter = AnthropicToResponsesConverter::new("muse");
        let mut events = Vec::new();
        events.extend(converter.feed(&json!({
            "type": "message_start",
            "message": {"id": "msg_1", "usage": {"input_tokens": 12, "cache_read_input_tokens": 2}}
        })));
        events.extend(converter.feed(&json!({
            "type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}
        })));
        events.extend(converter.feed(&json!({
            "type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "hel"}
        })));
        events.extend(converter.feed(&json!({
            "type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "lo"}
        })));
        events.extend(converter.feed(&json!({"type": "content_block_stop", "index": 0})));
        events.extend(converter.feed(&json!({
            "type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 7}
        })));
        events.extend(converter.feed(&json!({"type": "message_stop"})));
        events.extend(converter.finish());

        let payloads = event_payloads(&events);
        assert_eq!(payloads[0]["type"], json!("response.created"));
        assert!(payloads.iter().any(|e| e["type"] == json!("response.output_text.delta") && e["delta"] == json!("hel")));
        let completed = payloads.iter().find(|e| e["type"] == json!("response.completed")).expect("completed event");
        assert_eq!(completed["response"]["status"], json!("completed"));
        assert_eq!(completed["response"]["output"][0]["content"][0]["text"], json!("hello"));
        assert_eq!(completed["response"]["usage"]["input_tokens"], json!(12));
        assert_eq!(completed["response"]["usage"]["input_tokens_details"]["cached_tokens"], json!(2));
        assert_eq!(completed["response"]["usage"]["output_tokens"], json!(7));
    }

    #[test]
    fn anthropic_stream_tool_use_becomes_function_call_item() {
        let mut converter = AnthropicToResponsesConverter::new("muse");
        let mut events = Vec::new();
        events.extend(converter.feed(&json!({"type": "message_start", "message": {"usage": {}}})));
        events.extend(converter.feed(&json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": {"type": "tool_use", "id": "toolu_1", "name": "bash", "input": {}}
        })));
        events.extend(converter.feed(&json!({
            "type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"cmd\":"}
        })));
        events.extend(converter.feed(&json!({
            "type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "\"ls\"}"}
        })));
        events.extend(converter.feed(&json!({"type": "content_block_stop", "index": 0})));
        events.extend(converter.feed(&json!({
            "type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 3}
        })));
        events.extend(converter.feed(&json!({"type": "message_stop"})));

        let payloads = event_payloads(&events);
        let added = payloads
            .iter()
            .find(|e| e["type"] == json!("response.output_item.added") && e["item"]["type"] == json!("function_call"))
            .expect("function_call added event");
        assert_eq!(added["item"]["call_id"], json!("toolu_1"), "added must be addressable");
        assert_eq!(added["item"]["name"], json!("bash"), "added must carry the tool name");
        let completed = payloads.iter().find(|e| e["type"] == json!("response.completed")).expect("completed event");
        let call = completed["response"]["output"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == json!("function_call"))
            .expect("function_call item");
        assert_eq!(call["call_id"], json!("toolu_1"));
        assert_eq!(call["name"], json!("bash"));
        assert_eq!(call["arguments"], json!("{\"cmd\":\"ls\"}"));
    }

    #[test]
    fn anthropic_max_tokens_is_incomplete_not_failed() {
        let mut converter = AnthropicToResponsesConverter::new("muse");
        let _ = converter.feed(&json!({
            "type": "message_delta", "delta": {"stop_reason": "max_tokens"}, "usage": {"output_tokens": 9}
        }));
        let events = converter.feed(&json!({"type": "message_stop"}));
        let payloads = event_payloads(&events);
        let incomplete = payloads.iter().find(|e| e["type"] == json!("response.incomplete")).expect("incomplete event");
        assert_eq!(incomplete["response"]["incomplete_details"]["reason"], json!("max_output_tokens"));
        assert!(converter.is_done());
        assert!(!converter.is_failed());
    }
}
