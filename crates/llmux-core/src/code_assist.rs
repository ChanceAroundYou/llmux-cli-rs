//! Antigravity 私有后端的请求包装与响应拆包。
//!
//! Antigravity 客户端打的是
//! `https://daily-cloudcode-pa.googleapis.com/v1internal:{method}`；生成请求体
//! 不是裸 Gemini `GenerateContentRequest`，而是 agent 信封：
//! `{project, requestId, request: <Gemini body + labels/sessionId>, model,
//! userAgent: "antigravity", requestType: "agent"}`。响应仍裹在
//! `{response: <Gemini response>}` 里，两侧都必须处理，否则 llmux 现有的
//! `gemini_usage` 和 Anthropic/Chat 转换器会拿到空壳。

use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::collections::BTreeMap;

use crate::adapters::{Account, ProviderRequest};
use crate::gemini_auth::{self, ANTIGRAVITY_BASE, ANTIGRAVITY_DEFAULT_PROJECT, ANTIGRAVITY_USER_AGENT};

/// 会话标识按模型 + 请求体稳定派生，而不是每次随机：同一段对话的连续请求
/// 落到同一个 cascade/session 上。没有会话存储也不影响单轮请求。
fn session_seed(model: &str, body: &Value) -> String {
    let serialized = serde_json::to_string(body).unwrap_or_default();
    let mut hash = 0xcbf29ce484222325u64;
    for byte in model.as_bytes().iter().chain(serialized.as_bytes()) {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    (hash as i64).to_string()
}

/// 构造发往 Antigravity 的请求。`gemini_body` 必须是原生 Gemini
/// `GenerateContentRequest`（contents/generationConfig/tools…）。
pub async fn build_request(
    pool: &SqlitePool,
    account: &Account,
    model: &str,
    gemini_body: &Value,
    stream: bool,
) -> Result<ProviderRequest> {
    let project = gemini_auth::ensure_project(pool, account.id, &account.api_key).await?;
    let project = if project.trim().is_empty() {
        ANTIGRAVITY_DEFAULT_PROJECT.to_string()
    } else {
        project
    };
    // 家族名（gemini-4-hydrogen）本身在上游常常是 disabled 的，真正可调用的是
    // `-low/-medium/-high/-xhigh` 变体。用请求里的 thinking 预算选档；客户端
    // 完全没带就按 medium。选到变体后移除 thinkingBudget，避免模型档位和
    // 预算给出两套互相矛盾的控制。
    let budget = crate::gemini_catalog::thinking_budget(gemini_body);
    // 统一模型无预算时落最弱的 hydrogen（见 unified_family_from_budget）；
    // 单族家族名保持无预算默认 medium 变体（EffortTier 的既有语义）。
    let effective_family = if crate::gemini_catalog::is_unified_model(model) {
        crate::gemini_catalog::unified_family_from_budget(budget)
    } else {
        model
    };
    // 统一模型无预算 → hydrogen 族内取 low 变体（与单族默认 medium 不同）。
    let tier = if crate::gemini_catalog::is_unified_model(model) && budget.is_none() {
        crate::gemini_catalog::EffortTier::Low
    } else {
        crate::gemini_catalog::EffortTier::from_thinking_budget(budget)
    };
    let ids = crate::gemini_catalog::available_ids(pool, account).await;
    let variant = crate::gemini_catalog::select_variant(effective_family, &ids, tier);
    let upstream_model = variant.clone().unwrap_or_else(|| model.to_string());
    let method = if stream {
        "streamGenerateContent?alt=sse"
    } else {
        "generateContent"
    };
    let url = format!("{}:{}", ANTIGRAVITY_BASE, method);
    let mut headers = BTreeMap::new();
    headers.insert("content-type".to_string(), "application/json".to_string());
    headers.insert(
        "authorization".to_string(),
        format!("Bearer {}", account.api_key),
    );
    headers.insert("user-agent".to_string(), ANTIGRAVITY_USER_AGENT.to_string());

    let session = session_seed(&upstream_model, gemini_body);
    let trajectory = uuid::Uuid::new_v4().to_string();
    let step = 0;
    let mut request = gemini_body.clone();
    if variant.is_some() {
        crate::gemini_catalog::strip_thinking_budget(&mut request);
        if upstream_model != model {
            tracing::info!(
                "🧬 [{}] {} + effort {} → {}",
                account.alias,
                model,
                tier.as_str(),
                upstream_model
            );
        }
    }
    // 统一名 `gemini` 的三族共用同一输出钳制（见 gemini_catalog 的常量说明）：
    // 只压大值，不放大、不改写更小的请求值。原生 Gemini 入口的
    // generationConfig.maxOutputTokens 与 OpenAI 入口转来的都在这同一位置。
    if crate::gemini_catalog::is_unified_model(model) {
        if let Some(slot) = request.pointer_mut("/generationConfig/maxOutputTokens") {
            if let Some(v) = slot.as_i64() {
                if v > crate::gemini_catalog::UNIFIED_MAX_OUTPUT_TOKENS {
                    *slot = json!(crate::gemini_catalog::UNIFIED_MAX_OUTPUT_TOKENS);
                }
            }
        }
    }
    if let Some(obj) = request.as_object_mut() {
        obj.insert("sessionId".to_string(), json!(session.clone()));
        obj.insert(
            "labels".to_string(),
            json!({
                "cascade_id": session.clone(),
                "last_step_index": step.to_string(),
                "model_enum": "MODEL_PLACEHOLDER_M319",
                "request_id": format!("{trajectory}-{step}"),
                "root_cascade_id": session.clone(),
                "trajectory_id": trajectory.clone(),
                "used_claude": "false",
                "used_claude_conservative": "false",
                "used_non_gemini_model": "false",
            }),
        );
    }
    let body = json!({
        "project": project,
        "requestId": format!("agent/{session}/{}/{trajectory}/{step}", gemini_auth::now_ms()),
        "request": request,
        "model": upstream_model.clone(),
        "userAgent": "antigravity",
        "requestType": "agent",
    });
    Ok(ProviderRequest {
        method: "POST".to_string(),
        url,
        headers,
        body,
        effort: Default::default(),
        max_tokens: Default::default(),
        first_byte_timeout_secs: None,
        // usage_logs 记实际调用的变体，而不是客户端请求的家族名。
        upstream_model: Some(upstream_model),
    })
}

/// 上游错误可能在 HTTP 200 的 body 里，也可能藏在 `response` 外壳里。
pub fn failure_reason(v: &Value) -> Option<String> {
    let probe = v.get("response").filter(|r| r.is_object()).unwrap_or(v);
    if let Some(err) = probe.get("error") {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| err.as_str())
            .unwrap_or("unknown error");
        return Some(msg.to_string());
    }
    if probe.get("status").and_then(Value::as_str) == Some("failed") {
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
        return Err(anyhow!("Antigravity upstream failed: {reason}"));
    }
    Ok(unwrap_response(v))
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unwraps_antigravity_response_envelope() {
        let v = json!({"response": {"candidates": []}, "traceId": "t"});
        assert_eq!(unwrap_response(&v), json!({"candidates": []}));
        assert_eq!(unwrap_response(&json!({"candidates": []})), json!({"candidates": []}));
    }

    #[test]
    fn detects_failures_on_http_200() {
        assert!(failure_reason(&json!({"error": {"message": "nope"}})).is_some());
        assert!(failure_reason(&json!({"response": {"error": {"message": "nope"}}})).is_some());
        assert!(failure_reason(&json!({"status": "failed"})).is_some());
        assert!(failure_reason(&json!({"candidates": []})).is_none());
        assert!(check_success(&json!({"error": {"message": "nope"}})).is_err());
    }

    #[test]
    fn session_seed_is_stable_and_model_specific() {
        let body = json!({"contents": [{"parts": [{"text": "hi"}]}]});
        assert_eq!(session_seed("gemini-4-neon", &body), session_seed("gemini-4-neon", &body));
        assert_ne!(session_seed("gemini-4-neon", &body), session_seed("gemini-4-carbon", &body));
    }
}
