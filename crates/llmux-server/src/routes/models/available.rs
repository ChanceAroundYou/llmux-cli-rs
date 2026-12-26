use axum::{
    response::{IntoResponse, Response},
    Extension, Json,
};
use serde_json::{json, Value};
use sqlx::Row;

use llmux_core::context::lookup_context_length;
use llmux_core::dispatcher::{get_active_accounts, resolve_provider_type};

use crate::app::{AppState, ModelsCache};

/// 该账户被手动禁用的模型集合（只读事实，表不可用时返回空集）。
pub async fn disabled_model_set(pool: &sqlx::SqlitePool, account_id: i64) -> std::collections::HashSet<String> {
    match sqlx::query_scalar::<_, String>("SELECT model FROM disabled_models WHERE account_id = ?")
        .bind(account_id)
        .fetch_all(pool)
        .await
    {
        Ok(rows) => rows.into_iter().collect(),
        Err(_) => std::collections::HashSet::new(),
    }
}

/// 给模型数组里的每个对象打上 `disabled` 标记（true/false）。
///
/// 禁用的模型**不剔除**，而是留在列表里让前端变灰显示 —— 用户需要看到它们才能解除禁用。
/// 过滤只发生在真正消费的地方：探测（`do_fetch_models`）、`/v1/models` 广告、别名表单下拉。
pub async fn mark_disabled(models: &mut [Value], account_id: i64, pool: &sqlx::SqlitePool) {
    let disabled = disabled_model_set(pool, account_id).await;
    if disabled.is_empty() {
        return;
    }
    for m in models.iter_mut() {
        if let Some(obj) = m.as_object_mut() {
            let id = obj.get("id").and_then(Value::as_str).unwrap_or("");
            obj.insert("disabled".to_string(), json!(disabled.contains(id)));
        }
    }
}

// Cached flags may predate a toggle. Read all local overrides once per snapshot,
// after family collapse, so a re-enabled last model cannot stay grey forever.
pub(super) struct DisabledSnapshot(std::collections::HashMap<i64, std::collections::HashSet<String>>);

impl DisabledSnapshot {
    pub(super) async fn load(pool: &sqlx::SqlitePool) -> Option<Self> {
        let mut result = Self(Default::default());
        let rows = sqlx::query_as::<_, (i64, String)>("SELECT account_id, model FROM disabled_models")
            .fetch_all(pool).await.map_err(|e| tracing::warn!("disabled snapshot: {e}")).ok()?;
        for (id, model) in rows {
            result.0.entry(id).or_default().insert(model);
        }
        Some(result)
    }

    pub(super) fn apply(&self, account_id: i64, models: &mut [Value]) {
        let disabled = self.0.get(&account_id);
        for row in models {
            if let Some(id) = row.get("id").and_then(Value::as_str) {
                let flag = disabled.is_some_and(|set| set.contains(id));
                if flag || row.get("disabled").is_some() {
                    row["disabled"] = Value::Bool(flag);
                }
            }
        }
    }
}

/// Normalize a model object to a unified format.
///
/// Ensures every model has: `id`, `name`, `object`, `created`.
/// - `id`: extracted from `id` or Gemini's `name` (strips "models/" prefix)
/// - `name`: display name from `displayName` or `name`, fallback to `id`
/// - `object`: "model" if missing
/// - `created`: 0 if missing
fn normalize_model(m: &mut Value) {
    let Value::Object(obj) = m else { return };

    // Resolve id: use "id" if present, otherwise extract from Gemini's "name"
    let id = match (obj.get("id").and_then(Value::as_str), obj.get("name").and_then(Value::as_str)) {
        (Some(existing_id), _) if !existing_id.is_empty() => existing_id.to_string(),
        (_, Some(name)) => name.strip_prefix("models/").unwrap_or(name).to_string(),
        _ => String::new(),
    };

    // Resolve display name
    let display_name = obj
        .get("displayName")
        .and_then(Value::as_str)
        .map(|s| s.to_string())
        .or_else(|| {
            obj.get("name")
                .and_then(Value::as_str)
                .map(|n| n.strip_prefix("models/").unwrap_or(n).to_string())
        })
        .unwrap_or_else(|| id.clone());

    obj.insert("id".to_string(), json!(id));
    obj.insert("name".to_string(), json!(display_name));
    obj.entry("object".to_string()).or_insert(json!("model"));
    obj.entry("created".to_string()).or_insert(json!(0));

    // Resolve context length: upstream first, built-in table as fallback,
    // but take the larger of the two. Agnes /v1/models is stale (200k) while
    // the real window is 512k/1M (verified via wiki + 524288 probe); max()
    // fixes stale upstream without regressing providers that report larger.
    let upstream = extract_context_length(obj);
    let table = if id.is_empty() {
        None
    } else {
        lookup_context_length(&id)
    };
    let context_length = match (upstream, table) {
        (Some(u), Some(t)) => Some(u.max(t)),
        (Some(u), None) => Some(u),
        (None, Some(t)) => Some(t),
        (None, None) => None,
    };
    if let Some(ctx) = context_length {
        obj.insert("context_length".to_string(), json!(ctx));
    }
}

/// Coerce a JSON number (or numeric string) to u64.
fn as_u64_val(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_i64().and_then(|i| u64::try_from(i).ok()))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
}

/// Extract a canonical context length from upstream-specific fields.
fn extract_context_length(obj: &serde_json::Map<String, Value>) -> Option<u64> {
    // GitHub Copilot models: capabilities.limits.max_context_window_tokens
    if let Some(v) = obj
        .get("capabilities")
        .and_then(|c| c.get("limits"))
        .and_then(|l| l.get("max_context_window_tokens"))
        .and_then(as_u64_val)
    {
        return Some(v);
    }
    // Gemini: inputTokenLimit
    if let Some(v) = obj.get("inputTokenLimit").and_then(as_u64_val) {
        return Some(v);
    }
    // OpenAI-compatible variants (OpenRouter `context_length`, vLLM `max_model_len`, …)
    for key in [
        "context_length",
        "max_model_len",
        "max_context_length",
        "context_window",
    ] {
        if let Some(v) = obj.get(key).and_then(as_u64_val) {
            return Some(v);
        }
    }
    None
}

pub async fn get_available_models(
    Extension(state): Extension<AppState>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    let force = params.get("force").map(|v| v == "true").unwrap_or(false);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    // Try persistent cache first (survives restarts)
    if let Some((data, per_account, cached_at, stale)) = load_persistent_snapshot(&state.pool).await {
        if !force {
            // keep in-memory cache in sync for v1/models
            if let Ok(mut c) = state.models_cache.lock() {
                *c = Some(ModelsCache { data: data.clone(), created_at: cached_at, refreshing: false });
            }
            tracing::debug!("🤖 Returning {} models from persistent cache (stale={})", data.len(), stale);
            return Json(json!({ "data": data, "stale": stale, "cached_at": cached_at, "per_account": per_account })).into_response();
        }
    }

    let gemini_aliases = gemini_pro_aliases(&state.pool).await;
    if force {
        tracing::info!("🤖 Force refresh requested, bypassing cache");
        let raw = do_fetch_models(&state).await;
        persist_snapshot(&state.pool, &raw).await;
        let data = collapse_gemini_display(&raw, &gemini_aliases);
        {
            let mut cache = state.models_cache.lock().unwrap();
            *cache = Some(ModelsCache {
                data: data.clone(),
                created_at: now,
                refreshing: false,
            });
        }
        return Json(json!({ "data": data, "stale": false, "cached_at": now })).into_response();
    }

    // fallback: memory cache with stale-while-revalidate
    let (cached_data, need_refresh) = {
        let mut c = state.models_cache.lock().unwrap();
        match c.as_mut() {
            None => (None, false),
            Some(entry) => {
                let age = now - entry.created_at;
                let stale = age >= MODELS_TTL_SECS;
                let do_refresh = stale && !entry.refreshing;
                if do_refresh {
                    entry.refreshing = true;
                }
                (Some((entry.data.clone(), age, stale, entry.created_at)), do_refresh)
            }
        }
    };
    if let Some((data, age, stale, cached_at)) = cached_data {
        if need_refresh {
            let state_bg = state.clone();
            let cache_bg = state.models_cache.clone();
            let gemini_aliases = gemini_aliases.clone();
            tokio::spawn(async move {
                let raw = do_fetch_models(&state_bg).await;
                persist_snapshot(&state_bg.pool, &raw).await;
                let new_data = collapse_gemini_display(&raw, &gemini_aliases);
                let now_bg = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i64;
                let mut c = cache_bg.lock().unwrap();
                if let Some(e) = c.as_mut() {
                    e.data = new_data;
                    e.created_at = now_bg;
                    e.refreshing = false;
                }
            });
        }
        tracing::debug!(
            "🤖 Returning {} cached models (age: {}s{})",
            data.len(),
            age,
            if stale { ", refreshing in background" } else { "" }
        );
        return Json(json!({ "data": data, "stale": stale, "cached_at": cached_at })).into_response();
    }

    let raw = do_fetch_models(&state).await;
    persist_snapshot(&state.pool, &raw).await;
    let data = collapse_gemini_display(&raw, &gemini_aliases);
    {
        let mut cache = state.models_cache.lock().unwrap();
        *cache = Some(ModelsCache {
            data: data.clone(),
            created_at: now,
            refreshing: false,
        });
    }
    Json(json!({ "data": data, "stale": false, "cached_at": now })).into_response()
}

/// 抓取**成功**的模型缓存多久算「新鲜」。
const MODELS_TTL_SECS: i64 = 24 * 60 * 60;

/// 抓取**失败**的短退避。
///
/// 失败结果不能按成功 TTL 冻 24 小时：`account_model_cache.updated_at` 在失败时
/// 同样被写成当前时间，于是「刚试过、失败了」和「刚抓成功」在时间戳上长得一模一样。
/// 生产实测（2026-11-19）：Copilot 账户因容器到 LAN 的回程路由坏掉而失败一次，
/// 面板就把它的占位卡锁 24 小时，只能靠手动刷新（`force=true`）才重试。
/// 网络抖动、上游短暂 5xx、令牌刚换新，都属于「过一会儿就能自愈」的失败。
const MODELS_FAILED_RETRY_SECS: i64 = 5 * 60;

/// 一条缓存行是否需要重新抓取。`error` 非空 = 上次抓失败了，按短退避重试。
pub(super) fn cache_needs_refresh(updated_at: i64, error: Option<&str>, now: i64) -> bool {
    let age = now - updated_at;
    if error.is_some() {
        age >= MODELS_FAILED_RETRY_SECS
    } else {
        age >= MODELS_TTL_SECS
    }
}

/// gemini-pro 账户在展示层只暴露家族名（`gemini-4-hydrogen`），effort 变体
/// 由请求的 thinking 预算在 `code_assist::build_request` 里选择。缓存与路由
/// 永远保留上游真实 id，折叠只发生在 API 响应上。
pub(crate) async fn gemini_pro_aliases(pool: &sqlx::SqlitePool) -> std::collections::HashSet<String> {
    sqlx::query_scalar::<_, String>("SELECT alias FROM accounts WHERE category = 'gemini-pro'")
        .fetch_all(pool)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect()
}

pub(crate) fn collapse_gemini_display(
    models: &[Value],
    gemini_aliases: &std::collections::HashSet<String>,
) -> Vec<Value> {
    if gemini_aliases.is_empty() {
        return models.to_vec();
    }
    let mut indices: std::collections::HashMap<String, Vec<usize>> =
        std::collections::HashMap::new();
    for (i, m) in models.iter().enumerate() {
        if let Some(alias) = m.get("owned_by").and_then(Value::as_str) {
            if gemini_aliases.contains(alias) {
                indices.entry(alias.to_string()).or_default().push(i);
            }
        }
    }
    if indices.is_empty() {
        return models.to_vec();
    }
    let mut emitted: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(models.len());
    for m in models {
        let Some(alias) = m.get("owned_by").and_then(Value::as_str) else {
            out.push(m.clone());
            continue;
        };
        if !gemini_aliases.contains(alias) {
            out.push(m.clone());
            continue;
        }
        if !emitted.insert(alias.to_string()) {
            continue;
        }
        let mut group: Vec<Value> = indices
            .get(alias)
            .map(|v| v.iter().map(|&j| models[j].clone()).collect())
            .unwrap_or_default();
        out.append(&mut llmux_core::gemini_catalog::collapse_family_rows(&group));
    }
    out
}

/// 抓取失败（或上游确实回了空清单）时列表里那张占位卡的 id。
///
/// 创建处（SSE 的 `account` 事件、`do_fetch_models`）与识别处（`persist_snapshot`
/// 把错误串写回 `error` 列）必须是同一个字符串，所以只留这一处。
pub(crate) fn placeholder_id(alias: &str) -> String {
    format!("{alias}-models-unavailable")
}

/// 把 `model_aliases` 里的别名当作「上游模型」补进列表（账户缓存里没有的模型，
/// 比如别名手工指向了一个上游 `/models` 不广告的 id）。
///
/// **只补真的绑定了上游的别名**：`provider_id` 或 `account_ids` 至少有一个非空。
/// 两者都空的是**纯重定向**（`target_model` 存的是另一个别名的名字，见
/// `llmux_core::dispatcher::redirect_target`）—— 它不对应任何上游模型，它指向的
/// 那个模型在别处已经列出来了。此前的判据只看 `provider_id`，于是重定向别名被
/// 归进 `owned_by="custom"`，在模型管理页凭空造出一个「custom 账户」，里面挂着
/// 与真实账户**同名重复**的模型（生产实测：`gpt-6-sol → gpt6sol`、
/// `gpt-6-luna → os`）。
///
/// 不能改成「`provider_id` 为空就跳过」：`provider_id` 为空但 `account_ids` 非空
/// 是**合法绑定**（UI 里勾选账户保存就是这个形状）。
pub(super) async fn alias_model_rows(pool: &sqlx::SqlitePool) -> Vec<(String, String)> {
    let Ok(targets) = super::RetiredTargets::load(pool).await else { return Vec::new() };
    sqlx::query(
        "SELECT DISTINCT target_model, provider_id, account_ids FROM model_aliases \
         WHERE target_model IS NOT NULL AND target_model != '' \
           AND (COALESCE(provider_id, '') != '' OR COALESCE(account_ids, '') NOT IN ('', '[]'))",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default()
    .into_iter()
    .filter_map(|r| {
        let model: String = r.try_get("target_model").ok()?;
        let ids: Vec<i64> = r.try_get::<String, _>("account_ids").ok()
            .and_then(|raw| serde_json::from_str(&raw).ok()).unwrap_or_default();
        if !ids.is_empty() && ids.iter().all(|id| targets.contains(*id, &model)) { return None; }
        let provider = r.try_get::<String, _>("provider_id").unwrap_or_default();
        if ids.is_empty() && targets.provider_retired(&provider, &model) { return None; }
        Some((model, provider))
    })
    .collect::<std::collections::BTreeSet<_>>().into_iter().collect()
}

async fn load_persistent_snapshot(pool: &sqlx::SqlitePool) -> Option<(Vec<Value>, Vec<Value>, i64, bool)> {
    let rows = sqlx::query("SELECT c.account_id, c.alias, c.models_json, c.error, c.updated_at, a.category, a.base_url, a.chat_endpoint, a.responses_endpoint, a.messages_endpoint, a.anthropic_base_url FROM account_model_cache c JOIN accounts a ON a.id = c.account_id AND a.is_active = 1 AND COALESCE(a.category, '') NOT IN ('dots','zen_free','zen-free') ORDER BY c.updated_at DESC")
        .fetch_all(pool).await.ok()?;
    if rows.is_empty() { return None; }
    let mut all: Vec<Value> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut per_account: Vec<Value> = Vec::new();
    let mut max_ts: i64 = 0;
    let disabled = super::available::DisabledSnapshot::load(pool).await;
    for r in &rows {
        let alias: String = r.try_get("alias").unwrap_or_default();
        let category: String = r.try_get("category").unwrap_or_default();
        let j: String = r.try_get("models_json").unwrap_or_else(|_| "[]".into());
        let err: Option<String> = r.try_get("error").unwrap_or(None);
        let updated_at: i64 = r.try_get("updated_at").unwrap_or(0);
        let account_id: i64 = r.try_get("account_id").unwrap_or(0);
        max_ts = max_ts.max(updated_at);
        let mut models: Vec<Value> = serde_json::from_str(&j).unwrap_or_default();
        let policy = super::retirement(&r);
        models.retain(|m| !policy.rejects(m["id"].as_str().unwrap_or_default()));
        for m in &mut models { normalize_model(m); }
        if category == "gemini-pro" {
            models = llmux_core::gemini_catalog::collapse_family_rows(&models);
        }
        if let Some(flags) = &disabled { flags.apply(account_id, &mut models); }
        for m in &models { let id = m.get("id").and_then(Value::as_str).unwrap_or(""); let key = format!("{}:{}", alias, id); if seen.insert(key) { all.push(m.clone()); } }
        per_account.push(json!({"account_id": account_id, "alias": alias, "updated_at": updated_at, "error": err, "count": models.len()}));
    }
    // merge alias custom models
    let alias_rows = alias_model_rows(pool).await;
    for (model_id, provider) in alias_rows { if model_id.is_empty() { continue; } let owned_by = if provider.is_empty() { "custom".to_string() } else { provider.clone() }; let key = format!("{}:{}", owned_by, model_id); if seen.insert(key) { all.push(json!({"id": model_id, "object": "model", "created": 0, "owned_by": owned_by})); } }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    // 失败的行按短退避判定，别让一次网络抖动把账户冻 24 小时。判据见 `cache_needs_refresh`。
    let stale = per_account.iter().any(|p| {
        cache_needs_refresh(
            p.get("updated_at").and_then(Value::as_i64).unwrap_or(0),
            p.get("error").and_then(Value::as_str),
            now,
        )
    });
    Some((all, per_account, max_ts, stale))
}

pub(crate) async fn persist_snapshot(pool: &sqlx::SqlitePool, all_models: &[Value]) {
    // group by owned_by (alias)
    let mut by_alias: std::collections::HashMap<String, Vec<Value>> = std::collections::HashMap::new();
    for m in all_models { if let Some(alias) = m.get("owned_by").and_then(Value::as_str) { by_alias.entry(alias.to_string()).or_default().push(m.clone()); } }
    if by_alias.is_empty() { return; }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    // need account_id for each alias
    for (alias, models) in by_alias {
        let row = sqlx::query("SELECT id FROM accounts WHERE alias = ? LIMIT 1").bind(&alias).fetch_optional(pool).await.ok().flatten();
        let account_id: Option<i64> = row.and_then(|r| r.try_get::<i64,_>("id").ok());
        let Some(aid) = account_id else { continue; };
        // 禁用的模型也写进缓存（前端要显示灰卡），但打上 disabled 标记
        let mut models = models.clone();
        mark_disabled(&mut models, aid, pool).await;
        // 这次抓取是不是失败，只能从占位卡上看：`do_fetch_models` 把失败折进
        // `<alias>-models-unavailable` 这一条里（带 `error` 字段），没有别的出口。
        // 必须写回 `error` 列 —— 否则失败会被持久化成「刚刚成功」，刷新判据就按
        // 24h TTL 把它锁住（见 `cache_needs_refresh`）。
        let placeholder = placeholder_id(&alias);
        let fetch_error: Option<String> = models.iter().find_map(|m| {
            if m.get("id").and_then(Value::as_str) == Some(placeholder.as_str()) {
                m.get("error").and_then(Value::as_str).map(str::to_string)
            } else {
                None
            }
        });
        let j = serde_json::to_string(&models).unwrap_or_else(|_| "[]".into());
        let _ = sqlx::query("INSERT OR REPLACE INTO account_model_cache (account_id, alias, models_json, error, updated_at) VALUES (?, ?, ?, ?, ?)")
            .bind(aid).bind(&alias).bind(&j).bind(&fetch_error).bind(now).execute(pool).await;
    }
}

/// Fetch and merge models from all accounts. Extracted so it can be called
/// both synchronously (cold start) and from a background task (refresh).
async fn do_fetch_models(state: &AppState) -> Vec<Value> {
    let accounts = match get_active_accounts(&state.pool, None, &state.master_key).await {
        Ok(a) => a,
        Err(e) => {
            tracing::error!("Failed to list accounts for model fetch: {e}");
            return vec![];
        }
    };

    if accounts.is_empty() {
        return vec![];
    }

    let futures: Vec<_> = accounts
        .iter()
        .map(|account| {
            let account = account.clone();
            async move {
                let provider_type = resolve_provider_type(None, &account.provider_id);
                let (mut models, fetch_error) =
                    fetch_provider_models(&state.pool, &account, &provider_type, &state.master_key).await;
                if !models.is_empty() {
                    // 保留禁用模型进缓存（前端灰卡显示），但打标；探测层不再过滤
                    mark_disabled(&mut models, account.id as i64, &state.pool).await;
                }
                (account.alias, models, fetch_error)
            }
        })
        .collect();

    let results: Vec<(String, Vec<Value>, Option<String>)> =
        futures_util::future::join_all(futures).await;

    let mut all_models: Vec<Value> = Vec::new();
    let mut seen_keys = std::collections::HashSet::new();

    for (alias, models, fetch_error) in results {
        if models.is_empty() {
            let key = format!("{}:__unavailable__", alias);
            if seen_keys.insert(key) {
                let mut placeholder = json!({
                    "id": placeholder_id(&alias),
                    "name": alias,
                    "object": "model",
                    "created": 0,
                    "owned_by": alias,
                });
                if let Some(err) = &fetch_error {
                    placeholder["error"] = json!(err);
                }
                all_models.push(placeholder);
            }
            continue;
        }
        for mut m in models {
            let id = m.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            let key = format!("{}:{}", alias, id);
            if seen_keys.insert(key) {
                if let Value::Object(obj) = &mut m {
                    obj.insert("owned_by".to_string(), json!(alias));
                }
                all_models.push(m);
            }
        }
    }

    // Merge custom models from aliases
    let alias_model_rows = alias_model_rows(&state.pool).await;

    let alias_model_count = alias_model_rows.len();

    for (model_id, provider) in alias_model_rows {
        if model_id.is_empty() {
            continue;
        }
        let owned_by = if provider.is_empty() {
            "custom".to_string()
        } else {
            provider.clone()
        };
        let key = format!("{}:{}", owned_by, model_id);
        if seen_keys.insert(key) {
            all_models.push(json!({
                "id": model_id,
                "object": "model",
                "created": 0,
                "owned_by": owned_by,
            }));
        }
    }

    tracing::info!(
        "🤖 Fetched {} models ({} from APIs, {} from aliases)",
        all_models.len(),
        all_models.len().saturating_sub(alias_model_count),
        alias_model_count,
    );

    all_models
}

/// 拉取一个账户的模型清单。
///
/// `pool` 不是顺手传进去的装饰：codex 原生账户的 access_token 约 10 天到期，
/// 这一条路径（加载模型）此前只 `load_creds`、不查过期也不刷新，于是**空闲账户**
/// 到期后必然 401 → 面板只剩 `*-models-unavailable` 占位卡 → 更没有流量 →
/// 只有真实请求那条路径会自刷，而它已经没有流量了。刷新判据统一收在
/// [`llmux_core::codex_auth::ensure_fresh`]（非 codex 账户直接原样返回）。
/// codex 回 200 + 空清单不是成功：旧 `client_version` 会被后端过滤成空数组。
/// 返回 `Some(error)` 表示「是 codex 且没有任何有效 slug」；其它 provider 或非空
/// 清单返回 `None`。抽成纯函数便于契约测试，不依赖 HTTP。
pub fn codex_empty_list_error(
    provider_type: &str,
    models: &[Value],
    client_version: &str,
) -> Option<String> {
    if provider_type != "codex" {
        return None;
    }
    let non_empty = models
        .iter()
        .filter(|m| {
            m.get("id")
                .and_then(Value::as_str)
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
        })
        .count();
    (non_empty == 0).then(|| {
        format!(
            "codex backend returned 0 models for client_version={client_version}; version may be outdated"
        )
    })
}

pub async fn fetch_provider_models(
    pool: &sqlx::SqlitePool,
    account: &llmux_core::adapters::Account,
    provider_type: &str,
    secret: &str,
) -> (Vec<Value>, Option<String>) {
    // 版本从运行期状态里取（手动 pin > 探测通过的 last_good > 编译期兜底）。
    // 需要显式指定版本时用下面的 `_with_version`。
    let client_version = crate::codex_update::effective_client_version(pool).await;
    fetch_provider_models_with_version(pool, account, provider_type, &client_version, secret).await
}

pub async fn fetch_provider_models_with_version(
    pool: &sqlx::SqlitePool,
    account: &llmux_core::adapters::Account,
    provider_type: &str,
    client_version: &str,
    secret: &str,
) -> (Vec<Value>, Option<String>) {
    // SSE, force refresh and version probes share the same process-wide upstream budget.
    static MODEL_FETCHES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let _slot = MODEL_FETCHES.acquire().await.expect("model fetch gate never closes");
    // Google AI Pro：模型清单是账户级的。`gemini-4-hydrogen` 在部分账户上是
    // disabled，真正可调用的是 `-xhigh` 等变体，所以必须走 `:fetchAvailableModels`，
    // 不能再用镜像静态表。
    if llmux_core::adapters::is_gemini_pro(account) {
        return match llmux_core::gemini_catalog::fetch_model_rows(pool, account, secret).await {
            Ok(rows) => (rows, None),
            Err(e) => (vec![], Some(format!("Antigravity model list failed: {e}"))),
        };
    }
    let account = llmux_core::codex_auth::ensure_fresh(pool, account).await;

    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
    {
        Ok(c) => c,
        Err(e) => return (vec![], Some(format!("Failed to create HTTP client: {e}"))),
    };

    // base_url is the single endpoint source (0012 unification; accounts store
    // their base there). Guard against bare hostnames ("openrouter") which
    // would make reqwest fail with a Builder error.
    let base_from = |b: Option<&String>| -> Option<String> {
        b.filter(|s| !s.trim().is_empty())
            .map(|s| crate::routes::v1::helpers::normalize_base_url(s))
    };

    let (url, headers): (String, std::collections::BTreeMap<String, String>) = match provider_type
    {
        // codex 原生账户：`GET {CODEX_BACKEND_BASE}/models?client_version=…`。
        //
        // 三个坑都在这一个分支里：
        // 1. 后端是 codex 私有 API，没有 OpenAI 兼容的 `/models` 形状 —— 回的是
        //    `{"models": [{slug, context_window, display_name, …}]}`，不是 `{"data": […]}`。
        // 2. 凭据是 `codex_auth_json` 里的 OAuth access_token + 私有头（`originator` /
        //    `ChatGPT-Account-ID`），不是 `api_key`。带 api_key 去一律 401。
        // 3. 必须带 `?client_version=`，否则 400 `missing query client_version`；
        //    老版本（如 0.30.0）回空列表，取官方 CLI 最新 release（见
        //    `CODEX_MODELS_CLIENT_VERSION`）。凭据缺失时不断言 —— 让请求带空
        //    Bearer 去上游拿 401，错得清楚（与真实流量路径一致）。
        "codex" => {
            let version = client_version;
            let url = format!(
                "{}/models?client_version={}",
                crate::codex_update::codex_backend_base().trim_end_matches('/'),
                version
            );
            let mut headers = std::collections::BTreeMap::new();
            // 凭据在这里必然已刷新（函数开头 `ensure_fresh`）；缺失时不断言 ——
            // 让请求带空 Bearer 去上游拿 401，错得清楚（与真实流量路径一致）。
            let (token, account_id) = llmux_core::codex_auth::load_creds(&account)
                .map(|c| (c.access_token, c.account_id))
                .unwrap_or_default();
            headers.insert("authorization".to_string(), format!("Bearer {}", token));
            headers.insert(
                "originator".to_string(),
                llmux_core::codex_compat::CODEX_ORIGINATOR.to_string(),
            );
            if !account_id.is_empty() {
                headers.insert("ChatGPT-Account-ID".to_string(), account_id);
            }
            (url, headers)
        }

        "openai" => {
            let base = base_from(account.base_url.as_ref())
                .unwrap_or_else(|| "https://api.openai.com/v1".to_string());
            let url = format!("{}/models", base.trim_end_matches('/'));
            let mut headers = std::collections::BTreeMap::new();
            headers.insert(
                "authorization".to_string(),
                format!("Bearer {}", account.api_key),
            );
            (url, headers)
        }
        "anthropic" => {
            let base = base_from(account.base_url.as_ref())
                .or_else(|| base_from(account.anthropic_base_url.as_ref()))
                .or_else(|| base_from(account.messages_endpoint.as_ref()))
                .unwrap_or_else(|| "https://api.anthropic.com/v1".to_string());
            let url = format!("{}/models", base.trim_end_matches('/'));
            let mut headers = std::collections::BTreeMap::new();
            headers.insert("x-api-key".to_string(), account.api_key.clone());
            headers.insert("anthropic-version".to_string(), "2023-06-01".to_string());
            (url, headers)
        }
        "gemini" => {
            let url = "https://generativelanguage.googleapis.com/v1beta/models".to_string();
            let mut headers = std::collections::BTreeMap::new();
            headers.insert(
                "x-goog-api-key".to_string(),
                account.api_key.clone(),
            );
            (url, headers)
        }
        _ => {
            // Custom / OpenAI-compatible
            let base = base_from(account.base_url.as_ref())
                .unwrap_or_else(|| "https://api.openai.com/v1".to_string());
            let url = format!("{}/models", base.trim_end_matches('/'));
            let mut headers = std::collections::BTreeMap::new();
            headers.insert(
                "authorization".to_string(),
                format!("Bearer {}", account.api_key),
            );
            (url, headers)
        }
    };

    let mut req = client.get(&url);
    for (k, v) in &headers {
        req = req.header(k.as_str(), v.as_str());
    }

    let response = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("🤖 [{}] listModels error for {}: {e}", provider_type, account.alias);
            return (vec![], Some(format!("Network error: {e}")));
        }
    };

    if !response.status().is_success() {
        let status = response.status().as_u16();
        let body = response.text().await.unwrap_or_default();
        let err_msg = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|v| v.get("error").and_then(|e| e.get("message").and_then(Value::as_str).map(|s| s.to_string())))
            .unwrap_or_else(|| format!("HTTP {}", status));
        tracing::warn!(
            "🤖 [{}] listModels HTTP {} for {}: {}",
            provider_type,
            status,
            account.alias,
            err_msg
        );
        return (vec![], Some(err_msg));
    }

    let body_text = response.text().await.unwrap_or_default();
    let data: Value = match serde_json::from_str(&body_text) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(
                "🤖 [{}] listModels JSON parse error for {}: {}",
                provider_type,
                account.alias,
                e
            );
            return (vec![], Some(format!("JSON parse error: {e}")));
        }
    };

    // Platform-specific model array extraction
    let mut models = if provider_type == "gemini" {
        // Gemini returns { models: [...] }
        data.get("models")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    } else if provider_type == "codex" {
        // codex 私有后端回 `{"models": [{slug, context_window, display_name, …}]}`。
        // `normalize_model` 只认 `id`，这里把 `slug` 映射成 `id`，`context_window`
        // 映射成通用 `context_length`（`extract_context_length` 会读它，再与
        // 内置表取 max，以较大者为准）。
        data.get("models")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|m| {
                let slug = m.get("slug").and_then(Value::as_str).unwrap_or("").to_string();
                let display = m
                    .get("display_name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&slug)
                    .to_string();
                let ctx = m.get("context_window").and_then(|v| {
                    v.as_u64()
                        .or_else(|| v.as_i64().and_then(|i| u64::try_from(i).ok()))
                });
                let mut obj = serde_json::json!({
                    "id": slug,
                    "name": display,
                });
                if let Some(c) = ctx {
                    obj["context_length"] = serde_json::json!(c);
                }
                obj
            })
            .collect()
    } else {
        // OpenAI / Anthropic / Custom all return { data: [...] }
        data.get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };

    // Normalize all model objects to a unified format
    for m in &mut models {
        normalize_model(m);
    }

    models.retain(|m| !llmux_core::adapters::retired_model(&account, m["id"].as_str().unwrap_or_default()));

    // codex 的私有后端按 `client_version` 过滤模型：旧版本会回 200 + `models: []`。
    // 以前空清单被当成成功写进 account_model_cache，再冻 24h —— 面板只剩空列表，
    // 没有任何「版本过期」的信号。这里把它改成错误，让缓存走 5 分钟短退避，
    // 状态页也能直接显示原因。非 codex provider 的合法空清单不受影响。
    if let Some(msg) = codex_empty_list_error(provider_type, &models, client_version) {
        tracing::warn!("🤖 [codex] {} (account {})", msg, account.alias);
        // 回空表而不是带着一堆空 id 的 `models`：调用方用 `is_empty()` 判失败，
        // 占位卡/短退避都靠这个信号。
        return (Vec::new(), Some(msg));
    }

    tracing::debug!(
        "🤖 [{}] Successfully listed {} models from {}",
        provider_type,
        models.len(),
        account.alias
    );

    (models, None)
}

/// 只刷新 codex 原生账户的模型清单，并把结果写回 `account_model_cache`。
///
/// 与全量 `do_fetch_models` 的区别：不碰非 codex 账户（升级 codex 客户端版本
/// 不应让 Copilot/DeepSeek 的缓存时间戳跟着变），并且返回每个账户的原始清单
/// 供 `codex_update` 做 diff / 自动建别名。
pub(crate) async fn refresh_codex_models(
    state: &crate::app::AppState,
) -> Vec<(i64, String, Vec<Value>)> {
    use llmux_core::dispatcher::{get_active_accounts, resolve_provider_type};

    let accounts = match get_active_accounts(&state.pool, None, &state.master_key).await {
        Ok(a) => a,
        Err(e) => {
            tracing::warn!("codex-update: list accounts failed: {e}");
            return Vec::new();
        }
    };
    let codex_accounts: Vec<_> = accounts
        .into_iter()
        .filter(|a| {
            a.category == "codex" && resolve_provider_type(None, &a.provider_id) == "codex"
        })
        .collect();
    if codex_accounts.is_empty() {
        return Vec::new();
    }

    let results = futures_util::future::join_all(codex_accounts.into_iter().map(|account| async move {
        let (models, error) = fetch_provider_models(&state.pool, &account, "codex", &state.master_key).await;
        (account, models, error)
    }))
    .await;

    let mut all_models: Vec<Value> = Vec::new();
    let mut out: Vec<(i64, String, Vec<Value>)> = Vec::new();
    for (account, mut models, error) in results {
        if models.is_empty() {
            let mut ph = serde_json::json!({
                "id": placeholder_id(&account.alias),
                "name": account.alias,
                "object": "model",
                "created": 0,
                "owned_by": account.alias,
            });
            if let Some(ref e) = error {
                ph["error"] = serde_json::json!(e);
            }
            all_models.push(ph);
            out.push((account.id, account.alias, Vec::new()));
            continue;
        }
        for m in &mut models {
            if let Value::Object(obj) = m {
                obj.insert("owned_by".to_string(), serde_json::json!(account.alias));
            }
        }
        mark_disabled(&mut models, account.id, &state.pool).await;
        all_models.extend(models.iter().cloned());
        out.push((account.id, account.alias, models));
    }

    // 占位卡由 `persist_snapshot` 统一写回（它从占位卡 id 反推 error 列），
    // 这样「空清单 → error 非空」与全量刷新是同一条路径。
    persist_snapshot(&state.pool, &all_models).await;
    if let Ok(mut c) = state.models_cache.lock() {
        *c = None;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_collapse_only_touches_gemini_pro_accounts() {
        let rows = vec![
            json!({"id":"gemini-4-hydrogen-low","owned_by":"gp"}),
            json!({"id":"gemini-4-hydrogen-high","owned_by":"gp"}),
            json!({"id":"gpt-oss-120b-medium","owned_by":"other"}),
        ];
        let aliases: std::collections::HashSet<String> = ["gp".to_string()].into_iter().collect();
        let out = collapse_gemini_display(&rows, &aliases);
        let ids: Vec<&str> = out.iter().filter_map(|m| m["id"].as_str()).collect();
        assert_eq!(ids, vec!["gemini-4-hydrogen", "gpt-oss-120b-medium"]);
    }
}
