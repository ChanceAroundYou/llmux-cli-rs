use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{extract::Query, Extension, Json};
use serde_json::{json, Value};
use sqlx::Row;

use crate::app::AppState;

pub async fn route_history() -> impl IntoResponse {
    Json(llmux_core::smart_route::snapshot_history())
}

pub async fn get_models_summary(Extension(state): Extension<AppState>, Query(query): Query<super::health::CompactQuery>) -> Response {
    let (aliases_r, agg_r, accounts_r, health_r, queue_r) = tokio::join!(
        fetch_aliases(&state),
        fetch_aggregate_aliases(&state),
        fetch_accounts_light(&state),
        super::health::fetch_health_with_limits(&state, !query.compact),
        fetch_queue(&state),
    );

    let aliases = match aliases_r {
        Ok(v) => v,
        Err(e) => return crate::error::simple_error(format!("summary: aliases: {e}"), StatusCode::INTERNAL_SERVER_ERROR),
    };
    let aggregate_aliases = match agg_r {
        Ok(v) => v,
        Err(e) => return crate::error::simple_error(format!("summary: aggregate: {e}"), StatusCode::INTERNAL_SERVER_ERROR),
    };
    let accounts = match accounts_r {
        Ok(v) => v,
        Err(e) => return crate::error::simple_error(format!("summary: accounts: {e}"), StatusCode::INTERNAL_SERVER_ERROR),
    };
    let (health, account_limits) = match health_r {
        Ok(v) => v,
        Err(e) => return crate::error::simple_error(format!("summary: health: {e}"), StatusCode::INTERNAL_SERVER_ERROR),
    };
    let queue = match queue_r {
        Ok(v) => v,
        Err(e) => return crate::error::simple_error(format!("summary: queue: {e}"), StatusCode::INTERNAL_SERVER_ERROR),
    };

    let mut response = json!({
        "aliases": aliases,
        "aggregateAliases": aggregate_aliases,
        "accounts": accounts,
        "health": health,
        "queue": queue,
        "route_decisions": llmux_core::smart_route::snapshot_decisions(),
    });
    if query.compact { response["accountLimits"] = account_limits; }
    Json(response).into_response()
}

async fn fetch_aliases(state: &AppState) -> anyhow::Result<Value> {
    let rows = sqlx::query_as::<_, llmux_core::models::ModelAlias>(
        "SELECT id, alias, target_model, provider_id, account_ids, preferred_account_id, 'default' AS upstream_api, first_byte_timeout_secs FROM model_aliases ORDER BY id",
    )
    .fetch_all(&state.pool)
    .await?;
    Ok(serde_json::to_value(rows).unwrap_or(Value::Array(vec![])))
}

async fn fetch_aggregate_aliases(state: &AppState) -> anyhow::Result<Value> {
    super::aggregate::aggregate_alias_payloads(state).await
}

async fn fetch_accounts_light(state: &AppState) -> anyhow::Result<Value> {
    let rows = sqlx::query(
        "SELECT id, alias, provider_id, category, base_url, anthropic_base_url, is_active, chat_endpoint, responses_endpoint, messages_endpoint, default_protocol, balance_provider, limits_cache, unixepoch(limits_cache_updated_at) AS cache_ts FROM accounts WHERE COALESCE(category, '') NOT IN ('dots','zen_free','zen-free') ORDER BY id DESC",
    )
    .fetch_all(&state.pool)
    .await?;
    let out: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "id": r.try_get::<i64, _>("id").unwrap_or_default(),
                "alias": r.try_get::<String, _>("alias").unwrap_or_default(),
                "provider_id": r.try_get::<String, _>("provider_id").unwrap_or_default(),
                "category": r.try_get::<String, _>("category").unwrap_or_default(),
                "base_url": r.try_get::<Option<String>, _>("base_url").unwrap_or_default(),
                "anthropic_base_url": r.try_get::<Option<String>, _>("anthropic_base_url").unwrap_or_default(),
                "is_active": r.try_get::<i64, _>("is_active").unwrap_or_default(),
                "chat_endpoint": r.try_get::<Option<String>, _>("chat_endpoint").unwrap_or_default(),
                "responses_endpoint": r.try_get::<Option<String>, _>("responses_endpoint").unwrap_or_default(),
                "messages_endpoint": r.try_get::<Option<String>, _>("messages_endpoint").unwrap_or_default(),
                "balance_status": crate::routes::accounts::balance_status(r),
                "default_protocol": r.try_get::<Option<String>, _>("default_protocol").unwrap_or_default(),
            })
        })
        .collect();
    Ok(Value::Array(out))
}

async fn fetch_queue(state: &AppState) -> anyhow::Result<Value> {
    let q = state.test_queue.lock().unwrap();
    Ok(json!({
        "isRunning": q.is_running,
        "total": q.total,
        "current": q.current,
        "progress": q.progress,
        "scope": q.scope,
    }))
}
