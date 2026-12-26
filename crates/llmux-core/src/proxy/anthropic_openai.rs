//! Anthropic Messages API ↔ OpenAI Chat Completions protocol conversion.
//!
//! Pure functions and a streaming SSE state machine. No network I/O here —
//! the route layer (llmux-server) drives HTTP. This mirrors the Bun version's
//! `src/services/anthropic_ingress.ts` and additionally handles the gaps that
//! version ignored: `thinking` request param,
//! cache usage fields, real streaming usage, and
//! `image` url sources.

use serde_json::{json, Map, Value};
use std::collections::HashMap;

// ---------------------------------------------------------------------------
// Request conversion: Anthropic Messages → OpenAI Chat Completions
// ---------------------------------------------------------------------------

/// Anthropic `thinking.budget_tokens` → OpenAI `reasoning_effort` tier.
///
/// There is no exact conversion: one is a token count, the other a named tier.
/// Breakpoints are chosen around what clients actually send — Claude Code's
/// default is 4096 (→ medium), and "give it real room" requests land in the
/// tens of thousands (→ high). Deliberately coarse, because the route layer's
/// `apply_reasoning_effort` steps the result down to whatever the upstream
/// accepts: landing one tier high costs a redial, not a failure.
/// Absent/zero budget means "on, no stated size" → the portable middle.
pub(crate) fn effort_from_thinking_budget(thinking: &Value) -> Option<&'static str> {
    match thinking.get("budget_tokens").and_then(Value::as_i64) {
        Some(n) if n <= 0 => Some("low"),
        Some(n) if n < 4_000 => Some("low"),
        Some(n) if n < 24_000 => Some("medium"),
        Some(_) => Some("high"),
        None => Some("medium"),
    }
}

/// Drop the `x-anthropic-billing-header` text block from the top-level
/// `system` array.
///
/// The Anthropic SDK prepends it, and its value encodes the client build
/// (`cc_version=2.1.283.f99`), so it changes between CLI releases. It sits at
/// token 0, which makes it a cache-buster for the *whole* conversation: a
/// different value there means the upstream's KV prefix cache misses, and
/// every turn re-prefills from scratch. The block carries nothing the model
/// needs, so removing it is safe — the remaining system blocks are untouched.
fn strip_billing_header(system: &Value) -> Value {
    const MARKER: &str = "x-anthropic-billing-header:";
    let Value::Array(blocks) = system else {
        return system.clone();
    };
    Value::Array(
        blocks
            .iter()
            .filter(|b| {
                !b.get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.trim_start().starts_with(MARKER))
            })
            .cloned()
            .collect(),
    )
}

/// 剥掉 OpenAI chat 形状里没有的 Anthropic 专有字段。
///
/// 起因（2026-10-14 生产实测）：`os` 的首选 `cat-jam-free` 对带 `cache_control`
/// 的 text 块回 `[invalid_value] Invalid value for 'messages[0].content'`，对带
/// `is_error` 的 tool 消息回 `[unsupported_parameter]`，而**每个真实 Claude Code
/// 请求都带这两个字段** —— 于是该候选对真实流量 20 次尝试 0 成功，只在用裸字符串
/// 拨测时是绿的。
///
/// 为什么是**收尾遍历**而不是在 `transform_anthropic_message` 里删：顶层 `system`
/// 的块数组不经过那个函数（见本函数开头单独构造 system 的那段），而生产的
/// `messages[0]` 恰恰就是它。
///
/// 为什么删白名单外的一切（`zzz` 也会被同一条规则拒）不在这里实现：那种白名单
/// 有静默丢掉未知字段的风险，见 docs/archive/2026-10/strict-chat-content-fields-fix.md §7。
fn strip_anthropic_only_fields(messages: &mut [Value]) {
    for msg in messages {
        if let Some(parts) = msg.get_mut("content").and_then(Value::as_array_mut) {
            for part in parts {
                if let Some(obj) = part.as_object_mut() {
                    obj.remove("cache_control");
                }
            }
        }
        if msg.get("role").and_then(Value::as_str) == Some("tool") {
            if let Some(obj) = msg.as_object_mut() {
                obj.remove("is_error");
            }
        }
        // `reasoning_signature` is Anthropic-only: strict chat upstreams reject
        // it (`[unsupported_parameter] ... messages[i].reasoning_signature`,
        // real 400 from cat-jam via llmux 2026-10-14), while `reasoning_content`
        // passes through fine. Same class of fix as `cache_control`/`is_error`
        // above (28b0ccd).
        if let Some(obj) = msg.as_object_mut() {
            obj.remove("reasoning_signature");
        }
    }
}

/// Convert an Anthropic `/v1/messages` request body to an OpenAI
/// `/chat/completions` request body. `resolved_model` is the dispatcher-resolved
/// target model (alias expansion already applied upstream).
pub fn anthropic_to_openai_request(
    anthropic_body: &Value,
    resolved_model: &str,
) -> anyhow::Result<Value> {
    anthropic_to_openai_request_with(anthropic_body, resolved_model, true)
}

/// Same as [`anthropic_to_openai_request`], but lets the caller suppress the
/// per-text-block `prompt_cache_breakpoint` marker. Upstreams that reject the
/// field are recorded in a blacklist and routed here with `false`.
pub fn anthropic_to_openai_request_with(
    anthropic_body: &Value,
    resolved_model: &str,
    add_cache_breakpoint: bool,
) -> anyhow::Result<Value> {
    let body_obj = anthropic_body
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("Anthropic request body must be an object"))?;

    let mut messages: Vec<Value> = Vec::new();

    // Anthropic top-level `system` (string or block array) → first system message.
    if let Some(system) = body_obj.get("system") {
        if system.is_string() || system.is_array() {
            messages.push(json!({ "role": "system", "content": strip_billing_header(system) }));
        }
    }

    if let Some(arr) = body_obj.get("messages").and_then(Value::as_array) {
        // Images extracted from `tool_result` blocks wait here (see
        // `flush_result_images`): they must not separate the tool messages
        // answering an assistant turn from each other, so they surface only
        // when a non-tool message is about to be emitted — or at the end.
        let mut pending_result_images: Vec<Value> = Vec::new();
        for msg in arr {
            transform_anthropic_message(msg, &mut messages, add_cache_breakpoint, &mut pending_result_images);
        }
        flush_result_images(&mut messages, &mut pending_result_images);
    }

    let mut out = Map::new();
    out.insert("model".to_string(), json!(resolved_model));
    let mut normalized = crate::proxy::normalize_system_messages(messages);
    strip_anthropic_only_fields(&mut normalized);
    out.insert("messages".to_string(), Value::Array(normalized));

    for key in ["max_tokens", "temperature", "top_p"] {
        if let Some(v) = body_obj.get(key) {
            out.insert(key.to_string(), v.clone());
        }
    }
    // Explicitly set `stream` (defaulting to false). Some OpenAI-compatible
    // gateways (e.g. opencode zen/go) intermittently 500 on a request where the
    // field is absent, while `stream: false` is stable — and Anthropic semantics
    // already imply non-streaming when omitted.
    let stream = body_obj.get("stream").and_then(Value::as_bool).unwrap_or(false);
    out.insert("stream".to_string(), json!(stream));
    if let Some(v) = body_obj.get("stop_sequences") {
        out.insert("stop".to_string(), v.clone());
    }
    if let Some(v) = body_obj.get("tools") {
        out.insert("tools".to_string(), map_tools_to_openai(v));
    }
    if let Some(v) = body_obj.get("tool_choice") {
        out.insert("tool_choice".to_string(), map_tool_choice_to_openai(v));
    }

    // Extended thinking. `thinking` is an Anthropic-only request parameter:
    // OpenAI and every OpenAI-compatible upstream reject it outright
    // (`Unknown parameter: 'thinking'` → 400). Translate the intent instead —
    // Anthropic expresses it as `thinking.budget_tokens`, OpenAI as a
    // `reasoning_effort` tier. Keep the budget→max_tokens backstop: Anthropic's
    // max_tokens excludes the thinking budget, so a client that sends only
    // `budget_tokens` still gets a usable output ceiling.
    if let Some(thinking) = body_obj.get("thinking") {
        let enabled = match thinking.get("type").and_then(Value::as_str) {
            // Anthropic sends "enabled"/"disabled"; clients that speak OpenAI's
            // vocabulary send "adaptive"/"auto" (or a bare budget) meaning "on".
            Some("disabled") => false,
            _ => true,
        };
        if enabled {
            if !out.contains_key("max_tokens") {
                if let Some(budget) = thinking.get("budget_tokens").and_then(Value::as_i64) {
                    out.insert("max_tokens".to_string(), json!(budget));
                }
            }
            // Only when the client did not already pick a tier — an explicit
            // `reasoning_effort` is theirs to choose, and `apply_reasoning_effort`
            // (route layer) reconciles it with what the upstream accepts.
            if !out.contains_key("reasoning_effort") {
                if let Some(effort) = effort_from_thinking_budget(thinking) {
                    out.insert("reasoning_effort".to_string(), json!(effort));
                }
            }
        }
    }

    // Ask for real usage in the stream tail (DeepSeek/OpenAI-compatible gateways
    // honor this). Falls back to zeroed usage when a provider rejects it.
    if out.get("stream").and_then(Value::as_bool) == Some(true) {
        out.insert(
            "stream_options".to_string(),
            json!({ "include_usage": true }),
        );
    }

    let mut out = Value::Object(out);
    // 少数上游（cat-jam / beam）要求每个历史 assistant 消息都带回
    // `reasoning_content`，而客户端的 clear_thinking 会把 thinking 块清掉，
    // 出站于是缺字段、整轮 400。详见 `crate::reasoning_replay`。
    if crate::reasoning_replay::requires(resolved_model) {
        crate::reasoning_replay::backfill(&mut out);
    }
    Ok(out)
}

/// Expand one Anthropic message into OpenAI messages. `tool_result` blocks
/// become standalone `role: "tool"` messages; the rest (text/image/tool_use/
/// thinking) collapse into a single message carrying content parts, tool_calls,
/// and message-level reasoning fields.
///
/// `pending_result_images` accumulates image parts extracted from `tool_result`
/// content blocks (Claude Code packs screenshots there). They are surfaced by
/// [`flush_result_images`] just before a non-tool message is emitted, so tool
/// messages answering one assistant turn stay contiguous even when parallel
/// results arrive in separate Anthropic messages.
fn transform_anthropic_message(
    msg: &Value,
    messages: &mut Vec<Value>,
    add_cache_breakpoint: bool,
    pending_result_images: &mut Vec<Value>,
) {
    let role = msg
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("user")
        .to_string();
    let content = msg.get("content");

    match content {
        Some(Value::String(s)) => {
            // Buffered tool-result images surface before this message too —
            // a plain-string turn must not skip the flush (the array path
            // flushes right before its combined message).
            flush_result_images(messages, pending_result_images);
            messages.push(json!({ "role": role, "content": s }));
        }
        Some(Value::Array(blocks)) => {
            let mut parts: Vec<Value> = Vec::new();
            let mut tool_calls: Vec<Value> = Vec::new();
            let mut tool_results: Vec<Value> = Vec::new();
            let mut reasoning_content: Option<String> = None;
            let mut reasoning_signature: Option<String> = None;

            for block in blocks {
                let block_type = block.get("type").and_then(Value::as_str).unwrap_or_default();
                match block_type {
                    "thinking" => {
                        if let Some(t) = block.get("thinking").and_then(Value::as_str) {
                            reasoning_content = Some(t.to_string());
                        }
                        if let Some(sig) = block.get("signature").and_then(Value::as_str) {
                            reasoning_signature = Some(sig.to_string());
                        }
                    }
                    "text" => {
                        // `cache_control` is intentionally NOT carried over: it is an
                        // Anthropic-only field and strict chat upstreams reject it
                        // (real 400 from Console Go's cat-jam-free — it 400s even
                        // on unknown keys, see `strip_anthropic_only_fields`).
                        // Mark the part as an explicit shared-prefix boundary for
                        // ninfer's KV-cache reuse instead. ninfer keeps the last four markers
                        // per request and drops the rest, so tagging every text block
                        // is safe there; gateways that don't know the field ignore it.
                        let mut part = json!({
                            "type": "text",
                            "text": block.get("text").cloned().unwrap_or(Value::Null),
                        });
                        if add_cache_breakpoint {
                            part["prompt_cache_breakpoint"] = json!({ "mode": "explicit" });
                        }
                        parts.push(part);
                    }
                    "image" => {
                        if let Some(url) = image_block_to_url(block) {
                            parts.push(json!({ "type": "image_url", "image_url": { "url": url } }));
                        }
                    }
                    "tool_use" => {
                        let id = block.get("id").and_then(Value::as_str).unwrap_or_default();
                        let name = block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                        tool_calls.push(json!({
                            "id": id,
                            "type": "function",
                            "function": { "name": name, "arguments": input.to_string() }
                        }));
                    }
                    "tool_result" => {
                        let tool_use_id = block
                            .get("tool_use_id")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let (content_str, images) = tool_result_content(block);
                        let tool_msg =
                            json!({ "role": "tool", "tool_call_id": tool_use_id, "content": content_str });
                        // `is_error` is Anthropic-only: OpenAI has no such flag and
                        // strict upstreams reject the message outright
                        // (`[unsupported_parameter] ... messages[i].is_error`, real
                        // 400 from Console Go's cat-jam-free). The error text itself
                        // is already inside `content`, so dropping the flag loses
                        // nothing the model can use.
                        tool_results.push(tool_msg);
                        pending_result_images.extend(images);
                    }
                    _ => {
                        // redacted_thinking and any future block types: ignore.
                    }
                }
            }

            // Tool results are standalone messages (they reference a prior
            // assistant tool_use by id). Emit before the containing message.
            for tr in tool_results {
                messages.push(tr);
            }

            let has_parts = !parts.is_empty();
            let has_tools = !tool_calls.is_empty();
            let has_reasoning = reasoning_content.is_some();
            if has_parts || has_tools || has_reasoning {
                // Buffered tool-result images surface right before the first
                // non-tool message — never between two tool messages, so a
                // later message's results answering the same assistant turn
                // stay contiguous even when an earlier result carried an image.
                flush_result_images(messages, pending_result_images);
                let mut out_msg = Map::new();
                out_msg.insert("role".to_string(), json!(role));
                if has_parts {
                    // A single plain text block flattens to a string, but a text
                    // block carrying `cache_control` or `prompt_cache_breakpoint`
                    // stays an array to preserve them.
                    let flattenable = parts.len() == 1
                        && parts[0].get("type").and_then(Value::as_str) == Some("text")
                        && parts[0].get("cache_control").is_none()
                        && parts[0].get("prompt_cache_breakpoint").is_none();
                    if flattenable {
                        out_msg.insert(
                            "content".to_string(),
                            parts[0].get("text").cloned().unwrap_or(Value::Null),
                        );
                    } else {
                        out_msg.insert("content".to_string(), Value::Array(parts));
                    }
                } else if has_tools {
                    out_msg.insert("content".to_string(), Value::Null);
                } else {
                    out_msg.insert("content".to_string(), Value::String(String::new()));
                }
                if has_tools {
                    out_msg.insert("tool_calls".to_string(), Value::Array(tool_calls));
                }
                if let Some(rc) = reasoning_content {
                    out_msg.insert("reasoning_content".to_string(), json!(rc));
                }
                if let Some(rs) = reasoning_signature {
                    out_msg.insert("reasoning_signature".to_string(), json!(rs));
                }
                messages.push(Value::Object(out_msg));
            }
        }
        _ => {
            // content missing → skip
        }
    }
}

/// Anthropic image block source → OpenAI image_url (base64 data URI or plain url).
fn image_block_to_url(block: &Value) -> Option<String> {
    let source = block.get("source")?;
    let stype = source.get("type").and_then(Value::as_str).unwrap_or_default();
    match stype {
        "base64" => {
            let media = source
                .get("media_type")
                .and_then(Value::as_str)
                .unwrap_or("image/jpeg");
            let data = source.get("data").and_then(Value::as_str).unwrap_or("");
            Some(format!("data:{media};base64,{data}"))
        }
        "url" => source
            .get("url")
            .and_then(Value::as_str)
            .map(str::to_string),
        _ => None,
    }
}

/// Split a `tool_result` block's `content` into the string payload for the
/// OpenAI tool message plus any image blocks found inside.
///
/// Claude Code packs screenshots and document reads into `tool_result` content
/// arrays (text / image / document blocks). The old fallback stringified the
/// whole array, embedding base64 payloads as literal JSON text in the tool
/// message: tens of KB of noise per image, and the model reads base64
/// gibberish instead of pixels. Text blocks are joined into the payload;
/// images are returned separately for [`flush_result_images`] to surface as a
/// follow-up user message (OpenAI tool content is a plain string — strict
/// upstreams reject array content, same class of rejection as `is_error` /
/// `cache_control`); documents get a named placeholder because Chat
/// Completions has no document input channel.
fn tool_result_content(block: &Value) -> (String, Vec<Value>) {
    let mut texts: Vec<String> = Vec::new();
    let mut images: Vec<Value> = Vec::new();
    match block.get("content") {
        Some(Value::String(s)) => return (s.clone(), images),
        Some(Value::Array(blocks)) => {
            for b in blocks {
                match b.get("type").and_then(Value::as_str).unwrap_or_default() {
                    "text" => {
                        if let Some(t) = b.get("text").and_then(Value::as_str) {
                            texts.push(t.to_string());
                        }
                    }
                    "image" => {
                        if let Some(url) = image_block_to_url(b) {
                            images.push(json!({ "type": "image_url", "image_url": { "url": url } }));
                        }
                    }
                    "document" => {
                        // Name what was withheld so the model knows a document
                        // arrived, without the base64 payload.
                        let media = b
                            .get("source")
                            .and_then(|s| s.get("media_type"))
                            .and_then(Value::as_str)
                            .unwrap_or("application/octet-stream");
                        match b.get("title").and_then(Value::as_str) {
                            Some(title) => texts.push(format!(
                                "[document \"{title}\" ({media}) omitted: not transcribable on this route]"
                            )),
                            None => texts.push(format!(
                                "[document ({media}) omitted: not transcribable on this route]"
                            )),
                        }
                    }
                    _ => {
                        // Unknown block types are skipped, never stringified.
                    }
                }
            }
        }
        _ => {}
    }
    (texts.join("\n"), images)
}

/// Surface buffered tool-result images as one standalone `user` message.
///
/// Buffering (rather than emitting inline at the `tool_result`) keeps parallel
/// tool results contiguous: a later message's tool messages are never
/// separated from the assistant `tool_calls` they answer by an image turn.
fn flush_result_images(messages: &mut Vec<Value>, pending: &mut Vec<Value>) {
    if pending.is_empty() {
        return;
    }
    messages.push(json!({
        "role": "user",
        "content": Value::Array(std::mem::take(pending)),
    }));
}

/// Anthropic tools → OpenAI `type: "function"` array.
pub fn map_tools_to_openai(tools: &Value) -> Value {
    let mut out = Vec::new();
    if let Some(arr) = tools.as_array() {
        for tool in arr {
            let mut function = Map::new();
            if let Some(name) = tool.get("name") {
                function.insert("name".to_string(), name.clone());
            }
            if let Some(desc) = tool.get("description") {
                function.insert("description".to_string(), desc.clone());
            }
            let params = tool
                .get("input_schema")
                .cloned()
                .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
            function.insert("parameters".to_string(), params);
            out.push(json!({ "type": "function", "function": Value::Object(function) }));
        }
    }
    Value::Array(out)
}

/// Anthropic tool_choice → OpenAI tool_choice.
pub fn map_tool_choice_to_openai(choice: &Value) -> Value {
    match choice {
        Value::String(s) => json!(s),
        Value::Object(obj) => match obj.get("type").and_then(Value::as_str) {
            Some("auto") => json!("auto"),
            Some("any") => json!("required"),
            Some("tool") => {
                let name = obj.get("name").and_then(Value::as_str).unwrap_or_default();
                json!({ "type": "function", "function": { "name": name } })
            }
            _ => json!("auto"),
        },
        _ => json!("auto"),
    }
}

// ---------------------------------------------------------------------------
// Response conversion: OpenAI Chat Completions → Anthropic Messages
// ---------------------------------------------------------------------------

/// 从 chat 的 message / delta 里取推理文本。三种落法（2026-11-20 实测）：
///
/// - `reasoning_content`：DeepSeek 系与多数 OpenAI 兼容上游；
/// - `reasoning_details`：OpenRouter 形状，条目按 `type` 分
///   `reasoning.text`（`text`）/ `reasoning.summary`（`summary`）；
/// - `reasoning`：OpenRouter 的纯字符串版本。
///
/// 优先级按上面顺序，且**只取第一个非空的**：`hy4-flash-free` 的每个 chunk
/// 同时带 `reasoning` 与 `reasoning_details`（同一段文本的两份表示），照单全收
/// 会把每个思考片段重复发两遍。`null`（结束 chunk 上确实出现过 `"reasoning":null`）
/// 一律当「没有」。
///
/// 这个函数是唯一判据 —— 漏掉一种落法不是「少显示一段思考」：只在 reasoning 里
/// 出 token 的流会被 `produced_output()` 判成空响应，整笔记成失败。
fn reasoning_text(obj: &Value) -> Option<String> {
    if let Some(rc) = obj.get("reasoning_content").and_then(Value::as_str) {
        if !rc.is_empty() {
            return Some(rc.to_string());
        }
    }
    if let Some(details) = obj.get("reasoning_details").and_then(Value::as_array) {
        let mut text = String::new();
        for item in details {
            let piece = match item.get("type").and_then(Value::as_str) {
                Some("reasoning.summary") => item.get("summary").and_then(Value::as_str),
                // `reasoning.text` and any future text-bearing type.
                _ => item.get("text").and_then(Value::as_str),
            };
            if let Some(piece) = piece {
                text.push_str(piece);
            }
        }
        if !text.is_empty() {
            return Some(text);
        }
    }
    if let Some(r) = obj.get("reasoning").and_then(Value::as_str) {
        if !r.is_empty() {
            return Some(r.to_string());
        }
    }
    None
}

/// Convert a non-streaming OpenAI Chat Completions response to an Anthropic
/// Messages response. `resolved_model` is echoed back as the response model.
pub fn openai_to_anthropic_response(openai_body: &Value, resolved_model: &str) -> Value {
    let choice = &openai_body["choices"][0];
    let message = &choice["message"];

    let mut content: Vec<Value> = Vec::new();

    if let Some(rc) = reasoning_text(message) {
        let mut block = json!({ "type": "thinking", "thinking": rc });
        if let Some(sig) = message.get("reasoning_signature").and_then(Value::as_str) {
            block["signature"] = json!(sig);
        }
        content.push(block);
    }

    match message.get("content") {
        Some(Value::String(s)) => {
            if !s.is_empty() {
                content.push(json!({ "type": "text", "text": s }));
            }
        }
        Some(Value::Array(parts)) => {
            for p in parts {
                if p.get("type").and_then(Value::as_str) == Some("text") {
                    if let Some(text) = p.get("text").and_then(Value::as_str) {
                        content.push(json!({ "type": "text", "text": text }));
                    }
                }
            }
        }
        _ => {}
    }

    if let Some(tcs) = message.get("tool_calls").and_then(Value::as_array) {
        let mut malformed: Vec<Value> = Vec::new();
        for (i, tc) in tcs.iter().enumerate() {
            let id = tc.get("id").and_then(Value::as_str).unwrap_or_default();
            let name = tc
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            // The Anthropic SDK refuses a message carrying a tool_use block
            // with an empty id or name, losing the whole reply — not just this
            // call. Defaulting to "" here manufactures exactly that block.
            if id.is_empty() || name.is_empty() {
                malformed.push(json!({
                    "index": i,
                    "has_id": !id.is_empty(),
                    "has_name": !name.is_empty(),
                    "keys": tc.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>()),
                }));
                continue;
            }
            let args = tc
                .get("function")
                .and_then(|f| f.get("arguments"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let input = serde_json::from_str::<Value>(args).unwrap_or_else(|_| json!({}));
            content.push(json!({ "type": "tool_use", "id": id, "name": name, "input": input }));
        }
        if !malformed.is_empty() {
            tracing::warn!(
                model = %resolved_model,
                dropped = malformed.len(),
                ?malformed,
                "upstream tool_calls missing id/name; dropped"
            );
        }
    }

    let finish = choice
        .get("finish_reason")
        .and_then(Value::as_str)
        .unwrap_or("stop");
    let stop_reason = map_stop_reason(finish).to_string();

    let usage = &openai_body["usage"];
    let raw_prompt = usage.get("prompt_tokens").and_then(Value::as_i64).unwrap_or(0);
    let output_tokens = usage.get("completion_tokens").and_then(Value::as_i64).unwrap_or(0);
    let (cache_read, cache_create) = cache_usage_from_openai(usage);
    // 4-store-3-display: fresh input = prompt - read (creation always 0 for OpenAI)
    let input_tokens = (raw_prompt - cache_read).max(0);

    json!({
        "id": openai_body.get("id").cloned().unwrap_or_else(|| json!("msg_unset")),
        "type": "message",
        "role": "assistant",
        "model": resolved_model,
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "usage": {
            "input_tokens": input_tokens,
            "output_tokens": output_tokens,
            "cache_read_input_tokens": cache_read,
            "cache_creation_input_tokens": cache_create,
        }
    })
}

/// Map OpenAI finish_reason to Anthropic stop_reason.
fn map_stop_reason(finish: &str) -> &str {
    match finish {
        "tool_calls" => "tool_use",
        "stop" => "end_turn",
        "length" => "max_tokens",
        other => other,
    }
}

/// Extract cache token counts from an OpenAI usage object.
///
/// Recognizes several vendor spellings: DeepSeek's `prompt_cache_hit_tokens`,
/// OpenAI's `prompt_tokens_details.cached_tokens`, the /responses
/// `input_tokens_details.cached_tokens`, and a top-level `cached_tokens`.
///
/// 4-store-3-display contract: `cache_creation` is only meaningful for
/// Anthropic native (`cache_creation_input_tokens`). For all OpenAI-compatible
/// upstreams `creation` is always 0 — the uncached portion is `input` (fresh),
/// i.e. `input = prompt - read`. DeepSeek's `prompt_cache_miss_tokens` is
/// therefore *not* a creation count but the fresh input itself.
pub fn cache_usage_from_openai(usage: &Value) -> (i64, i64) {
    // Anthropic upstreams (including llmux's own post-conversion output) may
    // already present canonical cache fields. Those are authoritative even if
    // an alias also echoes OpenAI/Responses vendor spellings. Prefer them so
    // the 4-store-3-display contract stays consistent across protocols.
    if let Some(read) = usage.get("cache_read_input_tokens").and_then(Value::as_i64) {
        let create = usage
            .get("cache_creation_input_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0);
        return (read.max(0), create);
    }

    let cache_read = usage
        .get("prompt_cache_hit_tokens")
        .and_then(Value::as_i64)
        .or_else(|| detail_cached_tokens(usage))
        .or_else(|| usage.get("cached_tokens").and_then(Value::as_i64))
        .unwrap_or(0)
        .max(0);

    // creation is only valid for Anthropic native; for OpenAI-compatible
    // upstreams it is always 0 (uncached tokens belong to `input`).
    let cache_create = 0;

    (cache_read, cache_create)
}

/// `cached_tokens` under either the chat-completions `prompt_tokens_details` or
/// the /responses `input_tokens_details` object.
fn detail_cached_tokens(usage: &Value) -> Option<i64> {
    ["prompt_tokens_details", "input_tokens_details"]
        .iter()
        .find_map(|k| usage.get(k).and_then(|d| d.get("cached_tokens")).and_then(Value::as_i64))
}

// ---------------------------------------------------------------------------
// Streaming SSE state machine: OpenAI chunks → Anthropic SSE events
// ---------------------------------------------------------------------------

/// How long a tool_call fragment may stay incomplete before the converter
/// stops waiting for an identity. Deliberately generous: a slow-but-correct
/// upstream must never lose a call, so this only fires for streams that are
/// genuinely stuck. Measured 2026-09-26: every tool_call seen in production
/// carried id+name on its **first** delta, and the orphan warn never fired —
/// so the deadline is headroom, not a tuned value.
const TOOL_IDENTITY_TIMEOUT_MS: u64 = 30_000;

/// A tool_call whose identity has not fully arrived yet.
struct PendingTool {
    id: String,
    name: String,
    args: String,
    /// Epoch millis of the first fragment for this index — the timeout anchor.
    first_seen_ms: u64,
}

/// Resolve a `PendingTool` now that we can no longer wait.
///
/// The two fields are deliberately treated differently, because they are not
/// symmetric in recoverability:
///
/// - `name` must be one the client declared. There is no way to invent it, and
///   guessing (e.g. "if there is only one tool, it must be that one") silently
///   calls the wrong function. So a missing name ends the call.
/// - `id` is an opaque correlation string with no meaning to either side, so a
///   missing one is simply made up. That is strictly better than dropping: the
///   call survives with a real name and a synthesized id.
///
/// This is the "补上" path — the point being that a recoverable gap should be
/// recovered, not thrown away.
enum Resolution {
    /// Complete: open the block (or the missing id was synthesized).
    Open { id: String, name: String, args: String, synthesized_id: bool },
    /// Unrecoverable: the name never arrived. Drop the call and let the caller
    /// warn — emitting it would have the SDK reject the whole message.
    Drop { reason: &'static str },
}

fn resolve_pending(p: &PendingTool) -> Resolution {
    if p.name.is_empty() {
        return Resolution::Drop { reason: "missing_function_name" };
    }
    if p.id.is_empty() {
        // Anthropic ids are conventionally `toolu_…`; any opaque unique string
        // is valid to the SDK, and this one only has to be unique within the
        // message.
        return Resolution::Open {
            id: format!("toolu_{}", uuid_simple()),
            name: p.name.clone(),
            args: p.args.clone(),
            synthesized_id: true,
        };
    }
    Resolution::Open {
        id: p.id.clone(),
        name: p.name.clone(),
        args: p.args.clone(),
        synthesized_id: false,
    }
}

/// Stateful converter from OpenAI stream chunks to Anthropic SSE events.
/// `feed` returns Anthropic event strings (`event: <type>\ndata: <json>\n\n`)
/// to emit for each OpenAI chunk; `finish` closes open blocks and terminates
/// with `message_stop`.
///
/// Block indices are **allocated in the order blocks actually open**, never
/// computed from what is expected to precede them. Anthropic's SDK accumulates
/// a stream with `content.push(block)` plus `content[event.index] = …`, so a
/// gap in the numbering is not cosmetic: a tool-only turn (no thinking, no
/// text) used to start at index 1, and `@anthropic-ai/sdk` died with
/// `Cannot read properties of undefined (reading 'push')` (2026-11-20, hy4
/// via zen go). A turn is free to open thinking-only, text-only, tool-only,
/// or any combination — the counter makes every sequence dense from 0.
pub struct OpenAISseConverter {
    message_started: bool,
    /// Block index of the open thinking/text block, `None` until it opens.
    thinking_index: Option<usize>,
    text_index: Option<usize>,
    /// OpenAI tool index → Anthropic block index, for opened calls only.
    tool_indices: HashMap<usize, usize>,
    next_block_index: usize,
    message_id: String,
    model: String,
    pending_stop_reason: Option<String>,
    terminal_error: Option<String>,
    last_usage: Option<Value>,
    /// tool index → (id, name, buffered arguments-so-far, first-seen epoch ms),
    /// held until the block can be opened safely. Emitting on `index` alone
    /// produced `id:""`/`name:""` tool_use blocks, which the Anthropic SDK
    /// rejects ("tool_calls without a complete id and function name") — a hard
    /// client error the gateway had logged as a 200. Never open speculatively.
    ///
    /// The `first_seen` stamp is the timeout anchor: measured from when the
    /// fragment **first appeared**, not from the last argument increment, so a
    /// stream that keeps dribbling arguments cannot postpone the deadline
    /// forever (the arguments arriving say nothing about whether the identity
    /// will).
    pending_tools: HashMap<usize, PendingTool>,
    /// Block indices that were opened and are awaiting `content_block_stop`.
    live_tools: Vec<usize>,
    finished: bool,
}

impl OpenAISseConverter {
    pub fn new(model: &str) -> Self {
        let message_id = format!("msg_{}", uuid_simple());
        Self {
            message_started: false,
            thinking_index: None,
            text_index: None,
            tool_indices: HashMap::new(),
            next_block_index: 0,
            message_id,
            model: model.to_string(),
            pending_stop_reason: None,
            terminal_error: None,
            last_usage: None,
            pending_tools: HashMap::new(),
            live_tools: Vec::new(),
            finished: false,
        }
    }

    /// Reserve the next content block index. Indices must be dense from 0.
    fn alloc_block(&mut self) -> usize {
        let index = self.next_block_index;
        self.next_block_index += 1;
        index
    }

    /// Feed one OpenAI SSE `data:` payload (parsed JSON). Returns the Anthropic
    /// SSE event strings to emit, in order.
    pub fn feed(&mut self, chunk: &Value) -> Vec<String> {
        if self.finished {
            return Vec::new();
        }
        let mut events = Vec::new();

        if tracing::enabled!(tracing::Level::TRACE) {
            if let Some(choices) = chunk.get("choices").and_then(Value::as_array) {
                if let Some(first) = choices.first() {
                    let finish = first.get("finish_reason").and_then(Value::as_str).unwrap_or("");
                    let has_content = first.get("delta").and_then(|d| d.get("content")).is_some();
                    let has_tool = first.get("delta").and_then(|d| d.get("tool_calls")).is_some();
                    tracing::trace!(
                        finish_reason = finish,
                        has_content, has_tool, finished = self.finished,
                        "converter.feed"
                    );
                }
            } else if chunk.get("usage").is_some() {
                tracing::trace!("converter.feed: usage chunk");
            }
        }

        if !self.message_started {
            self.message_started = true;
            events.push(sse_event(
                "message_start",
                json!({
                    "type": "message_start",
                    "message": {
                        "id": self.message_id,
                        "type": "message",
                        "role": "assistant",
                        "model": self.model,
                        // `content` must be present and empty. The official SDK
                        // seeds its accumulator with this very object and then
                        // does `snapshot.content.push(...)` on every
                        // `content_block_start`; omitting the key crashed every
                        // stream with `Cannot read properties of undefined
                        // (reading 'push')` (2026-11-20, @anthropic-ai/sdk
                        // 1.11.0 against /v1/messages on chat-backed aliases).
                        "content": [],
                        "stop_reason": null,
                        "stop_sequence": null,
                        "usage": { "input_tokens": 0, "output_tokens": 0 },
                    }
                }),
            ));
        }

        // stream_options.include_usage tail chunk carries the full usage.
        if let Some(usage) = chunk.get("usage") {
            if usage.is_object() {
                self.last_usage = Some(usage.clone());
            }
        }

        let Some(choice) = chunk
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
        else {
            return events;
        };

        if let Some(delta) = choice.get("delta") {
            // Reasoning (thinking) content. 三种落法见 `reasoning_text`。
            if let Some(rc) = reasoning_text(delta) {
                let index = match self.thinking_index {
                    Some(index) => index,
                    None => {
                        let index = self.alloc_block();
                        self.thinking_index = Some(index);
                        events.push(sse_event(
                            "content_block_start",
                            json!({
                                "type": "content_block_start",
                                "index": index,
                                "content_block": { "type": "thinking", "thinking": "" }
                            }),
                        ));
                        index
                    }
                };
                events.push(sse_event(
                    "content_block_delta",
                    json!({
                        "type": "content_block_delta",
                        "index": index,
                        "delta": { "type": "thinking_delta", "thinking": rc }
                    }),
                ));
            }
            if let Some(sig) = delta.get("reasoning_signature").and_then(Value::as_str) {
                if !sig.is_empty() {
                    // The signature belongs to the thinking block and that block
                    // is closed the moment the text block opens. With dense
                    // indices a stale `index` is no longer harmless — 0 may be
                    // some other block by now — so drop it instead of guessing.
                    match (self.thinking_index, self.text_index) {
                        (Some(index), None) => events.push(sse_event(
                            "content_block_delta",
                            json!({
                                "type": "content_block_delta",
                                "index": index,
                                "delta": { "type": "signature_delta", "signature": sig }
                            }),
                        )),
                        _ => tracing::debug!(
                            "converter.feed: reasoning_signature without an open thinking block; dropped"
                        ),
                    }
                }
            }

            // Visible text.
            if let Some(text) = delta.get("content").and_then(Value::as_str) {
                if !text.is_empty() {
                    let index = match self.text_index {
                        Some(index) => index,
                        None => {
                            // Close the thinking block before opening text (Anthropic
                            // requires blocks to be closed before a sibling opens).
                            if let Some(thinking) = self.thinking_index {
                                events.push(sse_event(
                                    "content_block_stop",
                                    json!({ "type": "content_block_stop", "index": thinking }),
                                ));
                            }
                            let index = self.alloc_block();
                            self.text_index = Some(index);
                            events.push(sse_event(
                                "content_block_start",
                                json!({
                                    "type": "content_block_start",
                                    "index": index,
                                    "content_block": { "type": "text", "text": "" }
                                }),
                            ));
                            index
                        }
                    };
                    events.push(sse_event(
                        "content_block_delta",
                        json!({
                            "type": "content_block_delta",
                            "index": index,
                            "delta": { "type": "text_delta", "text": text }
                        }),
                    ));
                }
            }

            // Tool call fragments. A block may only be opened once its `id`
            // AND `name` are known — see `pending_tools`. Arguments that
            // arrive before that are held back and flushed on open, so the
            // block still carries the complete input.
            if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
                for tc in tcs {
                    let Some(tc_index) = tc.get("index").and_then(Value::as_i64) else {
                        continue;
                    };
                    let tc_index = tc_index as usize;
                    let id = tc.get("id").and_then(Value::as_str).unwrap_or_default();
                    let name = tc
                        .get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let args = tc
                        .get("function")
                        .and_then(|f| f.get("arguments"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();

                    // Not open yet: absorb whatever identity arrived plus any
                    // arguments so far, and only open once complete.
                    if !self.tool_indices.contains_key(&tc_index) {
                        let now = now_ms();
                        let slot = self.pending_tools.entry(tc_index).or_insert_with(|| PendingTool {
                            id: String::new(),
                            name: String::new(),
                            args: String::new(),
                            first_seen_ms: now,
                        });
                        if !id.is_empty() {
                            slot.id = id.to_string();
                        }
                        if !name.is_empty() {
                            slot.name = name.to_string();
                        }
                        if !args.is_empty() {
                            slot.args.push_str(args);
                        }
                        let (pid, pname, buffered) = {
                            let s = &self.pending_tools[&tc_index];
                            (s.id.clone(), s.name.clone(), s.args.clone())
                        };
                        if pid.is_empty() || pname.is_empty() {
                            // Still incomplete — emit nothing yet.
                            continue;
                        }
                        self.pending_tools.remove(&tc_index);
                        let block_index = self.alloc_block();
                        self.tool_indices.insert(tc_index, block_index);
                        self.live_tools.push(block_index);
                        events.push(sse_event(
                            "content_block_start",
                            json!({
                                "type": "content_block_start",
                                "index": block_index,
                                "content_block": { "type": "tool_use", "id": pid, "name": pname, "input": {} }
                            }),
                        ));
                        if !buffered.is_empty() {
                            events.push(sse_event(
                                "content_block_delta",
                                json!({
                                    "type": "content_block_delta",
                                    "index": block_index,
                                    "delta": { "type": "input_json_delta", "partial_json": buffered }
                                }),
                            ));
                        }
                        continue;
                    }
                    if !args.is_empty() {
                        events.push(sse_event(
                            "content_block_delta",
                            json!({
                                "type": "content_block_delta",
                                "index": self.tool_indices[&tc_index],
                                "delta": { "type": "input_json_delta", "partial_json": args }
                            }),
                        ));
                    }
                }
            }
        }

        // Finish reason (may arrive in the final content chunk).
        if let Some(fr) = choice.get("finish_reason").and_then(Value::as_str) {
            if !fr.is_empty() && self.pending_stop_reason.is_none() {
                match fr {
                    "tool_calls" | "stop" | "length" => {
                        self.pending_stop_reason = Some(map_stop_reason(fr).to_string());
                    }
                    _ => self.terminal_error = Some(format!("Upstream stream ended with {fr}")),
                }
            }
        }

        events.extend(self.expire_stalled_tools(now_ms()));

        events
    }

    /// Give up on tool_calls that have been waiting for an identity past the
    /// deadline. Called on every chunk, so a stream that stays alive but stuck
    /// (arguments trickling, identity never arriving) still gets resolved
    /// instead of buffering until the connection dies.
    ///
    /// This is a bound on the *wait*, not a pause: the converter is driven by
    /// whatever bytes arrive, so "waiting 30s" can only mean "keep buffering
    /// across chunks until 30s have passed". There is no way to actually sleep
    /// here, and none is wanted — the client is being streamed to.
    fn expire_stalled_tools(&mut self, now_ms: u64) -> Vec<String> {
        if self.pending_tools.is_empty() {
            return Vec::new();
        }
        let due: Vec<usize> = self
            .pending_tools
            .iter()
            .filter(|(_, p)| now_ms.saturating_sub(p.first_seen_ms) >= TOOL_IDENTITY_TIMEOUT_MS)
            .map(|(i, _)| *i)
            .collect();
        if due.is_empty() {
            return Vec::new();
        }
        let mut events = Vec::new();
        for idx in due {
            let Some(p) = self.pending_tools.remove(&idx) else {
                continue;
            };
            events.extend(self.emit_resolved(idx, &p, "identity_timeout"));
        }
        events
    }

    /// Emit (or discard) one resolved tool_call. `trigger` only shapes the log
    /// line — the decision comes from the field asymmetry in `resolve_pending`.
    fn emit_resolved(&mut self, tc_index: usize, p: &PendingTool, trigger: &'static str) -> Vec<String> {
        match resolve_pending(p) {
            Resolution::Drop { reason } => {
                tracing::warn!(
                    model = %self.model,
                    index = tc_index,
                    reason,
                    trigger,
                    has_id = !p.id.is_empty(),
                    has_name = !p.name.is_empty(),
                    buffered_args = p.args.len(),
                    "dropping tool_call: function name never arrived"
                );
                Vec::new()
            }
            Resolution::Open { id, name, args, synthesized_id } => {
                if synthesized_id {
                    tracing::warn!(
                        model = %self.model,
                        index = tc_index,
                        trigger,
                        name = %name,
                        buffered_args = args.len(),
                        "upstream omitted tool_call id; synthesized one so the call is not lost"
                    );
                }
                let block_index = self.alloc_block();
                self.tool_indices.insert(tc_index, block_index);
                self.live_tools.push(block_index);
                let mut events = vec![sse_event(
                    "content_block_start",
                    json!({
                        "type": "content_block_start",
                        "index": block_index,
                        "content_block": { "type": "tool_use", "id": id, "name": name, "input": {} }
                    }),
                )];
                if !args.is_empty() {
                    events.push(sse_event(
                        "content_block_delta",
                        json!({
                            "type": "content_block_delta",
                            "index": block_index,
                            "delta": { "type": "input_json_delta", "partial_json": args }
                        }),
                    ));
                }
                events
            }
        }
    }

    /// End-of-stream: close open blocks, emit `message_delta` (real usage when
    /// available), and terminate with `message_stop`. Idempotent.
    pub fn finish(&mut self) -> Vec<String> {
        if self.finished {
            tracing::trace!("converter.finish: already finished");
            return Vec::new();
        }
        self.finished = true;

        if let Some(message) = self.terminal_error.take() {
            return vec![sse_event(
                "error",
                json!({"type":"error","error":{"type":"api_error","message":message}}),
            )];
        }

        let stop_reason = self
            .pending_stop_reason
            .clone()
            .unwrap_or_else(|| "end_turn".to_string());
        tracing::trace!(
            text_block = self.text_index.is_some(),
            thinking = self.thinking_index.is_some(),
            tools = self.tool_indices.len(),
            stop_reason,
            "converter.finish"
        );

        let mut events = Vec::new();

        // Tools still waiting for an identity are resolved **before** the stop
        // events below: resolving may open a block (a synthesized id is enough
        // to make the call usable), and that block then needs its
        // content_block_stop like any other. Same decision as the mid-stream
        // timeout, so the two paths cannot drift.
        if !self.pending_tools.is_empty() {
            let mut pending: Vec<(usize, PendingTool)> = self.pending_tools.drain().collect();
            pending.sort_by_key(|(i, _)| *i);
            for (idx, p) in pending {
                events.extend(self.emit_resolved(idx, &p, "stream_end"));
            }
        }

        // Close blocks in order: text first (its thinking sibling was already
        // closed at open time), then tools.
        if let Some(text_index) = self.text_index {
            events.push(sse_event(
                "content_block_stop",
                json!({ "type": "content_block_stop", "index": text_index }),
            ));
        } else if let Some(thinking_index) = self.thinking_index {
            events.push(sse_event(
                "content_block_stop",
                json!({ "type": "content_block_stop", "index": thinking_index }),
            ));
        }

        let mut sorted: Vec<usize> = self.live_tools.clone();
        sorted.sort_unstable();
        for block_index in sorted {
            events.push(sse_event(
                "content_block_stop",
                json!({ "type": "content_block_stop", "index": block_index }),
            ));
        }

        let mut delta_usage = Map::new();
        if self.last_usage.is_some() {
            // Full usage so downstream (mindfs etc.) can read input tokens.
            let (input, output, cache_read, cache_create) = self.usage_tokens();
            delta_usage.insert("output_tokens".to_string(), json!(output));
            delta_usage.insert("input_tokens".to_string(), json!(input));
            delta_usage.insert("cache_read_input_tokens".to_string(), json!(cache_read));
            delta_usage.insert("cache_creation_input_tokens".to_string(), json!(cache_create));
        }
        events.push(sse_event(
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": { "stop_reason": stop_reason, "stop_sequence": null },
                "usage": Value::Object(delta_usage)
            }),
        ));

        events.push(sse_event("message_stop", json!({ "type": "message_stop" })));
        events
    }

    /// Tokens seen during streaming, from the include_usage tail chunk.
    /// Returns `(input, output, cache_read, cache_create)`.
    /// 4-store-3-display: for OpenAI-compatible tails `cache_create` is always 0.
    pub fn usage_tokens(&self) -> (i64, i64, i64, i64) {
        let Some(usage) = &self.last_usage else {
            return (0, 0, 0, 0);
        };
        let raw_prompt = usage.get("prompt_tokens").and_then(Value::as_i64).unwrap_or(0);
        let output = usage.get("completion_tokens").and_then(Value::as_i64).unwrap_or(0);
        let (cache_read, cache_create) = cache_usage_from_openai(usage);
        let input = (raw_prompt - cache_read).max(0);
        (input, output, cache_read, cache_create)
    }

    /// Did this stream carry **any** output — assistant text, thinking, or a
    /// tool call?
    ///
    /// A direct observation of what was emitted, for the empty-response check
    /// in the callers. Token counts are not a substitute: a tool-call-only or
    /// thinking-only turn legitimately reports few or zero completion tokens,
    /// and a stream that emitted nothing at all may still bill tokens.
    ///
    /// `text_index` / `thinking_index` are only set when a real block is
    /// opened, and `tool_indices` only when a tool block is opened —
    /// all three are driven by the payload, not by any arrival heuristic.
    pub fn produced_output(&self) -> bool {
        self.text_index.is_some() || self.thinking_index.is_some() || !self.tool_indices.is_empty()
    }
}

/// Build a single Anthropic SSE frame: `event: <type>\ndata: <json>\n\n`.
fn sse_event(event_type: &str, data: Value) -> String {
    let data_str = data.to_string();
    let mut s = String::with_capacity(16 + event_type.len() + data_str.len());
    s.push_str("event: ");
    s.push_str(event_type);
    s.push_str("\ndata: ");
    s.push_str(&data_str);
    s.push_str("\n\n");
    s
}

// ---------------------------------------------------------------------------
// SSE framing helper
// ---------------------------------------------------------------------------

/// Split complete SSE events out of a byte buffer. Handles chunk boundaries:
/// the buffer accumulates until a blank-line terminator (`\n\n`) is found, then
/// that event is drained. `max_events` bounds the number of events returned per
/// call; `0` means no limit (drain everything). Incomplete trailing data stays
/// in `buffer`.
pub fn parse_sse_chunks(buffer: &mut Vec<u8>, max_events: usize) -> Vec<String> {
    let mut events = Vec::new();
    let mut start = 0usize;
    let len = buffer.len();
    while start + 1 < len {
        if max_events > 0 && events.len() >= max_events {
            break;
        }
        // Accept LF and CRLF independently, preserving the original event bytes.
        let mut found = None;
        let mut i = start;
        while i + 1 < len {
            if buffer[i] == b'\n' && buffer[i + 1] == b'\n' {
                found = Some(i + 2);
                break;
            }
            if buffer[i..].starts_with(b"\n\r\n") {
                found = Some(i + 3);
                break;
            }
            i += 1;
        }
        let Some(end) = found else { break };
        // slice is &buffer[start..end], no per-event drain
        events.push(String::from_utf8_lossy(&buffer[start..end]).into_owned());
        start = end;
    }
    if start > 0 {
        buffer.drain(..start);
    }
    events
}

/// Extract the JSON payload of an `data:` line from a raw SSE event block.
/// Returns `None` when the event has no `data:` line.
pub fn sse_data_payload(event_text: &str) -> Option<&str> {
    event_text.lines().find_map(|line| {
        let line = line.trim();
        line.strip_prefix("data:").map(str::trim).filter(|p| !p.is_empty())
    })
}

fn uuid_simple() -> String {
    use uuid::Uuid;
    Uuid::new_v4().simple().to_string()
}

/// Epoch millis, for the tool-identity deadline. A clock before the epoch
/// clamps to 0, which only makes the timeout unreachable — the safe direction,
/// since it degrades to the old "wait for end of stream" behaviour.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending(id: &str, name: &str, args: &str) -> PendingTool {
        PendingTool {
            id: id.to_string(),
            name: name.to_string(),
            args: args.to_string(),
            first_seen_ms: 0,
        }
    }

    /// id and name are not equally recoverable: name cannot be invented, id can.
    #[test]
    fn resolve_synthesizes_a_missing_id_but_keeps_the_name() {        match resolve_pending(&pending("", "Bash", "{\"a\":1}")) {
            Resolution::Open { id, name, args, synthesized_id } => {
                assert!(synthesized_id, "id was missing, so it must be flagged synthesized");
                assert!(!id.is_empty(), "a synthesized id must still be a real id");
                assert_eq!(name, "Bash");
                assert_eq!(args, "{\"a\":1}");
            }
            Resolution::Drop { reason } => panic!("must not drop: a real name is present ({reason})"),
        }
    }

    /// Nothing to invent from — the call is unrecoverable, and emitting it
    /// would have the SDK reject the whole message.
    #[test]
    fn resolve_drops_when_the_name_is_missing_even_with_an_id() {
        match resolve_pending(&pending("call_1", "", "{}")) {
            Resolution::Drop { reason } => assert_eq!(reason, "missing_function_name"),
            Resolution::Open { .. } => panic!("must not open a nameless tool_use block"),
        }
    }

    /// The normal case must be untouched: no synthesis, no drop.
    #[test]
    fn resolve_passes_through_a_complete_tool_call() {
        match resolve_pending(&pending("call_1", "Edit", "{}")) {
            Resolution::Open { id, name, args, synthesized_id } => {
                assert!(!synthesized_id);
                assert_eq!(id, "call_1");
                assert_eq!(name, "Edit");
                assert_eq!(args, "{}");
            }
            Resolution::Drop { reason } => panic!("must not drop a complete call ({reason})"),
        }
    }

    /// The deadline must be measured from first sight, not from the last
    /// argument increment — otherwise a stream that keeps dribbling arguments
    /// postpones the deadline forever.
    #[test]
    fn expiry_is_anchored_to_first_sight_not_the_latest_fragment() {
        let mut conv = OpenAISseConverter::new("m");
        // First fragment: name arrives, id never does. Stamps first_seen_ms.
        conv.feed(&json!({
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{"index": 0, "function": {"name": "Bash", "arguments": "{"}}]},
                "finish_reason": null
            }]
        }));

        // Well past the deadline, but the pending entry is young in this test's
        // clock unless we move it back. Age it directly.
        let aged = now_ms() - TOOL_IDENTITY_TIMEOUT_MS - 1;
        conv.pending_tools.get_mut(&0).unwrap().first_seen_ms = aged;

        let evs = conv.expire_stalled_tools(now_ms());
        let text: Vec<&str> = evs.iter().map(|s| s.as_str()).collect();
        assert!(
            text.iter().any(|s| s.contains("content_block_start") && s.contains("tool_use")),
            "an expired-but-named call must be recovered, not dropped: {text:?}"
        );
        assert!(
            text.iter().any(|s| s.contains("input_json_delta")),
            "buffered arguments must be flushed on the synthesized open: {text:?}"
        );
        assert!(conv.pending_tools.is_empty(), "expired entry must be removed");
    }

    /// Below the deadline nothing is forced — a slow but correct upstream keeps
    /// its chance to deliver the real id.
    #[test]
    fn nothing_is_expired_before_the_deadline() {
        let mut conv = OpenAISseConverter::new("m");
        conv.feed(&json!({
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{"index": 0, "function": {"name": "Bash", "arguments": "{"}}]},
                "finish_reason": null
            }]
        }));
        assert!(conv.expire_stalled_tools(now_ms()).is_empty());
        assert_eq!(conv.pending_tools.len(), 1, "must still be waiting");
    }

    /// A block opened at end-of-stream still needs its content_block_stop.
    /// Regression: resolving pending after the stop loop left it dangling.
    #[test]
    fn a_call_recovered_at_stream_end_is_properly_closed() {
        let mut conv = OpenAISseConverter::new("m");
        let mut all = Vec::new();
        // name but no id — recoverable, so it must open…
        all.extend(conv.feed(&json!({
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{"index": 0, "function": {"name": "Bash", "arguments": "{}"}}]},
                "finish_reason": "tool_calls"
            }]
        })));
        // …and stay open until finish() resolves it.
        all.extend(conv.finish());

        let text: Vec<&str> = all.iter().map(|s| s.as_str()).collect();
        let starts = text.iter().filter(|s| s.contains("content_block_start") && s.contains("tool_use")).count();
        let stops = text.iter().filter(|s| s.contains("content_block_stop")).count();
        assert_eq!(starts, 1, "a named call must be recovered at stream end: {text:?}");
        assert_eq!(stops, 1, "every started block must be closed: {text:?}");
    }

    /// A nameless call is still dropped even at end-of-stream, and leaves no
    /// dangling stop event behind.
    #[test]
    fn a_nameless_call_at_stream_end_is_dropped_without_dangling_stop() {
        let mut conv = OpenAISseConverter::new("m");
        let mut all = Vec::new();
        all.extend(conv.feed(&json!({
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{"index": 0, "function": {"arguments": "{\"a\":1}"}}]},
                "finish_reason": "tool_calls"
            }]
        })));
        all.extend(conv.finish());

        let text: Vec<&str> = all.iter().map(|s| s.as_str()).collect();
        // Match the content block, not the bare word: `stop_reason` is also
        // "tool_use" and would false-positive here.
        assert!(
            !text.iter().any(|s| s.contains("\"type\":\"tool_use\"")),
            "nameless call must not open: {text:?}"
        );
        let starts = text.iter().filter(|s| s.contains("content_block_start")).count();
        let stops = text.iter().filter(|s| s.contains("content_block_stop")).count();
        assert_eq!(starts, stops, "every started block must be closed: {text:?}");
    }

    // --- produced_output: the direct empty-response signal ------------------
    //
    // Replaces the `output_tokens == 0 && chunks <= 4` proxy that the streaming
    // routes used. That proxy was wrong in both directions (see the callers):
    // a tool-call-only turn reports ~0 completion tokens but DID produce
    // output, while a genuinely empty response can span more than four chunks.

    /// A stream carrying only a tool call produced output, even though it bills
    /// essentially no completion tokens.
    #[test]
    fn a_tool_call_only_stream_counts_as_produced_output() {
        let mut conv = OpenAISseConverter::new("m");
        conv.feed(&json!({
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{
                    "index": 0,
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "Bash", "arguments": "{}"}
                }]},
                "finish_reason": "tool_calls"
            }]
        }));
        assert!(conv.produced_output(), "a delivered tool call IS output");
    }

    /// A thinking-only turn also counts: the model did produce content, it just
    /// did not go into `content`.
    #[test]
    fn a_thinking_only_stream_counts_as_produced_output() {
        let mut conv = OpenAISseConverter::new("m");
        conv.feed(&json!({
            "choices": [{"index": 0, "delta": {"reasoning_content": "thinking…"}, "finish_reason": null}]
        }));
        assert!(conv.produced_output(), "reasoning content IS output");
    }

    /// 一个纯 tool_call 的回合（没有思考、没有文本）必须从 block index **0**
    /// 开始。旧实现按「tools 总在 text 之后」推算索引，于是这种流从 1 开始、
    /// 0 是个洞 —— `@anthropic-ai/sdk` 按 `content[event.index]` 累积，遇到洞直接
    /// 抛 `Cannot read properties of undefined (reading 'push')`（2026-11-20，
    /// hy4-flash-free 强制调用 Bash 时复现）。客户端整条回复丢失。
    #[test]
    fn block_indices_are_dense_from_zero_when_a_turn_is_tool_only() {
        let mut conv = OpenAISseConverter::new("m");
        let events = conv.feed(&json!({
            "choices": [{"index": 0, "finish_reason": "tool_calls", "delta": {
                "content": "",
                "tool_calls": [{
                    "index": 0, "id": "call_1", "type": "function",
                    "function": {"name": "Bash", "arguments": "{\"command\":\"echo hi\"}"}
                }]
            }}]
        }));
        let started = events.iter().find(|e| e.contains("content_block_start")).expect("a tool block must open");
        assert!(started.contains("\"index\":0"), "tool-only turn must start at 0: {started}");
        let finished = conv.finish();
        let stops: Vec<_> = finished.iter().filter(|e| e.contains("content_block_stop")).collect();
        assert_eq!(stops.len(), 1);
        assert!(stops[0].contains("\"index\":0"), "must close the same block: {stops:?}");
    }

    /// 思考 + 工具调用（没有文本）时索引是 0、1 —— 不是 0、2。
    #[test]
    fn a_thinking_then_tool_turn_numbers_its_blocks_contiguously() {
        let mut conv = OpenAISseConverter::new("m");
        conv.feed(&json!({
            "choices": [{"index": 0, "finish_reason": null, "delta": {"reasoning": "plan"}}]
        }));
        let events = conv.feed(&json!({
            "choices": [{"index": 0, "finish_reason": "tool_calls", "delta": {
                "tool_calls": [{
                    "index": 0, "id": "call_1", "type": "function",
                    "function": {"name": "Bash", "arguments": "{}"}
                }]
            }}]
        }));
        let started = events.iter().find(|e| e.contains("content_block_start")).expect("tool block");
        assert!(started.contains("\"index\":1"), "tool follows thinking at 1: {started}");
    }

    /// 思考 + 文本 + 工具依次出现时是 0、1、2，且各自的 close 落在同一个索引上。
    #[test]
    fn thinking_text_and_tools_get_sequential_indices() {
        let mut conv = OpenAISseConverter::new("m");
        conv.feed(&json!({
            "choices": [{"index": 0, "finish_reason": null, "delta": {"reasoning": "plan"}}]
        }));
        conv.feed(&json!({
            "choices": [{"index": 0, "finish_reason": null, "delta": {"content": "hi"}}]
        }));
        let events = conv.feed(&json!({
            "choices": [{"index": 0, "finish_reason": "tool_calls", "delta": {
                "tool_calls": [{
                    "index": 0, "id": "call_1", "type": "function",
                    "function": {"name": "Bash", "arguments": "{}"}
                }]
            }}]
        }));
        let started = events.iter().find(|e| e.contains("content_block_start")).expect("tool block");
        assert!(started.contains("\"index\":2"), "tool follows thinking+text at 2: {started}");
    }

    /// OpenRouter 形状的推理字段（生产：`hy4-flash-free` 经 zen go 直连）：
    /// 思考文本只在 `reasoning` / `reasoning_details` 里，`content` 一直是空串。
    /// 只认 `reasoning_content` 时这种流会被判成「空响应」→ 按失败记账，而客户端
    /// 收到的是**没有任何 content block** 的 message_stop（2026-11-20 实测 221 条
    /// `truncated: done=true empty=true` 全是这个形状）。
    #[test]
    fn reasoning_and_reasoning_details_are_thinking_output() {
        let mut conv = OpenAISseConverter::new("m");
        let events = conv.feed(&json!({
            "choices": [{"index": 0, "finish_reason": null, "delta": {
                "content": "",
                "reasoning": "We",
                "reasoning_details": [{"type": "reasoning.text", "text": "We", "format": "unknown", "index": 0}]
            }}]
        }));
        assert!(conv.produced_output(), "reasoning IS output");
        // `reasoning` 与 `reasoning_details` 是同一段文本的两份表示，只能发一次。
        let deltas: Vec<_> = events
            .iter()
            .filter(|e| e.contains("thinking_delta"))
            .collect();
        assert_eq!(deltas.len(), 1, "duplicated thinking deltas: {events:?}");
        assert!(deltas[0].contains("\"thinking\":\"We\""));
    }

    /// `reasoning_details` 里的摘要型条目也带文本；`reasoning.encrypted` 之类
    /// 没有可显示文本的条目必须被忽略而不是拼进思考块。
    #[test]
    fn reasoning_details_summaries_count_and_encrypted_entries_are_skipped() {
        let mut conv = OpenAISseConverter::new("m");
        conv.feed(&json!({
            "choices": [{"index": 0, "finish_reason": null, "delta": {
                "reasoning_details": [
                    {"type": "reasoning.summary", "summary": "sum"},
                    {"type": "reasoning.encrypted", "data": "AAAA"}
                ]
            }}]
        }));
        assert!(conv.produced_output());
    }

    /// 结束 chunk 会带 `"reasoning": null` —— 不是文本，不能因此开一个空的思考块。
    #[test]
    fn a_null_reasoning_field_is_not_output() {
        let mut conv = OpenAISseConverter::new("m");
        let events = conv.feed(&json!({
            "choices": [{"index": 0, "finish_reason": "length", "delta": {"content": "", "reasoning": null}}],
            "usage": {"prompt_tokens": 26, "completion_tokens": 1}
        }));
        assert!(!conv.produced_output());
        assert!(events.iter().all(|e| !e.contains("thinking_delta")));
    }

    /// 非流式响应走的是另一条代码路径（`openai_to_anthropic_response`），同一份
    /// 上游响应必须得到同样的 thinking 块。
    #[test]
    fn non_stream_reasoning_becomes_a_thinking_block() {
        let msg = openai_to_anthropic_response(
            &json!({
                "choices": [{"index": 0, "finish_reason": "stop", "message": {
                    "role": "assistant",
                    "content": "hello",
                    "reasoning": "thinking…",
                    "reasoning_details": [{"type": "reasoning.text", "text": "thinking…"}]
                }}],
                "usage": {"prompt_tokens": 5, "completion_tokens": 7}
            }),
            "m",
        );
        assert_eq!(msg["content"][0]["type"], json!("thinking"));
        assert_eq!(msg["content"][0]["thinking"], json!("thinking…"));
        assert_eq!(msg["content"][1]["type"], json!("text"));
    }

    /// The case `c7b57e2` existed to catch: a stream that finishes without ever
    /// emitting text, thinking or a tool call — no matter how many keep-alive
    /// frames preceded it.
    #[test]
    fn a_stream_that_only_ever_sent_role_and_keepalives_produced_nothing() {
        let mut conv = OpenAISseConverter::new("m");
        conv.feed(&json!({
            "choices": [{"index": 0, "delta": {"role": "assistant"}, "finish_reason": null}]
        }));
        conv.feed(&json!({
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 1200, "completion_tokens": 0}
        }));
        assert!(!conv.produced_output(), "no text, no thinking, no tool call");
    }

    /// Every text block gets an explicit shared-prefix marker for ninfer's
    /// KV-cache reuse. ninfer keeps the last four per request and drops the
    /// rest, so tagging all of them is safe; other gateways ignore the field.
    #[test]
    fn text_blocks_carry_a_prompt_cache_breakpoint() {
        let msg = json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "one"},
                {"type": "text", "text": "two"}
            ]
        });
        let mut out = Vec::new();
        transform_anthropic_message(&msg, &mut out, true, &mut Vec::new());
        let parts = out[0]["content"].as_array().unwrap();
        assert_eq!(parts.len(), 2);
        for p in parts {
            assert_eq!(p["prompt_cache_breakpoint"], json!({"mode": "explicit"}));
        }
    }

    /// A lone text block would normally flatten to a string, but it must stay
    /// an array so the marker (which lives on the part) survives.
    #[test]
    fn a_lone_text_block_stays_an_array_to_keep_its_marker() {
        let msg = json!({
            "role": "user",
            "content": [{"type": "text", "text": "hi"}]
        });
        let mut out = Vec::new();
        transform_anthropic_message(&msg, &mut out, true, &mut Vec::new());
        assert!(out[0]["content"].is_array(), "带 marker 的 text 不得扁平化成字符串");
        assert_eq!(
            out[0]["content"][0]["prompt_cache_breakpoint"],
            json!({"mode": "explicit"})
        );
    }
    /// The SDK's billing header sits at token 0 and re-encodes the client build,
    /// so leaving it in breaks KV prefix reuse for the whole conversation.
    #[test]
    fn billing_header_block_is_dropped_from_the_system_array() {
        let sys = json!([
            {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.283.f99; cc_entrypoint=sdk-go;"},
            {"type": "text", "text": "You are Claude Code."},
            {"type": "text", "text": "main system prompt"}
        ]);
        let out = strip_billing_header(&sys);
        let blocks = out.as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["text"], json!("You are Claude Code."));
        assert_eq!(blocks[1]["text"], json!("main system prompt"));
    }

    /// `message_start.message` must be a complete Message object — in
    /// particular `content` must exist (as `[]`) before any
    /// `content_block_start`. The official SDK takes this object as its
    /// accumulator snapshot and pushes each opened block onto `.content`; a
    /// missing key turns the first block into
    /// `Cannot read properties of undefined (reading 'push')` and the client
    /// loses the whole turn (2026-11-20, SDK 1.11.0).
    #[test]
    fn message_start_carries_an_empty_content_array() {
        let mut conv = OpenAISseConverter::new("m");
        let events = conv.feed(&json!({
            "choices": [{"index": 0, "finish_reason": null, "delta": {"content": "hi"}}]
        }));
        let start = events
            .iter()
            .find(|e| e.contains("\"type\":\"message_start\""))
            .expect("stream must start with message_start");
        assert!(start.contains("\"content\":[]"), "content missing: {start}");
        assert!(start.contains("\"stop_reason\":null"), "stop_reason missing: {start}");
        assert!(start.contains("\"stop_sequence\":null"), "stop_sequence missing: {start}");
    }

    /// A plain string `system` has no blocks to inspect and must pass through
    /// byte-identical.
    #[test]
    fn a_string_system_passes_through_untouched() {
        let out = strip_billing_header(&json!("just a system prompt"));
        assert_eq!(out, json!("just a system prompt"));
    }

    /// End to end: the converted request's leading system message carries no
    /// billing header, and the client's own system text survives.
    #[test]
    fn converted_request_has_no_billing_header() {
        let body = json!({
            "system": [
                {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.283.7a6;"},
                {"type": "text", "text": "keep me"}
            ],
            "messages": [{"role": "user", "content": "hi"}]
        });
        let out = anthropic_to_openai_request(&body, "qwen3.8-27b").unwrap();
        let content = &out["messages"][0]["content"];
        let text = content.to_string();
        assert!(!text.contains("billing-header"), "billing header survived: {text}");
        assert!(text.contains("keep me"));
    }

    // --- tool_result content blocks (Claude Code images / documents) --------

    /// A `tool_result` whose content is an array with text + image: the text
    /// becomes the tool message payload, the image surfaces as an `image_url`
    /// part in a follow-up user message. The base64 payload must never appear
    /// as literal text (the old fallback stringified whole block arrays).
    #[test]
    fn tool_result_image_becomes_image_part_not_base64_text() {
        let body = json!({
            "model": "m",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "toolu_img", "name": "Read", "input": {}}
                ]},
                {"role": "user", "content": [{
                    "type": "tool_result",
                    "tool_use_id": "toolu_img",
                    "content": [
                        {"type": "text", "text": "screenshot of the terminal"},
                        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "QUJD"}}
                    ]
                }]}
            ]
        });
        let req = anthropic_to_openai_request(&body, "t").unwrap();
        let msgs = req["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3, "assistant + tool + image user message: {msgs:?}");

        assert_eq!(msgs[0]["role"], json!("assistant"));
        assert_eq!(msgs[1]["role"], json!("tool"));
        assert_eq!(msgs[1]["tool_call_id"], json!("toolu_img"));
        assert_eq!(msgs[1]["content"], json!("screenshot of the terminal"));
        let payload = msgs[1]["content"].as_str().unwrap().to_string();
        assert!(!payload.contains("QUJD"), "base64 leaked into tool text: {payload}");
        assert!(!payload.contains("image"), "block JSON leaked into tool text: {payload}");

        assert_eq!(msgs[2]["role"], json!("user"));
        let parts = msgs[2]["content"].as_array().expect("image message carries parts");
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0]["type"], json!("image_url"));
        assert_eq!(parts[0]["image_url"]["url"], json!("data:image/png;base64,QUJD"));
    }

    /// Parallel tool calls whose results arrive in SEPARATE Anthropic user
    /// messages keep their order and ids, and an image in the first result
    /// must not separate the two tool messages from each other.
    #[test]
    fn parallel_tool_results_across_messages_stay_contiguous_and_ordered() {
        let body = json!({
            "model": "m",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "call_1", "name": "A", "input": {}},
                    {"type": "tool_use", "id": "call_2", "name": "B", "input": {}}
                ]},
                {"role": "user", "content": [{
                    "type": "tool_result",
                    "tool_use_id": "call_1",
                    "content": [
                        {"type": "text", "text": "first"},
                        {"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": "REFG"}}
                    ]
                }]},
                {"role": "user", "content": [{
                    "type": "tool_result",
                    "tool_use_id": "call_2",
                    "content": "second"
                }]}
            ]
        });
        let req = anthropic_to_openai_request(&body, "t").unwrap();
        let msgs = req["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 4, "assistant + 2 tools + image: {msgs:?}");

        assert_eq!(msgs[0]["role"], json!("assistant"));
        assert_eq!(msgs[1]["role"], json!("tool"));
        assert_eq!(msgs[1]["tool_call_id"], json!("call_1"));
        assert_eq!(msgs[1]["content"], json!("first"));
        assert_eq!(msgs[2]["role"], json!("tool"));
        assert_eq!(msgs[2]["tool_call_id"], json!("call_2"));
        assert_eq!(msgs[2]["content"], json!("second"));
        assert_eq!(msgs[3]["role"], json!("user"));
        assert_eq!(msgs[3]["content"][0]["image_url"]["url"], json!("data:image/jpeg;base64,REFG"));
    }

    /// Parallel results in ONE message keep block order and ids.
    #[test]
    fn parallel_tool_results_in_one_message_keep_block_order() {
        let msg = json!({
            "role": "user",
            "content": [
                {"type": "tool_result", "tool_use_id": "call_2", "content": "b contents"},
                {"type": "tool_result", "tool_use_id": "call_1", "content": "a contents"}
            ]
        });
        let mut out = Vec::new();
        transform_anthropic_message(&msg, &mut out, false, &mut Vec::new());
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], json!({"role": "tool", "tool_call_id": "call_2", "content": "b contents"}));
        assert_eq!(out[1], json!({"role": "tool", "tool_call_id": "call_1", "content": "a contents"}));
    }

    /// A document block gets a named placeholder — no base64 payload, since
    /// Chat Completions has no document input channel.
    #[test]
    fn tool_result_document_becomes_placeholder_without_payload() {
        let msg = json!({
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": "toolu_doc",
                "content": [
                    {"type": "text", "text": "before"},
                    {"type": "document", "title": "Report Q3",
                     "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERi0"}}
                ]
            }]
        });
        let mut out = Vec::new();
        transform_anthropic_message(&msg, &mut out, false, &mut Vec::new());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["role"], json!("tool"));
        assert_eq!(out[0]["tool_call_id"], json!("toolu_doc"));
        let content = out[0]["content"].as_str().unwrap().to_string();
        assert!(content.contains("before"), "text block lost: {content}");
        assert!(content.contains("Report Q3"), "document title lost: {content}");
        assert!(content.contains("application/pdf"), "media type lost: {content}");
        assert!(content.contains("omitted"), "no omission marker: {content}");
        assert!(!content.contains("JVBERi0"), "base64 payload leaked: {content}");
    }

    /// A string `content` passes through unchanged — the regression guard for
    /// the pre-existing shape.
    #[test]
    fn string_tool_result_content_passes_through() {
        let msg = json!({
            "role": "user",
            "content": [
                {"type": "tool_result", "tool_use_id": "toolu_x", "content": "done\n"}
            ]
        });
        let mut out = Vec::new();
        transform_anthropic_message(&msg, &mut out, false, &mut Vec::new());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0], json!({"role": "tool", "tool_call_id": "toolu_x", "content": "done\n"}));
    }

    /// Unknown block types and malformed sources are skipped, never
    /// stringified into the tool payload.
    #[test]
    fn unknown_tool_result_blocks_are_skipped_not_stringified() {
        let msg = json!({
            "role": "user",
            "content": [
                {"type": "tool_result", "tool_use_id": "toolu_u", "content": [
                    {"type": "mystery", "blob": "xyz"},
                    {"type": "image", "source": {"type": "ftp", "url": "ftp://x/y.png"}}
                ]}
            ]
        });
        let mut out = Vec::new();
        transform_anthropic_message(&msg, &mut out, false, &mut Vec::new());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["role"], json!("tool"));
        assert_eq!(out[0]["content"], json!(""), "unknown blocks must not leak into text");
    }

    /// A plain string user message after a buffered image triggers the flush
    /// (image surfaces before the string message): the flush must not depend
    /// on the triggering message carrying content parts.
    #[test]
    fn string_message_after_buffered_image_triggers_flush() {
        let body = json!({
            "model": "m",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "call_1", "name": "A", "input": {}}
                ]},
                {"role": "user", "content": [{
                    "type": "tool_result",
                    "tool_use_id": "call_1",
                    "content": [
                        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "QUJD"}}
                    ]
                }]},
                {"role": "user", "content": "continue"}
            ]
        });
        let req = anthropic_to_openai_request(&body, "t").unwrap();
        let msgs = req["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 4, "assistant + tool + image + string: {msgs:?}");
        assert_eq!(msgs[1]["role"], json!("tool"));
        assert_eq!(msgs[1]["tool_call_id"], json!("call_1"));
        assert_eq!(msgs[1]["content"], json!(""));
        assert_eq!(msgs[2]["role"], json!("user"));
        assert_eq!(msgs[2]["content"][0]["image_url"]["url"], json!("data:image/png;base64,QUJD"));
        assert_eq!(msgs[3]["role"], json!("user"));
        assert_eq!(msgs[3]["content"], json!("continue"));
    }

    /// A url-source image in a tool_result surfaces as a plain image_url.
    #[test]
    fn tool_result_url_image_surfaces_as_plain_url() {
        let msg = json!({
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": "toolu_url",
                "content": [
                    {"type": "image", "source": {"type": "url", "url": "https://x/y.png"}}
                ]
            }]
        });
        let mut out = Vec::new();
        let mut pending = Vec::new();
        transform_anthropic_message(&msg, &mut out, false, &mut pending);
        // No combined message follows, so the image stays buffered until flush.
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["content"], json!(""));
        flush_result_images(&mut out, &mut pending);
        assert_eq!(out.len(), 2);
        assert_eq!(out[1]["role"], json!("user"));
        assert_eq!(out[1]["content"][0]["image_url"]["url"], json!("https://x/y.png"));
    }
}
