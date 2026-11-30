//! OpenAI Chat ⇄ Gemini `generateContent` 转换。
//!
//! 仅用于 `category=gemini-pro` 的账户：这类账户的额度在 Antigravity 私有
//! 后端，不能走 `generativelanguage.googleapis.com` 的 OpenAI 兼容端点。
//! 因此把 Chat 请求转成 Gemini 原生 body，再由 `code_assist::build_request`
//! 包装后发往私有后端；回程反向转换为 Chat / Chat streaming。

use serde_json::{json, Value};
use std::time::{SystemTime, UNIX_EPOCH};

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn text_from_content(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| {
                if p.get("type").and_then(Value::as_str) == Some("text") {
                    p.get("text").and_then(Value::as_str)
                } else {
                    p.get("text").and_then(Value::as_str)
                }
            })
            .collect::<Vec<_>>()
            .join(""),
        Value::Null => String::new(),
        _ => Value::to_string(content),
    }
}

fn text_part(text: String) -> Value {
    json!({ "text": text })
}

/// OpenAI Chat 请求 → Gemini `GenerateContentRequest`。
pub fn chat_to_gemini(body: &Value, model: &str) -> Value {
    let messages = body.get("messages").and_then(Value::as_array);
    let mut system_parts = Vec::new();
    let mut contents: Vec<Value> = Vec::new();

    if let Some(messages) = messages {
        for msg in messages {
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("user");
            match role {
                "system" | "developer" => {
                    let t = text_from_content(msg.get("content").unwrap_or(&Value::Null));
                    if !t.is_empty() {
                        system_parts.push(text_part(t));
                    }
                }
                "assistant" => {
                    let mut parts = Vec::new();
                    let t = text_from_content(msg.get("content").unwrap_or(&Value::Null));
                    if !t.is_empty() {
                        parts.push(text_part(t));
                    }
                    if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
                        for call in calls {
                            let name = call
                                .pointer("/function/name")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            if name.is_empty() {
                                continue;
                            }
                            let args = call
                                .pointer("/function/arguments")
                                .and_then(Value::as_str)
                                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                                .unwrap_or_else(|| json!({}));
                            parts.push(json!({
                                "functionCall": { "name": name, "args": args }
                            }));
                        }
                    }
                    if !parts.is_empty() {
                        contents.push(json!({ "role": "model", "parts": parts }));
                    }
                }
                "tool" => {
                    let name = msg
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_string();
                    let response = serde_json::from_str::<Value>(
                        msg.get("content").and_then(Value::as_str).unwrap_or("{}"),
                    )
                    .unwrap_or_else(|_| json!({ "output": text_from_content(msg.get("content").unwrap_or(&Value::Null)) }));
                    contents.push(json!({
                        "role": "user",
                        "parts": [{ "functionResponse": { "name": name, "response": response } }]
                    }));
                }
                _ => {
                    let mut parts = Vec::new();
                    let content = msg.get("content").unwrap_or(&Value::Null);
                    if let Value::Array(items) = content {
                        for item in items {
                            if item.get("type").and_then(Value::as_str) == Some("image_url") {
                                let url = item
                                    .pointer("/image_url/url")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default();
                                if let Some((mime, data)) = parse_data_url(url) {
                                    parts.push(json!({
                                        "inlineData": { "mimeType": mime, "data": data }
                                    }));
                                }
                            } else if let Some(t) = item.get("text").and_then(Value::as_str) {
                                if !t.is_empty() {
                                    parts.push(text_part(t.to_string()));
                                }
                            }
                        }
                    } else {
                        let t = text_from_content(content);
                        if !t.is_empty() {
                            parts.push(text_part(t));
                        }
                    }
                    if !parts.is_empty() {
                        contents.push(json!({ "role": "user", "parts": parts }));
                    }
                }
            }
        }
    }

    let mut generation = json!({});
    for (openai, gemini) in [
        ("temperature", "temperature"),
        ("top_p", "topP"),
        ("frequency_penalty", "frequencyPenalty"),
        ("presence_penalty", "presencePenalty"),
    ] {
        if let Some(v) = body.get(openai) {
            generation[gemini] = v.clone();
        }
    }
    let max = body
        .get("max_tokens")
        .or_else(|| body.get("max_completion_tokens"));
    if let Some(v) = max {
        generation["maxOutputTokens"] = v.clone();
    }
    if let Some(stop) = body.get("stop") {
        match stop {
            Value::String(s) => {
                generation["stopSequences"] = json!([s]);
            }
            Value::Array(_) => {
                generation["stopSequences"] = stop.clone();
            }
            _ => {}
        }
    }
    if let Some(effort) = body.get("reasoning_effort").and_then(Value::as_str) {
        let budget = match effort {
            "low" => 1024,
            "medium" => 8192,
            "high" => 16_384,
            // xhigh 必须与 high 区分开：两者都落到 16384 时，
            // Antigravity 的 -xhigh 变体永远选不中。
            "xhigh" => 32_768,
            _ => 0,
        };
        if budget > 0 {
            generation["thinkingConfig"] = json!({ "thinkingBudget": budget });
        }
    }

    let mut out = json!({
        "contents": contents,
        "generationConfig": generation,
    });
    if !system_parts.is_empty() {
        out["systemInstruction"] = json!({ "parts": system_parts });
    }
    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        let decls: Vec<Value> = tools
            .iter()
            .filter_map(|t| t.get("function"))
            .map(|f| {
                let mut d = f.clone();
                if d.get("parameters").is_none() {
                    d["parameters"] = json!({ "type": "object", "properties": {} });
                }
                d
            })
            .collect();
        if !decls.is_empty() {
            out["tools"] = json!([{ "functionDeclarations": decls }]);
        }
    }
    if let Some(choice) = body.get("tool_choice") {
        let (mode, names) = match choice {
            Value::String(s) if s == "none" => ("NONE", None),
            Value::String(s) if s == "required" => ("ANY", None),
            Value::Object(o) => {
                let name = o
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                ("ANY", name)
            }
            _ => ("AUTO", None),
        };
        let mut config = json!({ "mode": mode });
        if let Some(name) = names {
            config["allowedFunctionNames"] = json!([name]);
        }
        out["toolConfig"] = json!({ "functionCallingConfig": config });
    }
    let _ = model; // 模型名由 code_assist::build_request 放在外层 wrapper。
    out
}

fn parse_data_url(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    let mime = meta.strip_suffix(";base64").unwrap_or(meta);
    if mime.is_empty() || data.is_empty() {
        return None;
    }
    Some((mime.to_string(), data.to_string()))
}

fn finish_reason(reason: Option<&str>) -> Option<&'static str> {
    match reason.unwrap_or_default() {
        "STOP" => Some("stop"),
        "MAX_TOKENS" | "TOKEN_LIMIT" => Some("length"),
        "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" => Some("content_filter"),
        _ => None,
    }
}

fn usage_from(v: &Value) -> Option<Value> {
    let usage = v.get("usageMetadata")?;
    let prompt = usage.get("promptTokenCount").and_then(Value::as_i64).unwrap_or(0);
    let cached = usage
        .get("cachedContentTokenCount")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let completion = usage
        .get("candidatesTokenCount")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        + usage
            .get("thoughtsTokenCount")
            .and_then(Value::as_i64)
            .unwrap_or(0);
    Some(json!({
        "prompt_tokens": prompt,
        "completion_tokens": completion,
        "total_tokens": usage.get("totalTokenCount").and_then(Value::as_i64).unwrap_or(prompt + completion),
        "prompt_tokens_details": { "cached_tokens": cached },
    }))
}

/// Gemini 完整响应 → Chat Completions 响应。
pub fn gemini_to_chat(v: &Value, model: &str) -> Value {
    let candidate = v
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|a| a.first());
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut tool_calls = Vec::new();
    if let Some(c) = candidate {
        if let Some(parts) = c.pointer("/content/parts").and_then(Value::as_array) {
            for (idx, p) in parts.iter().enumerate() {
                if p.get("thought").and_then(Value::as_bool) == Some(true) {
                    if let Some(t) = p.get("text").and_then(Value::as_str) {
                        reasoning.push_str(t);
                    }
                } else if let Some(t) = p.get("text").and_then(Value::as_str) {
                    content.push_str(t);
                }
                if let Some(call) = p.get("functionCall") {
                    let name = call.get("name").and_then(Value::as_str).unwrap_or("tool");
                    let args = call.get("args").unwrap_or(&Value::Null).to_string();
                    tool_calls.push(json!({
                        "id": format!("call_{}_{}", now_secs(), idx),
                        "type": "function",
                        "index": idx,
                        "function": { "name": name, "arguments": args },
                    }));
                }
            }
        }
    }
    let mut message = json!({ "role": "assistant", "content": content });
    if !reasoning.is_empty() {
        message["reasoning_content"] = json!(reasoning);
    }
    if !tool_calls.is_empty() {
        message["tool_calls"] = json!(tool_calls);
    }
    let mut choice = json!({
        "index": 0,
        "message": message,
        "finish_reason": finish_reason(candidate.and_then(|c| c.get("finishReason")).and_then(Value::as_str)),
    });
    if let Some(usage) = usage_from(v) {
        choice["usage"] = usage.clone();
    }
    let mut out = json!({
        "id": v.get("responseId").and_then(Value::as_str).unwrap_or("gemini-pro"),
        "object": "chat.completion",
        "created": now_secs(),
        "model": model,
        "choices": [choice],
    });
    if let Some(usage) = usage_from(v) {
        out["usage"] = usage;
    }
    out
}

/// 一条 Gemini SSE `data:` JSON → 若干 OpenAI Chat chunk。
pub fn gemini_chunk_to_openai(v: &Value, model: &str) -> Vec<Value> {
    let mut out = Vec::new();
    if let Some(usage) = usage_from(v) {
        out.push(json!({
            "id": "gemini-pro",
            "object": "chat.completion.chunk",
            "created": now_secs(),
            "model": model,
            "choices": [],
            "usage": usage,
        }));
    }
    let Some(candidates) = v.get("candidates").and_then(Value::as_array) else {
        return out;
    };
    for c in candidates {
        let mut delta = json!({});
        let mut tool_calls = Vec::new();
        if let Some(parts) = c.pointer("/content/parts").and_then(Value::as_array) {
            for (idx, p) in parts.iter().enumerate() {
                if let Some(t) = p.get("text").and_then(Value::as_str) {
                    if p.get("thought").and_then(Value::as_bool) == Some(true) {
                        delta["reasoning_content"] = json!(t);
                    } else {
                        delta["content"] = json!(t);
                    }
                }
                if let Some(call) = p.get("functionCall") {
                    tool_calls.push(json!({
                        "index": idx,
                        "id": format!("call_{}_{}", now_secs(), idx),
                        "type": "function",
                        "function": {
                            "name": call.get("name").and_then(Value::as_str).unwrap_or("tool"),
                            "arguments": call.get("args").unwrap_or(&Value::Null).to_string(),
                        }
                    }));
                }
            }
        }
        if !tool_calls.is_empty() {
            delta["tool_calls"] = json!(tool_calls);
        }
        let index = c.get("index").and_then(Value::as_i64).unwrap_or(0);
        let reason = c.get("finishReason").and_then(Value::as_str);
        let mut choice = json!({
            "index": index,
            "delta": delta,
            "finish_reason": finish_reason(reason),
        });
        if c.get("finishReason").is_some() && finish_reason(reason).is_none() {
            choice["finish_reason"] = json!("stop");
        }
        out.push(json!({
            "id": "gemini-pro",
            "object": "chat.completion.chunk",
            "created": now_secs(),
            "model": model,
            "choices": [choice],
        }));
    }
    out
}

/// 完整 SSE 文本 → OpenAI `data:` 行（末尾含 `[DONE]`）。
pub fn gemini_sse_to_openai_lines(raw: &str, model: &str) -> Vec<String> {
    let mut lines = Vec::new();
    for line in raw.lines() {
        let data = line.trim();
        let Some(payload) = data.strip_prefix("data:") else {
            continue;
        };
        let payload = payload.trim();
        if payload.is_empty() || payload == "[DONE]" {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(payload) else {
            continue;
        };
        let v = crate::code_assist::unwrap_stream_chunk(&v);
        if let Some(reason) = crate::code_assist::failure_reason(&v) {
            lines.push(format!("data: {}", json!({ "error": { "message": reason } })));
            continue;
        }
        for chunk in gemini_chunk_to_openai(&v, model) {
            lines.push(format!("data: {}", chunk));
        }
    }
    lines.push("data: [DONE]".to_string());
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_request_maps_system_tools_and_generation() {
        let body = json!({
            "messages": [
                {"role": "system", "content": "be terse"},
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": null, "tool_calls": [
                    {"function": {"name": "f", "arguments": "{\"x\":1}"}}
                ]},
                {"role": "tool", "name": "f", "content": "{\"ok\":true}"}
            ],
            "temperature": 0.2,
            "max_tokens": 64,
            "stop": "END",
            "reasoning_effort": "medium",
            "tools": [{"type": "function", "function": {"name": "f", "description": "d"}}],
            "tool_choice": {"type": "function", "function": {"name": "f"}}
        });
        let g = chat_to_gemini(&body, "gemini-4-neon");
        assert_eq!(g["systemInstruction"]["parts"][0]["text"], "be terse");
        assert_eq!(g["contents"][0]["role"], "user");
        assert_eq!(g["contents"][1]["parts"][0]["functionCall"]["name"], "f");
        assert_eq!(g["contents"][2]["parts"][0]["functionResponse"]["name"], "f");
        assert_eq!(g["generationConfig"]["maxOutputTokens"], 64);
        assert_eq!(g["generationConfig"]["stopSequences"][0], "END");
        assert_eq!(g["generationConfig"]["thinkingConfig"]["thinkingBudget"], 8192);
        assert_eq!(g["tools"][0]["functionDeclarations"][0]["name"], "f");
        assert_eq!(g["toolConfig"]["functionCallingConfig"]["mode"], "ANY");
        assert_eq!(g["toolConfig"]["functionCallingConfig"]["allowedFunctionNames"][0], "f");
    }

    #[test]
    fn xhigh_is_distinguishable_from_high() {
        let high = chat_to_gemini(
            &json!({"messages": [{"role":"user","content":"hi"}], "reasoning_effort":"high"}),
            "gemini-4-hydrogen",
        );
        let xhigh = chat_to_gemini(
            &json!({"messages": [{"role":"user","content":"hi"}], "reasoning_effort":"xhigh"}),
            "gemini-4-hydrogen",
        );
        assert_eq!(high["generationConfig"]["thinkingConfig"]["thinkingBudget"], 16_384);
        assert_eq!(xhigh["generationConfig"]["thinkingConfig"]["thinkingBudget"], 32_768);
    }

    #[test]
    fn gemini_response_maps_text_reasoning_tool_and_usage() {
        let v = json!({
            "responseId": "r1",
            "candidates": [{
                "finishReason": "STOP",
                "content": {"parts": [
                    {"text": "think", "thought": true},
                    {"text": "hello"},
                    {"functionCall": {"name": "f", "args": {"x": 1}}}
                ]}
            }],
            "usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 4,
                              "thoughtsTokenCount": 2, "totalTokenCount": 9,
                              "cachedContentTokenCount": 1}
        });
        let chat = gemini_to_chat(&v, "m");
        assert_eq!(chat["id"], "r1");
        assert_eq!(chat["choices"][0]["message"]["content"], "hello");
        assert_eq!(chat["choices"][0]["message"]["reasoning_content"], "think");
        assert_eq!(chat["choices"][0]["message"]["tool_calls"][0]["function"]["name"], "f");
        assert_eq!(chat["choices"][0]["finish_reason"], "stop");
        assert_eq!(chat["usage"]["prompt_tokens"], 3);
        assert_eq!(chat["usage"]["completion_tokens"], 6);
        assert_eq!(chat["usage"]["prompt_tokens_details"]["cached_tokens"], 1);
    }

    #[test]
    fn sse_unwraps_code_assist_and_terminates_with_done() {
        let raw = "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hi\"}]}}]}}\n\n";
        let lines = gemini_sse_to_openai_lines(raw, "m");
        assert!(lines.iter().any(|l| l.contains("\"content\":\"hi\"")));
        assert_eq!(lines.last().map(String::as_str), Some("data: [DONE]"));
    }
}
