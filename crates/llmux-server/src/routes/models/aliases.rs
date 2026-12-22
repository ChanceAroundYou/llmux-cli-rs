use axum::{
    extract::Path,
    http::StatusCode,
    response::{IntoResponse, Response},
    Extension, Json,
};
use serde_json::{json, Value};

use llmux_core::models::ModelAlias;

use crate::app::AppState;

/// 别名绑定的账户里有没有 codex（`identifier` 是账户 id 的 JSON 数组字符串，
/// 缺省 = 按 `provider_id` 匹配该 provider 下的全部账户 —— 与路由侧同一套
/// 语义）。
///
/// 账户查询失败时返回 false：宁可把旧的 upstream_api 原样存下，也不因为一次
/// 查询抖动就把别名悄悄改掉。
async fn alias_binds_codex_account(
    pool: &sqlx::SqlitePool,
    identifier: Option<&str>,
    provider_id: Option<&str>,
) -> bool {
    let ids: Vec<i64> = identifier
        .and_then(|s| serde_json::from_str::<Vec<i64>>(s).ok())
        .unwrap_or_default();
    if !ids.is_empty() {
        let placeholders = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT COUNT(*) FROM accounts WHERE id IN ({placeholders}) AND category = 'codex'"
        );
        let mut query = sqlx::query_scalar::<_, i64>(&sql);
        for id in &ids {
            query = query.bind(id);
        }
        return query.fetch_one(pool).await.unwrap_or(0) > 0;
    }
    let Some(provider_id) = provider_id.filter(|p| !p.is_empty()) else {
        return false;
    };
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM accounts WHERE provider_id = ? AND category = 'codex'",
    )
    .bind(provider_id)
    .fetch_one(pool)
    .await
    .unwrap_or(0)
        > 0
}

pub async fn get_model_aliases(Extension(state): Extension<AppState>) -> Response {
    match sqlx::query_as::<_, ModelAlias>(
        "SELECT id, alias, target_model, provider_id, account_ids, preferred_account_id, upstream_api, first_byte_timeout_secs FROM model_aliases ORDER BY id",
    )
    .fetch_all(&state.pool)
    .await
    {
        Ok(aliases) => Json(serde_json::to_value(aliases).unwrap_or(Value::Array(vec![])))
            .into_response(),
        Err(e) => crate::error::simple_error(
            format!("Failed to list aliases: {e}"),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    }
}

/// 测试用：跳过保存别名后的后台协议探测。生产默认 false。
/// 那个探测会打真实上游（codex 固定后端 / 账户 base_url），在离线契约测试里
/// 只会拖慢 runtime 关闭；不影响任何写入语义。
pub(crate) static SKIP_VERIFY_FOR_TEST: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[doc(hidden)]
pub fn skip_alias_verify_for_test(skip: bool) {
    SKIP_VERIFY_FOR_TEST.store(skip, std::sync::atomic::Ordering::Relaxed);
}

/// 普通别名写入内核的完整错误集合（含路由专用的 id 不存在）。
/// `AliasWriteError` 保持给 `codex_update` 的三分支不变。
pub(crate) enum AliasUpsertError {
    OrdinaryConflict { existing_id: i64 },
    AggregateConflict,
    NotFound,
    Internal(String),
}

impl From<AliasUpsertError> for AliasWriteError {
    fn from(e: AliasUpsertError) -> Self {
        match e {
            AliasUpsertError::OrdinaryConflict { existing_id } => {
                AliasWriteError::OrdinaryConflict { existing_id }
            }
            AliasUpsertError::AggregateConflict => AliasWriteError::AggregateConflict,
            AliasUpsertError::NotFound => AliasWriteError::Internal("alias id not found".to_string()),
            AliasUpsertError::Internal(e) => AliasWriteError::Internal(e),
        }
    }
}

/// 某普通别名是不是另一条别名重定向链上的纯跳板：
/// `provider_id` 为空且没绑具体账户（与 `dispatcher::redirect_target` 同一口径）。
fn is_pure_redirect_row(
    target_model: &str,
    provider_id: Option<&str>,
    account_ids: Option<&str>,
) -> bool {
    if provider_id.is_some() {
        return false;
    }
    let has_accounts = account_ids
        .and_then(|s| serde_json::from_str::<Vec<i64>>(s).ok())
        .is_some_and(|ids| !ids.is_empty());
    if has_accounts {
        return false;
    }
    !target_model.trim().is_empty()
}

/// 改名时把 API Key 的 `allowed_models` 里的旧别名改写成新别名 —— 授权跟着名字走。
/// `*` / `["*"]` 与无法解析的旧值原样保留；替换后去重保持顺序。
pub(crate) async fn rewrite_allowed_models_alias_in_tx(
    conn: &mut sqlx::SqliteConnection,
    old_alias: &str,
    new_alias: &str,
) -> Result<usize, String> {
    if old_alias == new_alias {
        return Ok(0);
    }
    let rows: Vec<(i64, String)> = sqlx::query_as("SELECT id, allowed_models FROM api_keys")
        .fetch_all(&mut *conn)
        .await
        .map_err(|e| format!("Failed to read api keys for rename: {e}"))?;
    let mut changed = 0usize;
    for (id, allowed) in rows {
        if allowed.trim() == "*" || allowed.trim() == "\"*\"" {
            continue;
        }
        let Ok(models) = serde_json::from_str::<Vec<String>>(&allowed) else {
            continue;
        };
        if !models.iter().any(|m| m == old_alias) {
            continue;
        }
        let mut updated_models: Vec<String> = Vec::with_capacity(models.len());
        for m in models {
            let mapped = if m == old_alias {
                new_alias.to_string()
            } else {
                m
            };
            if !updated_models.contains(&mapped) {
                updated_models.push(mapped);
            }
        }
        let serialized = serde_json::to_string(&updated_models)
            .map_err(|e| format!("Failed to serialize allowed_models: {e}"))?;
        sqlx::query("UPDATE api_keys SET allowed_models = ? WHERE id = ?")
            .bind(serialized)
            .bind(id)
            .execute(&mut *conn)
            .await
            .map_err(|e| format!("Failed to rewrite api key {id} allowed_models: {e}"))?;
        changed += 1;
    }
    Ok(changed)
}

/// 改名时同步聚合候选里记录来源的字段（普通别名用 `via_alias`，聚合用 `via_aggregate`）。
/// 返回被改写的聚合别名列表，供提交后失效缓存 / 重展开。
pub(crate) async fn rewrite_candidate_source_refs_in_tx(
    conn: &mut sqlx::SqliteConnection,
    field: &str,
    old_alias: &str,
    new_alias: &str,
    exclude_aggregate_id: Option<i64>,
) -> Result<Vec<String>, String> {
    if old_alias == new_alias {
        return Ok(Vec::new());
    }
    let rows: Vec<(i64, String, String)> =
        sqlx::query_as("SELECT id, alias, candidates FROM aggregate_aliases")
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| format!("Failed to read aggregate candidates for rename: {e}"))?;
    let mut touched = Vec::new();
    for (id, agg_alias, candidates_json) in rows {
        if Some(id) == exclude_aggregate_id {
            continue;
        }
        let Ok(mut items) = serde_json::from_str::<Vec<Value>>(&candidates_json) else {
            continue;
        };
        let mut changed = false;
        for item in items.iter_mut() {
            let Some(obj) = item.as_object_mut() else {
                continue;
            };
            if obj.get(field).and_then(Value::as_str) == Some(old_alias) {
                obj.insert(field.to_string(), Value::String(new_alias.to_string()));
                changed = true;
            }
        }
        if !changed {
            continue;
        }
        let serialized = serde_json::to_string(&items)
            .map_err(|e| format!("Failed to serialize aggregate candidates: {e}"))?;
        sqlx::query(
            "UPDATE aggregate_aliases SET candidates = ?, updated_at = CURRENT_TIMESTAMP WHERE id = ?",
        )
        .bind(serialized)
        .bind(id)
        .execute(&mut *conn)
        .await
        .map_err(|e| format!("Failed to rewrite aggregate {agg_alias} candidate refs: {e}"))?;
        touched.push(agg_alias);
    }
    Ok(touched)
}

/// 改名时同步纯重定向普通别名的 `target_model`（旧名 → 新名）。
/// 绑定账户/provider 的别名里同名字符串是普通模型名，不碰。
pub(crate) async fn rewrite_redirecting_alias_targets_in_tx(
    conn: &mut sqlx::SqliteConnection,
    old_alias: &str,
    new_alias: &str,
    exclude_row_id: Option<i64>,
) -> Result<Vec<String>, String> {
    if old_alias == new_alias {
        return Ok(Vec::new());
    }
    let rows: Vec<(i64, String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT id, alias, target_model, provider_id, account_ids FROM model_aliases",
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(|e| format!("Failed to read redirect aliases for rename: {e}"))?;
    let mut touched = Vec::new();
    for (id, row_alias, target_model, provider_id, account_ids) in rows {
        if Some(id) == exclude_row_id {
            continue;
        }
        if !is_pure_redirect_row(&target_model, provider_id.as_deref(), account_ids.as_deref()) {
            continue;
        }
        if llmux_core::dispatcher::sanitize_model_name(&target_model) != old_alias {
            continue;
        }
        sqlx::query("UPDATE model_aliases SET target_model = ? WHERE id = ?")
            .bind(new_alias)
            .bind(id)
            .execute(&mut *conn)
            .await
            .map_err(|e| format!("Failed to rewrite redirecting alias {row_alias}: {e}"))?;
        touched.push(row_alias);
    }
    Ok(touched)
}

/// 普通别名写入失败的原因。路由层把它翻译成具体 HTTP 状态；自动建别名
/// （`codex_update`）只关心「同名冲突 → 跳过」和「内部错误 → 记日志」。
pub(crate) enum AliasWriteError {
    OrdinaryConflict { existing_id: i64 },
    AggregateConflict,
    Internal(String),
}

/// 普通别名的唯一写入内核：同名冲突判定 → 聚合冲突处理 → UPSERT → 缓存失效 →
/// 引用它的聚合候选重展开 → 后台拨测。
///
/// 路由 `set_model_alias` 与 codex 自动建别名共用这一份，保证：
/// - 同名普通别名**永不静默覆盖**（只有 `self_id` 是自己时才更新）；
/// - 聚合同名只有 `overwrite_aggregate=true`（用户 confirm）才覆盖；
/// - 写完必须同时失效 models 缓存、聚合缓存并 resync。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn upsert_model_alias(
    state: &AppState,
    alias: &str,
    target_model: &str,
    provider_id: Option<String>,
    account_ids: Option<String>,
    preferred_account_id: Option<i64>,
    upstream_api: String,
    first_byte_timeout_secs: Option<i64>,
    self_id: Option<i64>,
    overwrite_aggregate: bool,
) -> Result<(), AliasWriteError> {
    upsert_model_alias_in_tx(
        state,
        alias,
        target_model,
        provider_id,
        account_ids,
        preferred_account_id,
        upstream_api,
        first_byte_timeout_secs,
        self_id,
        overwrite_aggregate,
    )
    .await
    .map_err(AliasWriteError::from)
}

/// 普通别名的唯一写入内核：同名冲突判定 → 聚合冲突处理 → 改名（含引用 / 授权同步）
/// 或创建更新 → 提交 → 缓存失效 → 引用它的聚合候选重展开 → 后台拨测。
///
/// 全部写操作（冲突判定、删除被覆盖聚合、改名、API Key allowed_models 重写、
/// 聚合候选来源 / 纯重定向 target 改写）在**同一个事务**里完成；任何一步失败都不会
/// 留下半改状态。缓存失效和内存态更新只在提交成功后执行。
#[allow(clippy::too_many_arguments)]
async fn upsert_model_alias_in_tx(
    state: &AppState,
    alias: &str,
    target_model: &str,
    provider_id: Option<String>,
    account_ids: Option<String>,
    preferred_account_id: Option<i64>,
    upstream_api: String,
    first_byte_timeout_secs: Option<i64>,
    self_id: Option<i64>,
    overwrite_aggregate: bool,
) -> Result<(), AliasUpsertError> {
    let mut tx = state.pool.begin().await.map_err(|e| {
        AliasUpsertError::Internal(format!("Failed to begin alias transaction: {e}"))
    })?;

    // 携带 id = 编辑既有行；id 找不到时不静默新建。携带 id 且 alias 改变 = 原子改名。
    let target_row: Option<(i64, String)> = match self_id {
        Some(id) => {
            let row = sqlx::query_as::<_, (i64, String)>(
                "SELECT id, alias FROM model_aliases WHERE id = ?",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| {
                AliasUpsertError::Internal(format!("Failed to lookup alias by id: {e}"))
            })?;
            match row {
                Some(row) => Some(row),
                None => return Err(AliasUpsertError::NotFound),
            }
        }
        None => None,
    };

    // 同名冲突：alias 上有 UNIQUE，而 `INSERT … ON CONFLICT(alias) DO UPDATE` 永远不会
    // 报冲突 —— 目标名已被**另一条**别名占用时，它会静默改掉那一条的 target/绑定/协议。
    // 判据只有「同名且不是自己」这一条；同名且是自己 → 正常更新。
    //
    // 这里排在聚合别名冲突检查之前：名字被普通别名占用时**没有 confirm 逃生口**
    // （静默删掉别人的别名不是用户想要的），而前端对 409 的分支是看 `conflict` 字段，
    // 先返回才不会把这种冲突渲染成「要覆盖聚合别名吗？」的确认框。
    let existing_by_alias: Option<i64> =
        sqlx::query_scalar("SELECT id FROM model_aliases WHERE alias = ?")
            .bind(alias)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| {
                AliasUpsertError::Internal(format!("Failed to check alias name collision: {e}"))
            })?;
    match (target_row.as_ref(), existing_by_alias) {
        (Some((row_id, _)), Some(existing_id)) if existing_id != *row_id => {
            tracing::warn!(
                "🏷️ 拒绝保存别名 {alias}：名字已被别名 #{existing_id} 占用（请求携带 self_id={self_id:?}）"
            );
            return Err(AliasUpsertError::OrdinaryConflict { existing_id });
        }
        (None, Some(existing_id)) => {
            tracing::warn!(
                "🏷️ 拒绝创建别名 {alias}：名字已被别名 #{existing_id} 占用"
            );
            return Err(AliasUpsertError::OrdinaryConflict { existing_id });
        }
        _ => {}
    }

    // If an aggregate alias with same name exists, require confirm to overwrite
    let agg_exists: Option<i64> =
        sqlx::query_scalar("SELECT id FROM aggregate_aliases WHERE alias = ?")
            .bind(alias)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| {
                AliasUpsertError::Internal(format!("Failed to check aggregate collision: {e}"))
            })?;
    let mut deleted_aggregate_at_alias = false;
    if agg_exists.is_some() {
        if !overwrite_aggregate {
            return Err(AliasUpsertError::AggregateConflict);
        }
        sqlx::query("DELETE FROM aggregate_aliases WHERE alias = ?")
            .bind(alias)
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                AliasUpsertError::Internal(format!("Failed to remove overwritten aggregate: {e}"))
            })?;
        deleted_aggregate_at_alias = true;
    }

    // 改名：先把所有已知引用 / 授权在同一个事务里迁移到新名字。
    // 普通别名候选引用记录在 via_alias；纯重定向别名看 target_model；API Key 看 allowed_models。
    let mut renamed_old: Option<String> = None;
    let mut touched_aggregates: Vec<String> = Vec::new();
    if let Some((row_id, old_alias)) = target_row.as_ref() {
        if old_alias != alias {
            let old_alias = old_alias.clone();
            rewrite_redirecting_alias_targets_in_tx(&mut *tx, &old_alias, alias, Some(*row_id))
                .await
                .map_err(AliasUpsertError::Internal)?;
            touched_aggregates.extend(
                rewrite_candidate_source_refs_in_tx(&mut *tx, "via_alias", &old_alias, alias, None)
                    .await
                    .map_err(AliasUpsertError::Internal)?,
            );
            rewrite_allowed_models_alias_in_tx(&mut *tx, &old_alias, alias)
                .await
                .map_err(AliasUpsertError::Internal)?;
            renamed_old = Some(old_alias);
        }
    }

    // 原地 UPDATE / INSERT，不是 `INSERT OR REPLACE`。REPLACE 是「删旧行 + 插新行」，
    // 在 `alias` UNIQUE 上每次保存都会换一个 rowid（AUTOINCREMENT 不会复用）——
    // 而上面的冲突判据靠「库里同名行的 id == 请求携带的 self_id」，id 每次保存都漂，
    // 同一条别名连着保存两次就会把自己判成冲突。带 id 改名也用 UPDATE 保留 rowid。
    if let Some((row_id, _)) = target_row.as_ref() {
        sqlx::query(
            "UPDATE model_aliases SET alias = ?, target_model = ?, provider_id = ?, account_ids = ?, preferred_account_id = ?, upstream_api = ?, first_byte_timeout_secs = ? WHERE id = ?",
        )
        .bind(alias)
        .bind(target_model)
        .bind(provider_id.clone())
        .bind(&account_ids)
        .bind(preferred_account_id)
        .bind(&upstream_api)
        .bind(first_byte_timeout_secs)
        .bind(row_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| AliasUpsertError::Internal(format!("Failed to set alias: {e}")))?;
    } else {
        sqlx::query(
            "INSERT INTO model_aliases (alias, target_model, provider_id, account_ids, preferred_account_id, upstream_api, first_byte_timeout_secs) VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(alias)
        .bind(target_model)
        .bind(provider_id.clone())
        .bind(&account_ids)
        .bind(preferred_account_id)
        .bind(&upstream_api)
        .bind(first_byte_timeout_secs)
        .execute(&mut *tx)
        .await
        .map_err(|e| AliasUpsertError::Internal(format!("Failed to set alias: {e}")))?;
    }

    tx.commit().await.map_err(|e| {
        AliasUpsertError::Internal(format!("Failed to commit alias transaction: {e}"))
    })?;

    // 提交成功后才动缓存和内存路由。
    if let Ok(mut cache) = state.models_cache.lock() {
        *cache = None;
    }
    state.invalidate_model_cache(alias);
    if let Some(old_alias) = renamed_old.as_deref() {
        state.invalidate_model_cache(old_alias);
    }
    if deleted_aggregate_at_alias {
        state.aggregate_router.lock().unwrap().remove(alias);
        state.invalidate_aggregate_cache(alias);
        match llmux_core::aggregate::aggregates_referencing_aggregate(&state.pool, alias).await {
            Ok(refs) => {
                for agg in refs {
                    state.invalidate_aggregate_cache(&agg);
                }
            }
            Err(e) => tracing::warn!("Failed to list aggregates referencing deleted aggregate {alias}: {e}"),
        }
        tracing::info!(
            "🏷️ Overwrote aggregate alias '{}' with ordinary alias (confirmed)",
            alias
        );
    }
    for agg in &touched_aggregates {
        state.invalidate_aggregate_cache(agg);
    }
    state.clear_auth_cache();

    // 这条普通别名改了绑定 / 协议 / 超时 / 名字 → 引用它的聚合别名候选跟着重新展开。
    // 「加进聚合就跟着别名走」是这条机制的全部意义：留着旧快照，用户就会在
    // 聚合里用到早就停用的账户。失败只记日志 —— 别名本身已经保存成功了，
    // 不能因为刷新失败回 500 让用户以为别名没存上。
    match llmux_core::aggregate::resync_alias_candidates(&state.pool, alias).await {
        Ok(touched) => {
            for agg in &touched {
                state.invalidate_aggregate_cache(agg);
            }
            if !touched.is_empty() {
                if let Ok(mut cache) = state.models_cache.lock() {
                    *cache = None;
                }
                tracing::info!(
                    "🔀 别名 {alias} 变更 → {} 个聚合别名候选已重新展开: {:?}",
                    touched.len(),
                    touched
                );
            }
        }
        Err(e) => tracing::warn!("🔀 刷新引用别名 {alias} 的聚合别名失败: {e}"),
    }
    tracing::info!(
        "🏷️ Set alias {} -> {} (provider: {:?}), cache invalidated",
        alias,
        target_model,
        provider_id
    );
    // 保存后自动验证：探到的协议只记录 + 提示，不改配置。
    // 后台跑，别拖慢保存接口（多账户时逐个探可达数分钟）。
    let ids: Vec<i64> = account_ids
        .as_deref()
        .and_then(|s| serde_json::from_str::<Vec<i64>>(s).ok())
        .unwrap_or_default();
    let bg_state = state.clone();
    let target_model_owned = target_model.to_string();
    let provider_owned = provider_id.clone();
    if !SKIP_VERIFY_FOR_TEST.load(std::sync::atomic::Ordering::Relaxed) {
        tokio::spawn(async move {
            super::verify::verify_targets(
                &bg_state,
                &target_model_owned,
                provider_owned.as_deref(),
                &ids,
            )
            .await;
        });
    }
    Ok(())
}

pub async fn set_model_alias(
    Extension(state): Extension<AppState>,
    Json(body): Json<Value>,
) -> Response {
    let Some(alias) = body.get("alias").and_then(Value::as_str).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) else {
        return crate::error::simple_error(
            "Missing required fields: alias, target_model",
            StatusCode::BAD_REQUEST,
        );
    };
    let Some(target_model) = body.get("target_model").and_then(Value::as_str).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) else {
        return crate::error::simple_error(
            "Missing required fields: alias, target_model",
            StatusCode::BAD_REQUEST,
        );
    };
    let confirm = body.get("confirm").and_then(Value::as_bool).unwrap_or(false);
    // 编辑态携带的自身 id（可选）：用来区分「同名更新自己」和「名字被别的别名占着」。
    let self_id = body.get("id").and_then(Value::as_i64);

    let provider_id: Option<String> = body.get("provider_id").and_then(Value::as_str).map(|s| s.to_string());

    // Parse account_ids: JSON array like [1,5] or comma-separated "1,5"
    let account_ids = body.get("account_ids").and_then(|v| {
        if v.is_array() {
            Some(serde_json::to_string(v).unwrap_or_default())
        } else {
            v.as_str().map(|s| s.to_string())
        }
    });

    let preferred_account_id = body
        .get("preferred_account_id")
        .and_then(|v| v.as_i64());
    let upstream_api = llmux_core::protocol::DownstreamMode::from_str(body.get("upstream_api").and_then(Value::as_str).unwrap_or("default")).as_str().to_string();

    {
        let ids = account_ids.as_deref().and_then(|s| serde_json::from_str::<Vec<i64>>(s).ok()).unwrap_or_default();
        let Ok(targets) = super::RetiredTargets::load(&state.pool).await else {
            return crate::error::simple_error("Cannot check account categories", StatusCode::INTERNAL_SERVER_ERROR);
        };
        if ids.iter().any(|id| targets.contains(*id, &target_model))
            || (ids.is_empty() && targets.provider_retired(provider_id.as_deref().unwrap_or_default(), &target_model)) {
            return crate::error::simple_error("This account or model is retired", StatusCode::BAD_REQUEST);
        }
    }

    // codex 账户只有 Responses 一种形状（`…/backend-api/codex` 拼不出
    // `/chat/completions`）。别名指向 codex 账户时，无论客户端传什么
    // upstream_api 一律存 responses —— 否则库里留着一个永远不该生效的值，
    // 拨测每轮都要为它报一次「配置可能写错了」。运行时 target_protocol 也会
    // 兜底，这里是把错误挡在写入侧（不静默：日志留一行）。
    let upstream_api = if upstream_api != "responses"
        && alias_binds_codex_account(&state.pool, account_ids.as_deref(), provider_id.as_deref()).await
    {
        tracing::info!(
            "🏷️ alias {alias}: upstream_api {upstream_api} → responses（绑定的 codex 账户只有 responses）"
        );
        "responses".to_string()
    } else {
        upstream_api
    };
    let first_byte_timeout_secs = match body.get("first_byte_timeout_secs") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_i64() {
            Some(seconds)
                if (1..=llmux_core::adapters::MAX_FIRST_BYTE_TIMEOUT_SECS as i64).contains(&seconds) =>
            {
                Some(seconds)
            }
            _ => return crate::error::simple_error("first_byte_timeout_secs must be an integer from 1 to 600, or null", StatusCode::BAD_REQUEST),
        },
    };

    // Forced protocols no longer reject unsupported bound accounts (2026-08):
    // the UI warns and the runtime skips unsupported accounts (supports guard in
    // dispatch_with_conversion).

    match upsert_model_alias_in_tx(
        &state,
        &alias,
        &target_model,
        provider_id,
        account_ids,
        preferred_account_id,
        upstream_api,
        first_byte_timeout_secs,
        self_id,
        confirm,
    )
    .await
    {
        Ok(()) => {
            Json(json!({ "success": true, "message": "Alias set successfully" })).into_response()
        }
        Err(AliasUpsertError::OrdinaryConflict { existing_id }) => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": format!("Alias name already taken: {alias}"),
                "code": "alias_name_taken",
                "conflict": "ordinary",
                "alias": alias,
                "existing_id": existing_id,
            })),
        )
            .into_response(),
        Err(AliasUpsertError::AggregateConflict) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": format!("alias '{}' already exists as an aggregate alias", alias),
                "code": "alias_conflict",
                "conflict": "aggregate",
                "alias": alias,
            })),
        )
            .into_response(),
        Err(AliasUpsertError::NotFound) => (
            StatusCode::NOT_FOUND,
            Json(json!({
                "error": format!("Alias id not found: {self_id:?}"),
                "code": "alias_not_found",
                "id": self_id,
            })),
        )
            .into_response(),
        Err(AliasUpsertError::Internal(e)) => {
            crate::error::simple_error(e, StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

pub async fn delete_model_alias(
    Extension(state): Extension<AppState>,
    Path(id): Path<String>,
) -> Response {
    let alias_row = match sqlx::query_as::<_, ModelAlias>(
        "SELECT id, alias, target_model, provider_id, account_ids, preferred_account_id, upstream_api, first_byte_timeout_secs FROM model_aliases WHERE id = ?",
    )
    .bind(&id)
    .fetch_optional(&state.pool)
    .await
    {
        Ok(Some(row)) => row,
        Ok(None) => {
            return crate::error::simple_error("Alias not found", StatusCode::NOT_FOUND);
        }
        Err(e) => {
            return crate::error::simple_error(
                format!("Failed to lookup alias: {e}"),
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };

    // Delete the alias
    if let Err(e) = sqlx::query("DELETE FROM model_aliases WHERE id = ?")
        .bind(&id)
        .execute(&state.pool)
        .await
    {
        return crate::error::simple_error(
            format!("Failed to delete alias: {e}"),
            StatusCode::INTERNAL_SERVER_ERROR,
        );
    }

    // 引用这条别名的聚合别名：解析缓存立刻作废（`HOT_CACHE_TTL` 60s，不作废的话
    // 运行时最长一分钟还拿着「来源健在」的旧快照）。候选本身**不删** —— 它们会在
    // 运行时被标成 `stale_source` 跳过（Deferred，不计失败）；删掉会让「只剩这一个
    // 候选」的聚合别名变成非法空列表，等于替用户删了别名。
    // 排在 api_keys 级联之前：那条链路可能提前 return，作废不能跟着一起被跳过。
    match llmux_core::aggregate::aggregates_referencing(&state.pool, &alias_row.alias).await {
        Ok(aggs) => {
            for agg in &aggs {
                state.invalidate_aggregate_cache(agg);
            }
            if !aggs.is_empty() {
                tracing::warn!(
                    "🔀 别名 {} 已删除 → {} 个聚合别名的候选来源失效（运行时跳过、不计失败）: {:?}",
                    alias_row.alias,
                    aggs.len(),
                    aggs
                );
            }
        }
        Err(e) => tracing::warn!("🔀 查找引用别名 {} 的聚合别名失败: {e}", alias_row.alias),
    }

    // Cascade-clean API keys: remove the alias name from allowed_models.
    // Bun stores allowed_models as JSON arrays like ["gpt-4","claude-3"].
    let api_keys: Vec<(i64, String)> =
        match sqlx::query_as("SELECT id, allowed_models FROM api_keys")
            .fetch_all(&state.pool)
            .await
        {
            Ok(rows) => rows,
            Err(_) => {
                return Json(
                    json!({ "success": true, "message": "Alias deleted and API Keys synced successfully" }),
                )
                .into_response();
            }
        };

    for (key_id, allowed_models) in &api_keys {
        if allowed_models == "*" {
            continue;
        }
        if let Ok(mut models) = serde_json::from_str::<Vec<String>>(allowed_models) {
            if models.contains(&alias_row.alias) {
                models.retain(|m| m != &alias_row.alias);
                let updated = if models.is_empty() {
                    "*".to_string()
                } else {
                    serde_json::to_string(&models).unwrap_or_else(|_| "*".to_string())
                };
                let _ = sqlx::query("UPDATE api_keys SET allowed_models = ? WHERE id = ?")
                    .bind(&updated)
                    .bind(key_id)
                    .execute(&state.pool)
                    .await;
                tracing::info!("🔄 Removed alias {} from API Key ID: {}", alias_row.alias, key_id);
            }
        }
    }

    // Invalidate models cache
    if let Ok(mut cache) = state.models_cache.lock() {
        *cache = None;
    }
    state.invalidate_model_cache(&alias_row.alias);
    state.clear_auth_cache();

    Json(json!({ "success": true, "message": "Alias deleted and API Keys synced successfully" })).into_response()
}
