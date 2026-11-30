//! Antigravity 账户的模型清单。
//!
//! 不能用静态表：同一个 `gemini-4-hydrogen` 在部分账户上是
//! `disabled=true`，实际可调用的是 `gemini-4-hydrogen-xhigh` 等变体。
//! Antigravity Hub 的 `:fetchAvailableModels` 返回账户级清单（含 `disabled`
//! 与 `quotaInfo`），模型页直接用它；拿不到就报错让上层走 5 分钟短退避，
//! 不要把上一版静态表当成“仍然可用”。

use anyhow::{anyhow, Result};
use serde_json::{json, Value};

use crate::adapters::Account;
use crate::gemini_auth::{self, ANTIGRAVITY_BASE, ANTIGRAVITY_USER_AGENT};

/// 从 `:fetchAvailableModels` 的响应里取出**可调用**模型 id。
///
/// 响应形如 `{"models": {"gemini-4-hydrogen-xhigh": {"maxTokens": 1048576,
/// "quotaInfo": {...}}, "gemini-4-argon-disabled": {"disabled": true}}}`。
/// `disabled=true` 的条目保留在响应里但不该出现在模型列表。
pub fn parse_available_models(v: &Value) -> Vec<String> {
    let mut ids: Vec<String> = v
        .get("models")
        .and_then(Value::as_object)
        .map(|models| {
            models
                .iter()
                .filter(|(_, m)| m.get("disabled").and_then(Value::as_bool) != Some(true))
                .map(|(id, _)| id.clone())
                .collect()
        })
        .unwrap_or_default();
    ids.sort();
    ids.dedup();
    ids
}

/// 返回已经归一化的模型行，形状与 `normalize_model` 的产物一致。
pub fn model_rows_from_ids(ids: &[String]) -> Vec<Value> {
    ids.iter()
        .map(|id| {
            json!({
                "id": id,
                "name": id,
                "object": "model",
                "created": 0,
                "owned_by": "gemini-pro",
                "context_length": crate::context::lookup_context_length(id).unwrap_or(1_000_000),
            })
        })
        .collect()
}

/// 实时拉取该账户的 Antigravity 模型清单。
pub async fn fetch_model_rows(
    pool: &sqlx::SqlitePool,
    account: &Account,
    secret: &str,
) -> Result<Vec<Value>> {
    let account = gemini_auth::ensure_fresh(pool, account, secret).await;
    let project = gemini_auth::ensure_project(pool, account.id, &account.api_key).await?;
    let resp = crate::adapters::get_client()
        .post(format!("{}:fetchAvailableModels", ANTIGRAVITY_BASE))
        .header("authorization", format!("Bearer {}", account.api_key))
        .header("user-agent", ANTIGRAVITY_USER_AGENT)
        .json(&json!({ "project": project }))
        .send()
        .await
        .map_err(|e| anyhow!("Antigravity fetchAvailableModels request failed: {e}"))?;
    let status = resp.status();
    let body: Value = resp
        .json()
        .await
        .map_err(|e| anyhow!("Antigravity fetchAvailableModels returned non-JSON: {e}"))?;
    if let Some(err) = body.get("error") {
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        return Err(anyhow!(
            "Antigravity fetchAvailableModels failed (HTTP {status}): {message}"
        ));
    }
    if !status.is_success() {
        return Err(anyhow!(
            "Antigravity fetchAvailableModels failed with HTTP {status}"
        ));
    }
    let ids = parse_available_models(&body);
    if ids.is_empty() {
        return Err(anyhow!("Antigravity returned no available models"));
    }
    Ok(model_rows_from_ids(&ids))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_account_specific_models_and_drops_disabled() {
        let v = json!({
            "models": {
                "gemini-4-hydrogen-xhigh": {"maxTokens": 1048576},
                "gemini-4-hydrogen": {"disabled": true},
                "gemini-4-hydrogen-high": {"maxTokens": 1048576},
                "claude-sonnet-4-6": {"maxTokens": 250000}
            }
        });
        assert_eq!(
            parse_available_models(&v),
            vec![
                "claude-sonnet-4-6".to_string(),
                "gemini-4-hydrogen-high".to_string(),
                "gemini-4-hydrogen-xhigh".to_string(),
            ]
        );
    }

    #[test]
    fn rows_are_normalized_and_non_empty_context() {
        let rows = model_rows_from_ids(&["gemini-4-hydrogen-xhigh".to_string()]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["object"], "model");
        assert_eq!(rows[0]["owned_by"], "gemini-pro");
        assert_eq!(rows[0]["id"], "gemini-4-hydrogen-xhigh");
        assert!(rows[0]["context_length"].as_i64().unwrap_or(0) > 0);
    }
}
