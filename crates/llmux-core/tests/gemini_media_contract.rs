//! gemini-pro（Antigravity 通道）多模态载荷与工具历史契约矩阵。
//! 纯函数测试 —— 不联网。覆盖 `chat_to_gemini` / `gemini_to_chat` /
//! `gemini_chunk_to_openai` 的媒体形状与工具回合往返。

use llmux_core::proxy::gemini_openai::{
    chat_to_gemini, gemini_chunk_to_openai, gemini_to_chat,
};
use serde_json::{json, Value};

fn contents_of(body: &Value) -> &Vec<Value> {
    body["contents"].as_array().unwrap()
}

/// 真签名编码后有数百字符；`decode_tool_id` 拒绝短负载（<32 字符），
/// 所以测试签名必须够长，否则会被当成客户端自己的 id。
fn long_sig(tag: &str) -> String {
    format!("{tag}{}", "x".repeat(48))
}

// ---------------------------------------------------------------------------
// 请求侧：图片（inlineData 与占位文本）
// ---------------------------------------------------------------------------

#[test]
fn data_url_image_object_form_becomes_inline_data() {
    let body = json!({
        "messages": [{
            "role": "user",
            "content": [
                {"type": "text", "text": "what is this?"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,QUJD", "detail": "auto"}}
            ]
        }]
    });
    let g = chat_to_gemini(&body, "m");
    let parts = contents_of(&g)[0]["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0]["text"], "what is this?");
    assert_eq!(parts[1]["inlineData"]["mimeType"], "image/png");
    assert_eq!(parts[1]["inlineData"]["data"], "QUJD");
}

#[test]
fn data_url_image_legacy_string_form_becomes_inline_data() {
    // 旧字符串形：URL 直接挂在 `image_url` 上，不在 `{url: …}` 对象里。
    let body = json!({
        "messages": [{
            "role": "user",
            "content": [
                {"type": "image_url", "image_url": "data:image/jpeg;base64,/9j/4AAQ"}
            ]
        }]
    });
    let g = chat_to_gemini(&body, "m");
    let parts = contents_of(&g)[0]["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0]["inlineData"]["mimeType"], "image/jpeg");
    assert_eq!(parts[0]["inlineData"]["data"], "/9j/4AAQ");
}

#[test]
fn remote_image_url_becomes_placeholder_and_turn_survives() {
    // 远程 URL 没有已验收的承载方式：不发未验收的 `fileData`（可能整条 400），
    // 也不静默丢 —— 落成占位文本，回合保留。
    let body = json!({
        "messages": [{
            "role": "user",
            "content": [
                {"type": "image_url", "image_url": {"url": "https://example.com/a.png"}}
            ]
        }]
    });
    let g = chat_to_gemini(&body, "m");
    let contents = contents_of(&g);
    assert_eq!(contents.len(), 1, "image-only turn must not vanish");
    let parts = contents[0]["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 1);
    assert!(parts[0]["text"].as_str().unwrap().contains("image omitted"));
    let serialized = g.to_string();
    assert!(!serialized.contains("fileData"), "unvetted fileData must not be sent");
    assert!(!serialized.contains("inlineData"));
}

#[test]
fn mixed_media_parts_keep_order() {
    let body = json!({
        "messages": [{
            "role": "user",
            "content": [
                {"type": "text", "text": "compare"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,QUJD"}},
                {"type": "text", "text": "and this one"},
                {"type": "image_url", "image_url": {"url": "https://example.com/b.png"}}
            ]
        }]
    });
    let g = chat_to_gemini(&body, "m");
    let parts = contents_of(&g)[0]["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 4);
    assert_eq!(parts[0]["text"], "compare");
    assert_eq!(parts[1]["inlineData"]["data"], "QUJD");
    assert_eq!(parts[2]["text"], "and this one");
    assert!(parts[3]["text"].as_str().unwrap().contains("image omitted"));
}

#[test]
fn non_base64_data_url_is_not_sent_as_inline_data() {
    // inlineData 只认 base64；原文 data URL 塞进去会被后端解码成乱码。
    let body = json!({
        "messages": [{
            "role": "user",
            "content": [
                {"type": "image_url", "image_url": {"url": "data:image/png,RAWBYTES"}}
            ]
        }]
    });
    let g = chat_to_gemini(&body, "m");
    let serialized = g.to_string();
    assert!(!serialized.contains("inlineData"));
    assert!(!serialized.contains("RAWBYTES"));
    assert!(serialized.contains("image omitted"));
}

#[test]
fn image_part_without_url_is_skipped_quietly() {
    // 连 url 字段都没有：无从命名，不落占位文本。
    let body = json!({
        "messages": [{
            "role": "user",
            "content": [
                {"type": "image_url"},
                {"type": "text", "text": "hi"}
            ]
        }]
    });
    let g = chat_to_gemini(&body, "m");
    let parts = contents_of(&g)[0]["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0]["text"], "hi");
}

#[test]
fn audio_and_file_parts_get_explicit_placeholders() {
    let body = json!({
        "messages": [{
            "role": "user",
            "content": [
                {"type": "input_audio", "input_audio": {"data": "AAA", "format": "wav"}},
                {"type": "file", "file": {"filename": "a.pdf", "file_data": "data:application/pdf;base64,QUJD"}}
            ]
        }]
    });
    let g = chat_to_gemini(&body, "m");
    let parts = contents_of(&g)[0]["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 2);
    assert!(parts[0]["text"].as_str().unwrap().contains("audio omitted"));
    assert!(parts[1]["text"].as_str().unwrap().contains("document omitted"));
    let serialized = g.to_string();
    assert!(!serialized.contains("inlineData"));
}

#[test]
fn plain_text_content_still_converts() {
    let body = json!({
        "messages": [
            {"role": "system", "content": "be terse"},
            {"role": "user", "content": "hello"}
        ]
    });
    let g = chat_to_gemini(&body, "m");
    assert_eq!(g["systemInstruction"]["parts"][0]["text"], "be terse");
    assert_eq!(contents_of(&g)[0]["role"], "user");
    assert_eq!(contents_of(&g)[0]["parts"][0]["text"], "hello");
}

// ---------------------------------------------------------------------------
// 请求侧：工具历史
// ---------------------------------------------------------------------------

fn gemini_tool_response() -> Value {
    json!({
        "candidates": [{
            "content": {"parts": [
                {"text": "planning", "thought": true},
                {"functionCall": {"name": "read_file", "args": {"path": "a.rs"}, "id": "call_abc"},
                 "thoughtSignature": long_sig("sig-abc")},
                {"functionCall": {"name": "list_dir", "args": {"path": "."}, "id": "call_def"},
                 "thoughtSignature": long_sig("sig-def")}
            ]},
            "finishReason": "STOP"
        }]
    })
}

#[test]
fn tool_round_trip_preserves_call_ids_signatures_and_names() {
    // 上游响应 → Chat → 客户端原样回传 → Gemini 历史：id 与签名成对还原，
    // functionResponse 的名字从 assistant 回合回查。
    let chat = gemini_to_chat(&gemini_tool_response(), "gemini-4-hydrogen");
    let tcs = chat["choices"][0]["message"]["tool_calls"].as_array().unwrap().clone();
    assert_eq!(tcs.len(), 2);

    let replay = json!({
        "messages": [
            {"role": "user", "content": "go"},
            {"role": "assistant", "content": "", "tool_calls": tcs},
            {"role": "tool", "tool_call_id": tcs[0]["id"], "content": "{\"ok\":true}"},
            {"role": "tool", "tool_call_id": tcs[1]["id"], "content": "{\"ok\":false}"}
        ]
    });
    let g = chat_to_gemini(&replay, "m");
    let contents = contents_of(&g);
    let model_turn = contents[1].as_object().unwrap();
    assert_eq!(model_turn["role"], "model");
    let calls = model_turn["parts"].as_array().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["functionCall"]["id"], "call_abc");
    assert_eq!(calls[0]["thoughtSignature"], long_sig("sig-abc"));
    assert_eq!(calls[1]["functionCall"]["id"], "call_def");
    assert_eq!(calls[1]["thoughtSignature"], long_sig("sig-def"));

    let resp_turn = contents[2].as_object().unwrap();
    assert_eq!(resp_turn["role"], "user");
    let fr = &resp_turn["parts"][0]["functionResponse"];
    assert_eq!(fr["name"], "read_file");
    assert_eq!(fr["id"], "call_abc");
    assert_eq!(fr["response"], json!({"ok": true}));
    let fr2 = &contents[3]["parts"][0]["functionResponse"];
    assert_eq!(fr2["name"], "list_dir");
    assert_eq!(fr2["id"], "call_def");
    assert_eq!(fr2["response"], json!({"ok": false}));
}

#[test]
fn tool_message_with_empty_name_falls_back_to_id_lookup() {
    let body = json!({
        "messages": [
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_1", "type": "function",
                 "function": {"name": "fetch", "arguments": "{}"}}
            ]},
            {"role": "tool", "name": "", "tool_call_id": "call_1", "content": "{}"}
        ]
    });
    let g = chat_to_gemini(&body, "m");
    let fr = &contents_of(&g)[1]["parts"][0]["functionResponse"];
    assert_eq!(fr["name"], "fetch");
}

#[test]
fn tool_content_as_part_array_is_not_silently_emptied() {
    // 契约上 tool content 是字符串，但个别客户端发 part 数组 ——
    // 旧行为整体丢成 `{}`，现在取其中的文本。
    let body = json!({
        "messages": [
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_1", "type": "function",
                 "function": {"name": "read", "arguments": "{}"}}
            ]},
            {"role": "tool", "tool_call_id": "call_1",
             "content": [{"type": "text", "text": "file contents here"}]}
        ]
    });
    let g = chat_to_gemini(&body, "m");
    let fr = &contents_of(&g)[1]["parts"][0]["functionResponse"];
    assert_eq!(fr["response"], json!({"output": "file contents here"}));
}

#[test]
fn malformed_tool_arguments_become_empty_object() {
    let body = json!({
        "messages": [
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_1", "type": "function",
                 "function": {"name": "f", "arguments": "{oops"}}
            ]}
        ]
    });
    let g = chat_to_gemini(&body, "m");
    let call = &contents_of(&g)[0]["parts"][0]["functionCall"];
    assert_eq!(call["args"], json!({}));
}

// ---------------------------------------------------------------------------
// 响应侧：index 连续性、args 缺省、finish_reason
// ---------------------------------------------------------------------------

#[test]
fn tool_call_indices_are_dense_when_thought_and_text_precede() {
    let resp = json!({
        "candidates": [{
            "content": {"parts": [
                {"text": "thinking", "thought": true},
                {"text": "sure"},
                {"functionCall": {"name": "a", "args": {"x": 1}}},
                {"functionCall": {"name": "b", "args": null}}
            ]},
            "finishReason": "STOP"
        }]
    });
    let chat = gemini_to_chat(&resp, "m");
    let choice = &chat["choices"][0];
    let tcs = choice["message"]["tool_calls"].as_array().unwrap();
    assert_eq!(tcs.len(), 2);
    assert_eq!(tcs[0]["index"], 0);
    assert_eq!(tcs[1]["index"], 1);
    // args 缺失 / 为 null 都落成 "{}"，不是 "null"。
    assert_eq!(tcs[1]["function"]["arguments"], "{}");
    assert_eq!(choice["finish_reason"], "tool_calls");
}

#[test]
fn stream_chunk_function_calls_get_dense_indices_and_default_args() {
    let sig = long_sig("s1");
    let chunk = json!({
        "candidates": [{
            "index": 0,
            "content": {"parts": [
                {"text": "thinking", "thought": true},
                {"text": "ok"},
                {"functionCall": {"name": "a", "id": "c1"}, "thoughtSignature": sig},
                {"functionCall": {"name": "b"}}
            ]}
        }]
    });
    let chunks = gemini_chunk_to_openai(&chunk, "m");
    let delta = &chunks[0]["choices"][0]["delta"];
    let tcs = delta["tool_calls"].as_array().unwrap();
    assert_eq!(tcs.len(), 2);
    assert_eq!(tcs[0]["index"], 0);
    assert_eq!(tcs[1]["index"], 1);
    assert_eq!(tcs[0]["function"]["arguments"], "{}");
    assert_eq!(tcs[1]["function"]["arguments"], "{}");
    // 签名进 id，重放时可解出。
    let id = tcs[0]["id"].as_str().unwrap();
    assert!(id.starts_with("c1__sig_"), "signature must ride in the id: {id}");
}

#[test]
fn stream_usage_chunk_has_no_choices() {
    let chunk = json!({
        "usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 4, "totalTokenCount": 7}
    });
    let chunks = gemini_chunk_to_openai(&chunk, "m");
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0]["choices"].as_array().unwrap().len(), 0);
    assert_eq!(chunks[0]["usage"]["prompt_tokens"], 3);
}