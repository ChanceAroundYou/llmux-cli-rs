//! Characterize OpenAI ingress handling of missing, blank, and unknown models.

use axum::{body::{to_bytes, Body}, http::{header, Method, Request, StatusCode}};
use serde_json::{json, Value};

async fn post(app: axum::Router, path: &str, body: Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, "Bearer sk-test")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = llmux_server::test_request(app, request).await;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn request(model: Option<&str>, endpoint: &str) -> Value {
    let mut body = json!({"messages": [{"role": "user", "content": "hello"}]});
    if endpoint == "responses" {
        body = json!({"input": "hello"});
    }
    if let Some(model) = model {
        body["model"] = json!(model);
    }
    body
}

#[tokio::test]
async fn chat_ingress_missing_blank_and_unknown_model_baseline() {
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, ?)")
        .bind("ingress-test").bind("sk-test").bind("*")
        .execute(&state.pool).await.unwrap();

    for (label, model, expected) in [
        ("missing", None, StatusCode::SERVICE_UNAVAILABLE),
        ("blank", Some("   "), StatusCode::SERVICE_UNAVAILABLE),
        ("unknown", Some("unrecognized-model"), StatusCode::SERVICE_UNAVAILABLE),
    ] {
        let (status, body) = post(app.clone(), "/v1/chat/completions", request(model, "chat")).await;
        assert_eq!(status, expected, "{label}: {body}");
    }
}

#[tokio::test]
async fn responses_ingress_missing_blank_and_unknown_model_baseline() {
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, ?)")
        .bind("ingress-test").bind("sk-test").bind("*")
        .execute(&state.pool).await.unwrap();

    for (label, model, expected) in [
        ("missing", None, StatusCode::BAD_REQUEST),
        ("blank", Some("   "), StatusCode::BAD_REQUEST),
        ("unknown", Some("unrecognized-model"), StatusCode::SERVICE_UNAVAILABLE),
    ] {
        let (status, body) = post(app.clone(), "/v1/responses", request(model, "responses")).await;
        assert_eq!(status, expected, "{label}: {body}");
    }
}
