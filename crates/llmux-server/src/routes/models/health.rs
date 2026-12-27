use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    extract::Query,
    Extension, Json,
};
use serde_json::{json, Value};
use sqlx::{sqlite::SqliteRow, Row};

use crate::app::AppState;

pub async fn get_models_health(Extension(state): Extension<AppState>, Query(query): Query<CompactQuery>) -> Response {
    match fetch_health_with_limits(&state, !query.compact).await {
        Ok((rows, account_limits)) if query.compact => {
            Json(json!({"rows": rows, "accountLimits": account_limits})).into_response()
        }
        Ok((rows, _)) => Json(rows).into_response(),
        Err(e) => crate::error::simple_error(format!("Failed to get model health: {e}"), StatusCode::INTERNAL_SERVER_ERROR),
    }
}

#[derive(serde::Deserialize, Default)]
pub struct CompactQuery {
    #[serde(default)]
    pub compact: bool,
}

// Load only accounts represented by health rows, never repeat their JSON in the model query.
pub(crate) async fn account_limits(state: &AppState, rows: &[SqliteRow]) -> sqlx::Result<Value> {
    let mut ids: Vec<i64> = rows.iter().map(|r| r.get("account_id")).collect();
    ids.dedup(); // health_rows orders by account, then model
    let mut limits = serde_json::Map::new();
    for chunk in ids.chunks(400) {
        let mut query = sqlx::QueryBuilder::new(
            "SELECT id, limits_cache, limits_cache_updated_at FROM accounts WHERE id IN (");
        let mut ids = query.separated(",");
        for id in chunk { ids.push_bind(*id); }
        query.push(")");
        for row in query.build().fetch_all(&state.pool).await? {
            let cache: Option<&str> = row.try_get("limits_cache")?;
            let cache: Value = cache.and_then(|s| serde_json::from_str(s).ok()).unwrap_or(Value::Null);
            let updated: Option<String> = row.try_get("limits_cache_updated_at")?;
            limits.insert(row.get::<i64, _>("id").to_string(), json!({
                "limits_cache": cache, "limits_cache_updated_at": updated,
            }));
        }
    }
    Ok(Value::Object(limits))
}

pub(crate) fn legacy_limits(rows: &mut [Value], limits: &Value) {
    for row in rows {
        let entry = &limits[row["account_id"].to_string()];
        row["limits_cache"] = entry["limits_cache"].clone();
        row["limits_cache_updated_at"] = entry["limits_cache_updated_at"].clone();
    }
}

pub(crate) async fn health_rows(state: &AppState) -> sqlx::Result<Vec<SqliteRow>> {
    // 键集合 = 真实流量 ∪ 拨测结果。必须取并集：只拨测过、没被真实调用过的
    // (账户, 模型) 在旧写法（FROM usage_logs）下会整个消失。流量侧的模型名
    // 经 `LATEST_TRAFFIC_CTE` 折回模型页展示的名字（gemini-pro 的 effort
    // 变体 → 家族名）；最新 id 直接从聚合结果连回，不物化全历史、不用相关子查询。
    let query = format!(
        "WITH {LATEST_TRAFFIC_CTE} \
         SELECT k.account_id, k.model, a.provider_id, \
                a.alias AS account_name, \
                t.timestamp AS traffic_at, t.success AS traffic_ok, \
                t.latency_ms AS traffic_latency, t.error_message AS traffic_err \
         FROM ( \
           SELECT account_id, model FROM latest_traffic \
           UNION \
           SELECT account_id, model FROM model_test_results \
         ) k \
         JOIN accounts a ON a.id = k.account_id \
         LEFT JOIN latest_traffic lt ON lt.account_id = k.account_id AND lt.model = k.model \
         LEFT JOIN usage_logs t ON t.id = lt.id \
         ORDER BY k.account_id, k.model",
        LATEST_TRAFFIC_CTE = super::LATEST_TRAFFIC_CTE,
    );
    sqlx::query(&query).fetch_all(&state.pool).await
}

pub(super) async fn fetch_health_with_limits(state: &AppState, include_limits: bool) -> anyhow::Result<(Vec<Value>, Value)> {
    let rows = health_rows(state).await?;
    let tests = llmux_core::probe::load_test_results(&state.pool).await;
    // 连续失败暂停状态（方案 A）。UI 据此把卡片打灰并显示还剩多久，
    // 而不是让一堆已下架的模型永远挂着红点。
    let suspensions = llmux_core::probe::load_suspensions(&state.pool).await;
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;

    let limits = account_limits(state, &rows).await?;
    let mut health: Vec<Value> = rows
        .iter()
        .map(|row: &SqliteRow| {
            let account_id = row.try_get::<i64, _>("account_id").unwrap_or_default();
            let model = row.try_get::<String, _>("model").unwrap_or_default();
            let traffic_at = row.try_get::<Option<i64>, _>("traffic_at").ok().flatten().unwrap_or(0);
            // 拨测记录（含协议集合）。由 usage_logs 之外独立提供 —— 见 0019/0020。
            let test = tests.get(&(account_id, model.clone()));
            // 展示层面合并「最近一次状态」：拨测（限手工，`manual`）与真实流量
            // 各带时间戳，谁更近谁显示。后台聚合探活/别名校验不在这里抢 ——
            // 它们每 300s 一轮，会把用户手动拨测的结果一遍遍刷掉。
            let (success, latency, error, last_checked) = match test.filter(|t| t.is_manual() && t.checked_at > traffic_at) {
                Some(t) => (t.success, t.latency_ms, t.error_message.clone(), t.checked_at),
                None => (
                    row.try_get::<Option<i64>, _>("traffic_ok").ok().flatten().unwrap_or_default(),
                    row.try_get::<Option<i64>, _>("traffic_latency").ok().flatten().unwrap_or_default(),
                    row.try_get::<Option<String>, _>("traffic_err").ok().flatten(),
                    traffic_at,
                )
            };
            // Sources and verdicts must come from one cache snapshot. Stored tests
            // are historical only and must not override a live rejection.
            let mut view = llmux_core::protocol::protocol_evidence(account_id, &model);
            let historical = view.sources.is_empty() && test.is_some();
            if let Some(t) = test.filter(|_| historical) {
                view.supported = t.protocols().iter().map(|p| p.as_str()).collect();
            }
            json!({
                "account_id": account_id,
                "provider_id": row.try_get::<String, _>("provider_id").unwrap_or_default(),
                "model": model,
                "last_checked": last_checked,
                "success": success,
                "latency": latency,
                "error": error,
                "account_name": row.try_get::<String, _>("account_name").unwrap_or_default(),
                "supported": view.supported,
                "protocol_sources": view.sources,
                "unsupported": view.rejected,
                "historical": historical,
                // 拨测结果单独回传，UI 可区分「拨测」与「真实流量」
                "test": test.map(|t| json!({
                    "success": t.success, "latency": t.latency_ms,
                    "error": t.error_message, "checked_at": t.checked_at,
                    "via": t.via, "source": t.source,
                })),
                // 自动拨测是否被暂停（连续失败 N 次触发）。`suspended` 为当前
                // 是否仍在冷却期内，`failures` 用于展示原因。
                "suspension": suspensions.get(&(account_id, model.clone())).map(|s| json!({
                    "suspended": s.is_suspended(now_ms),
                    "failures": s.consecutive_failures,
                    "remaining_secs": s.remaining_secs(now_ms),
                    "last_error": s.last_error,
                })),
            })
        })
        .collect();

    if include_limits { legacy_limits(&mut health, &limits); }
    Ok((health, limits))
}
