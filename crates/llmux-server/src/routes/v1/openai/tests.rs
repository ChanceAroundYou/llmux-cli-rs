#[test]
fn nonstream_usage_tracks_upstream_not_client_protocol() {
    use super::{Back, back_convert_non_streaming};
    let responses = serde_json::json!({"output":[], "usage":{"input_tokens":100,"output_tokens":3,"input_tokens_details":{"cached_tokens":70}}});
    let messages = serde_json::json!({"content":[],"usage":{"input_tokens":30,"output_tokens":3,"cache_read_input_tokens":70,"cache_creation_input_tokens":9}});
    for (back, data, created) in [(Back::MessagesFromResponses, responses, 0), (Back::ChatFromMessages, messages, 9)] {
        let (_, p,c,r,k) = back_convert_non_streaming(back, data, "test", &Default::default());
        assert_eq!((p,c,r,k), (30,3,70,created), "{back:?}");
    }
}

use serde_json::{json, Value};
use super::{build_target_request, coerce_nonstreaming_sse, drain_complete_utf8_lines, forward_and_back, AggregateStreamTracker, StreamOutcome};
use llmux_core::adapters::Account;
use llmux_core::protocol::{target_protocol, DownstreamMode, Protocol};

fn test_account(category: &str) -> Account {
    Account {
        id: 1,
        alias: "test".to_string(),
        provider_id: "test".to_string(),
        api_key: "test-key".to_string(),
        base_url: None,
        anthropic_base_url: None,
        is_active: 1,
        weight: 0,
        openai_compatible: 0,
        chat_endpoint: None,
        responses_endpoint: None,
        messages_endpoint: None,
        default_protocol: None,
        balance_provider: String::new(),
        balance_auth: String::new(),
        codex_auth_json: String::new(),
        category: category.to_string(),
    }
}

fn ingress_body(ingress: Protocol) -> Value {
    match ingress {
        Protocol::Chat => json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hello"}]
        }),
        Protocol::Responses => json!({
            "model": "m",
            "input": [{"type": "message", "role": "user",
                       "content": [{"type": "input_text", "text": "hello"}]}]
        }),
        Protocol::Messages => json!({
            "model": "m",
            "max_tokens": 16,
            "messages": [{"role": "user", "content": "hello"}]
        }),
    }
}

const ALL_INGRESSES: [Protocol; 3] = [Protocol::Chat, Protocol::Responses, Protocol::Messages];

/// Regression: `default` mode used to bypass `target_protocol`, so codex
/// candidates got `/backend-api/codex/chat/completions` (404). Every ingress
/// must force Responses and hit the codex Responses URL.
#[test]
fn preflight_filters_lossy_routes() {
    let plan = |ingress, account: &Account, body| super::Attempts::new()
        .targets(ingress, account, "model", &Default::default(), &body);
    let gemini = test_account("gemini-pro");
    let stream = serde_json::json!({"stream":true});
    assert_eq!(plan(Protocol::Messages, &gemini, stream.clone()), vec![Protocol::Chat]);
    assert!(plan(Protocol::Responses, &gemini, stream).is_empty());
    let mut chat = test_account("custom");
    chat.chat_endpoint = Some("http://localhost".into());
    chat.responses_endpoint = None;
    chat.messages_endpoint = None;
    chat.anthropic_base_url = None;
    let schema = serde_json::json!({"text":{"format":{"type":"json_schema"}}});
    assert!(plan(Protocol::Responses, &chat, schema.clone()).is_empty());
    chat.responses_endpoint = Some("http://localhost".into());
    assert_eq!(plan(Protocol::Responses, &chat, schema), vec![Protocol::Responses]);
}

#[test]
fn implicit_qwen_bridge_respects_explicit_protocol_and_tool_kind() {
    let mut a = test_account("custom");
    a.base_url = Some("http://localhost".into());
    a.default_protocol = Some("chat".into());
    a.responses_endpoint = None;
    let custom = std::collections::HashSet::from(["exec".to_owned()]);
    let qwen = "Qwen4-35B-A3B";
    let route = |a: &Account, model: &str, tools: &std::collections::HashSet<String>| {
        super::Attempts::new().targets(Protocol::Responses, a, model, tools, &serde_json::json!({}))[0]
    };
    assert_eq!(route(&a, qwen, &custom), Protocol::Chat);
    assert_eq!(route(&a, qwen, &Default::default()), Protocol::Responses);
    assert_eq!(route(&a, "another-model", &custom), Protocol::Responses);
    a.default_protocol = Some("responses".into());
    assert_eq!(route(&a, qwen, &custom), Protocol::Chat);
    a.responses_endpoint = Some("http://localhost/v1".into());
    assert_eq!(route(&a, qwen, &custom), Protocol::Responses);
}

#[test]
fn default_codex_account_targets_codex_responses_for_every_ingress() {
    let account = test_account("codex");
    for ingress in ALL_INGRESSES {
        let target = target_protocol(ingress, DownstreamMode::Default, &account);
        assert_eq!(
            target,
            Protocol::Responses,
            "codex must force Responses from {ingress:?}"
        );
        let body = ingress_body(ingress);
        let (forward, _back) = forward_and_back(ingress, target, &body, "gpt-5-codex", false)
            .expect("ingress→Responses conversion");
        let request = build_target_request(&account, target, &forward, &None);
        assert_eq!(
            request.url,
            "https://chatgpt.com/backend-api/codex/responses",
            "{ingress:?} ingress"
        );
    }
}

/// Regression: `default` mode + Messages-only account used to fall back to
/// `https://api.openai.com/v1` for Chat/Responses ingress. The decision
/// table must route every ingress to the configured Messages endpoint.
#[test]
fn default_messages_only_account_targets_messages_for_every_ingress() {
    let mut account = test_account("custom");
    account.messages_endpoint = Some("https://anthropic.test".to_string());
    account.default_protocol = Some("messages".to_string());
    for ingress in ALL_INGRESSES {
        let target = target_protocol(ingress, DownstreamMode::Default, &account);
        assert_eq!(target, Protocol::Messages, "{ingress:?} ingress");
        let body = ingress_body(ingress);
        let (forward, _back) = forward_and_back(ingress, target, &body, "m", false)
            .expect("ingress→Messages conversion");
        let request = build_target_request(&account, target, &forward, &None);
        assert_eq!(request.url, "https://anthropic.test/v1/messages");
        assert_eq!(
            request.headers.get("x-api-key").map(String::as_str),
            Some("test-key")
        );
    }
}

/// Same regression for a Responses-only account: no `base_url`, only
/// `responses_endpoint` + `default_protocol=responses`.
#[test]
fn default_responses_only_account_targets_responses_for_every_ingress() {
    let mut account = test_account("custom");
    account.responses_endpoint = Some("https://openai.test".to_string());
    account.default_protocol = Some("responses".to_string());
    for ingress in ALL_INGRESSES {
        let target = target_protocol(ingress, DownstreamMode::Default, &account);
        assert_eq!(target, Protocol::Responses, "{ingress:?} ingress");
        let body = ingress_body(ingress);
        let (forward, _back) = forward_and_back(ingress, target, &body, "m", false)
            .expect("ingress→Responses conversion");
        let request = build_target_request(&account, target, &forward, &None);
        assert_eq!(request.url, "https://openai.test/responses");
    }
}

/// The `unsupported_api_for_model` fallback must SEND an Anthropic body to
/// `/v1/messages`. It used to call the reverse converter, so a Chat body
/// went out unchanged (OpenAI-shaped) to an Anthropic endpoint.
#[test]
fn passthrough_borrows_the_resolved_payload() {
    for protocol in [Protocol::Chat, Protocol::Responses, Protocol::Messages] {
        let body = ingress_body(protocol);
        let (forward, _) = forward_and_back(protocol, protocol, &body, "m", false).unwrap();
        let value: &Value = &forward;
        assert!(std::ptr::eq(value, &body), "duplicated {protocol:?} payload");
    }
}

#[test]
fn forward_and_back_converts_chat_into_anthropic_shape() {
    let chat = json!({
        "model": "placeholder",
        "max_tokens": 32,
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{"type": "function", "function": {
            "name": "lookup",
            "description": "d",
            "parameters": {"type": "object", "properties": {}}
        }}],
    });
    let (converted, _) = forward_and_back(Protocol::Chat, Protocol::Messages, &chat, "resolved-model", false)
        .expect("chat→messages conversion");
    assert_eq!(converted["model"], json!("resolved-model"));
    assert_eq!(converted["max_tokens"], json!(32));
    // Anthropic tool shape: flat `name` + `input_schema`, no nested `function`.
    assert_eq!(converted["tools"][0]["name"], json!("lookup"));
    assert!(converted["tools"][0]["input_schema"].is_object(), "{converted}");
    assert!(converted["tools"][0].get("function").is_none(), "{converted}");
}


#[test]
fn gemini_stream_line_decoder_preserves_complete_lines_and_partial_tail() {
    let mut buffer = b"first\nsecond\npartial".to_vec();
    let lines = drain_complete_utf8_lines(&mut buffer);
    assert_eq!(lines, vec!["first\n", "second\n"]);
    assert_eq!(buffer, b"partial");
}

#[test]
fn gemini_stream_line_decoder_preserves_utf8_split_across_packets() {
    let input = "data: {\"text\":\"你好🙂\"}\n\ndata: [DONE]\n\n";
    let mut buffer = Vec::new();
    let mut lines = Vec::new();
    for chunk in input.as_bytes().chunks(2) {
        buffer.extend_from_slice(chunk);
        lines.extend(drain_complete_utf8_lines(&mut buffer));
    }
    let decoded = lines.concat();
    assert_eq!(decoded, input);
    assert!(!decoded.contains('\u{FFFD}'));
    assert!(buffer.is_empty());
}

#[tokio::test]
async fn aggregate_stream_tracker_finish_is_idempotent() {
    let state = crate::app::test_state().await;
    let tracker = AggregateStreamTracker::new(
        "dup-finish".to_string(),
        1,
        2,
        true,
        state.aggregate_router.clone(),
        state.pool.clone(),
    );

    // The first terminal outcome wins; duplicate reports (including one
    // that would otherwise advance three confirmations) are ignored.
    tracker.finish(StreamOutcome::Cancelled).await;
    for _ in 0..4 {
        tracker.finish(StreamOutcome::Completed).await;
    }
    assert_eq!(
        state.aggregate_router.lock().unwrap().get_active("dup-finish"),
        0,
        "finish() must settle the tracker exactly once"
    );
}

#[tokio::test]
async fn nonstreaming_sse_rejects_partial_error_and_unexpected_eof() {
    let zen = test_account("zen");
    let codex = test_account("codex");
    let parse_err = serde_json::from_slice::<Value>(b"data: {...}").unwrap_err();
    let chat_partial = b"data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\n";
    let chat_error = b"data: {\"error\":{\"message\":\"boom\"}}\n\n";
    let responses_partial = b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n";
    let responses_failed = b"data: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"message\":\"overloaded\"}}}\n\n";

    for body in [
        [chat_partial.as_slice(), chat_error.as_slice()].concat(),
        chat_partial.to_vec(),
    ] {
        assert!(coerce_nonstreaming_sse(&zen, &body, &json!({"model": "m"}), &parse_err)
            .await
            .is_err());
    }
    for body in [
        [responses_partial.as_slice(), responses_failed.as_slice()].concat(),
        responses_partial.to_vec(),
    ] {
        assert!(coerce_nonstreaming_sse(&codex, &body, &json!({"model": "m"}), &parse_err)
            .await
            .is_err());
    }

    // Explicit terminal frames still assemble normally.
    let responses_ok = [responses_partial.as_slice(),
        b"data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"output\":[]}}\n\n"].concat();
    assert!(coerce_nonstreaming_sse(&codex, &responses_ok, &json!({"model": "m"}), &parse_err)
        .await
        .is_ok());
}


#[tokio::test]
async fn translated_stream_stops_at_first_terminal_even_with_pending_upstream() {
    use super::{Back, StreamReply, UpstreamByteStream, stream_reply};
    let state = crate::app::test_state().await;
    let account = test_account("custom");
    let stop = r#"{"type":"message_stop"}"#;
    for (back, terminal, marker) in [
        (Back::ResponsesFromChat, "[DONE]", "response.completed"),
        (Back::ResponsesFromMessages, stop, "response.completed"),
        (Back::ChatFromMessages, stop, "[DONE]"),
        (Back::ChatFromResponses, r#"{"type":"response.completed","response":{"output":[]}}"#, "[DONE]"),
    ] {
        let input = UpstreamByteStream::from_parts(vec![
            "data: ".into(), format!("{terminal}\r\n\r").into(),
            format!("\ndata: {terminal}\n\n").into(),
        ], Box::pin(super::stream::pending()));
        let response = stream_reply(input, StreamReply {
            back, messages: false, model: "test", account: &account, pool: state.pool.clone(),
            start: std::time::Instant::now(), body: &Value::Null, usage_override: None,
            gemini_model: None, custom_tools: &Default::default(), tracker: None,
        }).await;
        let bytes = tokio::time::timeout(std::time::Duration::from_secs(2),
            axum::body::to_bytes(response.into_body(), 65536)).await.expect("waited for EOF").unwrap();
        let text = std::str::from_utf8(&bytes).unwrap();
        assert_eq!(text.lines().filter(|l| l.starts_with("data:") && l.contains(marker)).count(), 1, "{back:?}: {text}");
    }
}

#[tokio::test]
async fn already_resolved_candidate_reuses_large_prompt() {
    let state = crate::test_state().await;
    let account = test_account("custom");
    let body = serde_json::json!({"model":"m", "messages":[{"role":"user", "content":"x".repeat(1024*1024)}]});
    let mut attempts = super::Attempts::new();
    for model in ["m", "other"] {
        let candidate = super::attempt::Candidate::plan(&state, &mut attempts, Protocol::Chat,
            &account, model, &body, &Default::default());
        let (forward, _) = candidate.convert(Protocol::Chat, &mut attempts).unwrap();
        assert_eq!(forward["model"], model);
        assert_eq!(body["model"], "m");
        if model == "m" {
            let prompt = |v: &serde_json::Value| v["messages"][0]["content"].as_str().unwrap().as_ptr();
            assert!(prompt(&body) == prompt(&forward), "duplicated 1 MiB prompt");
        }
    }
}
