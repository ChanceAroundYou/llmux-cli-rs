//! usage_logs 的别名归属列契约：客户端请求名、聚合别名、候选下标各自独立落库。

use std::cell::RefCell;

use llmux_server::routes::v1::helpers::{spawn_log_usage_ip, UsageAttribution, USAGE_ATTRIBUTION};

#[tokio::test]
async fn attribution_follows_request_scope_and_aggregate_candidate_updates() {
    assert_eq!(UsageAttribution::current(), UsageAttribution::default());

    USAGE_ATTRIBUTION
        .scope(
            RefCell::new(UsageAttribution {
                requested_model: Some("X".into()),
                ..Default::default()
            }),
            async {
                UsageAttribution::note_aggregate_candidate("G", 2);
                assert_eq!(
                    UsageAttribution::current(),
                    UsageAttribution {
                        requested_model: Some("X".into()),
                        aggregate_alias: Some("G".into()),
                        candidate_idx: Some(2),
                        ..Default::default()
                    }
                );
            },
        )
        .await;

    assert_eq!(UsageAttribution::current(), UsageAttribution::default());
}

fn account() -> llmux_core::adapters::Account {
    llmux_core::adapters::Account {
        id: 9911,
        alias: "attr-account".into(),
        provider_id: "openai".into(),
        api_key: String::new(),
        base_url: None,
        anthropic_base_url: None,
        is_active: 1,
        weight: 1,
        openai_compatible: 1,
        chat_endpoint: None,
        responses_endpoint: None,
        messages_endpoint: None,
        default_protocol: None,
        balance_provider: String::new(),
        balance_auth: String::new(),
        codex_auth_json: String::new(),
        category: String::new(),
    }
}

async fn wait_for_rows(state: &llmux_server::app::AppState, n: i64) {
    for _ in 0..100 {
        let got: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM usage_logs WHERE account_id = 9911")
            .fetch_one(&state.pool)
            .await
            .unwrap();
        if got >= n {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("usage_logs 归属行没在 5s 内落库");
}

#[tokio::test]
async fn attribution_columns_record_requested_model_aggregate_and_candidate_index() {
    let state = llmux_server::test_state().await;
    let send = |attr: UsageAttribution| {
        spawn_log_usage_ip(
            state.pool.clone(),
            account(),
            "candidate-model".into(),
            "openai".into(),
            10,
            20,
            0,
            0,
            1500,
            true,
            None,
            Some(500),
            true,
            None,
            None,
            attr,
        );
    };

    send(UsageAttribution {
        requested_model: Some("X".into()),
        aggregate_alias: Some("G".into()),
        candidate_idx: Some(2),
        ..Default::default()
    });
    send(UsageAttribution {
        requested_model: Some("X".into()),
        ..Default::default()
    });
    send(UsageAttribution::default());

    wait_for_rows(&state, 3).await;
    let mut rows: Vec<(Option<String>, Option<String>, Option<i64>)> = sqlx::query_as(
        "SELECT requested_model, aggregate_alias, candidate_idx FROM usage_logs WHERE account_id = 9911",
    )
    .fetch_all(&state.pool)
    .await
    .unwrap();
    // 三个 spawn 并发写库，id 顺序不等于调用顺序；断言按内容排序。
    rows.sort();

    assert_eq!(
        rows,
        vec![
            (None, None, None),
            (Some("X".into()), None, None),
            (Some("X".into()), Some("G".into()), Some(2)),
        ]
    );
}

#[tokio::test]
async fn protocol_path_snapshot_survives_spawn_and_exhausted_usage_is_recorded() {
    use llmux_server::routes::v1::helpers::{set_protocol_path, record_exhausted_with_usage};
    let state = llmux_server::test_state().await;
    USAGE_ATTRIBUTION.scope(RefCell::new(UsageAttribution::default()), async {
        set_protocol_path("Messages → Responses".into());
        let snapshot = UsageAttribution::current();
        assert_eq!(snapshot.protocol_path.as_deref(), Some("Messages → Responses"));
        tokio::spawn(async move { assert_eq!(snapshot.protocol_path.as_deref(), Some("Messages → Responses")); }).await.unwrap();
        record_exhausted_with_usage(&state.pool, 9911, "candidate-model", 30, true, "failed".into(), (11, 12, 13, 14));
    }).await;
    wait_for_rows(&state, 1).await;
    let row: (Option<String>, i64, i64, i64, i64) = sqlx::query_as("SELECT protocol_path, input_tokens, output_tokens, cache_read_input_tokens, cache_creation_input_tokens FROM usage_logs WHERE account_id = 9911")
        .fetch_one(&state.pool).await.unwrap();
    assert_eq!(row, (Some("Messages → Responses".into()), 11, 12, 13, 14));
    let logs = llmux_core::usage::UsageService::new(state.pool.clone()).get_recent_logs(10, None, None).await.unwrap();
    assert_eq!(logs[0].protocol_path.as_deref(), Some("Messages → Responses"));
    sqlx::query("UPDATE usage_logs SET protocol_path = NULL WHERE account_id = 9911").execute(&state.pool).await.unwrap();
    let logs = llmux_core::usage::UsageService::new(state.pool.clone()).get_recent_logs(10, None, None).await.unwrap();
    assert_eq!(logs[0].protocol_path, None);
}
