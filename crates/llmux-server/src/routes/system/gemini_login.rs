//! Google AI Pro（Antigravity 订阅）登录。
//!
//! 上游 OAuth client 不支持设备码（实测 `invalid_client / Invalid client type`），
//! 所以交互是：界面打开授权页 → 用户在 Google 确认 → 浏览器落到
//! `http://localhost:51121/oauth-callback` → 页面打不开时复制地址栏整条 URL
//! （或其中的授权码）粘回来。PKCE verifier 与 state 只存在服务端内存，
//! 15 分钟失效，不落盘、不回显。
//!
//! 另一条入口是粘贴 Antigravity 凭据文件（`token` 嵌套）或扁平 OAuth JSON。
//! 两条都写入同一列：`accounts.gemini_auth_json`（AES-GCM 密文），access token
//! 镜像到 `api_key`。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use axum::extract::Query;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde_json::{json, Value};

use llmux_core::gemini_auth::{self, GeminiCreds};
use llmux_core::gemini_login;

use crate::app::AppState;

const LOGIN_TTL: Duration = Duration::from_secs(15 * 60);
const MAX_WAITING_LOGINS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GeminiLoginStatus {
    Pending,
    Authorizing,
    Completed,
    Failed,
}

impl GeminiLoginStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Authorizing => "authorizing",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone)]
pub struct GeminiLoginSession {
    pub id: String,
    pub account_id: i64,
    pub account_alias: String,
    pub auth_url: String,
    pub state: String,
    pub status: GeminiLoginStatus,
    pub message: String,
    pub identity: Option<gemini_auth::Identity>,
    pub plan_label: Option<String>,
    pub project_id: Option<String>,
    pub model_count: Option<usize>,
    created: Instant,
    verifier: String,
    /// 完成后的会话保留 15 分钟供页面刷新回看；之后由下一次 start 清掉。
    finished_at: Option<Instant>,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn json_error(message: String, status: StatusCode) -> Response {
    crate::error::simple_error(message, status)
}

fn login_guard(account: &llmux_core::adapters::Account) -> Option<String> {
    if !llmux_core::adapters::is_gemini_pro(account) {
        return Some(format!(
            "账户 {} 的类别是 {:?}，不是 gemini-pro —— 这条登录只给 Google AI Pro 账户用（先改账户类别）",
            account.alias, account.category
        ));
    }
    None
}

fn session_json(s: &GeminiLoginSession) -> Value {
    let now = Instant::now();
    let elapsed = s.created.elapsed().as_secs();
    json!({
        "session_id": s.id,
        "account_id": s.account_id,
        "account_alias": s.account_alias,
        "status": s.status.as_str(),
        "auth_url": s.auth_url,
        "state": s.state,
        "remaining_secs": LOGIN_TTL.as_secs().saturating_sub(elapsed),
        "expires_at_ms": now_ms() + (LOGIN_TTL.as_secs().saturating_sub(elapsed) as i64) * 1000,
        "message": s.message,
        "identity": s.identity.as_ref().map(|i| json!({
            "email": i.email,
            "name": i.name,
            "sub": i.sub,
        })),
        "plan_label": s.plan_label,
        "project_id": s.project_id,
        "models": s.model_count,
        // 刻意不返回 verifier / authorization code / token。
    })
}

fn prune(map: &mut HashMap<String, GeminiLoginSession>) {
    let now = Instant::now();
    map.retain(|_, s| match s.status {
        GeminiLoginStatus::Pending | GeminiLoginStatus::Authorizing => s.created.elapsed() < LOGIN_TTL,
        GeminiLoginStatus::Completed | GeminiLoginStatus::Failed => s
            .finished_at
            .map(|t| t.elapsed() < Duration::from_secs(15 * 60))
            .unwrap_or(false),
    });
}

async fn load_account(state: &AppState, id: i64) -> Result<llmux_core::adapters::Account, Response> {
    match llmux_core::aggregate::get_account_by_id(&state.pool, id, &state.master_key).await {
        Ok(Some(a)) => Ok(a),
        Ok(None) => Err(json_error(format!("Account {id} not found"), StatusCode::NOT_FOUND)),
        Err(e) => Err(json_error(
            format!("Failed to load account: {e}"),
            StatusCode::INTERNAL_SERVER_ERROR,
        )),
    }
}

/// 登录成功后的统一收尾：写凭据、清模型缓存。
async fn persist(
    state: &AppState,
    account_id: i64,
    mut creds: GeminiCreds,
    project_hint: &str,
) -> Result<(GeminiCreds, Option<gemini_auth::Identity>, Option<String>, String), String> {
    // userinfo 只用于回显，失败不影响凭据本身。
    let identity = gemini_auth::fetch_identity(&creds.access_token).await.ok();
    let mut warning = String::new();
    match gemini_auth::load_code_assist(&creds.access_token, project_hint).await {
        Ok(info) => {
            if let Some(p) = info.project_id {
                creds.project_id = Some(p);
            }
            if let Some(name) = info.tier_name {
                creds.plan_label = Some(name);
            } else if let Some(id) = info.tier_id {
                creds.plan_label = Some(id);
            }
            creds.plan_label = creds.plan_label.or_else(|| Some("Google AI Pro".to_string()));
        }
        Err(e) => {
            warning = format!("凭据已保存，但 Antigravity 项目查询失败：{e}");
            tracing::warn!("🔑 gemini-pro loadCodeAssist failed for account {account_id}: {e}");
        }
    }
    if let Some(i) = &identity {
        creds.email = i.email.clone();
        creds.sub = i.sub.clone();
    }
    gemini_auth::save_login_doc(&state.pool, account_id, &creds, &state.master_key)
        .await
        .map_err(|e| format!("凭据保存失败：{e}"))?;
    // 清掉这台账户的持久模型缓存占位与进程内缓存，下一次加载会走
    // `:fetchAvailableModels` 拉账户级清单。
    sqlx::query("DELETE FROM account_model_cache WHERE account_id = ?")
        .bind(account_id)
        .execute(&state.pool)
        .await
        .ok();
    state.model_cache.lock().unwrap().clear();
    let project = creds.project_id.clone();
    Ok((creds, identity, project, warning))
}

/// POST /api/system/gemini-login {"account_id": 123}
pub async fn start_gemini_login(
    Extension(state): Extension<AppState>,
    Json(body): Json<Value>,
) -> Response {
    let Some(account_id) = body.get("account_id").and_then(Value::as_i64) else {
        return json_error("Missing 'account_id'".to_string(), StatusCode::BAD_REQUEST);
    };
    let account = match load_account(&state, account_id).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    if let Some(reason) = login_guard(&account) {
        return json_error(reason, StatusCode::BAD_REQUEST);
    }
    let waiting = {
        let Ok(mut map) = state.gemini_logins.lock() else {
            return json_error("login registry poisoned".to_string(), StatusCode::INTERNAL_SERVER_ERROR);
        };
        prune(&mut map);
        map.values()
            .filter(|s| {
                s.status == GeminiLoginStatus::Pending || s.status == GeminiLoginStatus::Authorizing
            })
            .count()
    };
    if waiting >= MAX_WAITING_LOGINS {
        return json_error(
            format!("已有 {waiting} 个 Gemini 登录在等授权，先取消一个再发起"),
            StatusCode::TOO_MANY_REQUESTS,
        );
    }

    let pkce = gemini_login::new_pkce();
    let login_state = gemini_login::new_state();
    let auth_url = match gemini_login::build_auth_url(&login_state, &pkce.challenge) {
        Ok(url) => url,
        Err(e) => {
            return json_error(
                format!("Gemini 登录未配置：{e}"),
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        }
    };
    let session_id = uuid::Uuid::new_v4().to_string();
    let session = GeminiLoginSession {
        id: session_id.clone(),
        account_id,
        account_alias: account.alias.clone(),
        auth_url,
        state: login_state,
        status: GeminiLoginStatus::Pending,
        message: String::new(),
        identity: None,
        plan_label: None,
        project_id: None,
        model_count: None,
        created: Instant::now(),
        verifier: pkce.verifier,
        finished_at: None,
    };
    let view = session_json(&session);
    let Ok(mut map) = state.gemini_logins.lock() else {
        return json_error("login registry poisoned".to_string(), StatusCode::INTERNAL_SERVER_ERROR);
    };
    map.insert(session_id.clone(), session);
    tracing::info!("🔑 Gemini 登录已发起：账户 {}（会话 {session_id}）", account.alias);
    Json(view).into_response()
}

/// POST /api/system/gemini-login/complete {"session_id", "state"?, "code"}
pub async fn complete_gemini_login(
    Extension(state): Extension<AppState>,
    Json(body): Json<Value>,
) -> Response {
    let Some(session_id) = body.get("session_id").and_then(Value::as_str) else {
        return json_error("Missing 'session_id'".to_string(), StatusCode::BAD_REQUEST);
    };
    let Some(raw_code) = body.get("code").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) else {
        return json_error("Missing 'code'".to_string(), StatusCode::BAD_REQUEST);
    };
    let (code, url_state) = gemini_login::extract_code_and_state(raw_code);
    if code.trim().is_empty() {
        return json_error("授权码为空".to_string(), StatusCode::BAD_REQUEST);
    }
    let provided_state = body
        .get("state")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or(url_state);

    let (account_id, alias, verifier) = {
        let Ok(mut map) = state.gemini_logins.lock() else {
            return json_error("login registry poisoned".to_string(), StatusCode::INTERNAL_SERVER_ERROR);
        };
        prune(&mut map);
        let Some(s) = map.get_mut(session_id) else {
            return json_error(format!("Session {session_id} not found"), StatusCode::NOT_FOUND);
        };
        if s.status != GeminiLoginStatus::Pending {
            return json_error(
                format!("会话状态是 {}，授权码只能提交一次", s.status.as_str()),
                StatusCode::CONFLICT,
            );
        }
        if s.created.elapsed() >= LOGIN_TTL {
            s.status = GeminiLoginStatus::Failed;
            s.message = "登录窗口已过期，请重新发起".to_string();
            s.finished_at = Some(Instant::now());
            return json_error(s.message.clone(), StatusCode::GONE);
        }
        if let Some(got) = provided_state.as_deref() {
            if got != s.state {
                return json_error("state 不匹配，请重新发起登录".to_string(), StatusCode::BAD_REQUEST);
            }
        }
        // 单次性：先置 Authorizing，再出锁做网络请求。
        s.status = GeminiLoginStatus::Authorizing;
        (
            s.account_id,
            s.account_alias.clone(),
            s.verifier.clone(),
        )
    };

    let outcome = async {
        let creds = gemini_login::exchange_code(&code, &verifier).await?;
        let project_hint: String = sqlx::query_scalar(
            "SELECT COALESCE(gemini_project, '') FROM accounts WHERE id = ?",
        )
        .bind(account_id)
        .fetch_optional(&state.pool)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
        persist(&state, account_id, creds, &project_hint)
            .await
            .map_err(anyhow::Error::msg)
    }
    .await;

    let (creds, identity, project, warning) = match outcome {
        Ok(v) => v,
        Err(e) => {
            let msg = format!("{e}");
            if let Ok(mut map) = state.gemini_logins.lock() {
                if let Some(s) = map.get_mut(session_id) {
                    s.status = GeminiLoginStatus::Failed;
                    s.message = msg.clone();
                    s.finished_at = Some(Instant::now());
                }
            }
            tracing::warn!("🔑 Gemini 登录失败：账户 {alias}（会话 {session_id}）：{msg}");
            return json_error(msg, StatusCode::BAD_REQUEST);
        }
    };

    let view = if let Ok(mut map) = state.gemini_logins.lock() {
        if let Some(s) = map.get_mut(session_id) {
            s.status = GeminiLoginStatus::Completed;
            s.message = warning.clone();
            s.identity = identity.clone();
            s.plan_label = creds.plan_label.clone();
            s.project_id = project.clone();
            s.model_count = None;
            s.finished_at = Some(Instant::now());
            Some(session_json(s))
        } else {
            None
        }
    } else {
        None
    };
    tracing::info!(
        "🔑 Gemini 登录完成：账户 {alias}，邮箱 {}，项目 {}",
        identity.as_ref().and_then(|i| i.email.as_deref()).unwrap_or("?"),
        project.as_deref().unwrap_or("?")
    );
    match view {
        Some(v) => Json(v).into_response(),
        None => json_error("会话在完成前被清理".to_string(), StatusCode::GONE),
    }
}

/// POST /api/system/gemini-login/import {"account_id", "oauth_creds_json"}
pub async fn import_gemini_creds(
    Extension(state): Extension<AppState>,
    Json(body): Json<Value>,
) -> Response {
    let Some(account_id) = body.get("account_id").and_then(Value::as_i64) else {
        return json_error("Missing 'account_id'".to_string(), StatusCode::BAD_REQUEST);
    };
    let account = match load_account(&state, account_id).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    if let Some(reason) = login_guard(&account) {
        return json_error(reason, StatusCode::BAD_REQUEST);
    }
    let raw = match body.get("oauth_creds_json") {
        Some(Value::String(s)) => s.clone(),
        Some(v @ Value::Object(_)) => v.to_string(),
        _ => return json_error("Missing 'oauth_creds_json'".to_string(), StatusCode::BAD_REQUEST),
    };
    let creds = match GeminiCreds::from_json(&raw) {
        Ok(c) => c,
        Err(e) => return json_error(format!("凭据文件无效：{e}"), StatusCode::BAD_REQUEST),
    };
    let creds = if creds.is_expired() {
        match creds.refresh().await {
            Ok(next) => next,
            Err(e) => {
                return json_error(
                    format!("凭据已过期且刷新失败（需要重新登录或提供新的 Antigravity 凭据）：{e}"),
                    StatusCode::BAD_REQUEST,
                )
            }
        }
    } else {
        creds
    };
    let project_hint: String = sqlx::query_scalar(
        "SELECT COALESCE(gemini_project, '') FROM accounts WHERE id = ?",
    )
    .bind(account_id)
    .fetch_optional(&state.pool)
    .await
    .ok()
    .flatten()
    .unwrap_or_default();
    match persist(&state, account_id, creds, &project_hint).await {
        Ok((saved, identity, project, warning)) => {
            tracing::info!(
                "🔑 Gemini 凭据已导入：账户 {}，邮箱 {}",
                account.alias,
                identity.as_ref().and_then(|i| i.email.as_deref()).unwrap_or("?")
            );
            Json(json!({
                "success": true,
                "identity": identity.map(|i| json!({ "email": i.email, "name": i.name, "sub": i.sub })),
                "plan_label": saved.plan_label,
                "project_id": project,
                "models": null,
                "message": warning,
            }))
            .into_response()
        }
        Err(e) => json_error(e, StatusCode::BAD_REQUEST),
    }
}

/// GET /api/system/gemini-login[?session_id=]
pub async fn get_gemini_login(
    Extension(state): Extension<AppState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let Ok(map) = state.gemini_logins.lock() else {
        return json_error("login registry poisoned".to_string(), StatusCode::INTERNAL_SERVER_ERROR);
    };
    if let Some(id) = query.get("session_id").filter(|s| !s.is_empty()) {
        return match map.get(id) {
            Some(s) => Json(session_json(s)).into_response(),
            None => json_error(format!("Session {id} not found"), StatusCode::NOT_FOUND),
        };
    }
    let sessions: Vec<Value> = map.values().map(session_json).collect();
    Json(json!({ "sessions": sessions })).into_response()
}

/// POST /api/system/gemini-login-cancel {"session_id"}
pub async fn cancel_gemini_login(
    Extension(state): Extension<AppState>,
    Json(body): Json<Value>,
) -> Response {
    let Some(id) = body.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return json_error("Missing 'session_id'".to_string(), StatusCode::BAD_REQUEST);
    };
    let Ok(mut map) = state.gemini_logins.lock() else {
        return json_error("login registry poisoned".to_string(), StatusCode::INTERNAL_SERVER_ERROR);
    };
    let Some(s) = map.get_mut(id) else {
        return json_error(format!("Session {id} not found"), StatusCode::NOT_FOUND);
    };
    if s.status == GeminiLoginStatus::Pending {
        s.status = GeminiLoginStatus::Failed;
        s.message = "已取消".to_string();
        s.finished_at = Some(Instant::now());
    }
    Json(json!({ "success": true, "session": session_json(s) })).into_response()
}