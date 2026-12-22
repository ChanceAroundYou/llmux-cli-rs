// Contract tests for the media (image / document) and custom-tool paths of the
// Responses conversions in `proxy::responses`.
//
// Each test pins one behavior that was previously silently dropped or mangled:
// a media part flattening to an empty string, a `document` block serializing into
// an `input_text` blob, or a `custom_tool_call` being filtered out by a
// `type == "function_call"` guard.

use llmux_core::proxy::responses::*;
use serde_json::{json, Value};

const PNG_DATA_URL: &str = "data:image/png;base64,iVBORw0KGgo=";
const PDF_DATA_URL: &str = "data:application/pdf;base64,JVBERi0=";

fn image_item(url: &str) -> Value {
    json!({"type": "message", "role": "user",
        "content": [{"type": "input_text", "text": "what is this?"},
                    {"type": "input_image", "image_url": url}]})
}

// ---------------------------------------------------------------------------
// Responses ingress → Messages / Chat upstream: images must survive.
// ---------------------------------------------------------------------------

#[test]
fn responses_image_reaches_anthropic_as_a_base64_source() {
    let body = json!({"model": "m", "input": [image_item(PNG_DATA_URL)]});
    let out = responses_req_to_anthropic_req(&body, "claude");

    let content = &out["messages"][0]["content"];
    assert!(content.is_array(), "image turn collapsed to {content}");
    assert_eq!(content[0], json!({"type": "text", "text": "what is this?"}));
    assert_eq!(content[1]["type"], json!("image"));
    assert_eq!(content[1]["source"]["type"], json!("base64"));
    assert_eq!(content[1]["source"]["media_type"], json!("image/png"));
    assert_eq!(content[1]["source"]["data"], json!("iVBORw0KGgo="));
}

#[test]
fn responses_image_url_source_reaches_anthropic_as_a_url_source() {
    let body = json!({"model": "m", "input": [image_item("https://example.invalid/a.png")]});
    let out = responses_req_to_anthropic_req(&body, "claude");

    assert_eq!(out["messages"][0]["content"][1]["source"],
        json!({"type": "url", "url": "https://example.invalid/a.png"}));
}

#[test]
fn responses_image_reaches_chat_as_an_image_url_part() {
    let body = json!({"model": "m", "input": [image_item(PNG_DATA_URL)]});
    let out = responses_req_to_chat_req(&body);

    let content = &out["messages"][0]["content"];
    assert!(content.is_array(), "image turn collapsed to {content}");
    assert_eq!(content[0], json!({"type": "text", "text": "what is this?"}));
    assert_eq!(content[1]["type"], json!("image_url"));
    assert_eq!(content[1]["image_url"]["url"], json!(PNG_DATA_URL));
}

#[test]
fn image_detail_is_carried_to_chat() {
    let body = json!({"model": "m", "input": [{"type": "message", "role": "user",
        "content": [{"type": "input_image", "image_url": "https://example.invalid/a.png",
                     "detail": "high"}]}]});
    let out = responses_req_to_chat_req(&body);

    assert_eq!(out["messages"][0]["content"][0]["image_url"]["detail"], json!("high"));
}

// Text-only requests must convert to exactly what they converted to before —
// the array shape is only for turns that actually carry bytes.
#[test]
fn text_only_turns_keep_the_plain_string_shape() {
    let body = json!({"model": "m", "input": [
        {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]});

    let anth = responses_req_to_anthropic_req(&body, "claude");
    assert_eq!(anth["messages"][0]["content"], json!([{"type": "text", "text": "hi"}]));

    let chat = responses_req_to_chat_req(&body);
    assert_eq!(chat["messages"][0]["content"], json!("hi"));
}

// A media part we cannot resolve in-band (a stored file id) must not produce an
// empty `source` block, which the Messages API rejects outright. Dropping the
// unresolvable turn is the safe outcome: a malformed block fails the whole
// request, an absent one only loses that turn.
#[test]
fn unresolvable_media_part_does_not_emit_an_empty_source() {
    let body = json!({"model": "m", "input": [{"type": "message", "role": "user",
        "content": [{"type": "input_file", "file_id": "file_abc"}]}]});
    let out = responses_req_to_anthropic_req(&body, "claude");

    let messages = out["messages"].as_array().cloned().unwrap_or_default();
    for message in &messages {
        let blocks = match &message["content"] {
            Value::Array(blocks) => blocks.clone(),
            _ => continue,
        };
        for block in &blocks {
            assert!(block.get("source").is_some(), "source-less block in {blocks:?}");
        }
    }
}

// ---------------------------------------------------------------------------
// Multimodal tool history in both directions.
// ---------------------------------------------------------------------------

#[test]
fn responses_tool_result_image_reaches_anthropic_as_tool_result_content() {
    let body = json!({"model": "m", "input": [
        {"type": "function_call", "call_id": "c1", "name": "read", "arguments": "{}"},
        {"type": "function_call_output", "call_id": "c1", "output": [
            {"type": "output_text", "text": "screenshot attached"},
            {"type": "input_image", "image_url": PNG_DATA_URL}]}]});
    let out = responses_req_to_anthropic_req(&body, "claude");

    let result = out["messages"].as_array()
        .expect("messages")
        .iter()
        .flat_map(|m| m["content"].as_array().into_iter().flatten())
        .find(|b| b["type"] == json!("tool_result"))
        .expect("tool_result block");

    let content = result["content"].as_array().expect("tool_result content must stay an array");
    assert_eq!(content[0], json!({"type": "text", "text": "screenshot attached"}));
    assert_eq!(content[1]["type"], json!("image"));
    assert_eq!(content[1]["source"]["data"], json!("iVBORw0KGgo="));
}

// The Responses-side guard used to test only `type == "image"`, so a Chat tool
// message holding `image_url` parts fell through to `to_string()` and the model
// received a blob of JSON markup instead of the picture.
#[test]
fn chat_tool_message_image_becomes_input_image_not_a_json_blob() {
    let body = json!({"model": "m", "messages": [
        {"role": "assistant", "content": null, "tool_calls": [
            {"id": "call_1", "type": "function", "function": {"name": "read", "arguments": "{}"}}]},
        {"role": "tool", "tool_call_id": "call_1", "content": [
            {"type": "image_url", "image_url": {"url": PNG_DATA_URL}}]}]});
    let out = chat_to_responses(&body, "gpt");

    let output = out["input"].as_array()
        .expect("input")
        .iter()
        .find(|i| i["type"] == json!("function_call_output"))
        .expect("function_call_output")["output"]
        .clone();

    assert!(output.is_array(), "output was serialized to {output}");
    assert_eq!(output[0]["type"], json!("input_image"));
    assert_eq!(output[0]["image_url"], json!(PNG_DATA_URL));
}

#[test]
fn anthropic_tool_result_image_becomes_input_image_not_a_json_blob() {
    let body = json!({"model": "m", "messages": [
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_1", "content": [
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AA=="}}]}]}]});
    let out = anthropic_to_responses(&body, "gpt");

    let output = out["input"].as_array()
        .expect("input")
        .iter()
        .find(|i| i["type"] == json!("function_call_output"))
        .expect("function_call_output")["output"]
        .clone();

    assert!(output.is_array(), "output was serialized to {output}");
    assert_eq!(output[0]["type"], json!("input_image"));
    assert_eq!(output[0]["image_url"], json!("data:image/png;base64,AA=="));
}

// ---------------------------------------------------------------------------
// Messages ingress → Responses upstream: documents must survive.
// ---------------------------------------------------------------------------

#[test]
fn anthropic_document_becomes_input_file_not_serialized_text() {
    let body = json!({"model": "m", "messages": [{"role": "user", "content": [
        {"type": "text", "text": "summarize"},
        {"type": "document", "title": "report.pdf",
         "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERi0="}}]}]});
    let out = anthropic_to_responses(&body, "gpt");

    let content = out["input"][0]["content"].as_array().expect("content array");
    let file = content.iter().find(|p| p["type"] == json!("input_file"))
        .expect("document was dropped or serialized");
    assert_eq!(file["filename"], json!("report.pdf"));
    assert_eq!(file["file_data"], json!(PDF_DATA_URL));
    assert!(content.iter().all(|p| p["type"] != json!("input_text") || !p["text"].as_str().unwrap().contains("base64")),
        "document leaked as a serialized blob: {content:?}");
}

#[test]
fn anthropic_document_url_source_becomes_input_file() {
    let body = json!({"model": "m", "messages": [{"role": "user", "content": [
        {"type": "document", "source": {"type": "url", "url": "https://example.invalid/r.pdf"}}]}]});
    let out = anthropic_to_responses(&body, "gpt");

    let file = out["input"][0]["content"].as_array().expect("content array")
        .iter().find(|p| p["type"] == json!("input_file")).expect("input_file");
    assert_eq!(file["file_data"], json!("https://example.invalid/r.pdf"));
}

#[test]
fn anthropic_document_in_tool_result_survives() {
    let body = json!({"model": "m", "messages": [
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "c1", "content": [
            {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERi0="}}]}]}]});
    let out = anthropic_to_responses(&body, "gpt");

    let output = out["input"].as_array().expect("input")
        .iter().find(|i| i["type"] == json!("function_call_output"))
        .expect("function_call_output")["output"].clone();
    assert!(output.is_array(), "output was serialized to {output}");
    assert_eq!(output[0]["type"], json!("input_file"));
}

// ---------------------------------------------------------------------------
// Responses ingress → Messages upstream: input_file becomes a document.
// ---------------------------------------------------------------------------

#[test]
fn responses_input_file_reaches_anthropic_as_a_document() {
    let body = json!({"model": "m", "input": [{"type": "message", "role": "user",
        "content": [{"type": "input_file", "filename": "report.pdf", "file_data": PDF_DATA_URL}]}]});
    let out = responses_req_to_anthropic_req(&body, "claude");

    let content = out["messages"][0]["content"].as_array().expect("content array");
    let doc = content.iter().find(|b| b["type"] == json!("document")).expect("document block");
    assert_eq!(doc["title"], json!("report.pdf"));
    assert_eq!(doc["source"]["media_type"], json!("application/pdf"));
    assert_eq!(doc["source"]["data"], json!("JVBERi0="));
}

// ---------------------------------------------------------------------------
// Parallel custom tool calls in a stream.
// ---------------------------------------------------------------------------

fn custom_call_added(item_id: &str, call_id: &str, name: &str) -> String {
    format!("event: response.output_item.added\ndata: {{\"item\":{{\"type\":\"custom_tool_call\",
        \"id\":\"{item_id}\",\"call_id\":\"{call_id}\",\"name\":\"{name}\",\"status\":\"in_progress\"}}}}\n\n")
        .replace('\n', "")
}

fn custom_input_delta(item_id: &str, delta: &str) -> String {
    format!("event: response.custom_tool_call_input.delta\ndata: {{\"type\":\"response.custom_tool_call_input.delta\",\"item_id\":\"{item_id}\",\"delta\":\"{delta}\"}}\n\n")
}

fn completed_with_custom_calls(calls: &[Value]) -> String {
    let response = json!({"response": {"output": calls, "usage": {"input_tokens": 5, "output_tokens": 2}}});
    format!("event: response.completed\ndata: {}\n\n", response)
}

#[test]
fn parallel_custom_tool_calls_survive_to_chat() {
    let mut converter = ResponsesToChatConverter::new("muse");
    let frames = [
        custom_call_added("i1", "c1", "exec"),
        custom_call_added("i2", "c2", "exec"),
        custom_input_delta("i1", "sed -i a.txt"),
        custom_input_delta("i2", "rm b.txt"),
        completed_with_custom_calls(&[
            json!({"type": "custom_tool_call", "id": "i1", "call_id": "c1", "name": "exec", "input": "sed -i a.txt"}),
            json!({"type": "custom_tool_call", "id": "i2", "call_id": "c2", "name": "exec", "input": "rm b.txt"}),
        ]),
    ];
    let output = frames.into_iter().flat_map(|f| converter.feed(&f)).collect::<Vec<String>>()
        .into_iter().chain(converter.finish()).collect::<String>();

    // Two distinct tool_calls, each carrying its own raw input.
    assert_eq!(output.matches("\"type\":\"function\"").count(), 2, "got {output}");
    assert!(output.contains("sed -i a.txt"), "got {output}");
    assert!(output.contains("rm b.txt"), "got {output}");
    assert!(!output.contains("\"stop_reason\":\"end_turn\""), "got {output}");
}

#[test]
fn parallel_custom_tool_calls_survive_to_anthropic_as_wrapped_input() {
    let mut converter = ResponsesToAnthropicConverter::new("muse");
    let frames = [
        custom_call_added("i1", "c1", "exec"),
        custom_call_added("i2", "c2", "exec"),
        custom_input_delta("i1", "sed -i a.txt"),
        custom_input_delta("i2", "rm b.txt"),
        completed_with_custom_calls(&[
            json!({"type": "custom_tool_call", "id": "i1", "call_id": "c1", "name": "exec", "input": "sed -i a.txt"}),
            json!({"type": "custom_tool_call", "id": "i2", "call_id": "c2", "name": "exec", "input": "rm b.txt"}),
        ]),
    ];
    let output = frames.into_iter().flat_map(|f| converter.feed(&f)).collect::<Vec<String>>()
        .into_iter().chain(converter.finish()).collect::<String>();

    assert_eq!(output.matches("\"type\":\"tool_use\"").count(), 2, "got {output}");
    assert!(output.contains(r#"\"input\":\"sed -i a.txt\""#)
        || output.contains("\"input\":\"sed -i a.txt\""), "got {output}");
    assert!(output.contains("rm b.txt"), "got {output}");

    // Every delta must precede the first content_block_stop that closes a block.
    let events: Vec<&str> = output.split("\n\n").filter(|e| e.contains("data:")).collect();
    let first_stop = events.iter().position(|e| e.contains("content_block_stop"));
    let last_delta = events.iter().rposition(|e| e.contains("input_json_delta"));
    match (first_stop, last_delta) {
        (Some(stop), Some(delta)) => assert!(
            delta < stop,
            "a delta arrived after the blocks closed, got {output}"
        ),
        (None, Some(_)) => panic!("no content_block_stop, got {output}"),
        _ => panic!("no input_json_delta emitted, got {output}"),
    }
}

#[test]
fn custom_tool_call_input_fills_the_payload_from_deltas() {
    let mut converter = ResponsesToChatConverter::new("muse");
    let frames = [
        custom_call_added("i1", "c1", "exec"),
        custom_input_delta("i1", "echo "),
        custom_input_delta("i1", "hi"),
        completed_with_custom_calls(&[
            json!({"type": "custom_tool_call", "id": "i1", "call_id": "c1", "name": "exec", "input": "echo hi"}),
        ]),
    ];
    let output = frames.into_iter().flat_map(|f| converter.feed(&f)).collect::<Vec<String>>()
        .into_iter().chain(converter.finish()).collect::<String>();

    assert!(output.contains("echo hi"), "accumulated input missing, got {output}");
}

// A function call must still stream incrementally — the custom-tool buffering
// must not have leaked into the ordinary path.
#[test]
fn function_calls_still_stream_incrementally() {
    let mut converter = ResponsesToAnthropicConverter::new("muse");
    let frames = [
        "event: response.output_item.added\ndata: {\"item\":{\"type\":\"function_call\",\"id\":\"i1\",\"call_id\":\"c1\",\"name\":\"weather\",\"arguments\":\"\"}}\n\n".to_string(),
        "event: response.function_call_arguments.delta\ndata: {\"item_id\":\"i1\",\"delta\":\"{\\\"city\\\":\"}\n\n".to_string(),
        "event: response.function_call_arguments.delta\ndata: {\"item_id\":\"i1\",\"delta\":\"\\\"Paris\\\"}\"}\n\n".to_string(),
    ];
    let output = frames.into_iter().flat_map(|f| converter.feed(&f)).collect::<Vec<String>>()
        .into_iter().chain(converter.finish()).collect::<String>();

    // Two deltas, one per fragment — nothing is buffered for an ordinary call.
    assert_eq!(output.matches("input_json_delta").count(), 2, "got {output}");
    assert!(output.contains("Paris"), "got {output}");
}