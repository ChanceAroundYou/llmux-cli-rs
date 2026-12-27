//! `/api/models/summary` 与 `/api/models/health` 的查询契约。
//!
//! 新查询先在 `usage_logs` 的 `(account_id, model, id)` 覆盖索引上聚合每个
//! `(account_id, model)` 的 `MAX(id)`，再把 gemini-pro 的 effort 变体折回家族名
//! 并取家族内的最大 id，最后与 `model_test_results` 的键取并集并回连最新行。
//! 这里钉住与原「TRAFFIC_CTE + 相关子查询」完全一致的语义：Gemini 归一、
//! 最新记录按 id（不是 timestamp）选、拨测键并集与「只有 manual 且更新才覆盖
//! 真实流量」、summary 账户补上 category。

use axum::{Extension, extract::Query};
use serde_json::{json, Value};

use llmux_server::app::AppState;
use llmux_server::routes::models::health::get_models_health;
use llmux_server::routes::models::summary::get_models_summary;

async fn response_json(resp: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn insert_account(
    state: &AppState,
    id: i64,
    alias: &str,
    provider_id: &str,
    category: &str,
) {
    sqlx::query(
        "INSERT INTO accounts (id, alias, provider_id, api_key, is_active, weight, category, \
                               limits_cache, limits_cache_updated_at) \
         VALUES (?, ?, ?, 'sk-test', 1, 1, ?, ?, ?)",
    )
    .bind(id)
    .bind(alias)
    .bind(provider_id)
    .bind(category)
    .bind(json!({"rpm": 60}).to_string())
    .bind("2026-12-01T00:00:00Z")
    .execute(&state.pool)
    .await
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn insert_usage(
    state: &AppState,
    id: i64,
    account_id: i64,
    model: &str,
    timestamp: i64,
    latency_ms: i64,
    success: i64,
    error: Option<&str>,
) {
    sqlx::query(
        "INSERT INTO usage_logs (id, account_id, provider_id, model, timestamp, latency_ms, success, error_message, is_test) \
         VALUES (?, ?, 'test-provider', ?, ?, ?, ?, ?, 0)",
    )
    .bind(id)
    .bind(account_id)
    .bind(model)
    .bind(timestamp)
    .bind(latency_ms)
    .bind(success)
    .bind(error)
    .execute(&state.pool)
    .await
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn insert_test_result(
    state: &AppState,
    account_id: i64,
    model: &str,
    success: i64,
    latency_ms: i64,
    error: Option<&str>,
    supported: Option<&str>,
    checked_at: i64,
    source: &str,
) {
    sqlx::query(
        "INSERT INTO model_test_results \
         (account_id, model, success, latency_ms, error_message, via, supported, checked_at, source) \
         VALUES (?, ?, ?, ?, ?, NULL, ?, ?, ?)",
    )
    .bind(account_id)
    .bind(model)
    .bind(success)
    .bind(latency_ms)
    .bind(error)
    .bind(supported)
    .bind(checked_at)
    .bind(source)
    .execute(&state.pool)
    .await
    .unwrap();
}

fn find_row<'a>(rows: &'a [Value], account_id: i64, model: &str) -> &'a Value {
    rows.iter()
        .find(|r| r["account_id"] == json!(account_id) && r["model"] == json!(model))
        .unwrap_or_else(|| panic!("missing health row ({account_id}, {model}) in {rows:?}"))
}

#[tokio::test]
async fn summary_and_health_keep_latest_gemini_normalization_and_test_semantics() {
    let state = llmux_server::test_state().await;
    insert_account(&state, 1, "gem", "gemini-pro", "gemini-pro").await;
    insert_account(&state, 2, "plain", "custom", "custom").await;

    // gemini-pro 账户的 effort 变体必须折回 `gemini-4-hydrogen`，并且「最新」按 id：
    // id=20（timestamp 900）必须赢过 id=15（timestamp 5000）和 id=10。
    insert_usage(&state, 10, 1, "gemini-4-hydrogen-low", 1000, 111, 0, Some("old low")).await;
    insert_usage(&state, 20, 1, "gemini-4-hydrogen-medium", 900, 222, 1, None).await;
    insert_usage(&state, 15, 1, "gemini-4-hydrogen-high", 5000, 333, 0, Some("newer ts")).await;
    // 不参与折叠的独立模型名保持原样。
    insert_usage(
        &state,
        30,
        1,
        "gemini-4-hydrogen-tiered-high",
        3000,
        444,
        0,
        Some("tiered"),
    )
    .await;
    insert_usage(
        &state,
        40,
        1,
        "gemini-4-hydrogen-sonar",
        3100,
        555,
        0,
        Some("sonar"),
    )
    .await;
    // 归一后的家族名必须和拨测键并到同一行；更旧的 manual 不覆盖真实流量。
    insert_test_result(
        &state,
        1,
        "gemini-4-hydrogen",
        0,
        999,
        Some("old manual"),
        None,
        800,
        "manual",
    )
    .await;

    // 普通账户：真实流量最新行 id=50（timestamp 5000）。更新的 manual 拨测覆盖，
    // 更旧的 manual 拨测不覆盖；非 manual 拨测永不覆盖真实流量。
    insert_usage(&state, 50, 2, "gpt-x", 5000, 666, 0, Some("traffic err")).await;
    insert_test_result(&state, 2, "gpt-x", 1, 11, None, Some("chat"), 4000, "manual").await;

    insert_usage(&state, 60, 2, "gpt-y", 1000, 100, 0, Some("y err")).await;
    insert_test_result(
        &state,
        2,
        "gpt-y",
        1,
        33,
        None,
        Some("chat,messages"),
        2000,
        "manual",
    )
    .await;

    // 只拨测过、从没有真实流量的键必须出现在并集里。
    insert_test_result(&state, 2, "manual-only", 1, 77, None, Some("responses"), 7000, "manual").await;
    insert_test_result(&state, 2, "aggregate-only", 1, 88, None, None, 8000, "aggregate").await;

    // 已删除账户的流量行不进入 health（JOIN accounts 过滤）。
    insert_usage(&state, 70, 999, "ghost", 9000, 1, 1, None).await;

    let health = response_json(
        get_models_health(Extension(state.clone()), Query(Default::default())).await,
    )
    .await;

    let health_rows = health.as_array().expect("health array");
    assert_eq!(
        find_row(health_rows, 1, "gemini-4-hydrogen")["last_checked"],
        json!(900),
        "Gemini 归一后应取该家族 id 最大的真实流量行（id=20），而不是 timestamp 最大的"
    );
    assert_eq!(find_row(health_rows, 1, "gemini-4-hydrogen")["success"], json!(1));
    assert_eq!(find_row(health_rows, 1, "gemini-4-hydrogen")["latency"], json!(222));
    assert_eq!(find_row(health_rows, 1, "gemini-4-hydrogen")["error"], Value::Null);
    assert_eq!(
        health_rows
            .iter()
            .filter(|r| r["account_id"] == json!(1) && r["model"] == json!("gemini-4-hydrogen"))
            .count(),
        1,
        "归一家族键与拨测键必须并成一行，且更旧 manual 不覆盖流量: {health_rows:?}"
    );
    assert_eq!(
        find_row(health_rows, 1, "gemini-4-hydrogen")["test"]["checked_at"],
        json!(800)
    );
    for variant in [
        "gemini-4-hydrogen-low",
        "gemini-4-hydrogen-medium",
        "gemini-4-hydrogen-high",
    ] {
        assert!(
            !health_rows.iter().any(|r| r["model"] == variant),
            "effort 变体 {variant} 不该单独成行: {health_rows:?}"
        );
    }
    assert_eq!(
        find_row(health_rows, 1, "gemini-4-hydrogen-tiered-high")["last_checked"],
        json!(3000)
    );
    assert_eq!(
        find_row(health_rows, 1, "gemini-4-hydrogen-sonar")["last_checked"],
        json!(3100)
    );

    let gpt_x = find_row(health_rows, 2, "gpt-x");
    assert_eq!(gpt_x["last_checked"], json!(5000));
    assert_eq!(gpt_x["success"], json!(0));
    assert_eq!(gpt_x["latency"], json!(666));
    assert_eq!(gpt_x["error"], json!("traffic err"));
    assert_eq!(gpt_x["test"]["checked_at"], json!(4000));

    let gpt_y = find_row(health_rows, 2, "gpt-y");
    assert_eq!(gpt_y["last_checked"], json!(2000));
    assert_eq!(gpt_y["success"], json!(1));
    assert_eq!(gpt_y["latency"], json!(33));
    assert_eq!(gpt_y["test"]["source"], json!("manual"));

    let manual_only = find_row(health_rows, 2, "manual-only");
    assert_eq!(manual_only["last_checked"], json!(7000));
    assert_eq!(manual_only["success"], json!(1));
    assert_eq!(manual_only["latency"], json!(77));
    assert_eq!(manual_only["supported"], json!(["responses"]));

    let aggregate_only = find_row(health_rows, 2, "aggregate-only");
    assert_eq!(
        aggregate_only["last_checked"],
        json!(0),
        "非 manual 拨测不能覆盖真实流量（这里没有流量，保持 0）"
    );
    assert_eq!(aggregate_only["success"], json!(0));
    assert_eq!(aggregate_only["test"]["source"], json!("aggregate"));

    assert!(
        !health_rows.iter().any(|r| r["account_id"] == json!(999)),
        "没有 accounts 行的账户必须被 JOIN 过滤掉: {health_rows:?}"
    );

    // summary 与 health 共用同一份查询语义，且 accounts 补上 category。
    let summary = response_json(
        get_models_summary(Extension(state.clone()), Query(Default::default())).await,
    )
    .await;
    assert_eq!(summary["health"], health, "summary 必须保留拨测详情");
    assert_eq!(manual_only["historical"], true);
    assert_eq!(manual_only["protocol_sources"], json!({}));
    let accounts = summary["accounts"].as_array().expect("summary accounts");
    let gem = accounts.iter().find(|a| a["id"] == json!(1)).unwrap();
    assert_eq!(gem["category"], json!("gemini-pro"));
    let plain = accounts.iter().find(|a| a["id"] == json!(2)).unwrap();
    assert_eq!(plain["category"], json!("custom"));

    assert_eq!(find_row(health_rows, 1, "gemini-4-hydrogen")["limits_cache"], json!({"rpm":60}));
    let compact_health = response_json(get_models_health(Extension(state.clone()), Query(llmux_server::routes::models::health::CompactQuery { compact: true })).await).await;
    assert!(compact_health["rows"].is_array());
    assert_eq!(compact_health["accountLimits"]["1"]["limits_cache"], json!({"rpm":60}));
    assert!(compact_health["rows"][0].get("limits_cache").is_none());

    let compact_summary = response_json(get_models_summary(Extension(state.clone()), Query(llmux_server::routes::models::health::CompactQuery { compact: true })).await).await;
    assert!(compact_summary["accountLimits"]["1"]["limits_cache"].is_object());
    assert!(compact_summary["health"][0].get("limits_cache").is_none());
}
