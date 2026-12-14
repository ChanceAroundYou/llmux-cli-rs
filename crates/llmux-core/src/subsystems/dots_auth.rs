//! Dot OAuth 凭据生命周期（镜像 codex_auth.rs，但存 camelCase 三元组）。
//!
//! dots2api 把凭据存在自己的 SQLite 里（`credentials` 列，AES-256-GCM，
//! master.key 在 dots2api-data/）。迁移脚本解出后写进 llmux `accounts.dots_auth_json`
//! —— 字段形状用 dots2api 的 camelCase 原样（`accessToken`/`refreshToken`/`accountId`），
//! 因为刷新端点 `/oauth/token` 返回的也是这套形状；迁移只需填进去。
//! accessToken 另镜像进 `api_key`（与 gemini_auth 的惯例一样，加载路径自动解密）。

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use sqlx::SqlitePool;

use crate::codex_auth::{jwt_claims, CODEX_CLIENT_ID, REFRESH_URL};

#[derive(Debug, Clone, PartialEq)]
pub struct DotsCreds {
    pub access_token: String,
    pub refresh_token: String,
    pub account_id: String,
    pub expires_at_ms: Option<i64>,
}

impl DotsCreds {
    /// 从 dots_auth_json（camelCase）解析。缺 accessToken/accountId 判为未配置。
    pub fn from_auth_json(raw: &str) -> Result<Self> {
        let value: Value = serde_json::from_str(raw).context("dots_auth_json is not valid JSON")?;
        let access_token = value
            .get("accessToken")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let account_id = value
            .get("accountId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if access_token.trim().is_empty() || account_id.trim().is_empty() {
            return Err(anyhow!("dots_auth_json missing accessToken/accountId"));
        }
        Ok(Self {
            access_token,
            refresh_token: value
                .get("refreshToken")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            account_id,
            expires_at_ms: value.get("expiresAt").and_then(Value::as_i64),
        })
    }

    /// 过期判据：优先用 JWT 的 exp claim（与 codex_auth 同款），
    /// 没有 exp 时退回 expiresAt（Unix 毫秒），都没有则不过期（让上游 401 说真话）。
    pub fn is_expired(&self) -> bool {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        if let Some(exp) = jwt_claims(&self.access_token)
            .and_then(|claims| claims.get("exp").and_then(Value::as_i64))
        {
            return exp.saturating_mul(1000) < now_ms + 30_000;
        }
        match self.expires_at_ms {
            Some(exp_ms) => exp_ms < now_ms + 30_000,
            None => false,
        }
    }

    /// 用 refresh_token 换新 access_token，返回更新后的 auth_json（camelCase，原样保留未知字段与 idToken）。
    pub async fn refresh(&self, original_auth_json: &str) -> Result<String> {
        if self.refresh_token.is_empty() {
            return Err(anyhow!("access token expired and no refresh token; re-login required"));
        }
        let client = crate::adapters::get_client();
        let resp = client
            .post(REFRESH_URL)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(format!(
                "grant_type=refresh_token&client_id={}&refresh_token={}",
                CODEX_CLIENT_ID,
                urlencoding_refresh_token(&self.refresh_token)
            ))
            .send()
            .await
            .context("dots token refresh request failed")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(anyhow!("dots token refresh failed ({status}): {body}"));
        }
        let new_value: Value = resp.json().await.context("dots token refresh response was not JSON")?;
        let new_access = new_value
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if new_access.is_empty() {
            return Err(anyhow!("dots token refresh response missing access_token"));
        }
        let new_refresh = new_value
            .get("refresh_token")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let expires_in = new_value.get("expires_in").and_then(Value::as_i64).unwrap_or(0);
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);

        let mut merged: Value = serde_json::from_str(original_auth_json).unwrap_or_else(|_| json!({}));
        if let Some(obj) = merged.as_object_mut() {
            obj.insert("accessToken".into(), Value::String(new_access));
            if !new_refresh.is_empty() {
                obj.insert("refreshToken".into(), Value::String(new_refresh));
            }
            if expires_in > 0 {
                obj.insert("expiresAt".into(), json!(now_ms + expires_in * 1000));
            }
            if let Some(id_token) = new_value.get("id_token") {
                obj.insert("idToken".into(), id_token.clone());
            }
        }
        serde_json::to_string(&merged).context("failed to serialize updated dots auth JSON")
    }

    pub fn to_settings(&self, endpoint: &str, api_base: &str) -> crate::dots_connection::DotSettings {
        crate::dots_connection::DotSettings {
            access_token: self.access_token.clone(),
            account_id: self.account_id.clone(),
            endpoint: endpoint.to_string(),
            api_base: api_base.to_string(),
        }
    }
}

fn urlencoding_refresh_token(token: &str) -> String {
    // refresh_token 是不透明字符串，与 dots2api 的 ky 行为一致：原样放进 form body。
    token.to_string()
}

/// 从账户加载凭据。空/解析失败返回 None（调用方应走未连接的 fail-closed 路径）。
pub fn load_creds(account: &crate::adapters::Account) -> Option<DotsCreds> {
    if account.dots_auth_json.is_empty() {
        return None;
    }
    DotsCreds::from_auth_json(&account.dots_auth_json).ok()
}

/// 刷新并写回 DB。写回时一并镜像 accessToken 到 api_key 密文列（与 gemini 的惯例一致）。
pub async fn refresh_and_save(pool: &SqlitePool, account_id: i64, original_auth_json: &str, master_key: &str) -> Result<String> {
    let creds = DotsCreds::from_auth_json(original_auth_json)?;
    let new_json = creds.refresh(original_auth_json).await?;
    let new_creds = DotsCreds::from_auth_json(&new_json)?;
    let api_key_cipher = crate::crypto::encrypt_api_key(&new_creds.access_token, master_key)
        .context("failed to encrypt dots access token")?;
    sqlx::query("UPDATE accounts SET dots_auth_json = ?, api_key = ? WHERE id = ?")
        .bind(&new_json)
        .bind(api_key_cipher)
        .bind(account_id)
        .execute(pool)
        .await
        .context("failed to persist refreshed dots auth")?;
    tracing::info!("dots token refreshed for account id={account_id}");
    Ok(new_json)
}

pub fn needs_refresh(account: &crate::adapters::Account) -> bool {
    if !crate::adapters::is_dots_native(account) {
        return false;
    }
    match load_creds(account) {
        Some(creds) => creds.is_expired(),
        None => false,
    }
}

/// 需要就刷新；失败不吞 —— 返回原账户，让上游真实 401 正文可见（与 codex_auth::ensure_fresh 同惯例）。
pub async fn ensure_fresh(pool: &SqlitePool, account: &crate::adapters::Account, master_key: &str) -> crate::adapters::Account {
    if !needs_refresh(account) {
        return account.clone();
    }
    match refresh_and_save(pool, account.id, &account.dots_auth_json, master_key).await {
        Ok(new_json) => {
            tracing::info!(
                "🔑 dots token refreshed pre-request for account {} (id={})",
                account.alias,
                account.id
            );
            crate::adapters::Account { dots_auth_json: new_json.clone(), api_key: DotsCreds::from_auth_json(&new_json).map(|c| c.access_token).unwrap_or_default(), ..account.clone() }
        }
        Err(e) => {
            tracing::warn!(
                "🔑 dots pre-request refresh failed for account {} (id={}): {e}",
                account.alias,
                account.id
            );
            account.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn creds(exp_offset_ms: i64) -> DotsCreds {
        let exp = (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
            + exp_offset_ms)
            / 1000;
        // 伪造一个带 exp 的 JWT 形状字符串（payload 段是 {"exp":…} 的 base64url）。
        use base64::Engine as _;
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!(r#"{{"exp":{exp}}}"#));
        DotsCreds {
            access_token: format!("h.{payload}.s"),
            refresh_token: "rt".into(),
            account_id: "acct-1".into(),
            expires_at_ms: None,
        }
    }

    #[test]
    fn expired_token_needs_refresh_far_future_does_not() {
        assert!(creds(-60_000).is_expired());
        assert!(!creds(3_600_000).is_expired());
    }

    #[test]
    fn from_auth_json_requires_access_and_account() {
        let ok = r#"{"accessToken":"tok","refreshToken":"rt","accountId":"a1"}"#;
        let c = DotsCreds::from_auth_json(ok).unwrap();
        assert_eq!(c.access_token, "tok");
        assert_eq!(c.account_id, "a1");
        assert!(DotsCreds::from_auth_json(r#"{"accessToken":"tok"}"#).is_err());
        assert!(DotsCreds::from_auth_json("not json").is_err());
    }

    #[test]
    fn expires_at_fallback_when_no_jwt_exp() {
        let past = DotsCreds {
            access_token: "opaque-not-jwt".into(),
            refresh_token: "rt".into(),
            account_id: "a".into(),
            expires_at_ms: Some(1),
        };
        assert!(past.is_expired());
    }
}
