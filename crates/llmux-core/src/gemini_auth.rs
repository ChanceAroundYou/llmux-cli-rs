//! Google AI Pro（Gemini CLI 订阅）凭据生命周期。
//!
//! 凭据来自 Gemini CLI 的“Google 账号登录”：`oauth_creds.json` 形状是
//! `{access_token, refresh_token, scope, token_type, expiry_date}`。本模块只负责
//! 解析/刷新/落库；登录交互在 `gemini_login.rs`，上游请求在 `code_assist.rs`。
//!
//! 存储约定（迁移 0040）：
//! - `accounts.gemini_auth_json` 存**整份 JSON 的 AES-GCM 密文**；
//! - `accounts.api_key` 同时加密保存 access_token（沿用现有账户加载路径，
//!   传输层拿到的就是 `Account.api_key`，不需要扩展 `Account` 结构）；
//! - `accounts.gemini_project` 存 Code Assist 的 `cloudaicompanionProject` 明文。
//!
//! 两条凭据列必须一起更新；任何失败都保留旧值，绝不清空。

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::SqlitePool;

use crate::crypto::{decrypt_api_key, encrypt_api_key};

/// 公开的安装型应用 OAuth client（Gemini CLI 源码里的常量）。
///
/// Google 文档明确：安装型应用的 client secret 不作为秘密，因此这里保留默认值
/// 以便开箱即用；需要替换时用环境变量覆盖，不把任何用户凭据写进代码。
const DEFAULT_CLIENT_ID: &str =
    "";
const DEFAULT_CLIENT_SECRET: &str = "";

pub const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const USERINFO_URL: &str = "https://www.googleapis.com/oauth2/v2/userinfo";
pub const REDIRECT_URI: &str = "https://codeassist.google.com/authcode";
pub const CODE_ASSIST_BASE: &str = "https://cloudcode-pa.googleapis.com/v1internal";
pub const SCOPES: &[&str] = &[
    "https://www.googleapis.com/auth/cloud-platform",
    "https://www.googleapis.com/auth/userinfo.email",
    "https://www.googleapis.com/auth/userinfo.profile",
];

/// 提前 60 秒判过期，避免请求发出时刚好过期。
const EXPIRY_BUFFER_MS: i64 = 60_000;

pub fn client_id() -> String {
    std::env::var("GEMINI_OAUTH_CLIENT_ID").unwrap_or_else(|_| DEFAULT_CLIENT_ID.to_string())
}

pub fn client_secret() -> String {
    std::env::var("GEMINI_OAUTH_CLIENT_SECRET").unwrap_or_else(|_| DEFAULT_CLIENT_SECRET.to_string())
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GeminiCreds {
    pub access_token: String,
    pub refresh_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_type: Option<String>,
    /// epoch 毫秒。None = 未知，按已过期处理（会先刷新）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiry_date: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_label: Option<String>,
}

impl GeminiCreds {
    /// 接受 Gemini CLI 原始文件与我们的扩展字段；缺 refresh_token 直接拒绝，
    /// 否则账户会在 access token 过期后永久锁死。
    pub fn from_json(text: &str) -> Result<Self> {
        let v: Value = serde_json::from_str(text).context("gemini oauth json is not valid JSON")?;
        let access_token = v
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let refresh_token = v
            .get("refresh_token")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        if access_token.is_empty() {
            return Err(anyhow!("gemini oauth json missing access_token"));
        }
        if refresh_token.is_empty() {
            return Err(anyhow!("gemini oauth json missing refresh_token"));
        }
        let expiry_date = v.get("expiry_date").and_then(parse_i64);
        Ok(Self {
            access_token,
            refresh_token,
            scope: string_field(&v, "scope"),
            token_type: string_field(&v, "token_type"),
            expiry_date,
            project_id: string_field(&v, "project_id"),
            email: string_field(&v, "email"),
            sub: string_field(&v, "sub"),
            plan_label: string_field(&v, "plan_label"),
        })
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string())
    }

    pub fn is_expired(&self) -> bool {
        match self.expiry_date {
            Some(ts) => ts <= now_ms() + EXPIRY_BUFFER_MS,
            None => true,
        }
    }

    /// 用 refresh_token 换新 access_token；Google 若轮换 refresh_token，保留新的。
    pub async fn refresh(&self) -> Result<Self> {
        let resp = crate::adapters::get_client()
            .post(TOKEN_URL)
            .form(&[
                ("grant_type", "refresh_token"),
                ("client_id", client_id().as_str()),
                ("client_secret", client_secret().as_str()),
                ("refresh_token", self.refresh_token.as_str()),
            ])
            .send()
            .await
            .context("gemini token refresh request failed")?;
        let status = resp.status();
        let body: Value = resp
            .json()
            .await
            .context("gemini token refresh returned non-JSON")?;
        if !status.is_success() {
            let err = body
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("token_refresh_failed");
            let desc = body
                .get("error_description")
                .and_then(Value::as_str)
                .unwrap_or("");
            return Err(anyhow!("gemini token refresh failed: {err} {desc}"));
        }
        let access_token = body
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("gemini token refresh response missing access_token"))?
            .to_string();
        let expires_in = body.get("expires_in").and_then(parse_i64).unwrap_or(3600);
        let mut next = self.clone();
        next.access_token = access_token;
        next.expiry_date = Some(now_ms() + expires_in.max(60) * 1000);
        if let Some(rt) = body
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            next.refresh_token = rt.to_string();
        }
        if let Some(scope) = string_field(&body, "scope") {
            next.scope = Some(scope);
        }
        if let Some(tt) = string_field(&body, "token_type") {
            next.token_type = Some(tt);
        }
        Ok(next)
    }
}

fn string_field(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn parse_i64(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

/// 读取并解密整份凭据文档；空/坏数据返回 None。
pub async fn load_doc(pool: &SqlitePool, account_id: i64, secret: &str) -> Option<GeminiCreds> {
    let row: Option<(String,)> = sqlx::query_as(
        "SELECT COALESCE(gemini_auth_json, '') FROM accounts WHERE id = ?",
    )
    .bind(account_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    let ciphertext = row.map(|r| r.0).unwrap_or_default();
    if ciphertext.is_empty() {
        return None;
    }
    let plain = decrypt_api_key(&ciphertext, secret).ok()?;
    GeminiCreds::from_json(&plain).ok()
}

/// 同时写回整份文档密文、access_token 镜像密文与项目 id。
pub async fn save_doc(
    pool: &SqlitePool,
    account_id: i64,
    creds: &GeminiCreds,
    secret: &str,
) -> Result<()> {
    let doc_cipher = encrypt_api_key(&creds.to_json(), secret)?;
    let access_cipher = encrypt_api_key(&creds.access_token, secret)?;
    let project = creds.project_id.clone().unwrap_or_default();
    sqlx::query(
        "UPDATE accounts SET api_key = ?, gemini_auth_json = ?, gemini_project = ? WHERE id = ?",
    )
    .bind(access_cipher)
    .bind(doc_cipher)
    .bind(project)
    .bind(account_id)
    .execute(pool)
    .await
    .context("failed to persist gemini-pro credentials")?;
    Ok(())
}

pub async fn refresh_and_save(
    pool: &SqlitePool,
    account: &crate::adapters::Account,
    secret: &str,
) -> Result<crate::adapters::Account> {
    let current = load_doc(pool, account.id, secret)
        .await
        .ok_or_else(|| anyhow!("gemini-pro credentials missing for account {}", account.id))?;
    let next = current.refresh().await?;
    save_doc(pool, account.id, &next, secret).await?;
    tracing::info!(
        "🔑 gemini-pro token refreshed for account {} (id={})",
        account.alias,
        account.id
    );
    Ok(crate::adapters::Account {
        api_key: next.access_token,
        ..account.clone()
    })
}

/// 请求前/401 后/加载模型前统一入口；非 gemini-pro 账户零开销直返。
pub async fn ensure_fresh(
    pool: &SqlitePool,
    account: &crate::adapters::Account,
    secret: &str,
) -> crate::adapters::Account {
    if !crate::adapters::is_gemini_pro(account) {
        return account.clone();
    }
    match load_doc(pool, account.id, secret).await {
        Some(creds) if !creds.is_expired() => crate::adapters::Account {
            api_key: creds.access_token,
            ..account.clone()
        },
        Some(_) | None => match refresh_and_save(pool, account, secret).await {
            Ok(fresh) => fresh,
            Err(e) => {
                tracing::warn!(
                    "🔑 gemini-pro refresh failed for account {} (id={}): {e}",
                    account.alias,
                    account.id
                );
                account.clone()
            }
        },
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodeAssistInfo {
    pub project_id: Option<String>,
    pub tier_id: Option<String>,
    pub tier_name: Option<String>,
}

/// `loadCodeAssist`：拿项目 id 与套餐名。没有项目时按 Gemini CLI 的语义尝试 onboard。
pub async fn load_code_assist(access_token: &str, project_hint: &str) -> Result<CodeAssistInfo> {
    let client = crate::adapters::get_client();
    let body = json!({
        "cloudaicompanionProject": project_hint,
        "metadata": {
            "ideType": "IDE_UNSPECIFIED",
            "platform": "PLATFORM_UNSPECIFIED",
            "pluginType": "GEMINI",
            "duetProject": project_hint,
        }
    });
    let resp = client
        .post(format!("{CODE_ASSIST_BASE}:loadCodeAssist"))
        .bearer_auth(access_token)
        .json(&body)
        .send()
        .await
        .context("loadCodeAssist request failed")?;
    let status = resp.status();
    let value: Value = resp
        .json()
        .await
        .context("loadCodeAssist returned non-JSON")?;
    if !status.is_success() {
        return Err(anyhow!(
            "loadCodeAssist failed: HTTP {status} {}",
            summarize_error(&value)
        ));
    }
    let mut info = CodeAssistInfo {
        project_id: extract_project(&value),
        tier_id: value
            .pointer("/paidTier/id")
            .or_else(|| value.pointer("/currentTier/id"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        tier_name: value
            .pointer("/paidTier/name")
            .or_else(|| value.pointer("/currentTier/name"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
    };
    if info.project_id.is_some() {
        return Ok(info);
    }

    // 首次登录：按当前/允许的 tier 走 onboardUser，再轮询 LRO。
    let tier = info
        .tier_id
        .clone()
        .or_else(|| {
            value
                .get("allowedTiers")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(|t| t.get("id"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| "free-tier".to_string());
    let onboard = if tier == "free-tier" {
        json!({ "tierId": tier, "metadata": {
            "ideType": "IDE_UNSPECIFIED", "platform": "PLATFORM_UNSPECIFIED", "pluginType": "GEMINI"
        }})
    } else {
        json!({ "tierId": tier, "cloudaicompanionProject": project_hint, "metadata": {
            "ideType": "IDE_UNSPECIFIED", "platform": "PLATFORM_UNSPECIFIED",
            "pluginType": "GEMINI", "duetProject": project_hint
        }})
    };
    let mut lro: Value = client
        .post(format!("{CODE_ASSIST_BASE}:onboardUser"))
        .bearer_auth(access_token)
        .json(&onboard)
        .send()
        .await
        .context("onboardUser request failed")?
        .json()
        .await
        .context("onboardUser returned non-JSON")?;
    for _ in 0..12 {
        if lro.get("done").and_then(Value::as_bool).unwrap_or(false) {
            break;
        }
        let Some(name) = lro.get("name").and_then(Value::as_str) else {
            break;
        };
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        lro = client
            .get(format!("{CODE_ASSIST_BASE}/{name}"))
            .bearer_auth(access_token)
            .send()
            .await
            .context("onboardUser operation poll failed")?
            .json()
            .await
            .context("onboardUser operation returned non-JSON")?;
    }
    info.project_id = extract_project(&lro).or(info.project_id);
    if info.project_id.is_none() && !project_hint.is_empty() {
        info.project_id = Some(project_hint.to_string());
    }
    Ok(info)
}

fn extract_project(v: &Value) -> Option<String> {
    let p = v
        .get("cloudaicompanionProject")
        .or_else(|| v.pointer("/response/cloudaicompanionProject"))?;
    if let Some(s) = p.as_str().filter(|s| !s.trim().is_empty()) {
        return Some(s.trim().to_string());
    }
    p.get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string())
}

/// 账户的项目 id；没有就先 `loadCodeAssist` 并写回 `gemini_project`。
pub async fn ensure_project(
    pool: &SqlitePool,
    account_id: i64,
    access_token: &str,
) -> Result<String> {
    let existing: Option<(String,)> =
        sqlx::query_as("SELECT COALESCE(gemini_project, '') FROM accounts WHERE id = ?")
            .bind(account_id)
            .fetch_optional(pool)
            .await
            .context("failed to read gemini_project")?;
    if let Some((p,)) = existing {
        if !p.trim().is_empty() {
            return Ok(p);
        }
    }
    let info = load_code_assist(access_token, "").await?;
    let project = info
        .project_id
        .ok_or_else(|| anyhow!("Code Assist 未返回项目 id（可能仍在开通中），请稍后重试登录"))?;
    sqlx::query("UPDATE accounts SET gemini_project = ? WHERE id = ?")
        .bind(&project)
        .bind(account_id)
        .execute(pool)
        .await
        .context("failed to persist gemini_project")?;
    Ok(project)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identity {
    pub email: Option<String>,
    pub sub: Option<String>,
    pub name: Option<String>,
}

pub async fn fetch_identity(access_token: &str) -> Result<Identity> {
    let resp = crate::adapters::get_client()
        .get(USERINFO_URL)
        .bearer_auth(access_token)
        .send()
        .await
        .context("userinfo request failed")?;
    let status = resp.status();
    let v: Value = resp.json().await.context("userinfo returned non-JSON")?;
    if !status.is_success() {
        return Err(anyhow!("userinfo failed: HTTP {status}"));
    }
    Ok(Identity {
        email: string_field(&v, "email"),
        sub: string_field(&v, "id").or_else(|| string_field(&v, "sub")),
        name: string_field(&v, "name"),
    })
}

fn summarize_error(v: &Value) -> String {
    v.get("error")
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .or_else(|| v.get("error_description").and_then(Value::as_str))
        .unwrap_or("unknown")
        .to_string()
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cli_credentials_and_rejects_missing_refresh_token() {
        let c = GeminiCreds::from_json(
            r#"{"access_token":"a","refresh_token":"r","expiry_date":"123","scope":"s"}"#,
        )
        .unwrap();
        assert_eq!(c.access_token, "a");
        assert_eq!(c.refresh_token, "r");
        assert_eq!(c.expiry_date, Some(123));
        assert!(GeminiCreds::from_json(r#"{"access_token":"a"}"#).is_err());
        assert!(GeminiCreds::from_json(r#"{"refresh_token":"r"}"#).is_err());
    }

    #[test]
    fn expiry_is_conservative() {
        let mut c = GeminiCreds {
            access_token: "a".into(),
            refresh_token: "r".into(),
            scope: None,
            token_type: None,
            expiry_date: None,
            project_id: None,
            email: None,
            sub: None,
            plan_label: None,
        };
        assert!(c.is_expired(), "missing expiry must refresh");
        c.expiry_date = Some(now_ms() + 120_000);
        assert!(!c.is_expired());
        c.expiry_date = Some(now_ms() - 1);
        assert!(c.is_expired());
    }

    #[test]
    fn json_round_trip_preserves_optional_fields() {
        let c = GeminiCreds {
            access_token: "a".into(),
            refresh_token: "r".into(),
            scope: Some("scope".into()),
            token_type: Some("Bearer".into()),
            expiry_date: Some(42),
            project_id: Some("p".into()),
            email: Some("e@example.com".into()),
            sub: Some("sub".into()),
            plan_label: Some("Pro".into()),
        };
        assert_eq!(GeminiCreds::from_json(&c.to_json()).unwrap(), c);
    }
}
