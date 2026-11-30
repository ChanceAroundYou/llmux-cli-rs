//! Code Assist 私有后端的请求包装与响应拆包。
//!
//! Gemini CLI 打的是 `https://cloudcode-pa.googleapis.com/v1internal:{method}`：
//! 请求体不是裸 Gemini `GenerateContentRequest`，而是
//! `{model, project, user_prompt_id, request: <Gemini body>}`；响应同样裹在
//! `{response: <Gemini response>}` 里。两侧都必须处理，否则 llmux 现有的
//! `gemini_usage` 和 Anthropic/Chat 转换器会拿到空壳。

use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::collections::BTreeMap;

use crate::adapters::{Account, ProviderRequest};
use crate::gemini_auth::{self, CODE_ASSIST_BASE};

/// 构造发往 Code Assist 的请求。`gemini_body` 必须是原生 Gemini
/// `GenerateContentRequest`（contents/generationConfig/tools…）。
pub async fn build_request(
    pool: &SqlitePool,
    account: &Account,
    model: &str,
    gemini_body: &Value,
    stream: bool,
) -> Result<ProviderRequest> {
    let project = gemini_auth::ensure_project(pool, account.id, &account.api_key).await?;
    let method = if stream {
        "streamGenerateContent?alt=sse"
    } else {
        "generateContent"
    };
    let url = format!("{CODE_ASSIST_BASE}:{method}");
    let mut headers = BTreeMap::new();
    headers.insert("content-type".to_string(), "application/json".to_string());
    headers.insert(
        "authorization".to_string(),
        format!("Bearer {}", account.api_key),
    );
    headers.insert(
        "x-goog-api-client".to_string(),
        "llmux/1.0 (gemini-pro)".to_string(),
    );
    let body = json!({
        "model": model,
        "project": project,
        "user_prompt_id": uuid::Uuid::new_v4().to_string(),
        "request": gemini_body,
    });
    Ok(ProviderRequest {
        method: "POST".to_string(),
        url,
        headers,
        body,
        effort: Default::default(),
        max_tokens: Default::default(),
        first_byte_timeout_secs: None,
    })
}

/// 上游错误可能藏在 HTTP 200 的 body 里，也可能在 `response` 外层。
pub fn failure_reason(v: &Value) -> Option<String> {
    if let Some(err) = v.get("error") {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| err.as_str())
            .unwrap_or("unknown error");
        return Some(msg.to_string());
    }
    if v.get("status").and_then(Value::as_str) == Some("failed") {
        return Some("response status=failed".to_string());
    }
    None
}

/// 拆掉 `{response: ...}` 外壳；已经是 Gemini 形状的原样返回。
pub fn unwrap_response(v: &Value) -> Value {
    match v.get("response") {
        Some(inner) if inner.is_object() => inner.clone(),
        _ => v.clone(),
    }
}

/// 流式 SSE 的每条 `data:` JSON 都要拆包。
pub fn unwrap_stream_chunk(v: &Value) -> Value {
    unwrap_response(v)
}

pub fn check_success(v: &Value) -> Result<Value> {
    if let Some(reason) = failure_reason(v) {
        return Err(anyhow!("Code Assist upstream failed: {reason}"));
    }
    Ok(unwrap_response(v))
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unwraps_code_assist_response_envelope() {
        let v = json!({"response": {"candidates": []}, "traceId": "t"});
        assert_eq!(unwrap_response(&v), json!({"candidates": []}));
        assert_eq!(unwrap_response(&json!({"candidates": []})), json!({"candidates": []}));
    }

    #[test]
    fn detects_failures_on_http_200() {
        assert!(failure_reason(&json!({"error": {"message": "nope"}})).is_some());
        assert!(failure_reason(&json!({"status": "failed"})).is_some());
        assert!(failure_reason(&json!({"candidates": []})).is_none());
        assert!(check_success(&json!({"error": {"message": "nope"}})).is_err());
    }
}
