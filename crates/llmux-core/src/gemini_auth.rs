//! Google AI Pro（Antigravity 订阅）凭据生命周期。
//!
//! 凭据来自 Antigravity 客户端的“使用 Google 登录”：OAuth JSON 形状是
//! `{access_token, refresh_token, scope, token_type, expiry_date}`；Antigravity
//! 自己的凭据文件把同一组字段放在 `token` 下，两种形状都接受。本模块只负责
//! 解析/刷新/落库；登录交互在 `gemini_login.rs`，上游请求在 `code_assist.rs`。
//!
//! 存储约定（迁移 0040）：
//! - `accounts.gemini_auth_json` 存**整份 JSON 的 AES-GCM 密文**；
//! - `accounts.api_key` 同时加密保存 access_token（沿用现有账户加载路径，
//!   传输层拿到的就是 `Account.api_key`，不需要扩展 `Account` 结构）；
//! - `accounts.gemini_project` 存 Antigravity 的 `cloudaicompanionProject` 明文。
//!
//! 两条凭据列必须一起更新；任何失败都保留旧值，绝不清空。

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::SqlitePool;

use crate::crypto::{decrypt_api_key, encrypt_api_key};

// OAuth 客户端凭据只从环境读取：安装型应用的 id/secret 虽然公开，但写进仓库
// 会触发 GitHub 的 secret scanning，也会让凭据轮换必须改代码。缺失时明确报错，
// 不要用空值悄悄发出必然失败的 token 请求。

pub const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const USERINFO_URL: &str = "https://www.googleapis.com/oauth2/v2/userinfo";
/// 本机回环回调。浏览器打不开这个页面也没关系：复制地址栏整条 URL 粘回界面即可。
pub const REDIRECT_URI: &str = "http://localhost:51121/oauth-callback";
/// Antigravity 客户端实际使用的 v1internal 主机（不是已退役的 Gemini CLI 主机）。
pub const ANTIGRAVITY_BASE: &str = "https://daily-cloudcode-pa.googleapis.com/v1internal";
/// Antigravity Hub 客户端身份。Cloud Code 只对 Hub ≥2.23.0 开放 Gemini 4；
/// 旧的 `antigravity/cli/...` 会拿到 403 `SUBSCRIPTION_REQUIRED`。
pub const ANTIGRAVITY_USER_AGENT: &str =
    "antigravity/hub/2.24.0 (aidev_client; os_type=darwin; arch=arm64; cl=1000335682)";
/// onboardUser / LRO 轮询沿用 Node 客户端的 `X-Goog-Api-Client`。
pub const ANTIGRAVITY_GOOG_API_CLIENT: &str = "gl-node/22.21.1";
/// `loadCodeAssist` / `onboardUser` 没有返回项目时使用的 Hub 公共项目。
/// Antigravity Hub 自身也是这么兜底的；空 project 会触发 403 SUBSCRIPTION_REQUIRED。
pub const ANTIGRAVITY_DEFAULT_PROJECT: &str = "rising-fact-p41fc";
pub const SCOPES: &[&str] = &[
    "https://www.googleapis.com/auth/cloud-platform",
    "https://www.googleapis.com/auth/userinfo.email",
    "https://www.googleapis.com/auth/userinfo.profile",
    "https://www.googleapis.com/auth/aicode",
    "https://www.googleapis.com/auth/cclog",
    "https://www.googleapis.com/auth/experimentsandconfigs",
];

/// 提前 60 秒判过期，避免请求发出时刚好过期。
const EXPIRY_BUFFER_MS: i64 = 60_000;

fn require_env(name: &str) -> Result<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| anyhow!("{name} is not configured"))
}

pub fn client_id() -> Result<String> {
    require_env("GEMINI_OAUTH_CLIENT_ID")
}

pub fn client_secret() -> Result<String> {
    require_env("GEMINI_OAUTH_CLIENT_SECRET")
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
    /// 接受 Antigravity 凭据文件（`token` 嵌套）与扁平 OAuth JSON，也兼容已有
    /// 扩展字段；缺 refresh_token 直接拒绝，否则账户会在 access token 过期后
    /// 永久锁死。
    pub fn from_json(text: &str) -> Result<Self> {
        let v: Value = serde_json::from_str(text).context("gemini oauth json is not valid JSON")?;
        let token = v.get("token").filter(|t| t.is_object());
        let field = |name: &str| {
            token
                .and_then(|t| string_field(t, name))
                .or_else(|| string_field(&v, name))
                .unwrap_or_default()
        };
        let access_token = field("access_token").trim().to_string();
        let refresh_token = field("refresh_token").trim().to_string();
        if access_token.is_empty() {
            return Err(anyhow!("gemini oauth json missing access_token"));
        }
        if refresh_token.is_empty() {
            return Err(anyhow!("gemini oauth json missing refresh_token"));
        }
        let non_empty = |s: String| (!s.is_empty()).then_some(s);
        let expiry_date = token
            .and_then(|t| t.get("expiry").and_then(parse_i64))
            .or_else(|| v.get("expiry_date").and_then(parse_i64));
        Ok(Self {
            access_token,
            refresh_token,
            scope: non_empty(field("scope")),
            token_type: non_empty(field("token_type")),
            expiry_date,
            project_id: non_empty(field("project_id")),
            email: non_empty(field("email")),
            sub: non_empty(field("sub")),
            plan_label: non_empty(field("plan_label")),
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
        let client_id = client_id()?;
        let client_secret = client_secret()?;
        let resp = crate::adapters::get_client()
            .post(TOKEN_URL)
            .form(&[
                ("grant_type", "refresh_token"),
                ("client_id", client_id.as_str()),
                ("client_secret", client_secret.as_str()),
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
    crate::protocol::invalidate_account(account_id);
    Ok(())
}

/// Persist a newly authorized/imported login and invalidate its balance cache.
pub async fn save_login_doc(
    pool: &SqlitePool,
    account_id: i64,
    creds: &GeminiCreds,
    secret: &str,
) -> Result<()> {
    let doc_cipher = encrypt_api_key(&creds.to_json(), secret)?;
    let access_cipher = encrypt_api_key(&creds.access_token, secret)?;
    let project = creds.project_id.clone().unwrap_or_default();
    sqlx::query("UPDATE accounts SET api_key = ?, gemini_auth_json = ?, gemini_project = ?, limits_cache = NULL, limits_cache_updated_at = NULL WHERE id = ?")
        .bind(access_cipher).bind(doc_cipher).bind(project).bind(account_id)
        .execute(pool).await.context("failed to persist gemini-pro login credentials")?;
    crate::protocol::invalidate_account(account_id);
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

/// `loadCodeAssist`：拿项目 id 与套餐名。Antigravity 的 metadata 只能是
/// `{"ideType":"ANTIGRAVITY"}`；Gemini CLI 的 IDE_UNSPECIFIED / GEMINI 形状
/// 会被当成另一条已退役通道。没有项目时走 onboardUser 并轮询 LRO。
pub async fn load_code_assist(access_token: &str, project_hint: &str) -> Result<CodeAssistInfo> {
    let client = crate::adapters::get_client();
    let body = json!({ "metadata": { "ideType": "ANTIGRAVITY" } });
    let resp = client
        .post(format!("{}:loadCodeAssist", ANTIGRAVITY_BASE))
        .header("user-agent", ANTIGRAVITY_USER_AGENT)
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

    // 首次登录：按允许的 tier 走 onboardUser。Antigravity 的 LRO 用重复
    // POST 推进（不是 GET operation 路径），字段是 snake_case。
    let tier = info
        .tier_id
        .clone()
        .or_else(|| {
            value
                .get("allowedTiers")
                .and_then(Value::as_array)
                .and_then(|a| {
                    a.iter()
                        .find(|t| t.get("isDefault").and_then(Value::as_bool) == Some(true))
                        .or_else(|| a.first())
                })
                .and_then(|t| t.get("id"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| "free-tier".to_string());
    let onboard = json!({
        "tier_id": tier,
        "metadata": {
            "ide_type": "ANTIGRAVITY",
            "ide_version": "1.3.3",
            "ide_name": "antigravity",
        }
    });
    let mut lro = Value::Null;
    for attempt in 1..=5 {
        if attempt > 1 {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
        lro = client
            .post(format!("{}:onboardUser", ANTIGRAVITY_BASE))
            .header("user-agent", ANTIGRAVITY_USER_AGENT)
            .header("x-goog-api-client", ANTIGRAVITY_GOOG_API_CLIENT)
            .bearer_auth(access_token)
            .json(&onboard)
            .send()
            .await
            .context("onboardUser request failed")?
            .json()
            .await
            .context("onboardUser returned non-JSON")?;
        if lro.get("done").and_then(Value::as_bool).unwrap_or(false) {
            if let Some(err) = lro.get("error") {
                return Err(anyhow!("onboardUser failed: {}", summarize_error(err)));
            }
            break;
        }
    }
    info.project_id = extract_project(&lro).or(info.project_id);
    if info.project_id.is_none() && !project_hint.is_empty() {
        info.project_id = Some(project_hint.to_string());
    }
    // 个人 Google 账号的 onboardUser 可能返回 `cloudaicompanionProject: {}`。
    // Hub 客户端在拿不到项目时固定用公共项目；不兜底就会带着空 project 发请求，
    // 上游回报 403 SUBSCRIPTION_REQUIRED（不是账号没订阅）。
    info.project_id
        .get_or_insert_with(|| ANTIGRAVITY_DEFAULT_PROJECT.to_string());
    Ok(info)
}

fn extract_project(v: &Value) -> Option<String> {
    // Antigravity 的 LRO 结果把项目放在 `response` 里，字段名也可能是
    // `projectId` / `project`；兼容这些形状，免得首登拿到项目却报「未开通」。
    for pointer in [
        "/cloudaicompanionProject",
        "/response/cloudaicompanionProject",
        "/projectId",
        "/project",
        "/response/projectId",
        "/response/project",
    ] {
        let Some(p) = v.pointer(pointer) else {
            continue;
        };
        if let Some(s) = p.as_str().filter(|s| !s.trim().is_empty()) {
            return Some(s.trim().to_string());
        }
        if let Some(s) = p.get("id").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
            return Some(s.trim().to_string());
        }
    }
    None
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
        .ok_or_else(|| anyhow!("Antigravity 未返回项目 id（可能仍在开通中），请稍后重试登录"))?;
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
    fn unset_oauth_env_is_an_error_not_an_empty_client() {
        // 用确定不存在的变量名，避免依赖（也不会修改）真实进程环境。
        let err = require_env("GEMINI_OAUTH_CLIENT_ID_UNSET_FOR_TEST").unwrap_err();
        assert!(err.to_string().contains("not configured"));
    }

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
    fn parses_antigravity_token_file_shape() {
        let c = GeminiCreds::from_json(
            r#"{"auth_method":"oauth","token":{"access_token":"a","refresh_token":"r","expiry":9999999999999},"email":"me@example.com"}"#,
        )
        .unwrap();
        assert_eq!(c.access_token, "a");
        assert_eq!(c.refresh_token, "r");
        assert_eq!(c.expiry_date, Some(9_999_999_999_999));
        assert_eq!(c.email.as_deref(), Some("me@example.com"));

        // ISO 时间串先当过期：ensure_fresh 会立刻刷新并写回毫秒时间戳。
        let iso = GeminiCreds::from_json(
            r#"{"token":{"access_token":"a","refresh_token":"r","expiry":"2026-11-30T00:00:00Z"}}"#,
        )
        .unwrap();
        assert!(iso.is_expired());
    }

    #[test]
    fn extracts_project_from_antigravity_response_shapes() {
        assert_eq!(
            extract_project(&json!({"cloudaicompanionProject": "p1"})).as_deref(),
            Some("p1")
        );
        assert_eq!(
            extract_project(&json!({"response": {"projectId": "p2"}})).as_deref(),
            Some("p2")
        );
        assert_eq!(
            extract_project(&json!({"response": {"project": {"id": "p3"}}})).as_deref(),
            Some("p3")
        );
        assert_eq!(extract_project(&json!({"done": true})), None);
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
