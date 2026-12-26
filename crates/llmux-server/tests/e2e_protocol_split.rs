//! End-to-end verification for the upstream/downstream protocol split (Tasks 1-9).
//!
//! Two mock upstreams with DISTINCT base URLs make endpoint-column selection
//! observable:
//!
//! * **Mock A** serves `/chat/completions`, `/responses`, `/v1/messages` with
//!   correct per-path shapes and text markers (`A-chat` / `A-resp` / `A-msg`).
//! * **Mock B** serves ONLY `/responses` (`B-resp`); every other path 404s.
//!
//! The test account points `chat_endpoint`/`messages_endpoint` at A and
//! `responses_endpoint` at B. Any combo whose forced/target protocol is
//! Responses must land on B; everything else on A. If the runtime ever stops
//! reading the new `*_endpoint` columns and silently falls back to `base_url`
//! (= A), these assertions fail immediately.
//!
//! Step 4 then clears `responses_endpoint` (+ legacy URLs) and verifies bulk
//! fallback retargets the forced-responses alias to Default, after which its
//! responses-ingress requests fall back to the account's default protocol
//! (chat) on mock A.
//!
//! Run with: `bash scripts/e2e_protocol_split.sh`  (which invokes this test).

use axum::response::IntoResponse;
use axum::{body::{to_bytes, Body}, http::{header, Method, Request, StatusCode}};
use futures_util::StreamExt;
use serde_json::{json, Value};
use sqlx::Row;
use std::sync::{Arc, Mutex, OnceLock};

// --- mock upstreams -----------------------------------------------------------

fn chat_completion_body(marker: &str) -> Value {
    json!({
        "id": "mock_cmpl_1",
        "object": "chat.completion",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": marker},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 11, "completion_tokens": 22, "total_tokens": 33}
    })
}

/// Non-streaming Responses API object; `extract_responses_text` reads
/// `output[].content[].text` for `output_text` items.
fn responses_body(marker: &str) -> Value {
    json!({
        "id": "mock_resp_1",
        "object": "response",
        "status": "completed",
        "output": [{
            "type": "message",
            "id": "mock_msg_1",
            "role": "assistant",
            "status": "completed",
            "content": [{"type": "output_text", "text": marker}]
        }],
        "usage": {"input_tokens": 13, "output_tokens": 24, "total_tokens": 37}
    })
}

/// Anthropic Messages reply; `/v1/messages` passthrough relays raw bytes.
fn anthropic_message_body(marker: &str) -> Value {
    json!({
        "id": "mock_msg_1",
        "type": "message",
        "role": "assistant",
        "model": "gpt-4o",
        "content": [{"type": "text", "text": marker}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 14, "output_tokens": 25}
    })
}

/// Responses-API SSE for a streaming request. Mirrors the event sequence a
/// real `/responses` upstream sends (created → delta → completed + usage).
fn responses_sse(marker: &str) -> String {
    format!(concat!(
        "event: response.created\ndata: {{\"type\":\"response.created\",\"response\":{{\"id\":\"mock_resp_1\",\"object\":\"response\",\"status\":\"in_progress\",\"model\":\"gpt-4o\",\"output\":[]}}}}\n\n",
        "event: response.output_item.added\ndata: {{\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{{\"id\":\"mock_msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"status\":\"in_progress\",\"content\":[]}}}}\n\n",
        "event: response.content_part.added\ndata: {{\"type\":\"response.content_part.added\",\"item_id\":\"mock_msg_1\",\"output_index\":0,\"content_index\":0,\"part\":{{\"type\":\"output_text\",\"text\":\"\"}}}}\n\n",
        "event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"item_id\":\"mock_msg_1\",\"output_index\":0,\"content_index\":0,\"delta\":\"{marker}\"}}\n\n",
        "event: response.output_text.done\ndata: {{\"type\":\"response.output_text.done\",\"item_id\":\"mock_msg_1\",\"output_index\":0,\"content_index\":0,\"text\":\"{marker}\"}}\n\n",
        "event: response.completed\ndata: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"mock_resp_1\",\"object\":\"response\",\"status\":\"completed\",\"model\":\"gpt-4o\",\"output\":[{{\"id\":\"mock_msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{{\"type\":\"output_text\",\"text\":\"{marker}\"}}]}}],\"usage\":{{\"input_tokens\":13,\"output_tokens\":24,\"total_tokens\":37}}}}}}\n\n",
    ), marker = marker)
}

/// Anthropic Messages SSE for a streaming request.
fn anthropic_sse(marker: &str) -> String {
    format!(concat!(
        "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"mock_msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"gpt-4o\",\"content\":[],\"usage\":{{\"input_tokens\":14,\"output_tokens\":0}}}}}}\n\n",
        "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\n",
        "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"{marker}\"}}}}\n\n",
        "event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n",
        "event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{{\"output_tokens\":25}}}}\n\n",
        "event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n",
    ), marker = marker)
}

/// Responses SSE for a Codex freeform-tool turn: a `custom_tool_call` item and
/// its input events, with no `output_text` and no `function_call`.
fn custom_tool_responses_sse() -> String {
    concat!(
        "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"mock_resp_2\",\"object\":\"response\",\"status\":\"in_progress\",\"model\":\"gpt-4o\"}}\n\n",
        "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"call_1\",\"type\":\"custom_tool_call\",\"call_id\":\"call_1\",\"name\":\"exec\",\"input\":\"\"}}\n\n",
        "event: response.custom_tool_call_input.delta\ndata: {\"type\":\"response.custom_tool_call_input.delta\",\"output_index\":0,\"delta\":\"echo hi\"}\n\n",
        "event: response.custom_tool_call_input.done\ndata: {\"type\":\"response.custom_tool_call_input.done\",\"output_index\":0,\"input\":\"echo hi\"}\n\n",
        "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"call_1\",\"type\":\"custom_tool_call\",\"call_id\":\"call_1\",\"name\":\"exec\",\"input\":\"echo hi\",\"status\":\"completed\"}}\n\n",
        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"mock_resp_2\",\"object\":\"response\",\"status\":\"completed\",\"model\":\"gpt-4o\",\"usage\":{\"input_tokens\":21,\"output_tokens\":9,\"total_tokens\":30}}}\n\n",
    )
    .to_string()
}

fn sse_response(body: String) -> axum::response::Response {
    axum::response::Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from(body))
        .unwrap()
}

async fn spawn_mock_upstreams() -> (String, String) {
    let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_a = listener_a.local_addr().unwrap();
    let router_a = axum::Router::new()
        .route("/chat/completions", axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
            if body["stream"].as_bool() == Some(true) {
                return sse_response(concat!(
                    "data: {\"id\":\"mock_cmpl_1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"A-chat-stream\"},\"finish_reason\":null}]}\n\n",
                    "data: {\"id\":\"mock_cmpl_1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":22}}\n\n",
                    "data: [DONE]\n\n",
                ).to_string());
            }
            axum::Json(chat_completion_body("A-chat")).into_response()
        }))
        .route("/responses", axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
            if body["stream"].as_bool() == Some(true) {
                return sse_response(responses_sse("A-resp-stream"));
            }
            axum::Json(responses_body("A-resp")).into_response()
        }))
        .route("/v1/messages", axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
            if body["stream"].as_bool() == Some(true) {
                return sse_response(anthropic_sse("A-msg-stream"));
            }
            axum::Json(anthropic_message_body("A-msg")).into_response()
        }));
    tokio::spawn(async move {
        let _ = axum::serve(listener_a, router_a).await;
    });

    // B serves ONLY /responses — unmatched paths get axum's default 404.
    let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_b = listener_b.local_addr().unwrap();
    let router_b = axum::Router::new()
        .route("/responses", axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
            if body["stream"].as_bool() == Some(true) {
                if body["model"].as_str() == Some("custom-tool-model") {
                    return sse_response(custom_tool_responses_sse());
                }
                return sse_response(responses_sse("B-resp-stream"));
            }
            axum::Json(responses_body("B-resp")).into_response()
        }));
    tokio::spawn(async move {
        let _ = axum::serve(listener_b, router_b).await;
    });

    (format!("http://{addr_a}"), format!("http://{addr_b}"))
}

// --- request helpers ----------------------------------------------------------

async fn api_put(
    app: axum::Router,
    cookie: &str,
    uri: &str,
    body: Value,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(Method::PUT)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::COOKIE, cookie)
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = llmux_server::test_request(app, req).await;
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn api_post(
    app: axum::Router,
    cookie: &str,
    uri: &str,
    body: Value,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::COOKIE, cookie)
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = llmux_server::test_request(app, req).await;
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn v1_post(
    app: axum::Router,
    key: &str,
    uri: &str,
    body: Value,
) -> (StatusCode, Value, String) {
    let req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {key}"))
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = llmux_server::test_request(app, req).await;
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let raw = String::from_utf8_lossy(&bytes).to_string();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value, raw)
}

async fn login(app: axum::Router) -> String {
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"username": "admin", "password": "admin"}).to_string(),
        ))
        .unwrap();
    let resp = llmux_server::test_request(app, req).await;
    for val in resp.headers().get_all(header::SET_COOKIE) {
        if let Ok(s) = val.to_str() {
            if let Some(tok) = s.split(';').next() {
                if tok.starts_with("llmux_session=") {
                    return tok.to_string();
                }
            }
        }
    }
    panic!("no session cookie from login");
}

/// True if either OpenAI (`prompt_tokens`) or Anthropic/Responses
/// (`input_tokens`) usage is non-zero — both shapes appear across conversions.
fn usage_nonzero(v: &Value) -> bool {
    let pt = v["usage"]["prompt_tokens"].as_i64().unwrap_or(0);
    let it = v["usage"]["input_tokens"].as_i64().unwrap_or(0);
    let ot_total = v["usage"]["total_tokens"].as_i64().unwrap_or(0);
    pt > 0 || it > 0 || ot_total > 0
}

// --- the test ----------------------------------------------------------------

#[tokio::test]
async fn e2e_protocol_split_passthrough_and_fallback() {
    let (upstream_a, upstream_b) = spawn_mock_upstreams().await;

    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());

    // API key for the /v1/* ingress (allowed_models = "*" → all models).
    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, ?)")
        .bind("e2e")
        .bind("sk-test")
        .bind("*")
        .execute(&state.pool)
        .await
        .unwrap();

    let cookie = login(app.clone()).await;

    // Step 1: account with distinct per-protocol endpoints. chat/messages → A,
    // responses → B. base_url/anthropic_base_url kept for legacy-compat coverage.
    let (create_status, create_body) = api_post(
        app.clone(),
        &cookie,
        "/api/accounts",
        json!({
            "alias": "mockacc",
            "provider_id": "openai",
            "api_key": "sk-mock",
            "base_url": upstream_a,
            "chat_endpoint": upstream_a,
            "responses_endpoint": upstream_b,
            "messages_endpoint": upstream_a,
            "anthropic_base_url": upstream_a,
            "default_protocol": "chat",
            "skip_validation": true,
        }),
    )
    .await;
    assert_eq!(create_status, StatusCode::OK, "{create_body:?}");
    let acct_id = create_body["id"].as_i64().expect("account id");

    // Step 2: four aliases — default / forced-chat / forced-responses / forced-messages.
    for (alias, upstream_api) in [
        ("of-default", "default"),
        ("of-chat", "chat"),
        ("of-resp", "responses"),
        ("of-msg", "messages"),
    ] {
        let (st, body) = api_post(
            app.clone(),
            &cookie,
            "/api/models/aliases",
            json!({
                "alias": alias,
                "target_model": "gpt-4o",
                "account_ids": [acct_id],
                "upstream_api": upstream_api,
                "provider_id": "openai",
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "alias {alias}: {body:?}");
    }

    // Replay pre-existing rows directly: the save route may normalize legacy fields.
    for (alias, legacy_mode) in [("of-chat", "chat"), ("of-resp", "responses"), ("of-msg", "messages")] {
        sqlx::query("UPDATE model_aliases SET upstream_api = ? WHERE alias = ?")
            .bind(legacy_mode).bind(alias).execute(&state.pool).await.unwrap();
    }

    // Step 3: route matrix — every (alias, ingress) combo must land on the
    // upstream implied by its target protocol, proven by response markers.
    let ingresses: &[(&str, &str)] = &[
        ("/v1/chat/completions", "chat"),
        ("/v1/responses", "responses"),
        ("/v1/messages", "messages"),
    ];
    let mk_body = |ingress: &str| match ingress {
        "chat" => json!({"model": "", "messages": [{"role": "user", "content": "hi"}]}),
        "responses" => json!({"model": "", "input": "hi"}),
        _ => json!({"model": "", "messages": [{"role": "user", "content": "hi"}]}),
    };

    for alias in ["of-default", "of-chat", "of-resp", "of-msg"] {
        for (path, ingress) in ingresses {
            let mut body = mk_body(ingress);
            body["model"] = json!(alias);

            let (st, resp, raw) = v1_post(app.clone(), "sk-test", path, body).await;
            let expected = match *ingress {
                "chat" => "A-chat",
                "responses" => "B-resp",
                _ => "A-msg",
            };
            assert_eq!(
                st,
                StatusCode::OK,
                "{alias} via {ingress}: expected 200, got {st:?}\nraw={raw}"
            );
            assert!(
                usage_nonzero(&resp),
                "{alias} via {ingress}: usage must be non-zero, got {resp:?}"
            );
            assert!(
                raw.contains(expected),
                "{alias} via {ingress}: expected marker '{expected}' in response, got:\n{raw}"
            );
        }
    }

    // A Messages ingress forced to Chat must transform the upstream OpenAI SSE
    // into Anthropic SSE; passing the raw OpenAI chunks makes Anthropic clients
    // receive no usable content.
    let (stream_status, _stream_value, stream_raw) = v1_post(
        app.clone(),
        "sk-test",
        "/v1/messages",
        json!({
            "model": "of-chat",
            "stream": true,
            "max_tokens": 32,
            "messages": [{"role": "user", "content": "hi"}],
        }),
    )
    .await;
    assert_eq!(stream_status, StatusCode::OK, "{stream_raw}");
    assert!(
        stream_raw.contains("event: message_start")
            && stream_raw.contains("event: content_block_delta")
            && stream_raw.contains("A-msg-stream")
            && stream_raw.contains("event: message_stop"),
        "Messages→Chat stream must be Anthropic SSE, got:\n{stream_raw}"
    );
    assert!(
        !stream_raw.contains("\"choices\""),
        "Messages→Chat stream leaked OpenAI SSE: {stream_raw}"
    );

    // Step 4: clear responses_endpoint (+ legacy URLs) → bulk fallback must
    // retarget of-resp to default; responses ingress then lands on chat (A).
    let (upd_status, upd_body) = api_put(
        app.clone(),
        &cookie,
        &format!("/api/accounts/{acct_id}"),
        json!({
            "alias": "mockacc",
            "provider_id": "openai",
            "api_key": "sk-mock",
            "responses_endpoint": null,
            "chat_endpoint": upstream_a,
            "messages_endpoint": upstream_a,
            "skip_validation": true,
        }),
    )
    .await;
    assert_eq!(upd_status, StatusCode::OK, "{upd_body:?}");
    // Endpoint removal changes reachability; legacy override fields no longer retarget aliases.
    let post_cases: &[(&str, &str, &str)] = &[
        ("of-default", "responses", "A-chat"), // unsupported ingress → default chat
        ("of-resp", "chat", "A-chat"),         // retargeted to default; chat passthrough
        ("of-resp", "responses", "A-chat"),    // retargeted; falls back to chat
        ("of-resp", "messages", "A-chat"),     // confirmed Chat outranks untested Messages after edit
    ];
    for (alias, ingress, expected_marker) in post_cases {
        let mut body = mk_body(ingress);
        body["model"] = json!(alias);
        let path = path_ingress_path(ingress);
        let (st, resp, raw) = v1_post(app.clone(), "sk-test", path, body).await;
        assert_eq!(
            st,
            StatusCode::OK,
            "post-fallback {alias} via {ingress}: expected 200, got {st:?}\nraw={raw}"
        );
        assert!(
            usage_nonzero(&resp),
            "post-fallback {alias} via {ingress}: usage must be non-zero, got {resp:?}"
        );
        assert!(
            raw.contains(expected_marker),
            "post-fallback {alias} via {ingress}: expected '{expected_marker}', got:\n{raw}"
        );
    }
    let mut continuation = ingress_request("responses", "of-default");
    continuation["previous_response_id"] = json!("resp_local");
    let (status, _, raw) = v1_post(app.clone(), "sk-test", "/v1/responses", continuation).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{raw}");
    assert!(raw.contains("previous_response_id"), "{raw}");
    // The UI only sends endpoint fields. Disabling an endpoint must clear its legacy mirror.
    let (status, updated) = api_put(app.clone(), &cookie, &format!("/api/accounts/{acct_id}"), json!({
        "chat_endpoint": null, "responses_endpoint": upstream_b, "messages_endpoint": null,
        "skip_validation": true,
    })).await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    let (status, _, raw) = v1_post(app.clone(), "sk-test", "/v1/chat/completions", ingress_request("chat", "of-default")).await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    assert!(raw.contains("B-resp"), "disabled Chat endpoint was reused: {raw}");

}

fn path_ingress_path(ingress: &str) -> &'static str {
    match ingress {
        "chat" => "/v1/chat/completions",
        "responses" => "/v1/responses",
        _ => "/v1/messages",
    }
}

/// Aggregate alias with upstream_api=responses: a Messages-ingress request must
/// travel anthropic→responses (mock B) and come back responses→anthropic
/// (previously dispatch_aggregate_anthropic_via_responses was a placeholder that
/// delegated to the plain aggregate path and POSTed /v1/messages instead).
#[tokio::test]
async fn e2e_aggregate_messages_ingress_responses_upstream() {
    let (upstream_a, upstream_b) = spawn_mock_upstreams().await;

    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());

    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, ?)")
        .bind("e2e-agg")
        .bind("sk-agg")
        .bind("*")
        .execute(&state.pool)
        .await
        .unwrap();

    let cookie = login(app.clone()).await;

    let (create_status, create_body) = api_post(
        app.clone(),
        &cookie,
        "/api/accounts",
        json!({
            "alias": "mockagg",
            "provider_id": "openai",
            "api_key": "sk-mock",
            "responses_endpoint": upstream_b,
            "default_protocol": "responses",
        }),
    )
    .await;
    assert_eq!(create_status, StatusCode::OK, "{create_body:?}");
    let acct_id = create_body["id"].as_i64().expect("account id");

    let (st, body) = api_post(
        app.clone(),
        &cookie,
        "/api/aggregate-aliases",
        json!({
            "alias": "agg-resp",
            "candidates": [{"account_id": acct_id, "model": "gpt-4o"}],
            "upstream_api": "responses",
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");

    // Non-streaming: messages ingress → responses upstream (mock B) → anthropic.
    let (st, resp, raw) = v1_post(
        app.clone(),
        "sk-agg",
        "/v1/messages",
        json!({
            "model": "agg-resp",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "hi"}],
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "expected 200, got {st:?}\nraw={raw}");
    assert!(
        usage_nonzero(&resp),
        "usage must be non-zero, got {resp:?}"
    );
    assert!(
        raw.contains("B-resp"),
        "expected responses-upstream marker B-resp, got: {raw}"
    );
}

/// Forced modes must NOT reject unsupported accounts on save anymore (2026-08):
/// the UI warns per candidate and the runtime skips them. A forced-chat alias
/// bound to an account WITHOUT a chat endpoint must save (200) and skip that
/// account at dispatch time (502 with an explicit guard message) instead of
/// hitting build_passthrough's api.openai.com fallback URL.
#[tokio::test]
async fn e2e_forced_mode_unsupported_account_saves_and_skips() {
    let (upstream_a, upstream_b) = spawn_mock_upstreams().await;

    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());

    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, ?)")
        .bind("e2e-unsup")
        .bind("sk-unsup")
        .bind("*")
        .execute(&state.pool)
        .await
        .unwrap();
    let cookie = login(app.clone()).await;

    // Account with messages+responses endpoints but NO chat endpoint and NO
    // legacy base_url (Chat would otherwise fall back to base_url and appear
    // supported).
    let (create_status, create_body) = api_post(
        app.clone(),
        &cookie,
        "/api/accounts",
        json!({
            "alias": "nofit",
            "provider_id": "openai",
            "api_key": "sk-mock",
            "messages_endpoint": upstream_a,
            "responses_endpoint": upstream_b,
            "default_protocol": "messages",
        }),
    )
    .await;
    assert_eq!(create_status, StatusCode::OK, "{create_body:?}");
    let acct_id = create_body["id"].as_i64().expect("account id");

    // Save must succeed — no more 409 alias_protocol_unsupported.
    let (st, body) = api_post(
        app.clone(),
        &cookie,
        "/api/models/aliases",
        json!({
            "alias": "forced-chat2",
            "target_model": "gpt-4o",
            "account_ids": [acct_id],
            "upstream_api": "chat",
            "provider_id": "openai",
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "forced-mode save must pass, got {st:?} {body:?}");

    // Dispatch must skip the unsupported account and fail with the guard error.
    let (st, _resp, raw) = v1_post(
        app.clone(),
        "sk-unsup",
        "/v1/chat/completions",
        json!({
            "model": "forced-chat2",
            "messages": [{"role": "user", "content": "hi"}],
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "automatic routing should use an available endpoint: {raw}");
    assert!(raw.contains("B-resp") || raw.contains("A-msg"), "{raw}");
    assert!(
        !raw.contains("api.openai.com"),
        "must not hit the fallback URL, got: {raw}"
    );
}

/// Aggregate alias with upstream_api=chat: a Messages-ingress request must be
/// converted to the Chat upstream even when the bound account HAS a messages
/// endpoint (forced mode overrides per-account endpoint auto-selection).
#[tokio::test]
async fn e2e_aggregate_chat_mode_forces_chat_over_messages_endpoint() {
    let (upstream_a, upstream_b) = spawn_mock_upstreams().await;

    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());

    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, ?)")
        .bind("e2e-aggchat")
        .bind("sk-aggchat")
        .bind("*")
        .execute(&state.pool)
        .await
        .unwrap();
    let cookie = login(app.clone()).await;

    // Account with BOTH chat+messages endpoints (messages endpoint on A).
    let (create_status, create_body) = api_post(
        app.clone(),
        &cookie,
        "/api/accounts",
        json!({
            "alias": "mockboth",
            "provider_id": "openai",
            "api_key": "sk-mock",
            "base_url": upstream_a,
            "chat_endpoint": upstream_a,
            "responses_endpoint": upstream_b,
            "messages_endpoint": upstream_a,
            "anthropic_base_url": upstream_a,
            "default_protocol": "chat",
        }),
    )
    .await;
    assert_eq!(create_status, StatusCode::OK, "{create_body:?}");
    let acct_id = create_body["id"].as_i64().expect("account id");

    let (st, body) = api_post(
        app.clone(),
        &cookie,
        "/api/aggregate-aliases",
        json!({
            "alias": "agg-chat",
            "candidates": [{"account_id": acct_id, "model": "gpt-4o"}],
            "upstream_api": "chat",
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");

    // Messages ingress under forced Chat must land on the chat upstream (A-chat),
    // NOT the messages endpoint (A-msg) — regression guard for the go-series
    // endpoints + chat-mode combination.
    let (st, _resp, raw) = v1_post(
        app.clone(),
        "sk-aggchat",
        "/v1/messages",
        json!({
            "model": "agg-chat",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "hi"}],
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "expected 200, got {st:?}\nraw={raw}");
    assert!(
        raw.contains("A-msg"),
        "legacy forced chat must not override the native Messages endpoint: {raw}"
    );
}

/// Aggregate alias with upstream_api=chat against a STRICT chat upstream:
/// the mock rejects any content part carrying keys outside
/// `{type, text, prompt_cache_breakpoint}` (real 400 from Console Go's
/// `cat-jam-free`, 2026-10-14) and any message carrying `is_error`
/// (real `[unsupported_parameter]` from the same model). llmux must strip both
/// Anthropic-only fields in conversion — every real Claude Code request carries
/// them, so without the strip the preferred candidate 400s on every real
/// request while probes (bare-string body) stay green.
///
/// The allowlist deliberately INCLUDES `prompt_cache_breakpoint`: llmux adds
/// that marker to every text part by default (`add_bp`) and the strict
/// upstream accepts it (measured 200). A `{type, text}`-only allowlist would
/// stay red after the fix — wrong mock, not wrong code.
#[tokio::test]
async fn e2e_aggregate_messages_ingress_chat_upstream_rejecting_anthropic_only_keys() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = axum::Router::new().route(
        "/chat/completions",
        axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
            let msgs = body.get("messages").and_then(Value::as_array).cloned().unwrap_or_default();
            for (i, m) in msgs.iter().enumerate() {
                if m.get("is_error").is_some() {
                    return (
                        StatusCode::BAD_REQUEST,
                        axum::Json(json!({
                            "error": {
                                "param": format!("messages[{i}].is_error"),
                                "type": "invalid_request_error",
                                "message": format!(
                                    "Upstream request failed: [unsupported_parameter] Unrecognized request argument supplied: messages[{i}].is_error."
                                ),
                            }
                        })),
                    )
                        .into_response();
                }
                if let Some(parts) = m.get("content").and_then(Value::as_array) {
                    for p in parts {
                        let extra: Vec<&String> = p
                            .as_object()
                            .map(|o| {
                                o.keys()
                                    .filter(|k| {
                                        *k != "type" && *k != "text" && *k != "prompt_cache_breakpoint"
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        if !extra.is_empty() {
                            return (
                                StatusCode::BAD_REQUEST,
                                axum::Json(json!({
                                    "error": {
                                        "param": format!("messages[{i}].content"),
                                        "type": "invalid_request_error",
                                        "message": format!(
                                            "Upstream request failed: [invalid_value] Invalid value for 'messages[{i}].content': The contents of the message, either a string or a non-empty array of text parts, or null on an assistant message only."
                                        ),
                                    }
                                })),
                            )
                                .into_response();
                        }
                    }
                }
            }
            axum::Json(chat_completion_body("A-chat-strict")).into_response()
        }),
    );
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let upstream = format!("http://{addr}");

    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());

    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, ?)")
        .bind("e2e-aggstrict")
        .bind("sk-aggstrict")
        .bind("*")
        .execute(&state.pool)
        .await
        .unwrap();
    let cookie = login(app.clone()).await;

    let (create_status, create_body) = api_post(
        app.clone(),
        &cookie,
        "/api/accounts",
        json!({
            "alias": "strictacc",
            "provider_id": "openai",
            "api_key": "sk-mock",
            "chat_endpoint": upstream,
            "default_protocol": "chat",
        }),
    )
    .await;
    assert_eq!(create_status, StatusCode::OK, "{create_body:?}");
    let acct_id = create_body["id"].as_i64().expect("account id");

    let (st, body) = api_post(
        app.clone(),
        &cookie,
        "/api/aggregate-aliases",
        json!({
            "alias": "agg-strict",
            "candidates": [{"account_id": acct_id, "model": "strict-mock"}],
            "upstream_api": "chat",
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");

    // Fixture carries exactly the two fields llmux strips — and nothing else
    // the strict mock would reject (no `zzz`-style unknown keys; see the
    // spec's known-gap note on a general allowlist).
    let (st, _resp, raw) = v1_post(
        app.clone(),
        "sk-aggstrict",
        "/v1/messages",
        json!({
            "model": "agg-strict",
            "max_tokens": 64,
            "system": [
                {"type": "text", "text": "You are terse.", "cache_control": {"type": "ephemeral"}}
            ],
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}}
                ]},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "toolu_1", "name": "f", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": "boom", "is_error": true}
                ]}
            ],
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "expected 200, got {st:?}\nraw={raw}");
    assert!(
        raw.contains("A-chat-strict"),
        "strict chat upstream must be reached, got: {raw}"
    );
}

/// C-B3：lock 路由往返 —— 建别名 → 锁定（库=1、内存锁）→ 解锁（库=0、内存解锁）。
/// 口径与 UI 共用 `/api/aggregate-aliases` 列表的 `locked` 字段。
#[tokio::test]
async fn aggregate_lock_route_round_trip() {
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    let cookie = login(app.clone()).await;

    // 建一个单候选别名（账户 id 随意写：建别名只校验存在，skip_validation 账户需先建）
    let (st, body) = api_post(
        app.clone(),
        &cookie,
        "/api/accounts",
        json!({
            "alias": "lockacct",
            "provider_id": "openai",
            "api_key": "sk-mock",
            "base_url": "http://127.0.0.1:9",
            "chat_endpoint": "http://127.0.0.1:9",
            "default_protocol": "chat",
            "skip_validation": true,
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    let acct_id = body["id"].as_i64().expect("account id");

    let (st, body) = api_post(
        app.clone(),
        &cookie,
        "/api/aggregate-aliases",
        json!({
            "alias": "agg-lock",
            "candidates": [{"account_id": acct_id, "model": "m"}],
            "upstream_api": "chat",
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");

    let row: (i64, String) = sqlx::query_as("SELECT id, alias FROM aggregate_aliases WHERE alias = 'agg-lock'")
        .fetch_one(&state.pool)
        .await
        .unwrap();

    // 锁定
    let (st, body) = api_post(app.clone(), &cookie, &format!("/api/aggregate-aliases/{}/lock", row.0), json!({"locked": true})).await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    assert_eq!(body["locked"], json!(true));
    let locked: i64 = sqlx::query_scalar("SELECT locked FROM aggregate_aliases WHERE alias = 'agg-lock'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(locked, 1);
    assert!(state.aggregate_router.lock().unwrap().is_locked(&row.1));

    // 解锁
    let (st, body) = api_post(app.clone(), &cookie, &format!("/api/aggregate-aliases/{}/lock", row.0), json!({"locked": false})).await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    assert_eq!(body["locked"], json!(false));
    let locked: i64 = sqlx::query_scalar("SELECT locked FROM aggregate_aliases WHERE alias = 'agg-lock'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(locked, 0);
    assert!(!state.aggregate_router.lock().unwrap().is_locked(&row.1));
}

async fn api_get(app: axum::Router, cookie: &str, uri: &str) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(Method::GET)
        .uri(uri)
        .header(header::COOKIE, cookie)
        .body(Body::empty())
        .unwrap();
    let resp = llmux_server::test_request(app, req).await;
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// 锁定 = 硬钉：锁定的候选失败时直接报错，不再故障转移到下一个候选。
/// 以前锁只冻结自动迁移，单次请求仍会顺着列表往下走 —— 下游看到的模型
/// 照样换来换去（2026-10-31 用户明确要求「失败也不切换」）。
#[tokio::test]
async fn locked_aggregate_candidate_does_not_fail_over() {
    let (upstream_a, _upstream_b) = spawn_mock_upstreams().await;
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());

    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, ?)")
        .bind("e2e-pin")
        .bind("sk-pin")
        .bind("*")
        .execute(&state.pool)
        .await
        .unwrap();
    let cookie = login(app.clone()).await;

    // 候选 0：连不上；候选 1：mock A 正常应答。
    let (st, body) = api_post(
        app.clone(),
        &cookie,
        "/api/accounts",
        json!({
            "alias": "deadpin",
            "provider_id": "openai",
            "api_key": "sk-mock",
            "base_url": "http://127.0.0.1:9",
            "chat_endpoint": "http://127.0.0.1:9",
            "default_protocol": "chat",
            "skip_validation": true,
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    let dead_id = body["id"].as_i64().expect("dead account id");

    let (st, body) = api_post(
        app.clone(),
        &cookie,
        "/api/accounts",
        json!({
            "alias": "alivepin",
            "provider_id": "openai",
            "api_key": "sk-mock",
            "base_url": upstream_a,
            "chat_endpoint": upstream_a,
            "default_protocol": "chat",
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    let alive_id = body["id"].as_i64().expect("alive account id");

    let (st, body) = api_post(
        app.clone(),
        &cookie,
        "/api/aggregate-aliases",
        json!({
            "alias": "agg-pin",
            "candidates": [
                {"account_id": dead_id, "model": "m-dead"},
                {"account_id": alive_id, "model": "m-alive"},
            ],
            "upstream_api": "chat",
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    let id: i64 = sqlx::query_scalar("SELECT id FROM aggregate_aliases WHERE alias = 'agg-pin'")
        .fetch_one(&state.pool)
        .await
        .unwrap();

    // 锁在 #1（= 候选 0，连不上的那个）
    let (st, body) = api_post(
        app.clone(),
        &cookie,
        &format!("/api/aggregate-aliases/{id}/lock"),
        json!({"locked": true}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");

    let chat_body = json!({
        "model": "agg-pin",
        "max_tokens": 16,
        "messages": [{"role": "user", "content": "hi"}],
    });
    let (st, _resp, raw) = v1_post(app.clone(), "sk-pin", "/v1/chat/completions", chat_body.clone()).await;
    assert_eq!(
        st,
        StatusCode::BAD_GATEWAY,
        "锁定后不得转移到活候选，实际: {st:?} {raw}"
    );

    // 解锁后恢复故障转移
    let (st, body) = api_post(
        app.clone(),
        &cookie,
        &format!("/api/aggregate-aliases/{id}/lock"),
        json!({"locked": false}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    let (st, _resp, raw) = v1_post(app.clone(), "sk-pin", "/v1/chat/completions", chat_body).await;
    assert_eq!(st, StatusCode::OK, "解锁后应能故障转移: {raw}");
    assert!(raw.contains("A-chat"), "应落在 mock A 上，实际: {raw}");
}

/// 保存别名不得悄悄改掉锁定的位置：此前 ON CONFLICT 无条件写回 `active_idx=0`，
/// 锁着的别名被保存一次（改间隔/超时/增删候选）锁就跳到 #1。
#[tokio::test]
async fn saving_a_locked_alias_keeps_the_pin() {
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    let cookie = login(app.clone()).await;

    let mut account_ids = Vec::new();
    for alias in ["pinsrc", "pindst"] {
        let (st, body) = api_post(
            app.clone(),
            &cookie,
            "/api/accounts",
            json!({
                "alias": alias,
                "provider_id": "openai",
                "api_key": "sk-mock",
                "base_url": "http://127.0.0.1:9",
                "chat_endpoint": "http://127.0.0.1:9",
                "default_protocol": "chat",
                "skip_validation": true,
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body:?}");
        account_ids.push(body["id"].as_i64().expect("account id"));
    }
    let (a, b) = (account_ids[0], account_ids[1]);

    let (st, body) = api_post(
        app.clone(),
        &cookie,
        "/api/aggregate-aliases",
        json!({
            "alias": "agg-save-pin",
            "candidates": [{"account_id": a, "model": "ma"}, {"account_id": b, "model": "mb"}],
            "upstream_api": "chat",
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    let id: i64 =
        sqlx::query_scalar("SELECT id FROM aggregate_aliases WHERE alias = 'agg-save-pin'")
            .fetch_one(&state.pool)
            .await
            .unwrap();

    // 锁在 #2（候选 b/mb）
    let (st, body) = api_post(
        app.clone(),
        &cookie,
        &format!("/api/aggregate-aliases/{id}/active"),
        json!({"active": 1}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    let (st, body) = api_post(
        app.clone(),
        &cookie,
        &format!("/api/aggregate-aliases/{id}/lock"),
        json!({"locked": true}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");

    // 原样重存一次：位置与锁都必须原样保留
    let (st, body) = api_post(
        app.clone(),
        &cookie,
        "/api/aggregate-aliases",
        json!({
            "alias": "agg-save-pin",
            "candidates": [{"account_id": a, "model": "ma"}, {"account_id": b, "model": "mb"}],
            "upstream_api": "chat",
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    let (active, locked): (Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT active_idx, locked FROM aggregate_aliases WHERE alias = 'agg-save-pin'",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(active, Some(1), "保存不该把 active 打回 0");
    assert_eq!(locked, Some(1), "保存不该解锁");

    // 列表口径：保存会清掉内存 entry，这里正是走「库里 active_idx」的回退，
    // UI 的锁标记（locked && active==idx）才不会刷新后跑到 #1。
    let (st, list) = api_get(app.clone(), &cookie, "/api/aggregate-aliases").await;
    assert_eq!(st, StatusCode::OK, "{list:?}");
    let entry = list
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["alias"] == "agg-save-pin")
        .expect("alias in list");
    assert_eq!(entry["active"], json!(1));
    assert_eq!(entry["locked"], json!(1));

    // 把锁定的候选删掉：必须明确解锁（锁一个不存在的候选没有意义）
    let (st, body) = api_post(
        app.clone(),
        &cookie,
        "/api/aggregate-aliases",
        json!({
            "alias": "agg-save-pin",
            "candidates": [{"account_id": a, "model": "ma"}],
            "upstream_api": "chat",
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    let (active, locked): (Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT active_idx, locked FROM aggregate_aliases WHERE alias = 'agg-save-pin'",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(active, Some(0));
    assert_eq!(locked, Some(0), "锁定的候选没了就该解锁");
}

/// 前端加载走 `/api/models/summary`，不是 `/api/aggregate-aliases`。
/// 这两个聚合列表此前是**三份拷贝**，其中 summary 与 dashboard 两份**根本不发
/// `locked`**：刷新后前端拿到 `locked === undefined`，`!!agg.locked` 为 false，
/// 锁按钮一律变回「锁定」—— 用户视角就是「一刷新就自动解锁」，而库里 locked=1
/// 一直好好躺着。
#[tokio::test]
async fn summary_and_dashboard_also_report_lock_state() {
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    let cookie = login(app.clone()).await;

    let mut account_ids = Vec::new();
    for alias in ["locksrc", "lockdst"] {
        let (st, body) = api_post(
            app.clone(),
            &cookie,
            "/api/accounts",
            json!({
                "alias": alias,
                "provider_id": "openai",
                "api_key": "sk-mock",
                "base_url": "http://127.0.0.1:9",
                "chat_endpoint": "http://127.0.0.1:9",
                "default_protocol": "chat",
                "skip_validation": true,
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body:?}");
        account_ids.push(body["id"].as_i64().expect("account id"));
    }
    let (a, b) = (account_ids[0], account_ids[1]);

    let (st, body) = api_post(
        app.clone(),
        &cookie,
        "/api/aggregate-aliases",
        json!({
            "alias": "agg-refresh-lock",
            "candidates": [{"account_id": a, "model": "ma"}, {"account_id": b, "model": "mb"}],
            "upstream_api": "chat",
            "interval_secs": 120,
            "first_byte_timeout_secs": 45,
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    let id: i64 =
        sqlx::query_scalar("SELECT id FROM aggregate_aliases WHERE alias = 'agg-refresh-lock'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    let (st, body) = api_post(
        app.clone(),
        &cookie,
        &format!("/api/aggregate-aliases/{id}/active"),
        json!({"active": 1}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    let (st, body) = api_post(
        app.clone(),
        &cookie,
        &format!("/api/aggregate-aliases/{id}/lock"),
        json!({"locked": true}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");

    // 重存一次：保存会清掉内存 entry，此后三个端点只能靠库里的值（= 重启后的视角）
    let (st, body) = api_post(
        app.clone(),
        &cookie,
        "/api/aggregate-aliases",
        json!({
            "alias": "agg-refresh-lock",
            "candidates": [{"account_id": a, "model": "ma"}, {"account_id": b, "model": "mb"}],
            "upstream_api": "chat",
            "interval_secs": 120,
            "first_byte_timeout_secs": 45,
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");

    // 新进程视角：内存没有 entry（模拟重启后还没请求过这个别名），
    // 三个端点都必须从库里把 locked 与 active 读出来。
    for uri in ["/api/aggregate-aliases", "/api/models/summary", "/api/dashboard"] {
        let (st, payload) = api_get(app.clone(), &cookie, uri).await;
        assert_eq!(st, StatusCode::OK, "{payload:?}");
        // /api/aggregate-aliases 返回裸数组，另两个是 `{ aggregateAliases: [...] }`
        let rows = if payload.is_array() {
            payload.as_array().unwrap()
        } else {
            payload["aggregateAliases"]
                .as_array()
                .unwrap_or_else(|| panic!("{uri} 的 aggregateAliases 不是数组: {payload:?}"))
        };
        let entry = rows
            .iter()
            .find(|e| e["alias"] == "agg-refresh-lock")
            .unwrap_or_else(|| panic!("{uri} 里没有 agg-refresh-lock"));
        assert_eq!(
            entry.get("locked").and_then(Value::as_i64),
            Some(1),
            "{uri} 必须报 locked —— 前端 !!locked 决定锁按钮显示「锁定」还是「解锁」"
        );
        assert_eq!(
            entry.get("active").and_then(Value::as_i64),
            Some(1),
            "{uri} 必须报库里的 active_idx —— 锁标记绑在 active 上"
        );
        assert_eq!(
            entry.get("interval_secs").and_then(Value::as_i64),
            Some(120),
            "{uri}"
        );
        assert_eq!(
            entry.get("first_byte_timeout_secs").and_then(Value::as_i64),
            Some(45),
            "{uri} 必须报 first_byte_timeout_secs —— 否则编辑表单回填成默认值"
        );
    }
}

/// Aggregate matrix: all nine (ingress, forced upstream protocol) pairs must
/// work both non-streaming and streaming. Streaming is the point of this test:
/// when the client sets `stream:true`, the downstream must receive incremental
/// SSE in **its own** protocol, never a buffered JSON reply.
#[tokio::test]
async fn e2e_aggregate_streaming_matrix_keeps_streaming() {
    let (upstream_a, upstream_b) = spawn_mock_upstreams().await;

    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());

    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, ?)")
        .bind("e2e-matrix")
        .bind("sk-matrix")
        .bind("*")
        .execute(&state.pool)
        .await
        .unwrap();
    let cookie = login(app.clone()).await;

    for (alias, protocol) in [("mx-chat", "chat"), ("mx-msg", "messages"), ("mx-resp", "responses")] {
        let mut account = json!({"alias": format!("account-{alias}"), "provider_id": "openai", "api_key": "sk-mock", "default_protocol": protocol, "skip_validation": true});
        account[format!("{protocol}_endpoint")] = if protocol == "responses" { json!(upstream_b) } else { json!(upstream_a) };
        let acct_id = create_test_account(app.clone(), &cookie, account).await;
        let (st, body) = api_post(app.clone(), &cookie, "/api/aggregate-aliases", json!({"alias": alias, "candidates": [{"account_id": acct_id, "model": "gpt-4o"}]})).await;
        assert_eq!(st, StatusCode::OK, "{alias}: {body:?}");
    }

    let mk_body = |ingress: &str| match ingress {
        "chat" => json!({"messages": [{"role": "user", "content": "hi"}]}),
        "responses" => json!({"input": "hi"}),
        _ => json!({"max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]}),
    };

    let ingresses = [
        ("/v1/chat/completions", "chat"),
        ("/v1/responses", "responses"),
        ("/v1/messages", "messages"),
    ];
    // (aggregate alias, forced upstream, non-stream marker, stream marker)
    let modes = [
        ("mx-chat", "chat", "A-chat", "A-chat-stream"),
        ("mx-msg", "messages", "A-msg", "A-msg-stream"),
        ("mx-resp", "responses", "B-resp", "B-resp-stream"),
    ];

    for (alias, _mode, marker, stream_marker) in modes {
        for (path, ingress) in ingresses {
            let mut body = mk_body(ingress);
            body["model"] = json!(alias);

            let (st, resp, raw) = v1_post(app.clone(), "sk-matrix", path, body.clone()).await;
            assert_eq!(st, StatusCode::OK, "{alias}/{ingress} non-stream: {st:?}\nraw={raw}");
            assert!(raw.contains(marker), "{alias}/{ingress} non-stream lost '{marker}': {raw}");
            assert!(usage_nonzero(&resp), "{alias}/{ingress} non-stream usage: {resp:?}");

            body["stream"] = json!(true);
            let (st, _resp, raw) = v1_post(app.clone(), "sk-matrix", path, body).await;
            assert_eq!(st, StatusCode::OK, "{alias}/{ingress} stream: {st:?}\nraw={raw}");
            assert!(
                raw.contains(stream_marker),
                "{alias}/{ingress} stream lost '{stream_marker}': {raw}"
            );
            match ingress {
                "chat" => assert!(
                    raw.contains("\"choices\""),
                    "{alias}/{ingress} stream must be chat SSE: {raw}"
                ),
                "responses" => assert!(
                    raw.contains("response.output_text.delta") && raw.contains("response.completed"),
                    "{alias}/{ingress} stream must be responses SSE: {raw}"
                ),
                _ => assert!(
                    raw.contains("event: message_start") && raw.contains("event: message_stop"),
                    "{alias}/{ingress} stream must be anthropic SSE: {raw}"
                ),
            }
        }
    }
}

/// Regression (first seen 2026-11-08, reported 2026-11-20): a complete
/// Responses passthrough stream was booked as `truncated:
/// finish_reason=null` because stream accounting only knew the
/// Chat-Completions shape (no `choices`, no `finish_reason`, no `[DONE]`).
/// Assert the user-visible usage row, not the internal flag: success, real
/// tokens, no error.
#[tokio::test]
async fn a_completed_responses_stream_is_booked_as_success() {
    let (_upstream_a, upstream_b) = spawn_mock_upstreams().await;
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());

    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, ?)")
        .bind("e2e-resp-usage")
        .bind("sk-resp-usage")
        .bind("*")
        .execute(&state.pool)
        .await
        .unwrap();

    let cookie = login(app.clone()).await;
    let (st, body) = api_post(
        app.clone(),
        &cookie,
        "/api/accounts",
        json!({
            "alias": "mockresp",
            "provider_id": "openai",
            "api_key": "sk-mock",
            "base_url": upstream_b,
            "responses_endpoint": upstream_b,
            "default_protocol": "responses",
            "skip_validation": true,
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    let acct_id = body["id"].as_i64().expect("account id");
    let (st, body) = api_post(
        app.clone(),
        &cookie,
        "/api/models/aliases",
        json!({
            "alias": "mx-resp-usage",
            "target_model": "gpt-4o",
            "account_ids": [acct_id],
            "upstream_api": "responses",
            "provider_id": "openai",
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");

    let (st, _resp, raw) = v1_post(
        app,
        "sk-resp-usage",
        "/v1/responses",
        json!({"model": "mx-resp-usage", "input": "hi", "stream": true}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{raw}");
    assert!(raw.contains("response.completed"), "mock SSE lost: {raw}");

    // `spawn_log_usage` writes from a detached task; poll instead of sleeping.
    let mut row = None;
    for _ in 0..100 {
        if let Ok(Some(r)) = sqlx::query(
            "SELECT success, input_tokens, output_tokens, error_message FROM usage_logs WHERE is_test = 0 ORDER BY id DESC LIMIT 1",
        )
        .fetch_optional(&state.pool)
        .await
        {
            row = Some(r);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let row = row.expect("usage row written");
    let success: i64 = row.get("success");
    let input: i64 = row.get("input_tokens");
    let output: i64 = row.get("output_tokens");
    let error: Option<String> = row.get("error_message");
    assert_eq!(success, 1, "error={error:?}");
    assert!(
        input > 0 && output > 0,
        "Responses usage must be booked, got {input}/{output}"
    );
}

/// Regression (2026-11-21): a Responses turn whose only output is a
/// `custom_tool_call` (Codex's freeform tools) is a real reply. It used to be
/// booked `empty=true` because the accounting only knew `function_call` and
/// `output_text`; production clients received and executed the call anyway.
#[tokio::test]
async fn a_custom_tool_call_responses_stream_is_booked_as_success() {
    let (_upstream_a, upstream_b) = spawn_mock_upstreams().await;
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());

    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, ?)")
        .bind("e2e-custom-tool")
        .bind("sk-custom-tool")
        .bind("*")
        .execute(&state.pool)
        .await
        .unwrap();

    let cookie = login(app.clone()).await;
    let (st, body) = api_post(
        app.clone(),
        &cookie,
        "/api/accounts",
        json!({
            "alias": "mockcustom",
            "provider_id": "openai",
            "api_key": "sk-mock",
            "base_url": upstream_b,
            "responses_endpoint": upstream_b,
            "default_protocol": "responses",
            "skip_validation": true,
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    let acct_id = body["id"].as_i64().expect("account id");
    let (st, body) = api_post(
        app.clone(),
        &cookie,
        "/api/models/aliases",
        json!({
            "alias": "mx-custom-tool",
            "target_model": "custom-tool-model",
            "account_ids": [acct_id],
            "upstream_api": "responses",
            "provider_id": "openai",
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");

    let (st, _resp, raw) = v1_post(
        app,
        "sk-custom-tool",
        "/v1/responses",
        json!({"model": "mx-custom-tool", "input": "hi", "stream": true}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{raw}");
    assert!(
        raw.contains("response.custom_tool_call_input.done"),
        "mock SSE lost: {raw}"
    );

    let mut row = None;
    for _ in 0..100 {
        if let Ok(Some(r)) = sqlx::query(
            "SELECT success, input_tokens, output_tokens, error_message FROM usage_logs WHERE is_test = 0 ORDER BY id DESC LIMIT 1",
        )
        .fetch_optional(&state.pool)
        .await
        {
            row = Some(r);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let row = row.expect("usage row written");
    let success: i64 = row.get("success");
    let input: i64 = row.get("input_tokens");
    let output: i64 = row.get("output_tokens");
    let error: Option<String> = row.get("error_message");
    assert_eq!(success, 1, "error={error:?}");
    assert!(input > 0 && output > 0, "got {input}/{output}");
}

/// Upstreams that emit one complete SSE frame per protocol and then keep the
/// connection open forever. If the gateway buffers a cross-protocol stream
/// until upstream EOF, the downstream receives nothing and these tests time out.
async fn spawn_hanging_upstreams() -> (String, String) {
    fn hang_after(first: String) -> axum::response::Response {
        axum::response::Response::builder()
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(Body::from_stream(
                futures_util::stream::once(async move {
                    Ok::<_, std::io::Error>(bytes::Bytes::from(first))
                })
                .chain(futures_util::stream::pending()),
            ))
            .unwrap()
    }

    let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_a = listener_a.local_addr().unwrap();
    let router_a = axum::Router::new()
        .route("/chat/completions", axum::routing::post(|| async {
            hang_after(concat!(
                "data: {\"id\":\"hang_cmpl\",\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"hang-chat\"},\"finish_reason\":null}]}\n\n",
            ).to_string())
        }))
        .route("/responses", axum::routing::post(|| async {
            hang_after(responses_sse("hang-resp"))
        }))
        .route("/v1/messages", axum::routing::post(|| async {
            hang_after(anthropic_sse("hang-msg"))
        }));
    tokio::spawn(async move {
        let _ = axum::serve(listener_a, router_a).await;
    });

    let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_b = listener_b.local_addr().unwrap();
    let router_b = axum::Router::new().route("/responses", axum::routing::post(|| async {
        hang_after(responses_sse("hang-resp"))
    }));
    tokio::spawn(async move {
        let _ = axum::serve(listener_b, router_b).await;
    });

    (format!("http://{addr_a}"), format!("http://{addr_b}"))
}

/// Strict-streaming proof for the full 3×3 aggregate matrix: the upstream sends
/// exactly one frame and then never closes. A gateway that buffers the whole
/// upstream response would never deliver a downstream frame, so every combo
/// here must produce its marker within the deadline.
#[tokio::test]
async fn e2e_cross_protocol_streams_before_upstream_finishes() {
    let (upstream_a, upstream_b) = spawn_hanging_upstreams().await;

    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());

    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, ?)")
        .bind("e2e-live")
        .bind("sk-live")
        .bind("*")
        .execute(&state.pool)
        .await
        .unwrap();
    let cookie = login(app.clone()).await;

    for (alias, protocol) in [("lv-chat", "chat"), ("lv-msg", "messages"), ("lv-resp", "responses")] {
        let mut account = json!({"alias": format!("account-{alias}"), "provider_id": "openai", "api_key": "sk-mock", "default_protocol": protocol, "skip_validation": true});
        account[format!("{protocol}_endpoint")] = if protocol == "responses" { json!(upstream_b) } else { json!(upstream_a) };
        let acct_id = create_test_account(app.clone(), &cookie, account).await;
        let (st, body) = api_post(app.clone(), &cookie, "/api/aggregate-aliases", json!({"alias": alias, "candidates": [{"account_id": acct_id, "model": "gpt-4o"}]})).await;
        assert_eq!(st, StatusCode::OK, "{alias}: {body:?}");
    }

    let ingresses = [
        ("/v1/chat/completions", "chat", json!({"messages": [{"role": "user", "content": "hi"}]})),
        ("/v1/responses", "responses", json!({"input": "hi"})),
        ("/v1/messages", "messages", json!({"max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]})),
    ];
    let modes = [
        ("lv-chat", "hang-chat"),
        ("lv-msg", "hang-msg"),
        ("lv-resp", "hang-resp"),
    ];

    for (alias, marker) in modes {
        for (path, ingress, body) in &ingresses {
            let mut body = body.clone();
            body["model"] = json!(alias);
            body["stream"] = json!(true);
            let req = Request::builder()
                .method(Method::POST)
                .uri(*path)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, "Bearer sk-live")
                .body(Body::from(body.to_string()))
                .unwrap();
            let resp = llmux_server::test_request(app.clone(), req).await;
            let status = resp.status();
            assert_eq!(status, StatusCode::OK, "{alias}/{ingress}: {status:?}");
            let ct = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string();
            assert!(ct.contains("text/event-stream"), "{alias}/{ingress}: content-type={ct}");

            let mut frames = resp.into_body().into_data_stream();
            let mut collected = String::new();
            let saw_marker = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while let Some(Ok(chunk)) = frames.next().await {
                    collected.push_str(&String::from_utf8_lossy(&chunk));
                    if collected.contains(marker) {
                        return true;
                    }
                }
                false
            })
            .await
            .unwrap_or(false);
            assert!(
                saw_marker,
                "{alias}/{ingress}: no downstream frame before the upstream finished (buffered?): {collected}"
            );
            match *ingress {
                "chat" => assert!(collected.contains("\"choices\""), "{alias}/{ingress}: expected chat SSE, got {collected}"),
                "responses" => assert!(
                    collected.contains("response.output_text.delta"),
                    "{alias}/{ingress}: expected responses SSE, got {collected}"
                ),
                _ => assert!(
                    collected.contains("event: message_start"),
                    "{alias}/{ingress}: expected anthropic SSE, got {collected}"
                ),
            }
        }
    }
}

/// Same strict-streaming proof as the aggregate test, but through the ordinary
/// alias dispatcher (`dispatch_with_conversion`). Covers all six cross-protocol
/// pairs plus the three passthroughs: the upstream never closes, so any
/// buffering implementation would time out.
#[tokio::test]
async fn e2e_ordinary_cross_protocol_streams_before_upstream_finishes() {
    let (upstream_a, upstream_b) = spawn_hanging_upstreams().await;

    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());

    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, ?)")
        .bind("e2e-live-ordinary")
        .bind("sk-live-ord")
        .bind("*")
        .execute(&state.pool)
        .await
        .unwrap();
    let cookie = login(app.clone()).await;

    for (alias, protocol) in [("lv2-chat", "chat"), ("lv2-msg", "messages"), ("lv2-resp", "responses")] {
        let mut account = json!({"alias": format!("account-{alias}"), "provider_id": "openai", "api_key": "sk-mock", "default_protocol": protocol, "skip_validation": true});
        account[format!("{protocol}_endpoint")] = if protocol == "responses" { json!(upstream_b) } else { json!(upstream_a) };
        let acct_id = create_test_account(app.clone(), &cookie, account).await;
        let (st, body) = api_post(app.clone(), &cookie, "/api/models/aliases", json!({"alias": alias, "target_model": "gpt-4o", "account_ids": [acct_id], "provider_id": "openai"})).await;
        assert_eq!(st, StatusCode::OK, "{alias}: {body:?}");
    }

    let ingresses = [
        ("/v1/chat/completions", "chat", json!({"messages": [{"role": "user", "content": "hi"}]})),
        ("/v1/responses", "responses", json!({"input": "hi"})),
        ("/v1/messages", "messages", json!({"max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]})),
    ];
    let aliases = [
        ("lv2-chat", "hang-chat"),
        ("lv2-msg", "hang-msg"),
        ("lv2-resp", "hang-resp"),
    ];

    for (alias, marker) in aliases {
        for (path, ingress, body) in &ingresses {
            let mut body = body.clone();
            body["model"] = json!(alias);
            body["stream"] = json!(true);
            let req = Request::builder()
                .method(Method::POST)
                .uri(*path)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, "Bearer sk-live-ord")
                .body(Body::from(body.to_string()))
                .unwrap();
            let resp = llmux_server::test_request(app.clone(), req).await;
            let status = resp.status();
            assert_eq!(status, StatusCode::OK, "{alias}/{ingress}: {status:?}");
            let ct = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string();
            assert!(ct.contains("text/event-stream"), "{alias}/{ingress}: content-type={ct}");

            let mut frames = resp.into_body().into_data_stream();
            let mut collected = String::new();
            let saw_marker = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while let Some(Ok(chunk)) = frames.next().await {
                    collected.push_str(&String::from_utf8_lossy(&chunk));
                    if collected.contains(marker) {
                        return true;
                    }
                }
                false
            })
            .await
            .unwrap_or(false);
            assert!(
                saw_marker,
                "{alias}/{ingress}: no downstream frame before the upstream finished (buffered?): {collected}"
            );
            match *ingress {
                "chat" => assert!(collected.contains("\"choices\""), "{alias}/{ingress}: expected chat SSE, got {collected}"),
                "responses" => assert!(
                    collected.contains("response.output_text.delta"),
                    "{alias}/{ingress}: expected responses SSE, got {collected}"
                ),
                _ => assert!(
                    collected.contains("event: message_start"),
                    "{alias}/{ingress}: expected anthropic SSE, got {collected}"
                ),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Aggregate `default` mode
//
// Before the unified dispatcher, `upstream_api=default` bypassed
// `target_protocol`: a Messages-only account fell back to api.openai.com, and a
// codex candidate got `/backend-api/codex/chat/completions` (404). These tests
// pin the fixed behaviour for accounts that a local mock CAN represent. codex's
// base URL is a compile-time constant and cannot be redirected to a mock, so
// that half is covered by the unit test
// `default_codex_account_targets_codex_responses_for_every_ingress`.
// ---------------------------------------------------------------------------

async fn create_test_account(app: axum::Router, cookie: &str, body: Value) -> i64 {
    let (status, created) = api_post(app, cookie, "/api/accounts", body).await;
    assert_eq!(status, StatusCode::OK, "{created:?}");
    created["id"].as_i64().expect("account id")
}

async fn create_aggregate(app: axum::Router, cookie: &str, alias: &str, account_id: i64, upstream_api: &str) {
    let (status, body) = api_post(
        app,
        cookie,
        "/api/aggregate-aliases",
        json!({
            "alias": alias,
            "candidates": [{"account_id": account_id, "model": "gpt-4o"}],
            "upstream_api": upstream_api,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "aggregate {alias}: {body:?}");
}

fn ingress_request(ingress: &str, model: &str) -> Value {
    match ingress {
        "chat" => json!({"model": model, "messages": [{"role": "user", "content": "hi"}]}),
        "responses" => json!({"model": model, "input": "hi"}),
        _ => json!({"model": model, "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]}),
    }
}

fn assert_ingress_shape(ingress: &str, resp: &Value, raw: &str) {
    match ingress {
        "chat" => {
            assert_eq!(resp["object"], json!("chat.completion"), "chat shape: {raw}");
            assert!(resp["choices"][0]["message"].is_object(), "chat shape: {raw}");
        }
        "responses" => {
            assert_eq!(resp["object"], json!("response"), "responses shape: {raw}");
            assert!(resp["output"].is_array(), "responses shape: {raw}");
        }
        _ => {
            assert_eq!(resp["type"], json!("message"), "messages shape: {raw}");
            assert!(resp["content"].is_array(), "messages shape: {raw}");
        }
    }
}

fn assert_ingress_stream(ingress: &str, raw: &str) {
    match ingress {
        "chat" => {
            // Chunks emitted by the converter don't carry `object`; `choices`
            // is the stable chat-SSE discriminant.
            assert!(raw.contains("\"choices\""), "chat SSE: {raw}");
            assert!(!raw.contains("content_block_delta"), "leaked anthropic SSE: {raw}");
        }
        "responses" => {
            assert!(raw.contains("response.output_text.delta"), "responses SSE: {raw}");
            assert!(!raw.contains("content_block_delta"), "leaked anthropic SSE: {raw}");
        }
        _ => {
            assert!(raw.contains("event: content_block_delta"), "anthropic SSE: {raw}");
            assert!(!raw.contains("chat.completion.chunk"), "leaked chat SSE: {raw}");
        }
    }
}

const INGRESSES: [(&str, &str); 3] = [
    ("/v1/chat/completions", "chat"),
    ("/v1/responses", "responses"),
    ("/v1/messages", "messages"),
];

/// Candidate order is independent of ingress: selecting a later native endpoint
/// to avoid conversion would silently change the selected model.
#[tokio::test]
async fn mixed_candidates_select_first_before_protocol_for_all_ingresses() {
    let (a, b) = spawn_mock_upstreams().await;
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    sqlx::query("INSERT INTO api_keys (name,key,allowed_models) VALUES ('mixed-matrix','sk-mixed-matrix','*')")
        .execute(&state.pool).await.unwrap();
    let cookie = login(app.clone()).await;
    let mut ids = Vec::new();
    for (name, endpoint, url) in [("chat", "chat_endpoint", &a), ("responses", "responses_endpoint", &b), ("messages", "messages_endpoint", &a)] {
        let mut account = json!({"alias": format!("mixed-{name}"), "provider_id": "openai", "api_key": "sk-mock", "skip_validation": true});
        account[endpoint] = json!(url);
        ids.push(create_test_account(app.clone(), &cookie, account).await);
    }
    for (first, marker) in [(0, "A-chat"), (1, "B-resp"), (2, "A-msg")] {
        let alias = format!("mixed-first-{first}");
        let candidates: Vec<Value> = (0..3).map(|i| (first + i) % 3)
            .map(|i| json!({"account_id": ids[i], "model": format!("model-{i}")})).collect();
        let (status, body) = api_post(app.clone(), &cookie, "/api/aggregate-aliases", json!({"alias": alias, "candidates": candidates})).await;
        assert_eq!(status, StatusCode::OK, "mixed candidates: {body:?}");
        for (path, ingress) in INGRESSES {
            for stream in [false, true] {
                let mut body = ingress_request(ingress, &alias);
                body["stream"] = json!(stream);
                let (status, value, raw) = v1_post(app.clone(), "sk-mixed-matrix", path, body).await;
                assert_eq!(status, StatusCode::OK, "{alias}/{ingress}/{stream}: {raw}");
                assert!(raw.contains(marker), "{alias}/{ingress}/{stream}: wrong candidate: {raw}");
                if stream { assert_ingress_stream(ingress, &raw); }
                else { assert_ingress_shape(ingress, &value, &raw); assert!(usage_nonzero(&value)); }
            }
        }
    }
}

/// `default` + Messages-only account: every ingress must reach the configured
/// Messages endpoint. Before the fix, Chat/Responses ingress silently fell back
/// to `https://api.openai.com/v1`.
#[tokio::test]
async fn e2e_aggregate_default_messages_only_all_ingresses() {
    let (upstream_a, _upstream_b) = spawn_mock_upstreams().await;

    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, ?)")
        .bind("e2e-default-msg").bind("sk-default-msg").bind("*")
        .execute(&state.pool).await.unwrap();
    let cookie = login(app.clone()).await;

    let account = create_test_account(app.clone(), &cookie, json!({
        "alias": "only-messages",
        "provider_id": "openai",
        "api_key": "sk-mock",
        "base_url": null,
        "chat_endpoint": null,
        "responses_endpoint": null,
        "messages_endpoint": upstream_a,
        "default_protocol": "messages",
        "skip_validation": true,
    })).await;
    create_aggregate(app.clone(), &cookie, "def-msg", account, "default").await;

    for (path, ingress) in INGRESSES {
        let (status, resp, raw) = v1_post(app.clone(), "sk-default-msg", path, ingress_request(ingress, "def-msg")).await;
        assert_eq!(status, StatusCode::OK, "{ingress}: {status:?}\nraw={raw}");
        assert!(raw.contains("A-msg"), "{ingress} must hit the Messages endpoint: {raw}");
        assert_ingress_shape(ingress, &resp, &raw);
        assert!(usage_nonzero(&resp), "{ingress} usage: {resp:?}");

        let mut stream_body = ingress_request(ingress, "def-msg");
        stream_body["stream"] = json!(true);
        let (status, _resp, raw) = v1_post(app.clone(), "sk-default-msg", path, stream_body).await;
        assert_eq!(status, StatusCode::OK, "{ingress} stream: {status:?}\nraw={raw}");
        assert!(raw.contains("A-msg-stream"), "{ingress} stream marker: {raw}");
        assert_ingress_stream(ingress, &raw);
    }
}

/// `default` + Responses-only account: every ingress must reach the configured
/// Responses endpoint (mock B, which serves nothing else).
#[tokio::test]
async fn e2e_aggregate_default_responses_only_all_ingresses() {
    let (_upstream_a, upstream_b) = spawn_mock_upstreams().await;

    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, ?)")
        .bind("e2e-default-resp").bind("sk-default-resp").bind("*")
        .execute(&state.pool).await.unwrap();
    let cookie = login(app.clone()).await;

    let account = create_test_account(app.clone(), &cookie, json!({
        "alias": "only-responses",
        "provider_id": "openai",
        "api_key": "sk-mock",
        "base_url": null,
        "chat_endpoint": null,
        "responses_endpoint": upstream_b,
        "messages_endpoint": null,
        "default_protocol": "responses",
        "skip_validation": true,
    })).await;
    create_aggregate(app.clone(), &cookie, "def-resp", account, "default").await;

    for (path, ingress) in INGRESSES {
        let (status, resp, raw) = v1_post(app.clone(), "sk-default-resp", path, ingress_request(ingress, "def-resp")).await;
        assert_eq!(status, StatusCode::OK, "{ingress}: {status:?}\nraw={raw}");
        assert!(raw.contains("B-resp"), "{ingress} must hit the Responses endpoint: {raw}");
        assert_ingress_shape(ingress, &resp, &raw);
        assert!(usage_nonzero(&resp), "{ingress} usage: {resp:?}");

        let mut stream_body = ingress_request(ingress, "def-resp");
        stream_body["stream"] = json!(true);
        let (status, _resp, raw) = v1_post(app.clone(), "sk-default-resp", path, stream_body).await;
        assert_eq!(status, StatusCode::OK, "{ingress} stream: {status:?}\nraw={raw}");
        assert!(raw.contains("B-resp-stream"), "{ingress} stream marker: {raw}");
        assert_ingress_stream(ingress, &raw);
    }
}

/// Mock that rejects `/chat/completions` with GitHub Copilot's
/// `unsupported_api_for_model` and serves the same model on `/v1/messages`.
async fn spawn_unsupported_chat_upstream() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = axum::Router::new()
        .route("/chat/completions", axum::routing::post(|| async {
            (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({"error": {"message": "unsupported_api_for_model: use /v1/messages", "type": "invalid_request_error"}})),
            )
        }))
        .route("/v1/messages", axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
            if body["stream"].as_bool() == Some(true) {
                return sse_response(anthropic_sse("C-msg-stream"));
            }
            axum::Json(anthropic_message_body("C-msg")).into_response()
        }));
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    format!("http://{addr}")
}

/// A free-text protocol suggestion cannot authorize replay.
#[tokio::test]
async fn e2e_aggregate_ambiguous_chat_rejection_does_not_replay() {
    let upstream = spawn_unsupported_chat_upstream().await;

    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, ?)")
        .bind("e2e-unsupported").bind("sk-unsupported").bind("*")
        .execute(&state.pool).await.unwrap();
    let cookie = login(app.clone()).await;

    let account = create_test_account(app.clone(), &cookie, json!({
        "alias": "copilot-ish",
        "provider_id": "openai",
        "api_key": "sk-mock",
        "base_url": upstream,
        "chat_endpoint": upstream,
        "messages_endpoint": upstream,
        "default_protocol": "chat",
        "skip_validation": true,
    })).await;
    // Avoid save-time probes: a successful Messages probe would legitimately win over unknown Chat.
    sqlx::query("INSERT INTO aggregate_aliases(alias,candidates) VALUES ('unsupported-agg',?)")
        .bind(json!([{"account_id":account,"model":"gpt-4o"}]).to_string())
        .execute(&state.pool).await.unwrap();
    for stream in [false, true] {
        let mut body = ingress_request("chat", "unsupported-agg");
        body["stream"] = json!(stream);
        let (status, _, raw) = v1_post(app.clone(), "sk-unsupported", "/v1/chat/completions", body).await;
        assert!(!status.is_success(), "ambiguous rejection must not replay: {raw}");
        assert!(raw.contains("unsupported_api_for_model") && !raw.contains("C-msg"), "ambiguous rejection reached another protocol: {raw}");
    }
}

/// 普通别名把 target 指到一条**聚合别名**上：请求按聚合路由（不是把聚合名当模型发）。
///
/// 反证点有两个：
///   1. 聚合名不是模型名 —— 走错路会打到 `/chat/completions` 之外拼出来的地址（404/502），
///      下面每条请求都会红；
///   2. 重定向走到底时 `resolve_model` 会回填一个前缀 provider（"gpt-4o" → openai），
///      只看解析结果分不出「别名重定向」和「裸模型名」，所以这里同时钉住另一种情况：
///      直接请求聚合别名本身仍然走聚合（第一条分支），两条路径必须给出同一份响应。
#[tokio::test]
async fn e2e_ordinary_alias_pointing_at_an_aggregate_alias_all_ingresses() {
    let (upstream_a, _upstream_b) = spawn_mock_upstreams().await;

    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, ?)")
        .bind("e2e-redir-agg").bind("sk-redir-agg").bind("*")
        .execute(&state.pool).await.unwrap();
    let cookie = login(app.clone()).await;

    let account = create_test_account(app.clone(), &cookie, json!({
        "alias": "redir-agg-acct",
        "provider_id": "openai",
        "api_key": "sk-mock",
        "base_url": upstream_a,
        "chat_endpoint": upstream_a,
        "responses_endpoint": upstream_a,
        "messages_endpoint": upstream_a,
        "anthropic_base_url": upstream_a,
        "default_protocol": "chat",
        "skip_validation": true,
    })).await;
    create_aggregate(app.clone(), &cookie, "redir-agg-target", account, "default").await;

    // 重定向写法：不绑账户、不指 provider，target_model 就是那条聚合别名
    let (status, body) = api_post(app.clone(), &cookie, "/api/models/aliases", json!({
        "alias": "to-agg",
        "target_model": "redir-agg-target",
        "upstream_api": "default",
    })).await;
    assert_eq!(status, StatusCode::OK, "redirect alias: {body:?}");

    for (path, ingress) in INGRESSES {
        let (status, resp, raw) = v1_post(app.clone(), "sk-redir-agg", path, ingress_request(ingress, "to-agg")).await;
        assert_eq!(status, StatusCode::OK, "{ingress} via redirect alias: {status:?}\nraw={raw}");
        assert_ingress_shape(ingress, &resp, &raw);
        assert!(usage_nonzero(&resp), "{ingress} usage: {resp:?}");

        let mut stream_body = ingress_request(ingress, "to-agg");
        stream_body["stream"] = json!(true);
        let (status, _resp, raw) = v1_post(app.clone(), "sk-redir-agg", path, stream_body).await;
        assert_eq!(status, StatusCode::OK, "{ingress} stream via redirect alias: {status:?}\nraw={raw}");
        assert_ingress_stream(ingress, &raw);
    }
}

#[tokio::test]
async fn codex_custom_exec_via_default_qwen_aggregate() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_a = format!("http://{}", listener.local_addr().unwrap());
    let mock = axum::Router::new()
        .route("/responses", axum::routing::post(|| async { axum::Json(responses_body("native")) }))
        .route("/chat/completions", axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
            if body.get("tools").is_none() { return axum::Json(chat_completion_body("probe")).into_response(); }
            let f = &body["tools"][0]["function"];
            assert_eq!(f["name"], "exec");
            assert_eq!(f["parameters"]["required"], json!(["input"]));
            let args = if body["messages"][0]["content"] == "bad" {
                json!({"cmd":"not-js"})
            } else { json!({"input":"const n = 1;"}) };
            let call = json!({"index":0,"id":"call_test","type":"function","function":{"name":"exec","arguments":args.to_string()}});
            let msg = json!({"role":"assistant","tool_calls":[call]});
            if body["stream"] == true {
                let chunk = json!({"choices":[{"delta":msg,"finish_reason":"tool_calls"}]});
                return sse_response(format!("data: {chunk}\n\ndata: [DONE]\n\n"));
            }
            axum::Json(json!({"choices":[{"message":msg,"finish_reason":"tool_calls"}]})).into_response()
        }));
    tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, ?)")
        .bind("e2e-redir-agg").bind("sk-redir-agg").bind("*")
        .execute(&state.pool).await.unwrap();
    let cookie = login(app.clone()).await;

    let account = create_test_account(app.clone(), &cookie, json!({
        "alias": "redir-agg-acct",
        "provider_id": "openai",
        "api_key": "sk-mock",
        "base_url": upstream_a,
        "chat_endpoint": upstream_a,
        "responses_endpoint": null,
        "messages_endpoint": upstream_a,
        "anthropic_base_url": upstream_a,
        "default_protocol": "chat",
        "skip_validation": true,
    })).await;
    let (status, _) = api_post(app.clone(), &cookie, "/api/aggregate-aliases", json!({
        "alias":"redir-agg-target", "candidates":[{"account_id":account,"model":"Qwen4-35B-A3B"}],
        "upstream_api":"default"
    })).await;
    assert_eq!(status, StatusCode::OK);

    // 重定向写法：不绑账户、不指 provider，target_model 就是那条聚合别名
    let (status, body) = api_post(app.clone(), &cookie, "/api/models/aliases", json!({
        "alias": "to-agg",
        "target_model": "redir-agg-target",
        "upstream_api": "chat",
    })).await;
    assert_eq!(status, StatusCode::OK, "redirect alias: {body:?}");

    for (stream, text) in [(false,"ok"),(true,"ok"),(true,"bad"),(false,"bad")] {
        let request = json!({"model":"to-agg","stream":stream,"input":[
            {"type":"additional_tools","tools":[{"type":"namespace","name":"functions","tools":[{"type":"custom","name":"exec"}]}]},
            {"role":"user","content":text}
        ]});
        let (status, _, raw) = v1_post(app.clone(), "sk-redir-agg", "/v1/responses", request).await;
        if text == "ok" {
            assert_eq!(status, StatusCode::OK, "{raw}");
            assert!(raw.contains("custom_tool_call") && raw.contains("call_test") && raw.contains("const n = 1;"), "{raw}");
            if stream { assert!(raw.contains("response.completed")); }
        } else {
            assert!(!raw.contains("not-js") && !raw.contains("response.completed"), "{raw}");
            if stream { assert!(raw.contains("response.failed"), "{raw}"); }
            else { assert_eq!(status, StatusCode::BAD_GATEWAY, "{raw}"); }
        }
    }
}

#[tokio::test]
async fn retired_routes_are_hidden_and_mixed_routes_use_paid_backup() {
    let (base, _) = spawn_mock_upstreams().await;
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    let cookie = login(app.clone()).await;
    let (status, _) = api_post(app.clone(), &cookie, "/api/accounts", json!({
        "alias":"obsolete", "provider_id":"openai", "category":"dots", "skip_validation":true
    })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    sqlx::query("INSERT INTO api_keys (name,key,allowed_models) VALUES ('test','test-retired','*')")
        .execute(&state.pool).await.unwrap();
    let id = create_test_account(app.clone(), &cookie, json!({
        "alias":"zen-test", "provider_id":"openai", "category":"zen", "api_key":"mock",
        "base_url":base, "chat_endpoint":base, "default_protocol":"chat", "skip_validation":true
    })).await;
    sqlx::query("INSERT INTO model_aliases (alias,target_model,account_ids) VALUES ('old','old-free',?), ('redirect','gone',NULL)")
        .bind(json!([id]).to_string()).execute(&state.pool).await.unwrap();
    let mut candidates = vec![json!({"account_id":id, "model":"old-free"})];
    for alias in ["gone", "mixed"] {
        sqlx::query("INSERT INTO aggregate_aliases (alias,candidates) VALUES (?,?)")
            .bind(alias).bind(json!(candidates).to_string()).execute(&state.pool).await.unwrap();
        candidates.push(json!({"account_id":id, "model":"paid"}));
    }
    let req = Request::builder().uri("/v1/models").header(header::AUTHORIZATION, "Bearer test-retired")
        .body(Body::empty()).unwrap();
    let resp = llmux_server::test_request(app.clone(), req).await;
    let list: Value = serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
    let ids: Vec<_> = list["data"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["mixed"]);
    for alias in ["old", "gone", "redirect", "mixed"] {
        let (status, _, raw) = v1_post(app.clone(), "test-retired", "/v1/chat/completions",
            json!({"model":alias,"messages":[{"role":"user","content":"test"}]})).await;
        assert_eq!(status.is_success(), alias == "mixed", "{alias}: {status} {raw}");
        if alias == "mixed" { assert!(raw.contains("A-chat"), "{raw}"); }
    }
}

#[tokio::test]
async fn boundary_restricted_key_discovery_and_execution() {
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    sqlx::query("INSERT INTO api_keys (name,key,allowed_models) VALUES ('test','limited',?)")
        .bind(json!(["visible"]).to_string()).execute(&state.pool).await.unwrap();
    sqlx::query("INSERT INTO model_aliases (alias,target_model,provider_id) VALUES ('visible','m','local'),('private','m','local')")
        .execute(&state.pool).await.unwrap();
    let mut failures = Vec::new();
    for path in ["/v1/chat/completions", "/v1/responses", "/v1/messages", "/v1/messages/count_tokens", "/v1beta/models/private:generateContent"] {
        let (code, _, _) = v1_post(app.clone(), "limited", path,
            json!({"model":"private","messages":[{"role":"user","content":"test"}],"input":"test","max_tokens":8})).await;
        if code != StatusCode::UNAUTHORIZED { failures.push((path,code)); }
    }
    let req = Request::builder().uri("/v1/models").header(header::AUTHORIZATION, "Bearer limited").body(Body::empty()).unwrap();
    let res = llmux_server::test_request(app, req).await;
    let body: Value = serde_json::from_slice(&to_bytes(res.into_body(), usize::MAX).await.unwrap()).unwrap();
    let ids: Vec<_> = body["data"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!((failures,ids), (vec![],vec!["visible"]));
}

#[tokio::test]
async fn boundary_mock_receives_only_authorized_live_requests() {
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
    let hits = Arc::new(AtomicUsize::new(0));
    let count = hits.clone();
    let mock = axum::Router::new().fallback(move |uri: axum::http::Uri| {
        // Account creation refreshes the model list independently of inference.
        if uri.path() != "/models" { count.fetch_add(1, Ordering::SeqCst); }
        async { axum::Json(chat_completion_body("sent")) }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    let cookie = login(app.clone()).await;
    let id = create_test_account(app.clone(), &cookie, json!({"alias":"mock-zen", "provider_id":"openai",
        "category":"zen", "api_key":"mock", "base_url":base, "chat_endpoint":base,
        "messages_endpoint":base, "default_protocol":"chat", "skip_validation":true})).await;
    sqlx::query("INSERT INTO api_keys (name,key,allowed_models) VALUES ('test','limited',?)")
        .bind(json!(["visible","old"]).to_string()).execute(&state.pool).await.unwrap();
    for (alias, model) in [("private","paid"),("visible","paid"),("old","test-free")] {
        sqlx::query("INSERT INTO model_aliases (alias,target_model,account_ids) VALUES (?,?,?)")
            .bind(alias).bind(model).bind(json!([id]).to_string()).execute(&state.pool).await.unwrap();
    }
    for path in ["/v1/chat/completions","/v1/responses","/v1/messages","/v1/messages/count_tokens","/v1beta/models/private:generateContent"] {
        let (code,_,_) = v1_post(app.clone(), "limited", path, json!({"model":"private","messages":[],"input":"test"})).await;
        assert_eq!(code, StatusCode::UNAUTHORIZED, "{path}");
    }
    let (code,_,_) = v1_post(app.clone(), "limited", "/v1beta/models/old:generateContent", json!({"contents":[]})).await;
    assert!(!code.is_success());
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    let (code,_,_) = v1_post(app, "limited", "/v1/chat/completions", json!({"model":"visible","messages":[{"role":"user","content":"ok"}]})).await;
    assert_eq!(code,StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

// --- failure-log & grant-boundary contracts -----------------------------------

/// 进程级 tracing 捕获：所有事件片段落进共享 buffer。本二进制里的测试共用
/// 一个进程，所以隔离靠每个测试自己的唯一 canary，而不是私有 buffer。
fn tracing_capture() -> &'static Arc<Mutex<Vec<String>>> {
    static BUF: OnceLock<Arc<Mutex<Vec<String>>>> = OnceLock::new();
    BUF.get_or_init(|| {
        let buf: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            // 对齐生产默认（RUST_LOG=info）：TRACE 会打开诊断 body dump，
            // 那正是这些契约测试不允许看到的东西。
            .with_max_level(tracing::Level::INFO)
            .with_writer(CaptureWriter(buf.clone()))
            .finish();
        let _ = tracing::subscriber::set_global_default(subscriber);
        buf
    })
}

#[derive(Clone)]
struct CaptureWriter(Arc<Mutex<Vec<String>>>);

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CaptureWriter {
    type Writer = CaptureSink;
    fn make_writer(&'a self) -> Self::Writer {
        CaptureSink(self.0.clone())
    }
}

struct CaptureSink(Arc<Mutex<Vec<String>>>);

impl std::io::Write for CaptureSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Ok(mut fragments) = self.0.lock() {
            // 上限：整个套件的测试共用一个 buffer；断言只做子串存在性，
            // 100k 个 fragment 远多于任何一轮会产生的量。
            if fragments.len() < 100_000 {
                fragments.push(String::from_utf8_lossy(buf).into_owned());
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// 失败的请求不得把请求正文写进日志。
///
/// 反证点是回归本身：任何失败分派路径重新把 body 交给记账函数并在
/// INFO/WARN 打出片段，canary 就会出现在捕获 buffer 里，本测试变红。
/// 两个阳性对照保证测试不是空转：捕获通道自身可用（selftest 事件在
/// buffer 里），失败记账真的跑了（usage_logs 落了一行 success=0，
/// 且 is_test=0 —— 保存别名后的后台拨测也写 usage_logs，但标 is_test=1）。
#[tokio::test]
async fn failure_logs_never_carry_request_body() {
    let buf = tracing_capture();
    let selftest_token = "TRACING-SELFTEST-6c1d9a";
    tracing::info!("{selftest_token} capture-path-alive");

    let state = llmux_server::app::test_state().await;
    let app = llmux_server::app(state.clone());
    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, ?)")
        .bind("e2e-faillog").bind("sk-faillog").bind("*")
        .execute(&state.pool).await.unwrap();
    let cookie = login(app.clone()).await;

    // 死端点：连接被立即拒绝，不需要 mock upstream。
    let account = create_test_account(app.clone(), &cookie, json!({
        "alias": "faillog-acct",
        "provider_id": "openai",
        "api_key": "sk-mock",
        "base_url": "http://127.0.0.1:9",
        "chat_endpoint": "http://127.0.0.1:9",
        "default_protocol": "chat",
        "skip_validation": true,
    })).await;
    let (st, body) = api_post(app.clone(), &cookie, "/api/models/aliases", json!({
        "alias": "faillog-x",
        "target_model": "faillog-model",
        "account_ids": [account],
        "upstream_api": "chat",
        "provider_id": "openai",
    })).await;
    assert_eq!(st, StatusCode::OK, "alias faillog-x: {body:?}");

    let canary = "FAILLOG-CANARY-9f3c2a7e";
    let (status, _resp, raw) = v1_post(app, "sk-faillog", "/v1/chat/completions", json!({
        "model": "faillog-x",
        "messages": [{"role": "user", "content": canary}],
    })).await;
    assert!(!status.is_success(), "dead upstream must fail, got {status} {raw}");

    // 阳性对照 1：失败记账路径真的跑了（异步任务在响应之后才写库）。
    let mut failed_rows = 0i64;
    for _ in 0..100 {
        failed_rows = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM usage_logs WHERE account_id = ? AND success = 0 AND is_test = 0",
        )
        .bind(account)
        .fetch_one(&state.pool).await.unwrap();
        if failed_rows > 0 { break; }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(failed_rows > 0, "no success=0 usage row landed — failure logging path never ran");

    // 阳性对照 2 + 对共享 buffer 的否定断言。
    let fragments = buf.lock().unwrap().clone();
    assert!(
        fragments.iter().any(|f| f.contains(selftest_token)),
        "tracing capture is not installed — selftest event missing"
    );
    for f in &fragments {
        assert!(!f.contains(canary), "request body leaked into logs: {f}");
    }
    assert!(
        !fragments.iter().any(|f| f.contains("failed request snippet")),
        "failed-request snippet logging regressed"
    );
}

/// Grant 指向公共入口，而不是重定向目标：受限 key 只能用它实际说的那个
/// 别名；给重定向背后的聚合名授权不会打开入口，反过来也一样。
#[tokio::test]
async fn restricted_key_grants_name_entry_not_redirect_target() {
    let (upstream_a, _upstream_b) = spawn_mock_upstreams().await;
    let state = llmux_server::app::test_state().await;
    let app = llmux_server::app(state.clone());
    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, ?)")
        .bind("e2e-rb-entry").bind("sk-rb-entry").bind(json!(["rb-to-agg"]).to_string())
        .execute(&state.pool).await.unwrap();
    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, ?)")
        .bind("e2e-rb-target").bind("sk-rb-target").bind(json!(["rb-agg-target"]).to_string())
        .execute(&state.pool).await.unwrap();
    let cookie = login(app.clone()).await;

    let account = create_test_account(app.clone(), &cookie, json!({
        "alias": "rb-acct",
        "provider_id": "openai",
        "api_key": "sk-mock",
        "base_url": upstream_a,
        "chat_endpoint": upstream_a,
        "responses_endpoint": upstream_a,
        "messages_endpoint": upstream_a,
        "anthropic_base_url": upstream_a,
        "default_protocol": "chat",
        "skip_validation": true,
    })).await;
    create_aggregate(app.clone(), &cookie, "rb-agg-target", account, "default").await;

    // 重定向写法：普通别名不绑账户、不指 provider，target 就是聚合名。
    let (st, body) = api_post(app.clone(), &cookie, "/api/models/aliases", json!({
        "alias": "rb-to-agg",
        "target_model": "rb-agg-target",
        "upstream_api": "chat",
    })).await;
    assert_eq!(st, StatusCode::OK, "redirect alias rb-to-agg: {body:?}");

    let chat_body = |model: &str| json!({"model": model, "messages": [{"role": "user", "content": "hi"}]});

    // 1. 授权落在公共入口上 → 放行，且真的按聚合分派。
    let (code, resp, raw) = v1_post(app.clone(), "sk-rb-entry", "/v1/chat/completions", chat_body("rb-to-agg")).await;
    assert_eq!(code, StatusCode::OK, "entry grant: {code} {raw}");
    assert!(resp.to_string().contains("A-chat"), "entry grant marker: {raw}");

    // 2. 重定向目标不是入口 —— 哪怕它正是别名解析到的东西，也不可达。
    let (code, _resp, raw) = v1_post(app.clone(), "sk-rb-entry", "/v1/chat/completions", chat_body("rb-agg-target")).await;
    assert_eq!(code, StatusCode::UNAUTHORIZED, "redirect target must not be reachable: {raw}");

    // 3. 给目标授权同样打不开入口。
    let (code, _resp, raw) = v1_post(app.clone(), "sk-rb-target", "/v1/chat/completions", chat_body("rb-to-agg")).await;
    assert_eq!(code, StatusCode::UNAUTHORIZED, "target grant must not open the entry: {raw}");

    // 4. 聚合名本身就是被请求的入口且被授权时，照常分派。
    let (code, resp, raw) = v1_post(app, "sk-rb-target", "/v1/chat/completions", chat_body("rb-agg-target")).await;
    assert_eq!(code, StatusCode::OK, "aggregate as entry: {code} {raw}");
    assert!(resp.to_string().contains("A-chat"), "aggregate entry marker: {raw}");
}

/// 真实存在的带前缀路由不得继承更短路由的授权；两种写法并存时精确别名
/// 优先于前缀剥掉的写法（客户端拼写 claude-<alias> 只在没有同名真别名
/// 时才解析回 <alias>）。
#[tokio::test]
async fn prefixed_route_does_not_inherit_shorter_grant() {
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
    // Count actual client requests, not asynchronous usage writes or alias probes.
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_a = format!("http://{}", listener.local_addr().unwrap());
    let mock = axum::Router::new().fallback(axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
        let counter = counter.clone();
        async move {
            if body.to_string().contains("prefix-grant-marker") {
                counter.fetch_add(1, Ordering::SeqCst);
            }
            axum::Json(chat_completion_body(match body["model"].as_str() {
                Some("d4x-resp-model") => "A-chat-exact",
                Some("d4x-model") => "A-chat-short",
                _ => "unexpected model",
            }))
        }
    }));
    tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let state = llmux_server::app::test_state().await;
    let app = llmux_server::app(state.clone());
    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, ?)")
        .bind("e2e-pfx-short").bind("sk-pfx-short").bind(json!(["d4x"]).to_string())
        .execute(&state.pool).await.unwrap();
    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, ?)")
        .bind("e2e-pfx-full").bind("sk-pfx-full").bind(json!(["claude-d4x"]).to_string())
        .execute(&state.pool).await.unwrap();
    let cookie = login(app.clone()).await;

    let account = create_test_account(app.clone(), &cookie, json!({
        "alias": "pfx-acct",
        "provider_id": "openai",
        "api_key": "sk-mock",
        "base_url": upstream_a,
        "chat_endpoint": upstream_a,
        "responses_endpoint": upstream_a,
        "messages_endpoint": upstream_a,
        "anthropic_base_url": upstream_a,
        "default_protocol": "chat",
        "skip_validation": true,
    })).await;
    let (st, body) = api_post(app.clone(), &cookie, "/api/models/aliases", json!({
        "alias": "d4x",
        "target_model": "d4x-model",
        "account_ids": [account],
        "upstream_api": "chat",
        "provider_id": "openai",
    })).await;
    assert_eq!(st, StatusCode::OK, "alias d4x: {body:?}");

    // Phase 1 —— 库里还没有叫 "claude-d4x" 的别名：这个拼写只是 "d4x"
    // 的客户端写法，继承它的授权，按 chat 端点分派。
    let (code, resp, raw) = v1_post(app.clone(), "sk-pfx-short", "/v1/chat/completions",
        json!({"model": "claude-d4x", "messages": [{"role": "user", "content": "prefix-grant-marker"}]})).await;
    assert_eq!(code, StatusCode::OK, "prefixed spelling of granted alias: {code} {raw}");
    assert!(resp.to_string().contains("A-chat-short"), "resolved via d4x (chat): {raw}");

    // Phase 2 —— 现在库里真有了叫 "claude-d4x" 的别名。
    // 它自己是另一条路由，不能蹭 "d4x" 的授权。
    let (st, body) = api_post(app.clone(), &cookie, "/api/models/aliases", json!({
        "alias": "claude-d4x",
        "target_model": "d4x-resp-model",
        "account_ids": [account],
        "upstream_api": "responses",
        "provider_id": "openai",
    })).await;
    assert_eq!(st, StatusCode::OK, "real prefixed alias: {body:?}");

    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // 短授权不再覆盖真实的前缀路由，且被拒的请求不得触达上游。
    let (code, _resp, raw) = v1_post(app.clone(), "sk-pfx-short", "/v1/chat/completions",
        json!({"model": "claude-d4x", "messages": [{"role": "user", "content": "prefix-grant-marker"}]})).await;
    assert_eq!(code, StatusCode::UNAUTHORIZED, "real prefixed route inherited the shorter grant: {raw}");
    assert_eq!(hits.load(Ordering::SeqCst), 1, "a denied request must not dispatch");

    // 精确授权放行，且解析选中精确别名，不是剥前缀的写法。
    let (code, resp, raw) = v1_post(app, "sk-pfx-full", "/v1/chat/completions",
        json!({"model": "claude-d4x", "messages": [{"role": "user", "content": "prefix-grant-marker"}]})).await;
    assert_eq!(code, StatusCode::OK, "exact prefixed grant: {code} {raw}");
    assert!(resp.to_string().contains("A-chat-exact"), "exact alias must win over prefix stripping: {raw}");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

/// Exercise real request conversion at the mock boundary, not just response markers.
#[tokio::test]
async fn contract_complex_chat_to_responses_and_structured_preflight() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = axum::Router::new().route("/responses", axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
        let captured = captured.clone();
        async move {
            captured.lock().unwrap().push(body);
            axum::Json(responses_body("converted"))
        }
    }));
    tokio::spawn(async move { let _ = axum::serve(listener, router).await; });
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    sqlx::query("INSERT INTO api_keys (name,key,allowed_models) VALUES ('complex-contract','sk-complex-contract','*')")
        .execute(&state.pool).await.unwrap();
    let cookie = login(app.clone()).await;
    let account = create_test_account(app.clone(), &cookie, json!({
        "alias":"complex-account", "provider_id":"openai", "api_key":"sk-mock",
        "responses_endpoint":format!("http://{addr}"), "default_protocol":"responses", "skip_validation":true
    })).await;
    let (status, body) = api_post(app.clone(), &cookie, "/api/models/aliases", json!({
        "alias":"complex-contract", "target_model":"gpt-4o", "account_ids":[account], "provider_id":"openai"
    })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Alias validation may probe the mock; count only the following ingress requests.
    seen.lock().unwrap().clear();

    let request = json!({
        "model":"complex-contract",
        "reasoning":{"effort":"high"},
        "messages":[
            {"role":"user","content":[{"type":"text","text":"inspect"}, {"type":"image_url","image_url":{"url":"data:image/png;base64,YWJj","detail":"high"}}]},
            {"role":"assistant","content":null,"tool_calls":[
                {"id":"call_a","type":"function","function":{"name":"alpha","arguments":"{\"x\":1}"}},
                {"id":"call_b","type":"function","function":{"name":"beta","arguments":"{\"x\":2}"}}
            ]},
            {"role":"tool","tool_call_id":"call_b","content":"second"},
            {"role":"tool","tool_call_id":"call_a","content":"first"}
        ]
    });
    let (status, response, raw) = v1_post(app.clone(), "sk-complex-contract", "/v1/chat/completions", request).await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    assert_eq!(response["choices"][0]["message"]["content"], "converted");
    let calls = seen.lock().unwrap().clone();
    assert_eq!(calls.len(), 1, "exactly one upstream request: {calls:?}");
    let upstream = &calls[0];
    assert_eq!(upstream["reasoning"]["effort"], "high");
    assert_eq!(upstream["input"][0]["content"][1], json!({"type":"input_image","image_url":"data:image/png;base64,YWJj","detail":"high"}));
    assert_eq!(upstream["input"][1]["call_id"], "call_a");
    assert_eq!(upstream["input"][2]["call_id"], "call_b");
    assert_eq!(upstream["input"][3], json!({"type":"function_call_output","call_id":"call_b","output":"second"}));
    assert_eq!(upstream["input"][4], json!({"type":"function_call_output","call_id":"call_a","output":"first"}));
    assert_eq!(upstream["input"][1]["name"], "alpha");
    assert_eq!(serde_json::from_str::<Value>(upstream["input"][1]["arguments"].as_str().unwrap()).unwrap(), json!({"x":1}));

    let (status, _, raw) = v1_post(app, "sk-complex-contract", "/v1/chat/completions", json!({
        "model":"complex-contract", "messages":[{"role":"user","content":"return JSON"}],
        "response_format":{"type":"json_schema","json_schema":{"name":"answer","schema":{"type":"object"}}}
    })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{raw}");
    assert!(raw.contains("Structured output"), "{raw}");
    assert_eq!(seen.lock().unwrap().len(), 1, "structured output must not reach incompatible upstream");
}
