//! Dot 原生 adapter 契约：桥、截断、哨兵构建、protocol 门、凭据往返。
//! 真 Dot 后端不可达，行为等价由 parallel-run 验证（见 docs/archive/2026-12/dots2api-poc-verification.md）。

use llmux_core::adapters::{build_passthrough_with_beta, is_dots_native, Account};
use llmux_core::dots_compat::{fit_prompt, parse_remote_assistant, prepare_bridge, DEFAULT_MAX_PROMPT_BYTES, TRUNCATION_NOTICE};
use llmux_core::protocol::{endpoint_for, target_protocol, DownstreamMode, Protocol, DOTS_SENTINEL_BASE};
use llmux_core::subsystems::dots_auth::DotsCreds;
use serde_json::json;

fn dots_account() -> Account {
    Account {
        id: 99,
        alias: "dots-test".to_string(),
        provider_id: "dots".to_string(),
        api_key: "unused".to_string(),
        base_url: Some("https://home.xiaokubao.space/openai_dot/v1".to_string()),
        anthropic_base_url: None,
        is_active: 1,
        weight: 10,
        openai_compatible: 0,
        chat_endpoint: None,
        responses_endpoint: None,
        messages_endpoint: None,
        default_protocol: Some("chat".to_string()),
        balance_provider: String::new(),
        balance_auth: String::new(),
        codex_auth_json: String::new(),
        dots_auth_json: r#"{"accessToken":"tok","refreshToken":"rt","accountId":"acct-9"}"#.to_string(),
        category: "dots".to_string(),
    }
}

fn bash_tools() -> serde_json::Value {
    json!([{
        "type": "function",
        "function": {
            "name": "Bash",
            "description": "Run a shell command.",
            "parameters": {"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]}
        }
    }])
}

#[test]
fn dots_account_is_native_and_routes_chat_only() {
    let account = dots_account();
    assert!(is_dots_native(&account));
    assert_eq!(endpoint_for(&account, Protocol::Chat), Some(DOTS_SENTINEL_BASE));
    assert_eq!(endpoint_for(&account, Protocol::Responses), None);
    assert_eq!(endpoint_for(&account, Protocol::Messages), None);
    // 任何下游 mode 都落 Chat（Dots 无 Responses 直达；转换在 llmux 侧完成）。
    assert_eq!(target_protocol(Protocol::Chat, DownstreamMode::Default, &account), Protocol::Chat);
    assert_eq!(target_protocol(Protocol::Responses, DownstreamMode::Default, &account), Protocol::Chat);
    assert_eq!(target_protocol(Protocol::Messages, DownstreamMode::Default, &account), Protocol::Chat);
}

#[test]
fn build_produces_sentinel_request_carrying_creds() {
    let account = dots_account();
    let body = json!({
        "model": "dots-agent",
        "messages": [{"role": "user", "content": "ls"}],
        "tools": bash_tools(),
    });
    let req = build_passthrough_with_beta(&account, Protocol::Chat, &body, None);
    assert_eq!(req.url, DOTS_SENTINEL_BASE);
    assert_eq!(req.method, "POST");
    assert!(req.headers["x-llmux-dots-auth"].contains("acct-9"));
    assert_eq!(req.body["model"], "dots-agent");
    assert_eq!(req.upstream_model.as_deref(), Some("dots-agent"));
}

#[test]
fn bridge_tool_round_trip_matches_dots2api_shape() {
    let body = json!({
        "model": "dots-agent",
        "messages": [{"role": "user", "content": "What time is it in Tokyo? Use the tool."}],
        "tools": bash_tools(),
        "tool_choice": "auto",
    });
    let bridge = prepare_bridge(&body).unwrap();
    assert!(bridge.allow_tool_calls);
    assert!(bridge.prompt.contains("\"protocol\":\"llmux.dots.chat.v1\"") || bridge.prompt.contains("llmux.dots.chat.v1"));
    let out = parse_remote_assistant(
        r#"{"content":null,"tool_calls":[{"id":"x","name":"Bash","arguments":{"command":"TZ=Asia/Tokyo date"}}]}"#,
        &bridge,
    )
    .unwrap();
    assert_eq!(out["finish_reason"], "tool_calls");
    assert_eq!(out["message"]["tool_calls"][0]["function"]["name"], "Bash");
}

#[test]
fn fit_prompt_truncates_oversized_history_keeping_current_task() {
    let filler = "y".repeat(25_000);
    let mut messages = vec![json!({"role": "system", "content": "sys-prompt"})];
    for _ in 0..5 {
        messages.push(json!({"role": "user", "content": filler}));
    }
    messages.push(json!({"role": "user", "content": "DO THE CURRENT TASK"}));
    let body = json!({
        "model": "dots-agent",
        "messages": messages,
        "tools": bash_tools(),
    });
    let bridge = prepare_bridge(&body).unwrap();
    let fitted = fit_prompt(&bridge.prompt, DEFAULT_MAX_PROMPT_BYTES);
    assert!(fitted.len() <= DEFAULT_MAX_PROMPT_BYTES, "len={}", fitted.len());
    assert!(fitted.contains("DO THE CURRENT TASK"));
    assert!(fitted.contains(TRUNCATION_NOTICE));
}

#[test]
fn creds_round_trip_and_expiry() {
    let raw = r#"{"accessToken":"tok","refreshToken":"rt","accountId":"a1","expiresAt":1}"#;
    let creds = DotsCreds::from_auth_json(raw).unwrap();
    assert_eq!(creds.account_id, "a1");
    assert!(creds.is_expired(), "expiresAt=1 (1970) 必须判过期");
    let err = DotsCreds::from_auth_json(r#"{"accessToken":"tok"}"#);
    assert!(err.is_err(), "缺 accountId 应判未配置: {err:?}");
}
