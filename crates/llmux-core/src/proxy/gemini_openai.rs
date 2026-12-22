//! OpenAI Chat ⇄ Gemini `generateContent` 转换。
//!
//! 仅用于 `category=gemini-pro` 的账户：这类账户的额度在 Antigravity 私有
//! 后端，不能走 `generativelanguage.googleapis.com` 的 OpenAI 兼容端点。
//! 因此把 Chat 请求转成 Gemini 原生 body，再由 `code_assist::build_request`
//! 包装后发往私有后端；回程反向转换为 Chat / Chat streaming。

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde_json::{json, Map, Value};
use std::time::{SystemTime, UNIX_EPOCH};

/// Gemini 要求历史里的每个 `functionCall` part 都带 `thoughtSignature`，
/// 且签名与同一 part 上的上游 `functionCall.id` 绑定。Chat / Anthropic 协议
/// 没有签名字段，客户端唯一会原样回传的只有 tool call id —— 所以把签名
/// 编码进 id 本身（`{upstream_id}__sig_{base64url(sig)}`），回程时再解出来。
/// base64url 不含 `+` `/` `=`，整个 id 满足 Anthropic tool_use id 的
/// `[A-Za-z0-9_-]` 约束。
const SIGNATURE_MARKER: &str = "__sig_";

/// 上游无条件放行的占位签名：拿不到真签名时用它兜底。Gemini CLI 自己在
/// `historyHardening.ts` 里也用同一个常量（`SYNTHETIC_THOUGHT_SIGNATURE`）。
const SYNTHETIC_THOUGHT_SIGNATURE: &str = "skip_thought_signature_validator";

fn encode_tool_id(call_id: Option<&str>, idx: usize, signature: Option<&str>) -> String {
    let call_id = call_id.map(str::trim).filter(|s| !s.is_empty());
    let base = call_id
        .map(str::to_string)
        .unwrap_or_else(|| format!("call_{}_{}", now_secs(), idx));
    // 签名与上游 `functionCall.id` 绑定；没有 id 就凑不出合法的重放组合，
    // 宁可退回占位签名（下游 `chat_to_gemini` 会兜底）。
    match (call_id, signature.map(str::trim).filter(|s| !s.is_empty())) {
        (Some(_), Some(sig)) => {
            format!("{base}{SIGNATURE_MARKER}{}", URL_SAFE_NO_PAD.encode(sig.as_bytes()))
        }
        _ => base,
    }
}

/// 把 `encode_tool_id` 生成的 id 还原成 (上游 functionCall.id, 签名)。
/// 不含标记或解码失败时原样返回 id 并给出 None —— 这类历史只能兜底占位签名。
fn decode_tool_id(id: &str) -> (String, Option<String>) {
    let Some((base, encoded)) = id.rsplit_once(SIGNATURE_MARKER) else {
        return (id.to_string(), None);
    };
    // 真签名编码后有数百字符；短负载几乎不可能是我们生成的，别把它误当成
    // 签名把客户端的 id 弄坏。
    if base.is_empty() || encoded.len() < 32 {
        return (id.to_string(), None);
    }
    match URL_SAFE_NO_PAD
        .decode(encoded)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
    {
        Some(sig) => (base.to_string(), Some(sig)),
        None => (id.to_string(), None),
    }
}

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

/// JSON Schema → Gemini `Schema` proto。
///
/// Gemini 的 Schema 只认 OpenAPI 3.0 的一个子集，多一个字段整条请求就 400
/// （`Invalid JSON payload received. Unknown name "…"`）。OpenAI 工具定义是
/// JSON Schema（Claude Code 等客户端用 draft-07 子集），所以这里按白名单重建。
///
/// 白名单依据 2026-12-01 对真实上游的逐关键字实测：
/// - 拒绝：`$schema` `$defs` `$ref` `exclusiveMinimum` `exclusiveMaximum` `const`
///   以及数组形式的 `type`（`["string","null"]` → `Proto field is not repeating`）
/// - 接受：`type` `properties` `items` `required` `enum` `format` `title`
///   `description` `default` `anyOf` `oneOf` `minItems` `maxItems` `pattern`
///   `minimum` `maximum` `additionalProperties`
///
/// 没有等价物的关键字直接丢弃：工具 schema 只是给模型的提示，丢掉约束不会让
/// 请求非法，而留下它们会让整个请求被拒。
fn sanitize_schema(value: Value) -> Value {
    let Value::Object(map) = value else {
        // JSON Schema 允许 `true`/`false` 作为 schema；Gemini 不接受，退化为空 schema。
        return json!({});
    };

    // `$ref` 指向的 `$defs` 被整体丢弃，所以引用本身退化为宽松 schema，
    // 而不是把 Gemini 不认识的 `$defs` 一起传过去。
    if map.contains_key("$ref") {
        return json!({});
    }

    let mut out = Map::new();
    let mut nullable = map.get("nullable").and_then(Value::as_bool).unwrap_or(false);

    // Gemini 的 `type` 是单值枚举。`["string","null"]` 这类联合类型取第一个
    // 非 null 类型，`null` 用 `nullable` 表达；多个非 null 类型用 `anyOf`。
    match map.get("type") {
        Some(Value::String(t)) => {
            if is_gemini_type(t) {
                out.insert("type".to_string(), Value::String(t.clone()));
            } else if t == "null" {
                nullable = true;
            }
        }
        Some(Value::Array(types)) => {
            let mut names: Vec<&str> = Vec::new();
            for t in types {
                match t.as_str() {
                    Some("null") => nullable = true,
                    Some(t) if is_gemini_type(t) => names.push(t),
                    _ => {}
                }
            }
            match names.as_slice() {
                [t] => {
                    out.insert("type".to_string(), Value::String((*t).to_string()));
                }
                [] => {}
                many => {
                    out.insert(
                        "anyOf".to_string(),
                        Value::Array(
                            many.iter()
                                .map(|t| json!({ "type": t }))
                                .collect(),
                        ),
                    );
                }
            }
        }
        _ => {}
    }

    for (openai, gemini) in [
        ("format", "format"),
        ("title", "title"),
        ("description", "description"),
        ("pattern", "pattern"),
        ("minItems", "minItems"),
        ("maxItems", "maxItems"),
        ("minimum", "minimum"),
        ("maximum", "maximum"),
    ] {
        if let Some(v) = map.get(openai) {
            out.insert(gemini.to_string(), v.clone());
        }
    }
    if let Some(v) = map.get("default") {
        out.insert("default".to_string(), v.clone());
    }

    // Gemini 的 `enum` 是 repeated string；非字符串枚举值直接过滤。
    let enum_values: Vec<Value> = match (map.get("enum"), map.get("const")) {
        // 没有 `const` 等价物；它语义上等于单元素 enum。
        (None, Some(c)) => vec![c.clone()],
        (Some(Value::Array(vals)), _) => vals.clone(),
        _ => Vec::new(),
    };
    let enum_values: Vec<Value> = enum_values
        .into_iter()
        .filter_map(|v| match v {
            Value::Null => {
                nullable = true;
                None
            }
            Value::String(_) => Some(v),
            _ => None,
        })
        .collect();
    if !enum_values.is_empty() {
        out.insert("enum".to_string(), Value::Array(enum_values));
    }

    if let Some(Value::Object(props)) = map.get("properties") {
        let props = props
            .iter()
            .map(|(k, v)| (k.clone(), sanitize_schema(v.clone())))
            .collect::<Map<String, Value>>();
        out.insert("properties".to_string(), Value::Object(props));
        // 有 properties 就是对象；Gemini 靠 `type` 判断怎么解释它。
        if out.get("type").is_none() {
            out.insert("type".to_string(), Value::String("object".to_string()));
        }
    }
    if let Some(items) = map.get("items") {
        // 元组形式的 items（数组）取第一个；Gemini 没有 tuple 语义。
        let item = match items {
            Value::Array(list) => list
                .first()
                .cloned()
                .map(sanitize_schema)
                .unwrap_or_else(|| json!({})),
            other => sanitize_schema(other.clone()),
        };
        out.insert("items".to_string(), item);
        if out.get("type").is_none() {
            out.insert("type".to_string(), Value::String("array".to_string()));
        }
    }
    if let Some(Value::Array(tags)) = map.get("required") {
        let strings: Vec<Value> = tags.iter().filter(|t| t.is_string()).cloned().collect();
        out.insert("required".to_string(), Value::Array(strings));
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(Value::Array(options)) = map.get(key) {
            let options: Vec<Value> = options
                .iter()
                .cloned()
                .map(sanitize_schema)
                .collect();
            out.insert(key.to_string(), Value::Array(options));
        }
    }
    if nullable {
        out.insert("nullable".to_string(), Value::Bool(true));
    }
    Value::Object(out)
}

fn is_gemini_type(t: &str) -> bool {
    matches!(t, "string" | "number" | "integer" | "boolean" | "array" | "object")
}

/// OpenAI Chat 请求 → Gemini `GenerateContentRequest`。
pub fn chat_to_gemini(body: &Value, model: &str) -> Value {
    let messages = body.get("messages").and_then(Value::as_array);
    let mut system_parts = Vec::new();
    let mut contents: Vec<Value> = Vec::new();

    if let Some(messages) = messages {
        // tool 消息常常不带 name（Anthropic tool_result 转过来就没有），
        // 按 tool_call_id 回查同一次请求里 assistant 声明的原始名字。
        let mut call_names: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        for msg in messages {
            if msg.get("role").and_then(Value::as_str) != Some("assistant") {
                continue;
            }
            let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) else {
                continue;
            };
            for call in calls {
                let name = call
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if name.is_empty() {
                    continue;
                }
                let raw_id = call.get("id").and_then(Value::as_str).unwrap_or_default();
                let (call_id, _) = decode_tool_id(raw_id);
                if !call_id.is_empty() {
                    call_names.insert(call_id, name.to_string());
                }
            }
        }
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
                            let raw_id = call.get("id").and_then(Value::as_str).unwrap_or_default();
                            let (call_id, signature) = decode_tool_id(raw_id);
                            let mut function_call = json!({ "name": name, "args": args });
                            // 签名与这个上游 id 绑定，重放时必须成对出现。
                            if !call_id.is_empty() {
                                function_call["id"] = json!(call_id);
                            }
                            parts.push(json!({
                                "functionCall": function_call,
                                "thoughtSignature": signature
                                    .as_deref()
                                    .unwrap_or(SYNTHETIC_THOUGHT_SIGNATURE),
                            }));
                        }
                    }
                    if !parts.is_empty() {
                        contents.push(json!({ "role": "model", "parts": parts }));
                    }
                }
                "tool" => {
                    let raw_id = msg
                        .get("tool_call_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let (call_id, _) = decode_tool_id(raw_id);
                    let name = msg
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .or_else(|| call_names.get(&call_id).cloned())
                        .unwrap_or_else(|| "tool".to_string());
                    // 契约上 tool content 是字符串；个别客户端/工具发 part 数组 ——
                    // 原行为把非字符串内容静默丢成 `{}`，这里改为取其文本。
                    let response = match msg.get("content") {
                        None => json!({}),
                        Some(Value::String(s)) => serde_json::from_str::<Value>(s)
                            .unwrap_or_else(|_| json!({ "output": s.clone() })),
                        Some(other) => json!({ "output": text_from_content(other) }),
                    };
                    let mut function_response = json!({ "name": name, "response": response });
                    if !call_id.is_empty() {
                        function_response["id"] = json!(call_id);
                    }
                    contents.push(json!({
                        "role": "user",
                        "parts": [{ "functionResponse": function_response }]
                    }));
                }
                _ => {
                    let parts = user_content_parts(msg.get("content").unwrap_or(&Value::Null));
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
            .filter_map(|f| {
                // FunctionDeclaration 只认 name/description/parameters；`strict`
                // 之类的 OpenAI 专有字段带上就是 400。
                let name = f
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|n| !n.is_empty())?;
                let mut decl = json!({ "name": name });
                if let Some(desc) = f.get("description") {
                    decl["description"] = desc.clone();
                }
                // OpenAI 工具定义是 JSON Schema，Gemini 的 Schema proto 只认其中
                // 一个子集，多一个关键字整个请求就 400 —— 见 `sanitize_schema`。
                let params = f
                    .get("parameters")
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
                let mut params = sanitize_schema(params);
                if params.get("type").is_none() {
                    params["type"] = json!("object");
                }
                if params.get("properties").is_none() {
                    params["properties"] = json!({});
                }
                decl["parameters"] = params;
                Some(decl)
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
    // inlineData 只认 base64：非 base64 的 data URL（`data:image/png,RAW`）
    // 载荷是原文，直接塞进去会被后端按 base64 解码成乱码 —— 一律当
    // 「带不动」处理，由调用方落占位文本。
    let mime = meta.strip_suffix(";base64")?;
    if mime.is_empty() || data.is_empty() {
        return None;
    }
    Some((mime.to_string(), data.to_string()))
}

/// 带不动的多模态载荷的占位文本。模型至少知道「这里有一张图/一份文件/一段
/// 音频」，而不是对着无声消失的附件回答「我看不到图片」。
const OMITTED_IMAGE: &str =
    "[image omitted: this route cannot carry remote image URLs; resend the image inline as base64]";
const OMITTED_AUDIO: &str = "[audio omitted: audio input is not supported on this route]";
const OMITTED_FILE: &str = "[document omitted: file input is not supported on this route]";

/// `image_url` 的两种形状都认：对象形 `{"url": …}`，与把 URL 直接挂在
/// `image_url` 上的旧字符串形。
fn image_url_of(item: &Value) -> Option<&str> {
    let field = item.get("image_url")?;
    field
        .get("url")
        .and_then(Value::as_str)
        .or_else(|| field.as_str())
}

/// Chat user content → Gemini parts。
///
/// Parts proto 里实测能承载的只有 base64 `inlineData`（图片）。`fileData`、
/// 音频、文件载荷在 Antigravity 后端没有验收记录，而未验收字段可能让整条
/// 请求 400（`strict` 的教训见 `sanitize_schema`），所以带不动的内容一律
/// 落成显式占位文本，而不是静默丢弃或盲发未验收字段。
fn user_content_parts(content: &Value) -> Vec<Value> {
    let mut parts: Vec<Value> = Vec::new();
    match content {
        Value::Array(items) => {
            for item in items {
                match item.get("type").and_then(Value::as_str).unwrap_or_default() {
                    "image_url" => {
                        // 连 url 字段都没有时无从命名，跳过；有 url 但带不动
                        // （远程地址、非 base64 data URL）时落占位文本。
                        if let Some(url) = image_url_of(item) {
                            match parse_data_url(url) {
                                Some((mime, data)) => parts.push(json!({
                                    "inlineData": { "mimeType": mime, "data": data }
                                })),
                                None => parts.push(text_part(OMITTED_IMAGE.to_string())),
                            }
                        }
                    }
                    "input_audio" => parts.push(text_part(OMITTED_AUDIO.to_string())),
                    "file" | "input_file" => parts.push(text_part(OMITTED_FILE.to_string())),
                    _ => {
                        if let Some(t) = item.get("text").and_then(Value::as_str) {
                            if !t.is_empty() {
                                parts.push(text_part(t.to_string()));
                            }
                        }
                    }
                }
            }
        }
        other => {
            let t = text_from_content(other);
            if !t.is_empty() {
                parts.push(text_part(t));
            }
        }
    }
    parts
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
            // tool_calls 的 index 在数组内连续编号，不用 part 序号：
            // thought/text part 在前时 part 序号会留洞，严格的客户端按
            // 连续性校验 index。
            let mut tool_idx = 0;
            for p in parts.iter() {
                if p.get("thought").and_then(Value::as_bool) == Some(true) {
                    if let Some(t) = p.get("text").and_then(Value::as_str) {
                        reasoning.push_str(t);
                    }
                } else if let Some(t) = p.get("text").and_then(Value::as_str) {
                    content.push_str(t);
                }
                if let Some(call) = p.get("functionCall") {
                    let name = call.get("name").and_then(Value::as_str).unwrap_or("tool");
                    // args 缺失/为 null 时给 "{}" 而不是 "null"：OpenAI 客户端
                    // 按 JSON 对象解析 arguments，"null" 会让它们直接炸。
                    let args = match call.get("args") {
                        Some(a) if !a.is_null() => a.to_string(),
                        _ => "{}".to_string(),
                    };
                    tool_calls.push(json!({
                        "id": encode_tool_id(
                            call.get("id").and_then(Value::as_str),
                            tool_idx,
                            p.get("thoughtSignature").and_then(Value::as_str),
                        ),
                        "type": "function",
                        "index": tool_idx,
                        "function": { "name": name, "arguments": args },
                    }));
                    tool_idx += 1;
                }
            }
        }
    }
    let mut message = json!({ "role": "assistant", "content": content });
    if !reasoning.is_empty() {
        message["reasoning_content"] = json!(reasoning);
    }
    let has_tool_calls = !tool_calls.is_empty();
    if has_tool_calls {
        message["tool_calls"] = json!(tool_calls);
    }
    let mut choice = json!({
        "index": 0,
        "message": message,
        "finish_reason": finish_reason(candidate.and_then(|c| c.get("finishReason")).and_then(Value::as_str)),
    });
    // Gemini 在 functionCall 之后仍回 `finishReason: STOP`；Anthropic 客户端
    //（Claude Code）靠 `stop_reason == tool_use` 决定要不要继续跑工具。不改成
    // `tool_calls` 的话，响应里已有 tool_use 块，客户端却会把它当成回合结束。
    if has_tool_calls {
        choice["finish_reason"] = json!("tool_calls");
    }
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
            // index 按本帧内 functionCall 的序号连续编号。Gemini 的
            // functionCall part 是原子的（name+args 一帧到齐），但多个调用
            // 分散在多帧时，各帧都从 0 编号 —— 跨帧归并由下游 converter 按
            // index 处理，这里无跨帧状态（调用点逐帧无状态调用）。
            let mut tool_idx = 0;
            for p in parts.iter() {
                if let Some(t) = p.get("text").and_then(Value::as_str) {
                    if p.get("thought").and_then(Value::as_bool) == Some(true) {
                        delta["reasoning_content"] = json!(t);
                    } else {
                        delta["content"] = json!(t);
                    }
                }
                if let Some(call) = p.get("functionCall") {
                    let args = match call.get("args") {
                        Some(a) if !a.is_null() => a.to_string(),
                        _ => "{}".to_string(),
                    };
                    tool_calls.push(json!({
                        "index": tool_idx,
                        "id": encode_tool_id(
                            call.get("id").and_then(Value::as_str),
                            tool_idx,
                            p.get("thoughtSignature").and_then(Value::as_str),
                        ),
                        "type": "function",
                        "function": {
                            "name": call.get("name").and_then(Value::as_str).unwrap_or("tool"),
                            "arguments": args,
                        }
                    }));
                    tool_idx += 1;
                }
            }
        }
        if !tool_calls.is_empty() {
            delta["tool_calls"] = json!(tool_calls);
        }
        let index = c.get("index").and_then(Value::as_i64).unwrap_or(0);
        let reason = c.get("finishReason").and_then(Value::as_str);
        let has_tool_calls = !tool_calls.is_empty();
        let mut choice = json!({
            "index": index,
            "delta": delta,
            "finish_reason": finish_reason(reason),
        });
        if c.get("finishReason").is_some() && finish_reason(reason).is_none() {
            choice["finish_reason"] = json!("stop");
        }
        // 与 `gemini_to_chat` 同理：functionCall 的回合必须是 `tool_calls`，
        // 否则 Anthropic 侧会回 `end_turn`，客户端不跑工具。
        if has_tool_calls {
            choice["finish_reason"] = json!("tool_calls");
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
        // Gemini 在 functionCall 后仍回 STOP；Chat 语义必须是 tool_calls。
        assert_eq!(chat["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(chat["usage"]["prompt_tokens"], 3);
        assert_eq!(chat["usage"]["completion_tokens"], 6);
        assert_eq!(chat["usage"]["prompt_tokens_details"]["cached_tokens"], 1);
    }

    /// Gemini 4 在 functionCall 回合要求下一轮历史里每个 functionCall part 都带
    /// `thoughtSignature`，否则 400 INVALID_ARGUMENT（2026-12-01 生产实测）。
    /// Chat/Anthropic 客户端只回传 tool call id，所以签名必须编码进 id。
    #[test]
    fn tool_call_id_carries_signature_for_multi_turn_replay() {
        let sig = "ErQCCrECAVjVB3vMkWAa+OH1aSAj/Go=";
        let upstream = json!({
            "candidates": [{
                "finishReason": "STOP",
                "content": {"parts": [{
                    "functionCall": {
                        "id": "call_17403683998170743627",
                        "name": "get_weather",
                        "args": {"city": "Paris"}
                    },
                    "thoughtSignature": sig
                }]}
            }]
        });
        let chat = gemini_to_chat(&upstream, "m");
        let call = &chat["choices"][0]["message"]["tool_calls"][0];
        let id = call["id"].as_str().unwrap();
        // Anthropic tool_use id 只允许 [A-Za-z0-9_-]。
        assert!(
            id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
            "id 含不允许的字符: {id}"
        );
        assert!(id.starts_with("call_17403683998170743627__sig_"));

        // 客户端把 id 原样带回，重建第二轮请求。
        let body = json!({
            "messages": [
                {"role": "user", "content": "weather?"},
                {"role": "assistant", "content": null, "tool_calls": [call]},
                {"role": "tool", "tool_call_id": id, "content": "{\"temp\":\"18C\"}"},
                {"role": "user", "content": "thanks"}
            ]
        });
        let g = chat_to_gemini(&body, "m");
        let part = &g["contents"][1]["parts"][0];
        assert_eq!(part["functionCall"]["id"], "call_17403683998170743627");
        assert_eq!(part["functionCall"]["name"], "get_weather");
        assert_eq!(part["thoughtSignature"], sig);
        // functionResponse 同时还原上游 id，并从 assistant 回查缺失的 name。
        let resp = &g["contents"][2]["parts"][0]["functionResponse"];
        assert_eq!(resp["id"], "call_17403683998170743627");
        assert_eq!(resp["name"], "get_weather");
    }

    #[test]
    fn history_without_signature_gets_the_upstream_accepted_sentinel() {
        let body = json!({
            "messages": [
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "call_1796116023_0", "type": "function",
                     "function": {"name": "f", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "call_1796116023_0", "content": "{}"}
            ]
        });
        let g = chat_to_gemini(&body, "m");
        let part = &g["contents"][0]["parts"][0];
        assert_eq!(part["thoughtSignature"], SYNTHETIC_THOUGHT_SIGNATURE);
        assert_eq!(part["functionCall"]["id"], "call_1796116023_0");
        assert_eq!(
            g["contents"][1]["parts"][0]["functionResponse"]["id"],
            "call_1796116023_0"
        );
    }

    #[test]
    fn streaming_tool_chunk_id_carries_signature() {
        let sig = "ErQCCrECAVjVB3vMkWAa+OH1aSAj/GoM2QyMz4x";
        let v = json!({"candidates": [{"content": {"parts": [{
            "functionCall": {"id": "call_9", "name": "f", "args": {"x": 1}},
            "thoughtSignature": sig
        }]}}]});
        let chunks = gemini_chunk_to_openai(&v, "m");
        let id = chunks
            .iter()
            .find_map(|c| c.pointer("/choices/0/delta/tool_calls/0/id"))
            .and_then(Value::as_str)
            .expect("streaming tool call must carry an id")
            .to_string();
        assert!(id.starts_with("call_9__sig_"));
        assert!(id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));
        let (base, decoded) = decode_tool_id(&id);
        assert_eq!(base, "call_9");
        assert_eq!(decoded.as_deref(), Some(sig));
    }

    #[test]
    fn sse_unwraps_code_assist_and_terminates_with_done() {
        let raw = "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hi\"}]}}]}}\n\n";
        let lines = gemini_sse_to_openai_lines(raw, "m");
        assert!(lines.iter().any(|l| l.contains("\"content\":\"hi\"")));
        assert_eq!(lines.last().map(String::as_str), Some("data: [DONE]"));
    }

    /// 真实 Claude Code 请求里的工具 schema 形状：draft-07 的 `$schema`、
    /// `exclusiveMinimum`、`const`、`$ref`，以及 `["string","null"]` 联合类型。
    /// 这些原样发给 Antigravity 会被 400 拒绝（2026-12-01 生产实测）。
    #[test]
    fn claude_code_tool_schema_is_sanitized_for_gemini() {
        let body = json!({
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "function", "function": {
                "name": "Read",
                "description": "read a file",
                "strict": true,
                "parameters": {
                    "$schema": "http://json-schema.org/draft-07/schema#",
                    "$defs": {"S": {"type": "string"}},
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "path": {"type": ["string", "null"], "description": "p"},
                        "limit": {"type": "integer", "exclusiveMinimum": 0, "minimum": 1},
                        "mode": {"const": "fast"},
                        "ref": {"$ref": "#/$defs/S"},
                        "tags": {"type": "array", "items": [{"type": "string"}, {"type": "number"}], "minItems": 1},
                        "either": {"anyOf": [{"type": "string"}, {"type": "integer"}]}
                    },
                    "required": ["path", 7]
                }
            }}]
        });
        let g = chat_to_gemini(&body, "gemini-4-hydrogen");
        let decl = &g["tools"][0]["functionDeclarations"][0];
        // 只保留 FunctionDeclaration 认识的字段。
        let keys: Vec<&str> = decl.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys.len(), 3);
        for key in ["name", "description", "parameters"] {
            assert!(keys.contains(&key), "missing {key}");
        }
        assert!(decl.get("strict").is_none());

        let p = &decl["parameters"];
        assert_eq!(p["type"], "object");
        assert!(p.get("$schema").is_none());
        assert!(p.get("$defs").is_none());
        assert!(p.get("additionalProperties").is_none());

        assert_eq!(p["properties"]["path"]["type"], "string");
        assert_eq!(p["properties"]["path"]["nullable"], true);
        assert_eq!(p["properties"]["limit"]["minimum"], 1);
        assert!(p["properties"]["limit"].get("exclusiveMinimum").is_none());
        assert_eq!(p["properties"]["mode"]["enum"], json!(["fast"]));
        assert!(p["properties"]["mode"].get("const").is_none());
        // `$ref` 无法在不引入 Gemini 不认识的 `$defs` 的前提下表达，退化为宽松 schema。
        assert_eq!(p["properties"]["ref"], json!({}));
        assert_eq!(p["properties"]["tags"]["type"], "array");
        assert_eq!(p["properties"]["tags"]["items"], json!({"type": "string"}));
        assert_eq!(p["properties"]["tags"]["minItems"], 1);
        assert_eq!(
            p["properties"]["either"]["anyOf"],
            json!([{"type": "string"}, {"type": "integer"}])
        );
        // required 只保留字符串。
        assert_eq!(p["required"], json!(["path"]));
    }

    /// 多个非 null 的联合类型没有单值 `type` 可表达，用上游接受的 `anyOf`。
    #[test]
    fn multi_type_union_becomes_any_of() {
        let out = sanitize_schema(json!({"type": ["string", "integer", "null"]}));
        assert_eq!(out["nullable"], true);
        assert!(out.get("type").is_none());
        assert_eq!(out["anyOf"], json!([{"type": "string"}, {"type": "integer"}]));
    }

    /// 缺失或非对象的 parameters 必须补成空的 object schema；无名工具跳过。
    #[test]
    fn tool_without_name_or_parameters_still_produces_valid_declaration() {
        let body = json!({
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [
                {"type": "function", "function": {"description": "no name"}},
                {"type": "function", "function": {"name": "f", "parameters": true}}
            ]
        });
        let g = chat_to_gemini(&body, "m");
        let decls = g["tools"][0]["functionDeclarations"].as_array().unwrap();
        assert_eq!(decls.len(), 1);
        assert_eq!(decls[0]["name"], "f");
        assert_eq!(decls[0]["parameters"], json!({"type": "object", "properties": {}}));
    }
}
