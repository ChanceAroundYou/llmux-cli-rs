use axum::extract::Path;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use llmux_core::adapters::Account;
use llmux_core::crypto::encrypt_api_key;
use llmux_core::dispatcher::resolve_provider_type;
use serde_json::{json, Value};

use crate::app::AppState;
use crate::routes::models::fetch_provider_models;

/// 固定地址账户（只有 codex）的上游地址由代码决定，不接受用户配置。
/// 创建/更新时把端点钉成固定值并**覆盖**客户端传来的任何 URL —— 不是忽略，
/// 否则库里会留着没人用的旧地址（`http://codex-api:18080/v1` 就是退役 sidecar
/// 留下的），下次排障还会照着它去查一个不存在的容器。
///
/// codex 只留 responses：它的后端只认这一个形状，留个 chat 端点只会让
/// 「别名配成 /chat」时静默拼出 `…/codex/chat/completions` 这种不存在的路径。
/// zen 是普通账户同形，地址账户自配（spec 选了"账户自配"）—— 不进这个函数。
///
/// [`CODEX_BACKEND_BASE`]: llmux_core::codex_compat::CODEX_BACKEND_BASE
fn pin_fixed_endpoints(
    category: &str,
    base_url: &mut Option<String>,
    chat_endpoint: &mut Option<String>,
    responses_endpoint: &mut Option<String>,
    messages_endpoint: &mut Option<String>,
    default_protocol: &mut String,
) {
    if category == "gemini-pro" {
        // Antigravity 只有一条固定入口；真实 URL 与 body 包装由
        // `code_assist::build_request` 构造，这里写回基址只为 UI/校验有值。
        let fixed = llmux_core::gemini_auth::ANTIGRAVITY_BASE.to_string();
        *base_url = Some(fixed.clone());
        *chat_endpoint = Some(fixed);
        *responses_endpoint = None;
        *messages_endpoint = None;
        *default_protocol = "chat".to_string();
        return;
    }
    if category != "codex" {
        return;
    }
    let fixed = llmux_core::codex_compat::CODEX_BACKEND_BASE.to_string();
    *base_url = Some(fixed.clone());
    *responses_endpoint = Some(fixed);
    *chat_endpoint = None;
    *messages_endpoint = None;
    *default_protocol = "responses".to_string();
}

#[derive(serde::Deserialize, Default)]
pub struct BalanceQuery {
    #[serde(default)]
    force: bool,
}

const BALANCE_TTL: u64 = 300;
const FAILURE_TTL: u64 = 30;

#[tokio::test]
async fn balance_handlers_share_capacity_without_blocking_cache_hits_or_background() {
    use axum::extract::Query;
    use tokio::time::{timeout, Duration};
    let state = crate::app::test_state().await;
    let id = sqlx::query("INSERT INTO accounts(alias,provider_id,api_key,balance_provider,limits_cache,limits_cache_updated_at) VALUES('budget','custom','','newapi',?,CURRENT_TIMESTAMP)")
        .bind(json!({"ok":true,"provider":"newapi","summary":"42"}).to_string())
        .execute(&state.pool).await.unwrap().last_insert_rowid();
    let slots = &state.balance_probe_slots;
    assert_eq!(slots.available_permits(), 2);
    let held = slots.acquire_many(2).await.unwrap();
    let request = |force| get_account_balance(Extension(state.clone()), Path(id), Query(BalanceQuery { force }));
    let background = || get_account_balance_inner(Extension(state.clone()), Path(id), Query(BalanceQuery { force: true }), true);
    let limit = Duration::from_secs(2);
    assert_eq!(timeout(limit, request(false)).await.unwrap().status(), StatusCode::OK);
    assert_eq!(timeout(limit, background()).await.unwrap().status(), StatusCode::TOO_MANY_REQUESTS);
    drop(held);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    sqlx::query("UPDATE accounts SET base_url = ? WHERE id = ?")
        .bind(format!("http://{}/v1", listener.local_addr().unwrap())).bind(id)
        .execute(&state.pool).await.unwrap();
    {
        let mut foreground = Box::pin(request(true));
        // Wait for a real connection, not a timer: the request owns both locks now.
        let _connection = tokio::select! {
            conn = timeout(limit, listener.accept()) => conn.unwrap().unwrap(),
            _ = &mut foreground => panic!("probe finished before connecting"),
        };
        assert_eq!(slots.available_permits(), 1);
        assert_eq!(timeout(limit, background()).await.unwrap().status(), StatusCode::TOO_MANY_REQUESTS);
    }
    assert_eq!(timeout(limit, request(false)).await.unwrap().status(), StatusCode::OK);
    assert_eq!(slots.available_permits(), 2);
}

#[tokio::test]
async fn refresh_gate_deduplicates_and_sheds_without_waiters() {
    let gate = RefreshGate::default();
    let first = gate.try_run(1, std::future::pending()).unwrap();
    assert!(gate.try_run(1, async { panic!("duplicate") }).is_none());
    let second = gate.try_run(2, std::future::pending()).unwrap();
    assert!(gate.try_run(3, async { panic!("over capacity") }).is_none());
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    gate.try_run(1, async { true }).unwrap().await.unwrap();
    second.abort();
    let _ = second.await;
    gate.try_run(2, async { false }).unwrap().await.unwrap();
    assert!(gate.try_run(2, async { panic!("failure backoff") }).is_none());
}

// Acquire before spawning: no waiting task per account during a burst.
#[derive(Clone, Default)]
struct RefreshGate(std::sync::Arc<std::sync::Mutex<RefreshState>>);

#[derive(Default)]
struct RefreshState {
    running: std::collections::HashSet<i64>,
    failures: std::collections::VecDeque<(i64, std::time::Instant)>,
}

struct RefreshSlot(RefreshGate, i64);
impl Drop for RefreshSlot {
    fn drop(&mut self) {
        let RefreshGate(state) = &self.0;
        state.lock().unwrap_or_else(|e| e.into_inner()).running.remove(&self.1);
    }
}

impl RefreshGate {
    fn try_run(&self, id: i64, work: impl std::future::Future<Output = bool> + Send + 'static)
        -> Option<tokio::task::JoinHandle<()>> {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        while state.failures.front().is_some_and(|(_, at)| at.elapsed().as_secs() >= FAILURE_TTL) {
            state.failures.pop_front();
        }
        if state.running.len() >= 2 || state.failures.iter().any(|(key, _)| *key == id)
            || !state.running.insert(id) { return None; }
        drop(state);
        let slot = RefreshSlot(self.clone(), id);
        Some(tokio::spawn(async move {
            if !work.await {
                let RefreshGate(state) = &slot.0;
                let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
                if state.failures.len() >= 256 { state.failures.pop_front(); }
                state.failures.push_back((id, std::time::Instant::now()));
            }
            drop(slot);
        }))
    }
}

pub(crate) fn schedule_balance_refresh(state: AppState, id: i64) {
    static GATE: std::sync::LazyLock<RefreshGate> = std::sync::LazyLock::new(Default::default);
    GATE.try_run(id, async move {
        get_account_balance_inner(Extension(state), Path(id), axum::extract::Query(BalanceQuery::default()), true)
            .await.status().is_success()
    });
}

fn balance_endpoints(row: &sqlx::sqlite::SqliteRow) -> Vec<String> {
    use sqlx::Row;
    ["base_url", "anthropic_base_url", "chat_endpoint", "responses_endpoint", "messages_endpoint"]
        .iter().filter_map(|col| row.try_get::<String, _>(*col).ok()).collect()
}

fn cached_balance(row: &sqlx::sqlite::SqliteRow, provider: &str) -> Option<(u64, Value)> {
    use sqlx::Row;
    let at = u64::try_from(row.try_get::<i64, _>("cache_ts").ok()?).ok()?;
    let value: Value = serde_json::from_str(row.try_get::<&str, _>("limits_cache").ok()?).ok()?;
    (at > 0 && value["provider"] == provider && value["ok"].is_boolean()).then_some((at, value))
}

/// Returns the shared cache deadline in Unix milliseconds, clipped by a future reset.
fn balance_cache_deadline_ms(value: &Value, at: u64) -> u64 {
    let failed = value["ok"] != true || value["refresh_failed"] == true;
    let since = if failed { value["failed_at"].as_u64().unwrap_or(at) } else { at };
    let mut deadline = since.saturating_add(if failed { FAILURE_TTL } else { BALANCE_TTL }).saturating_mul(1000);
    if !failed {
        if let Some(reset) = value["windows"].as_array().into_iter().flatten()
            .filter_map(|window| window["resets_at"].as_u64())
            .filter(|ms| *ms > at.saturating_mul(1000)).min() {
            deadline = deadline.min(reset);
        }
    }
    deadline
}

/// A reset only invalidates a sample taken before that reset.
pub fn balance_refresh_eligible(value: Option<&Value>, at: u64, now: u64) -> bool {
    let Some(value) = value else { return true; };
    now.saturating_mul(1000) >= balance_cache_deadline_ms(value, at)
}

fn balance_snapshot(row: &sqlx::sqlite::SqliteRow) -> Option<Value> {
    use sqlx::Row;
    let explicit = row.try_get::<&str, _>("balance_provider").unwrap_or_default();
    if explicit.trim().eq_ignore_ascii_case("none") { return None; }
    let endpoints = balance_endpoints(row);
    let kind = llmux_core::balance::detect_kind(row.try_get("provider_id").unwrap_or_default(),
        &endpoints.iter().map(String::as_str).collect::<Vec<_>>(), explicit)?;
    let (at, mut value) = cached_balance(row, kind.as_str())?;
    let now = chrono_now_secs();
    let deadline = balance_cache_deadline_ms(&value, at);
    if now.saturating_mul(1000) >= deadline { return None; }
    let failed = value["ok"] == false || value["refresh_failed"].as_bool().unwrap_or(false);
    value["cached_at"] = json!(at.saturating_mul(1000));
    value["stale"] = json!(failed && value["ok"] == true);
    value["refresh_failed"] = json!(value["refresh_failed"] == true);
    Some(json!({"success": value["ok"], "balance": value, "updated_at": at,
        "valid_until_ms": deadline}))
}

pub(crate) fn balance_status(row: &sqlx::sqlite::SqliteRow) -> &'static str {
    fresh_balance(row, None).map_or_else(|status| status, |_| "fresh")
}

pub(crate) fn fresh_balance(row: &sqlx::sqlite::SqliteRow, refresh: Option<(&AppState, i64)>) -> Result<Value, &'static str> {
    use sqlx::Row;
    let explicit = row.try_get::<&str, _>("balance_provider").unwrap_or_default();
    if explicit.trim().eq_ignore_ascii_case("none") { return Err("disabled"); }
    let endpoints = balance_endpoints(row);
    let Some(kind) = llmux_core::balance::detect_kind(
        row.try_get("provider_id").unwrap_or_default(),
        &endpoints.iter().map(String::as_str).collect::<Vec<_>>(), explicit,
    ) else { return Err("unknown"); };
    let cached = cached_balance(row, kind.as_str());
    let now = chrono_now_secs();
    if let Some((state, id)) = refresh {
        use llmux_core::balance::BalanceKind::*;
        if matches!(kind, ChatGPT | Antigravity | CommandCode | OpenCode | OpenCodeGo | Api123 | Bailian)
            && cached.as_ref().is_none_or(|(at, v)| balance_refresh_eligible(Some(v), *at, now)) {
            schedule_balance_refresh(state.clone(), id);
        }
    }
    let Some((at, value)) = cached else { return Err("unknown"); };
    if value["ok"] == false { return Err("failed"); }
    if value["refresh_failed"] == true { return Err("refresh_failed"); }
    match now.checked_sub(at) {
        Some(age) if age < BALANCE_TTL => Ok(value),
        _ => Err("stale"),
    }
}

fn balance_response(mut value: Value, at: u64, failed: bool) -> Response {
    value["cached_at"] = json!(at * 1000);
    value["stale"] = json!(failed && value["ok"] == true);
    value["refresh_failed"] = json!(failed);
    Json(json!({"success": value["ok"], "balance": value, "updated_at": at})).into_response()
}

/// GET /api/accounts/:id/balance — probe the upstream balance/usage endpoint
/// for this account and cache the normalized result into `limits_cache`.
pub async fn get_account_balance(
    Extension(state): Extension<AppState>,
    Path(id): Path<i64>,
    axum::extract::Query(query): axum::extract::Query<BalanceQuery>,
) -> Response {
    get_account_balance_inner(Extension(state), Path(id), axum::extract::Query(query), false).await
}

async fn get_account_balance_inner(
    Extension(state): Extension<AppState>,
    Path(id): Path<i64>,
    axum::extract::Query(query): axum::extract::Query<BalanceQuery>,
    background: bool,
) -> Response {
    use sqlx::Row as _;
    // One lock order for foreground and background probes: account lock, cache lookup,
    // then semaphore. No task holds a global probe slot while waiting for account mutex.
    static LOCKS: std::sync::LazyLock<Vec<tokio::sync::Mutex<()>>> = std::sync::LazyLock::new(||
        (0..256).map(|_| tokio::sync::Mutex::new(())).collect());
    let lock = &LOCKS[id as usize % LOCKS.len()];
    let _guard = if background {
        match lock.try_lock() {
            Ok(guard) => guard,
            Err(_) => return crate::error::simple_error("余额查询并发繁忙", StatusCode::TOO_MANY_REQUESTS),
        }
    } else {
        lock.lock().await
    };
    let row = match sqlx::query(
        "SELECT limits_cache, unixepoch(limits_cache_updated_at) AS cache_ts, alias, category, provider_id, api_key, base_url, anthropic_base_url, chat_endpoint, responses_endpoint, messages_endpoint, balance_provider, balance_auth, codex_auth_json FROM accounts WHERE id = ? AND COALESCE(category,'') NOT IN ('dots','zen_free','zen-free')",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await
    {
        Ok(Some(r)) => r,
        Ok(None) => {
            return crate::error::simple_error(
                format!("Account with id {id} not found"),
                StatusCode::NOT_FOUND,
            )
        }
        Err(e) => {
            return crate::error::simple_error(
                format!("Failed to lookup account: {e}"),
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        }
    };

    let category: String = row.try_get("category").unwrap_or_else(|_| "custom".to_string());
    let provider_id: String = row.try_get("provider_id").unwrap_or_default();
    let alias: String = row.try_get("alias").unwrap_or_default();
    let mut enc_key: String = row.try_get("api_key").unwrap_or_default();
    let auth_cipher: String = row.try_get("balance_auth").unwrap_or_default();
    let endpoints = balance_endpoints(&row);
    let balance_provider: String = row.try_get("balance_provider").unwrap_or_default();

    // Explicit balance_provider (form dropdown) wins; host sniffing is fallback.
    let Some(kind) = llmux_core::balance::detect_kind(
        &provider_id,
        &endpoints.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
        &balance_provider,
    ) else {
        return crate::error::simple_error("此账户未配置余额查询方式", StatusCode::UNPROCESSABLE_ENTITY);
    };

    let (at, previous) = cached_balance(&row, kind.as_str())
        .map(|(at, value)| (at, Some(value))).unwrap_or_default();
    if let Some(old) = &previous {
        let now = chrono_now_secs();
        let failed = old["ok"] == false || old["refresh_failed"].as_bool().unwrap_or(false);
        if !query.force && !balance_refresh_eligible(Some(old), at, now) {
            return balance_response(old.clone(), at, failed);
        }
    }
    let _permit = if background {
        match state.balance_probe_slots.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => return crate::error::simple_error("余额查询并发繁忙", StatusCode::TOO_MANY_REQUESTS),
        }
    } else {
        match state.balance_probe_slots.clone().acquire_owned().await {
            Ok(permit) => permit,
            Err(_) => return crate::error::simple_error("余额查询已停止", StatusCode::SERVICE_UNAVAILABLE),
        }
    };
    let previous = previous.filter(|v| v["ok"] == true);
    // Dedicated balance_auth (cookie/token) wins; the upstream API key is the fallback —
    // except for opencode-go accounts that also carry an API key (see the helper).
    // codex 原生账户例外：余额凭据是 codex_auth_json 里的 access_token，
    // api_key 存的是 sidecar 内网 key，拿它打 wham/usage 必 401。
    // The source matters to the adapter (New API: user token = wallet, API key =
    // token quota), so it is carried alongside the credential instead of being
    // re-guessed from the credential's shape later.
    let (credential, uses_api_key) = if category == "codex" {
        match row
            .try_get::<Option<String>, _>("codex_auth_json")
            .unwrap_or_default()
            .filter(|s| !s.trim().is_empty())
            .and_then(|j| llmux_core::codex_auth::CodexCreds::from_auth_json(&j).ok())
        {
            Some(creds) => (creds.access_token, false),
            None => {
                return crate::error::simple_error(
                    "codex 账户未配置凭据：先跑 scripts/codex-login.sh 导入 auth.json",
                    StatusCode::UNPROCESSABLE_ENTITY,
                )
            }
        }
    } else {
        let decrypt = |cipher: &str| -> Result<String, String> {
            if cipher.is_empty() {
                Ok(String::new())
            } else {
                llmux_core::crypto::decrypt_api_key(cipher, &state.master_key).map_err(|e| e.to_string())
            }
        };
        let auth_plain = match decrypt(&auth_cipher) {
            Ok(value) => value,
            Err(error) => {
                return crate::error::simple_error(
                    format!("Failed to decrypt balance auth: {error}"),
                    StatusCode::INTERNAL_SERVER_ERROR,
                )
            }
        };
        let key_plain = match decrypt(&enc_key) {
            Ok(value) => value,
            Err(error) if auth_plain.is_empty() => {
                return crate::error::simple_error(
                    format!("Failed to decrypt API key: {error}"),
                    StatusCode::INTERNAL_SERVER_ERROR,
                )
            }
            // balance_auth 存在且已解密成功时，key 只用于 opencode-go 的 sk- 探测；
            // 解不开就当没有，不要为了它让一次本可用的探测失败。
            Err(_) => String::new(),
        };
        let uses_api_key = llmux_core::balance::balance_uses_api_key(kind, &auth_plain, &key_plain);
        let credential = if uses_api_key { key_plain } else { auth_plain };
        (credential, uses_api_key)
    };

    // gemini-pro 的 api_key 是 OAuth access_token，空闲账户会过期。余额探测和
    // 加载模型/拨测一样先走 ensure_fresh，否则点「查询余额」只会看到 401。
    // 刷新失败时保留原 token，让探测本身把上游错误报出来。
    let mut credential = credential;
    if category == "gemini-pro" {
        let probe_account = llmux_core::adapters::Account {
            id,
            alias,
            provider_id,
            api_key: credential.clone(),
            base_url: None,
            anthropic_base_url: None,
            is_active: 1,
            weight: 1,
            openai_compatible: 0,
            chat_endpoint: None,
            responses_endpoint: None,
            messages_endpoint: None,
            default_protocol: None,
            balance_provider: String::new(),
            balance_auth: String::new(),
            codex_auth_json: String::new(),
            category,
        };
        let fresh = llmux_core::gemini_auth::ensure_fresh(
            &state.pool,
            &probe_account,
            &state.master_key,
        )
        .await;
        if !fresh.api_key.trim().is_empty() {
            if fresh.api_key != credential {
                // Gemini 自动续期会重写 api_key；仅接受本次续期对应的密文。
                let stored = sqlx::query_scalar::<_, String>("SELECT api_key FROM accounts WHERE id = ?")
                    .bind(id).fetch_optional(&state.pool).await;
                if let Ok(Some(cipher)) = stored {
                    if llmux_core::crypto::decrypt_api_key(&cipher, &state.master_key).ok().as_ref() == Some(&fresh.api_key) {
                        enc_key = cipher;
                    }
                }
            }
            credential = fresh.api_key;
        }
    }

    let result = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        llmux_core::balance::fetch_balance(kind, &credential, uses_api_key, &endpoints),
    )
    .await
    .unwrap_or_else(|_| json!({"provider": kind.as_str(), "ok": false, "error": "timeout"}));
    drop(_permit);

    let now = chrono_now_secs();
    let failed = result["ok"] != true;
    let (value, timestamp) = match (failed, previous) {
        (true, Some(mut old)) => {
            old["refresh_failed"] = json!(true);
            old["failed_at"] = json!(now);
            (old, at)
        }
        _ => (result, now),
    };
    let saved = sqlx::query("UPDATE accounts SET limits_cache = ?, limits_cache_updated_at = datetime(?, 'unixepoch') WHERE id = ? AND limits_cache IS ? AND COALESCE(api_key,'') = ? AND COALESCE(balance_auth,'') = ? AND COALESCE(balance_provider,'') = ?
        AND category IS ? AND provider_id IS ? AND codex_auth_json IS ? AND base_url IS ?
        AND anthropic_base_url IS ? AND chat_endpoint IS ? AND responses_endpoint IS ? AND messages_endpoint IS ?")
        .bind(value.to_string()).bind(timestamp as i64).bind(id)
        .bind(row.try_get::<Option<String>,_>("limits_cache").unwrap_or_default())
        .bind(&enc_key).bind(&auth_cipher).bind(&balance_provider)
        .bind(row.get::<Option<String>, _>("category"))
        .bind(row.get::<Option<String>, _>("provider_id"))
        .bind(row.get::<Option<String>, _>("codex_auth_json"))
        .bind(row.get::<Option<String>, _>("base_url"))
        .bind(row.get::<Option<String>, _>("anthropic_base_url"))
        .bind(row.get::<Option<String>, _>("chat_endpoint"))
        .bind(row.get::<Option<String>, _>("responses_endpoint"))
        .bind(row.get::<Option<String>, _>("messages_endpoint"))
        .execute(&state.pool).await;
    match saved {
        Ok(r) if r.rows_affected() == 0 => return crate::error::simple_error("账户配置已变更，请刷新", StatusCode::CONFLICT),
        Err(e) => tracing::warn!("balance cache write failed for {id}: {e}"),
        _ => {}
    }
    balance_response(value, timestamp, failed)
}

fn chrono_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub async fn list_accounts(Extension(state): Extension<AppState>) -> Response {
    list_accounts_inner(state, false).await
}

pub async fn list_accounts_with_balance(
    Extension(state): Extension<AppState>,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    list_accounts_inner(state, query.get("include_balance").is_some_and(|v| v == "true" || v == "1")).await
}

async fn list_accounts_inner(state: AppState, include_balance: bool) -> Response {
    // Activity-aware ordering: 5h (0.5) > 24h (0.35) > 7d avg (0.15), log-compressed,
    // normalized, quantized to 0.05 buckets to debounce micro-jitters. Computed
    // atomically in this single request so the first frame is already final.
    use sqlx::Row as _;

    let now_ms: i64 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let t5 = now_ms - 5 * 60 * 60 * 1000;
    let t24 = now_ms - 24 * 60 * 60 * 1000;
    let t7 = now_ms - 7 * 24 * 60 * 60 * 1000;

    // Single LEFT JOIN: per-account rolling counts (is_test=0, weighted by success).
    // Filtering timestamp >= t7 keeps the scan bounded to 7d; older logs contribute 0
    // to all three windows and can be ignored.
    // Also pull limits_cache to derive balance-health tier for分组排序 (no extra round-trip).
    let rows = match sqlx::query(
        "SELECT a.id, a.alias, a.provider_id, a.base_url, a.anthropic_base_url, \
                a.is_active, a.weight, a.notes, a.openai_compatible, a.created_at, \
                a.chat_endpoint, a.responses_endpoint, a.messages_endpoint, \
                a.default_protocol, a.balance_provider, a.limits_cache, unixepoch(a.limits_cache_updated_at) AS cache_ts, a.codex_auth_json, a.gemini_auth_json, a.category, \
                COALESCE(s.c5, 0) AS c5, COALESCE(s.c24, 0) AS c24, COALESCE(s.c7, 0) AS c7 \
         FROM accounts a \
         LEFT JOIN ( \
           SELECT account_id, \
                  SUM(CASE WHEN timestamp >= ? THEN CASE WHEN success = 1 THEN 1.0 ELSE 0.2 END ELSE 0 END) AS c5, \
                  SUM(CASE WHEN timestamp >= ? THEN CASE WHEN success = 1 THEN 1.0 ELSE 0.2 END ELSE 0 END) AS c24, \
                  SUM(CASE WHEN timestamp >= ? THEN CASE WHEN success = 1 THEN 1.0 ELSE 0.2 END ELSE 0 END) AS c7 \
           FROM usage_logs WHERE is_test = 0 AND timestamp >= ? GROUP BY account_id \
         ) s ON s.account_id = a.id WHERE COALESCE(a.category,'') NOT IN ('dots','zen_free','zen-free')",
    )
    .bind(t5)
    .bind(t24)
    .bind(t7)
    .bind(t7)
    .fetch_all(&state.pool)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            return crate::error::simple_error(
                format!("Failed to list accounts: {e}"),
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        }
    };

    struct RowOut {
        id: i64,
        alias: String,
        provider_id: String,
        base_url: Option<String>,
        anthropic_base_url: Option<String>,
        is_active: i64,
        weight: i64,
        notes: Option<String>,
        openai_compatible: Option<i64>,
        created_at: Option<String>,
        chat_endpoint: Option<String>,
        responses_endpoint: Option<String>,
        messages_endpoint: Option<String>,
        default_protocol: Option<String>,
        balance_provider: Option<String>,
        balance_status: &'static str,
        balance_snapshot: Option<Value>,
        codex_auth_json: Option<String>,
        gemini_auth_json: Option<String>,
        category: Option<String>,
        c5: f64,
        c24: f64,
        c7: f64,
        raw: f64,
    }

    let items: Vec<RowOut> = rows
        .iter()
        .map(|r| {
            let c5: f64 = r.try_get::<f64, _>("c5").unwrap_or(0.0);
            let c24: f64 = r.try_get::<f64, _>("c24").unwrap_or(0.0);
            let c7: f64 = r.try_get::<f64, _>("c7").unwrap_or(0.0);
            let c7avg = c7 / 7.0;
            let raw = 0.50 * (1.0 + c5).ln() + 0.35 * (1.0 + c24).ln() + 0.15 * (1.0 + c7avg).ln();
            RowOut {
                id: r.try_get::<i64, _>("id").unwrap_or_default(),
                alias: r.try_get::<String, _>("alias").unwrap_or_default(),
                provider_id: r.try_get::<String, _>("provider_id").unwrap_or_default(),
                base_url: r.try_get::<Option<String>, _>("base_url").unwrap_or_default(),
                anthropic_base_url: r.try_get::<Option<String>, _>("anthropic_base_url").unwrap_or_default(),
                is_active: r.try_get::<i64, _>("is_active").unwrap_or(0),
                weight: r.try_get::<i64, _>("weight").unwrap_or(1),
                notes: r.try_get::<Option<String>, _>("notes").unwrap_or_default(),
                openai_compatible: r.try_get::<Option<i64>, _>("openai_compatible").unwrap_or_default(),
                created_at: r.try_get::<Option<String>, _>("created_at").unwrap_or_default(),
                chat_endpoint: r.try_get::<Option<String>, _>("chat_endpoint").unwrap_or_default(),
                responses_endpoint: r.try_get::<Option<String>, _>("responses_endpoint").unwrap_or_default(),
                messages_endpoint: r.try_get::<Option<String>, _>("messages_endpoint").unwrap_or_default(),
                default_protocol: r.try_get::<Option<String>, _>("default_protocol").unwrap_or_default(),
                balance_provider: r.try_get::<Option<String>, _>("balance_provider").unwrap_or_default(),
                balance_status: balance_status(r),
                balance_snapshot: include_balance.then(|| balance_snapshot(r)).flatten(),
                codex_auth_json: r.try_get::<Option<String>, _>("codex_auth_json").unwrap_or_default(),
                gemini_auth_json: r.try_get::<Option<String>, _>("gemini_auth_json").unwrap_or_default(),
                category: r.try_get::<Option<String>, _>("category").unwrap_or_default(),
                c5,
                c24,
                c7,
                raw,
            }
        })
        .collect();

    let max_raw = items.iter().map(|x| x.raw).fold(0.0_f64, f64::max);
    // Quantize score into 0.05 buckets (20 levels) to suppress micro-jitter.
    // Tier: 0 = 启用且用量正常(ok=true), 1 = 启用但无用量/探活异常, 2 = 已禁用
    let mut scored: Vec<(i32, bool, f64, f64, RowOut)> = items
        .into_iter()
        .map(|it| {
            let score = if max_raw > 1e-9 { it.raw / max_raw } else { 0.0 };
            let bucket = (score * 20.0).floor() / 20.0;
            // clamp to [0,1] for safety
            let bucket = bucket.clamp(0.0, 1.0);
            let healthy = it.balance_status == "fresh";
            let tier: i32 = if it.is_active == 0 { 2 } else if healthy { 0 } else { 1 };
            (tier, healthy, score, bucket, it)
        })
        .collect();

    scored.sort_by(|a, b| {
        // tier ASC (0 healthy enabled first) -> bucket DESC -> id DESC (stable)
        a.0.cmp(&b.0)
            .then_with(|| b.3.partial_cmp(&a.3).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| b.4.id.cmp(&a.4.id))
    });

    let out: Vec<Value> = scored
        .into_iter()
        .map(|(tier, healthy, score, bucket, r)| {
            let mut item = json!({
                "id": r.id,
                "alias": r.alias,
                "provider_id": r.provider_id,
                "api_key": Value::Null,
                "base_url": r.base_url,
                "anthropic_base_url": r.anthropic_base_url,
                "is_active": r.is_active,
                "weight": r.weight,
                "notes": r.notes,
                "openai_compatible": r.openai_compatible,
                "created_at": r.created_at,
                "chat_endpoint": r.chat_endpoint,
                "responses_endpoint": r.responses_endpoint,
                "messages_endpoint": r.messages_endpoint,
                "default_protocol": r.default_protocol,
                "balance_provider": r.balance_provider,
                "balance_auth": Value::Null,
                "codex_configured": r.codex_auth_json.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false),
                "gemini_configured": r.gemini_auth_json.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false),
                "category": r.category.unwrap_or_else(|| "custom".to_string()),
                // Activity (read-only, for UI ordering / hints)
                "requests_5h": r.c5,
                "requests_24h": r.c24,
                "requests_7d": r.c7,
                "activity_score": score,
                "activity_bucket": bucket,
                "balance_status": r.balance_status,
                "balance_ok": healthy,
                "balance_tier": tier,
            });
            if include_balance {
                if let Some(snapshot) = r.balance_snapshot { item["balance_snapshot"] = snapshot; }
            }
            item
        })
        .collect();
    Json(Value::Array(out)).into_response()
}

pub async fn get_account_key(
    Extension(state): Extension<AppState>,
    Path(id): Path<i64>,
) -> Response {
    let row = match sqlx::query("SELECT api_key, category FROM accounts WHERE id = ? AND COALESCE(category,'') NOT IN ('dots','zen_free','zen-free')")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
    {
        Ok(Some(r)) => r,
        Ok(None) => {
            return crate::error::simple_error(
                format!("Account with id {id} not found"),
                StatusCode::NOT_FOUND,
            )
        }
        Err(e) => {
            return crate::error::simple_error(
                format!("Failed to lookup account: {e}"),
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        }
    };
    use sqlx::Row as _;
    // OAuth 订阅账户的 api_key 是镜像的 access_token：绝不通过「查看 key」回显。
    if row.try_get::<Option<String>, _>("category").unwrap_or_default().as_deref() == Some("gemini-pro") {
        return Json(json!({ "key": "" })).into_response();
    }
    let enc: String = row.try_get("api_key").unwrap_or_default();
    if enc.is_empty() {
        return Json(json!({ "key": "" })).into_response();
    }
    match llmux_core::crypto::decrypt_api_key(&enc, &state.master_key) {
        Ok(k) => Json(json!({ "key": k })).into_response(),
        Err(e) => crate::error::simple_error(
            format!("Failed to decrypt API key: {e}"),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    }
}

pub async fn create_account(
    Extension(state): Extension<AppState>,
    Json(body): Json<Value>,
) -> Response {
    let missing = body.get("alias").is_none() || body.get("provider_id").is_none();
    if missing {
        return crate::error::simple_error(
            "Missing required fields: alias, provider_id",
            StatusCode::BAD_REQUEST,
        );
    }

    let alias = body["alias"].as_str().unwrap_or_default().to_string();
    let mut provider_id = body["provider_id"].as_str().unwrap_or_default().to_string();
    let api_key_plain = body.get("api_key").and_then(Value::as_str).unwrap_or_default().to_string();
    // Account category (封闭枚举 custom / codex / zen)。缺省 custom。
    let category = match body.get("category").and_then(Value::as_str) {
        None => "custom".to_string(),
        Some(value) => match value.trim().to_ascii_lowercase().as_str() {
            value if llmux_core::models::ACCOUNT_CATEGORIES.contains(&value.trim().to_ascii_lowercase().as_str()) => value.trim().to_ascii_lowercase(),
            _ => return crate::error::simple_error("Invalid category", StatusCode::BAD_REQUEST),
        },
    };
    let mut base_url = body["base_url"].as_str().map(|s| s.to_string());
    // gemini-pro 的 provider 是固定的：category 决定一切运行时分支，
    // provider_id=custom 会让拨测按通用 Chat 拼出不存在的 /v1internal/chat/completions。
    if category == "gemini-pro" {
        provider_id = "gemini-pro".to_string();
    }
    // codex 同理（2026-12-19 生产实例：Codex Zhihao 建好后一个模型都加载不出来）。
    // UI 建账户固定发 provider_id=custom，而模型加载/拨测/codex_update 全按
    // provider_id 解析协议 —— 不归一则 category=codex 账户被当 custom 打
    // {base_url}/models，chatgpt.com 回 401。转发路径认 category，所以只有
    // 这些「按 provider_id 选路」的路径会错，混合态最难排查。
    if category == "codex" {
        provider_id = "codex".to_string();
    }
    let anthropic_base_url = body["anthropic_base_url"].as_str().map(|s| s.to_string());
    let is_active = body["is_active"].as_i64().unwrap_or(1);
    let weight = body["weight"].as_i64().unwrap_or(1);
    let notes = body["notes"].as_str().map(|s| s.to_string());
    let openai_compatible = body["openai_compatible"].as_i64().unwrap_or(0);
    // UI removed the skip-validation checkbox (2026-08): validation never blocks
    // creation anymore. Field kept for backwards compatibility with old clients.
    let skip_validation = body["skip_validation"].as_bool().unwrap_or(true);
    // Balance query backend: "" (auto-detect), or one of the known kinds, "none" to disable.
    let balance_provider = body
        .get("balance_provider")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_lowercase())
        .unwrap_or_default();
    if !balance_provider.is_empty()
        && !["deepseek", "copilot", "openrouter", "commandcode", "opencode", "opencode-go", "opencode_go", "opencode-zen", "opencode_zen", "zen", "api123", "teamorouter", "bailian", "dashscope", "aliyun", "chatgpt", "chatgpt-plus", "codex", "openai", "openai-api", "newapi", "new-api", "new_api", "none"]
            .contains(&balance_provider.as_str())
    {
        return crate::error::simple_error(
            format!("Invalid balance_provider: {balance_provider}"),
            StatusCode::BAD_REQUEST,
        );
    }
    // Balanced-probe credential (cookie/token for Copilot/CommandCode/OpenCode).
    // Stored encrypted like the API key; empty = probe with the API key.
    let balance_auth_plain = body
        .get("balance_auth")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    if alias.is_empty()
        || provider_id.is_empty()
        || (category != "codex" && category != "gemini-pro" && api_key_plain.trim().is_empty())
    {
        return crate::error::simple_error(
            "alias, provider_id, and api_key must not be empty",
            StatusCode::BAD_REQUEST,
        );
    }

    // New multi-endpoint fields: explicit null/empty = disabled. If not provided, fall back to legacy base_url for compat.
    let mut chat_endpoint = body
        .get("chat_endpoint")
        .and_then(|v| if v.is_null() { Some(None) } else { v.as_str().map(|s| s.trim().to_string()).map(|s| if s.is_empty() { None } else { Some(s) }) })
        .unwrap_or_else(|| base_url.clone());
    // base_url fallback already handled above; keep as-is if body didn't contain chat_endpoint
    if !body.as_object().map(|m| m.contains_key("chat_endpoint")).unwrap_or(false) {
        chat_endpoint = base_url.clone();
    }
    // 0012: chat_endpoint is the single write channel; base_url always mirrors it.
    if let Some(ep) = &chat_endpoint {
        base_url = Some(ep.clone());
    }
    let mut responses_endpoint = body
        .get("responses_endpoint")
        .and_then(|v| if v.is_null() { Some(None) } else { v.as_str().map(|s| s.trim().to_string()).map(|s| if s.is_empty() { None } else { Some(s) }) })
        .unwrap_or(None);
    let mut messages_endpoint = body
        .get("messages_endpoint")
        .and_then(|v| if v.is_null() { Some(None) } else { v.as_str().map(|s| s.trim().to_string()).map(|s| if s.is_empty() { None } else { Some(s) }) })
        .unwrap_or_else(|| anthropic_base_url.clone());
    if !body.as_object().map(|m| m.contains_key("messages_endpoint")).unwrap_or(false) {
        messages_endpoint = anthropic_base_url.clone();
    }
    let mut default_protocol = body
        .get("default_protocol")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_lowercase())
        .unwrap_or_else(|| "chat".to_string());

    // Normalize default_protocol
    if !["chat", "responses", "messages"].contains(&default_protocol.as_str()) {
        default_protocol = "chat".to_string();
    }

    // codex 账户：端点由代码钉死，客户端传什么都覆盖。
    pin_fixed_endpoints(
        &category,
        &mut base_url,
        &mut chat_endpoint,
        &mut responses_endpoint,
        &mut messages_endpoint,
        &mut default_protocol,
    );

    // Validate at least one endpoint
    let enabled: Vec<&str> = [
        ("chat", chat_endpoint.as_deref()),
        ("responses", responses_endpoint.as_deref()),
        ("messages", messages_endpoint.as_deref()),
    ]
    .iter()
    .filter_map(|(k, v)| v.filter(|s| !s.trim().is_empty()).map(|_| *k))
    .collect();
    if enabled.is_empty() {
        return crate::error::simple_error("At least one endpoint is required", StatusCode::BAD_REQUEST);
    }
    if !enabled.contains(&default_protocol.as_str()) {
        default_protocol = enabled[0].to_owned();
    }
    // Validate URLs are parseable
    for ep in [&chat_endpoint, &responses_endpoint, &messages_endpoint].iter().filter_map(|o| o.as_deref()) {
        if url::Url::parse(ep).is_err() {
            return crate::error::simple_error(format!("Invalid endpoint URL: {ep}"), StatusCode::BAD_REQUEST);
        }
    }

    // Always try to validate — but only reject on failure if skip_validation is false.
    let test_account = Account {
        id: 0,
        alias: alias.clone(),
        provider_id: provider_id.clone(),
        api_key: api_key_plain.clone(),
        base_url: base_url.clone(),
        anthropic_base_url: anthropic_base_url.clone(),
        is_active,
        weight,
        openai_compatible,
        chat_endpoint: chat_endpoint.clone(),
        responses_endpoint: responses_endpoint.clone(),
        messages_endpoint: messages_endpoint.clone(),
        default_protocol: Some(default_protocol.clone()),
        balance_provider: balance_provider.clone(),
        balance_auth: balance_auth_plain.clone(),
        codex_auth_json: body["codex_auth_json"].as_str().unwrap_or("").to_string(),
        category: category.clone(),
    };

    let provider_type = {
        let pt = sqlx::query_scalar::<_, Option<String>>(
            "SELECT type FROM providers WHERE id = ?",
        )
        .bind(&provider_id)
        .fetch_optional(&state.pool)
        .await
        .ok()
        .flatten()
        .flatten();
        resolve_provider_type(pt.as_deref(), &provider_id)
    };

    let (models, _) = fetch_provider_models(&state.pool, &test_account, &provider_type, &state.master_key).await;
    if models.is_empty() && !skip_validation {
        return crate::error::simple_error(
            "accounts.validationFailed",
            StatusCode::BAD_REQUEST,
        );
    }
    let models_fetched = models.len();

    let encrypted_key = match encrypt_api_key(&api_key_plain, &state.master_key) {
        Ok(key) => key,
        Err(e) => {
            return crate::error::simple_error(
                format!("Failed to encrypt API key: {e}"),
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };
    let balance_auth_cipher = if balance_auth_plain.is_empty() {
        String::new()
    } else {
        match encrypt_api_key(&balance_auth_plain, &state.master_key) {
            Ok(c) => c,
            Err(e) => {
                return crate::error::simple_error(
                    format!("Failed to encrypt balance_auth: {e}"),
                    StatusCode::INTERNAL_SERVER_ERROR,
                )
            }
        }
    };

    match sqlx::query(
        "INSERT INTO accounts (alias, provider_id, api_key, base_url, anthropic_base_url, is_active, weight, notes, openai_compatible, chat_endpoint, responses_endpoint, messages_endpoint, default_protocol, balance_provider, balance_auth, codex_auth_json, category)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&alias)
    .bind(&provider_id)
    .bind(&encrypted_key)
    .bind(&base_url)
    .bind(&anthropic_base_url)
    .bind(is_active)
    .bind(weight)
    .bind(&notes)
    .bind(openai_compatible)
    .bind(&chat_endpoint)
    .bind(&responses_endpoint)
    .bind(&messages_endpoint)
    .bind(&default_protocol)
    .bind(&balance_provider)
    .bind(&balance_auth_cipher)
    .bind(body["codex_auth_json"].as_str().unwrap_or("").trim())
    .bind(&category)
    .execute(&state.pool)
    .await
    {
        Ok(result) => {
            let id = result.last_insert_rowid();
            Json(json!({
                "success": true,
                "id": id,
                "message": if skip_validation { "Account created (skipped validation)" } else { "Account verified and created successfully" },
                "modelCount": models_fetched,
                "skippedValidation": skip_validation,
            }))
            .into_response()
        }
        Err(e) => crate::error::simple_error(
            format!("Failed to create account: {e}"),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    }
}

pub async fn update_account(
    Extension(state): Extension<AppState>,
    Path(id): Path<i64>,
    Json(body): Json<Value>,
) -> Response {
    // Verify the account exists.
    let existing = sqlx::query_as::<_, llmux_core::models::Account>(
        "SELECT id, alias, provider_id, api_key, base_url, anthropic_base_url, is_active, weight, notes, limits_cache, limits_cache_updated_at, openai_compatible, created_at, chat_endpoint, responses_endpoint, messages_endpoint, default_protocol, balance_provider, balance_auth, codex_auth_json, category FROM accounts WHERE id = ? AND COALESCE(category,'') NOT IN ('dots','zen_free','zen-free')",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await;

    let existing = match existing {
        Ok(Some(acct)) => acct,
        Ok(None) => {
            return crate::error::simple_error(
                format!("Account with id {id} not found"),
                StatusCode::NOT_FOUND,
            );
        }
        Err(e) => {
            return crate::error::simple_error(
                format!("Failed to look up account: {e}"),
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };

    // Merge: use body values when present, otherwise keep existing. Explicit
    // null clears a field, a missing key keeps the stored value.
    let parse_ep = |v: &Value| -> Option<String> {
        if v.is_null() { None } else { v.as_str().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) }
    };
    let alias = body
        .get("alias")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or(existing.alias);
    let mut provider_id = body
        .get("provider_id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or(existing.provider_id);
    let category = match body.get("category").and_then(Value::as_str) {
        None => existing.category.clone().unwrap_or_else(|| "custom".to_string()),
        Some(value) => match value.trim().to_ascii_lowercase().as_str() {
            value if llmux_core::models::ACCOUNT_CATEGORIES.contains(&value.trim().to_ascii_lowercase().as_str()) => value.trim().to_ascii_lowercase(),
            _ => return crate::error::simple_error("Invalid category", StatusCode::BAD_REQUEST),
        },
    };
    // Explicit null = clear (consistent with the *_endpoint columns below);
    // missing key = keep existing.
    if category == "gemini-pro" {
        provider_id = "gemini-pro".to_string();
    }
    let mut base_url = if body.as_object().map(|m| m.contains_key("base_url")).unwrap_or(false) {
        body.get("base_url").and_then(parse_ep)
    } else {
        existing.base_url
    };
    let anthropic_base_url = if body.as_object().map(|m| m.contains_key("anthropic_base_url")).unwrap_or(false) {
        body.get("anthropic_base_url").and_then(parse_ep)
    } else {
        existing.anthropic_base_url
    };
    let is_active = body
        .get("is_active")
        .and_then(|v| v.as_i64())
        .unwrap_or(existing.is_active);
    let weight = body
        .get("weight")
        .and_then(|v| v.as_i64())
        .unwrap_or(existing.weight);
    let notes = body
        .get("notes")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or(existing.notes);
    let openai_compatible = body
        .get("openai_compatible")
        .and_then(|v| v.as_i64())
        .unwrap_or(existing.openai_compatible.unwrap_or(0));

    // Balance backend: missing key = keep existing; explicit null = clear (auto-detect);
    // string = set. Validated against the known kinds + "none".
    let balance_provider = match body.get("balance_provider") {
        None => existing.balance_provider.clone().unwrap_or_default(),
        Some(Value::Null) => String::new(),
        Some(v) => {
            let s = v.as_str().unwrap_or("").trim().to_lowercase();
            if !s.is_empty()
                && s != "none"
                && !["deepseek", "copilot", "openrouter", "commandcode", "opencode", "opencode-go", "opencode_go", "opencode-zen", "opencode_zen", "zen", "api123", "teamorouter", "bailian", "dashscope", "aliyun", "chatgpt", "chatgpt-plus", "codex", "openai", "openai-api", "newapi", "new-api", "new_api"].contains(&s.as_str())
            {
                return crate::error::simple_error(
                    format!("Invalid balance_provider: {s}"),
                    StatusCode::BAD_REQUEST,
                );
            }
            s
        }
    };

    // Balance probe credential: missing = keep existing, null = clear (fall back to
    // api_key), string = set. Stored encrypted; plaintext only feeds the test literal.
    let balance_auth_plain = body
        .get("balance_auth")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let balance_auth_cipher = match body.get("balance_auth") {
        None => existing.balance_auth.clone().unwrap_or_default(),
        Some(Value::Null) => String::new(),
        Some(v) => {
            let s = v.as_str().unwrap_or("").trim().to_string();
            if s.is_empty() {
                String::new()
            } else {
                match encrypt_api_key(&s, &state.master_key) {
                    Ok(c) => c,
                    Err(e) => {
                        return crate::error::simple_error(
                            format!("Failed to encrypt balance_auth: {e}"),
                            StatusCode::INTERNAL_SERVER_ERROR,
                        )
                    }
                }
            }
        }
    };

    // Codex auth.json: missing = keep existing, null = clear (回退 sidecar 路径),
    // string = set. 纯文本存（auth.json 里只有 OAuth token，没有 api_key 级别的
    // 机密要求；且 refresh 写回要频繁 UPDATE，加密会让每次都要解密再解析）。
    let codex_auth_json = match body.get("codex_auth_json") {
        None => existing.codex_auth_json.clone().unwrap_or_default(),
        Some(Value::Null) => String::new(),
        Some(v) => v.as_str().unwrap_or("").trim().to_string(),
    };

    // New multi-endpoint fields: explicit null/empty = disabled; missing = keep existing; legacy fallback only for create.
    let has_chat_key = body.as_object().map(|m| m.contains_key("chat_endpoint")).unwrap_or(false);
    let has_resp_key = body.as_object().map(|m| m.contains_key("responses_endpoint")).unwrap_or(false);
    let has_msg_key = body.as_object().map(|m| m.contains_key("messages_endpoint")).unwrap_or(false);
    let has_default_key = body.as_object().map(|m| m.contains_key("default_protocol")).unwrap_or(false);

    let mut chat_endpoint = if has_chat_key {
        body.get("chat_endpoint").and_then(parse_ep)
    } else {
        existing.chat_endpoint.clone()
    };
    // 0012: chat_endpoint is the single write channel; base_url mirrors it —
    // unless the client explicitly manages base_url (legacy compat keeps the
    // explicit value, e.g. clearing it while chat_endpoint stays).
    if has_chat_key && body.get("base_url").is_none() {
        base_url = chat_endpoint.clone();
    }
    let mut responses_endpoint = if has_resp_key {
        body.get("responses_endpoint").and_then(parse_ep)
    } else {
        existing.responses_endpoint.clone()
    };
    let mut messages_endpoint = if has_msg_key {
        body.get("messages_endpoint").and_then(parse_ep)
    } else {
        existing.messages_endpoint.clone()
    };
    let anthropic_base_url = if has_msg_key && messages_endpoint.is_none() && body.get("anthropic_base_url").is_none() {
        None
    } else {
        anthropic_base_url
    };
    let mut default_protocol = if has_default_key {
        body.get("default_protocol").and_then(|v| v.as_str()).map(|s| s.trim().to_lowercase()).unwrap_or_else(|| "chat".to_string())
    } else {
        existing.default_protocol.clone().unwrap_or_else(|| "chat".to_string())
    };
    if !["chat", "responses", "messages"].contains(&default_protocol.as_str()) {
        default_protocol = "chat".to_string();
    }

    // codex 账户：端点由代码钉死，客户端传什么都覆盖（含"没传"= 沿用旧值，
    // 旧值里可能就是退役 sidecar 地址）。
    pin_fixed_endpoints(
        &category,
        &mut base_url,
        &mut chat_endpoint,
        &mut responses_endpoint,
        &mut messages_endpoint,
        &mut default_protocol,
    );

    // Validate at least one endpoint and default in enabled set
    let enabled: Vec<&str> = [
        ("chat", chat_endpoint.as_deref()),
        ("responses", responses_endpoint.as_deref()),
        ("messages", messages_endpoint.as_deref()),
    ].iter().filter_map(|(k, v)| v.filter(|s| !s.trim().is_empty()).map(|_| *k)).collect();
    if enabled.is_empty() {
        return crate::error::simple_error("At least one endpoint is required", StatusCode::BAD_REQUEST);
    }
    // Auto-fix default_protocol if it was removed
    if !enabled.contains(&default_protocol.as_str()) {
        // pick fallback chat > messages > responses among remaining
        default_protocol = if enabled.contains(&"chat") { "chat".to_string() } else if enabled.contains(&"messages") { "messages".to_string() } else { "responses".to_string() };
    }
    for ep in [&chat_endpoint, &responses_endpoint, &messages_endpoint].iter().filter_map(|o| o.as_deref()) {
        if url::Url::parse(ep).is_err() {
            return crate::error::simple_error(format!("Invalid endpoint URL: {ep}"), StatusCode::BAD_REQUEST);
        }
    }



    // Handle API key: if a new one is provided, encrypt it; otherwise keep the old ciphertext.
    // Bun only re-validates when api_key !== "********" or base_url is present.
    let api_key_changed = body
        .get("api_key")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.is_empty() && s != "********");
    let base_url_changed = body.get("base_url").is_some() || has_chat_key || has_msg_key;
    let skip_validation = body["skip_validation"].as_bool().unwrap_or(true);

    let api_key_ciphertext = if api_key_changed {
        let new_key = body["api_key"].as_str().unwrap_or_default();

        if api_key_changed || base_url_changed {
            let test_account = Account {
                id,
                alias: alias.clone(),
                provider_id: provider_id.clone(),
                api_key: new_key.to_string(),
                base_url: base_url.clone(),
                anthropic_base_url: anthropic_base_url.clone(),
                is_active,
                weight,
                openai_compatible,
                chat_endpoint: chat_endpoint.clone(),
                responses_endpoint: responses_endpoint.clone(),
                messages_endpoint: messages_endpoint.clone(),
                default_protocol: Some(default_protocol.clone()),
        balance_provider: balance_provider.clone(),
        balance_auth: balance_auth_plain.clone(),
        codex_auth_json: body["codex_auth_json"].as_str().unwrap_or("").to_string(),
        category: category.clone(),
            };

            let provider_type = {
                let pt = sqlx::query_scalar::<_, Option<String>>(
                    "SELECT type FROM providers WHERE id = ?",
                )
                .bind(&test_account.provider_id)
                .fetch_optional(&state.pool)
                .await
                .ok()
                .flatten()
                .flatten();
                resolve_provider_type(pt.as_deref(), &test_account.provider_id)
            };

            let (models, _) =
                fetch_provider_models(&state.pool, &test_account, &provider_type, &state.master_key).await;
            if models.is_empty() && !skip_validation {
                return crate::error::simple_error(
                    "accounts.validationFailed",
                    StatusCode::BAD_REQUEST,
                );
            }
        }

        match encrypt_api_key(new_key, &state.master_key) {
            Ok(key) => key,
            Err(e) => {
                return crate::error::simple_error(
                    format!("Failed to encrypt API key: {e}"),
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        }
    } else {
        existing.api_key
    };

    let update_res = sqlx::query(
        "UPDATE accounts SET limits_cache = NULL, limits_cache_updated_at = NULL, alias = ?, provider_id = ?, api_key = ?, base_url = ?, anthropic_base_url = ?, is_active = ?, weight = ?, notes = ?, openai_compatible = ?, chat_endpoint = ?, responses_endpoint = ?, messages_endpoint = ?, default_protocol = ?, balance_provider = ?, balance_auth = ?, codex_auth_json = ?, category = ? WHERE id = ?",
    )
    .bind(&alias)
    .bind(&provider_id)
    .bind(&api_key_ciphertext)
    .bind(&base_url)
    .bind(&anthropic_base_url)
    .bind(is_active)
    .bind(weight)
    .bind(&notes)
    .bind(openai_compatible)
    .bind(&chat_endpoint)
    .bind(&responses_endpoint)
    .bind(&messages_endpoint)
    .bind(&default_protocol)
    .bind(&balance_provider)
    .bind(&balance_auth_cipher)
    .bind(&codex_auth_json)
    .bind(&category)
    .bind(id)
    .execute(&state.pool)
    .await;
    match update_res {
        Ok(_) => {
            if is_active == 0 {
                let _ = sqlx::query("DELETE FROM account_model_cache WHERE account_id = ?")
                    .bind(id)
                    .execute(&state.pool)
                    .await;
            }
            // Account edits can change protocol availability and routing input
            // for every bound route; drop all cached smart decisions.
            llmux_core::protocol::invalidate_account(id);
            llmux_core::smart_route::invalidate_all();
            Json(json!({ "success": true, "message": "Account updated successfully" })).into_response()
        }
        Err(e) => crate::error::simple_error(
            format!("Failed to update account: {e}"),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    }
}

pub async fn delete_account(
    Extension(state): Extension<AppState>,
    Path(id): Path<i64>,
) -> Response {
    let mut tx = match state.pool.begin().await {
        Ok(tx) => tx,
        Err(e) => {
            return crate::error::simple_error(
                format!("Failed to start transaction: {e}"),
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };

    // Delete usage_logs and model cache for this account first.
    if let Err(e) = sqlx::query("DELETE FROM usage_logs WHERE account_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await
    {
        return crate::error::simple_error(
            format!("Failed to delete usage logs: {e}"),
            StatusCode::INTERNAL_SERVER_ERROR,
        );
    }
    let _ = sqlx::query("DELETE FROM account_model_cache WHERE account_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await;

    let result = sqlx::query("DELETE FROM accounts WHERE id = ? AND COALESCE(category,'') NOT IN ('dots','zen_free','zen-free')")
        .bind(id)
        .execute(&mut *tx)
        .await;

    match result {
        Ok(query_result) => {
            if query_result.rows_affected() == 0 {
                return crate::error::simple_error(
                    format!("Account with id {id} not found"),
                    StatusCode::NOT_FOUND,
                );
            }
            if let Err(e) = tx.commit().await {
                return crate::error::simple_error(
                    format!("Failed to commit transaction: {e}"),
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
            llmux_core::protocol::invalidate_account(id);
            llmux_core::smart_route::invalidate_all();
            Json(json!({
                "success": true,
                "message": "Account and all associated history deleted successfully"
            }))
            .into_response()
        }
        Err(e) => crate::error::simple_error(
            format!("Failed to delete account: {e}"),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    }
}

pub async fn export_account_usage(
    Extension(state): Extension<AppState>,
    Path(id): Path<i64>,
) -> Response {
    let rows = sqlx::query_as::<_, (i64, Option<String>, i64, i64, i64, i64)>(
        "SELECT timestamp, model, input_tokens, output_tokens, latency_ms, success FROM usage_logs WHERE account_id = ? ORDER BY timestamp DESC",
    )
    .bind(id)
    .fetch_all(&state.pool)
    .await;

    let rows = match rows {
        Ok(rows) => rows,
        Err(e) => {
            return crate::error::simple_error(
                format!("Failed to query usage logs: {e}"),
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };

    let mut csv = String::from("Timestamp,Model,Input Tokens,Output Tokens,Latency (ms),Status\n");
    for (timestamp, model, input, output, latency, success) in &rows {
        let status = if *success != 0 { "Success" } else { "Failed" };
        let model = model.as_deref().unwrap_or("unknown");
        csv.push_str(&format!(
            "{timestamp},{model},{input},{output},{latency},{status}\n"
        ));
    }

    let mut response = (StatusCode::OK, csv).into_response();
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("text/csv; charset=utf-8"),
    );
    let disposition = format!("attachment; filename=\"usage_history_account_{id}.csv\"");
    if let Ok(value) = axum::http::HeaderValue::from_str(&disposition) {
        response
            .headers_mut()
            .insert(axum::http::header::CONTENT_DISPOSITION, value);
    }
    response
}
