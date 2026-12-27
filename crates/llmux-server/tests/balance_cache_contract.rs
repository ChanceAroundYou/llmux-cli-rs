use axum::{extract::Query, routing::get, Extension, Router, body::{Body, to_bytes}, http::Request};
use llmux_server::{app::test_state, routes::{accounts::get_account_balance, models::health::CompactQuery}};
use tower::ServiceExt;
use serde_json::{Value, json};

#[test]
fn stale_balance_cache_is_eligible_for_background_refresh_but_fresh_and_failed_backoff_are_not() {
    use llmux_server::routes::accounts::balance_refresh_eligible;
    let now = 10_000;
    let reset = json!({"ok":true,"windows":[{"resets_at":10000000}]});
    assert!(balance_refresh_eligible(Some(&reset), now-1, now));
    assert!(!balance_refresh_eligible(Some(&reset), now, now+1));
    assert!(balance_refresh_eligible(Some(&json!({"ok":true})), 9_699, now));
    assert!(!balance_refresh_eligible(Some(&json!({"ok":true})), 9_701, now));
    assert!(balance_refresh_eligible(Some(&json!({"ok":false,"failed_at":9_969})), 9_000, now));
    assert!(!balance_refresh_eligible(Some(&json!({"ok":false,"failed_at":9_990})), 9_000, 10_010));
    assert!(!balance_refresh_eligible(Some(&json!({"ok":true,"refresh_failed":true,"failed_at":9_990})), 9_000, now));
    assert!(balance_refresh_eligible(Some(&json!({"ok":true,"refresh_failed":true,"failed_at":9_969})), 9_000, now));
}

#[tokio::test]
async fn fresh_cache_skips_probe_and_failed_refresh_preserves_success() {
    let state = test_state().await;
    let saved = json!({"ok":true,"provider":"newapi","summary":"42"});
    let id = sqlx::query("INSERT INTO accounts(alias,provider_id,api_key,balance_provider,limits_cache,limits_cache_updated_at) VALUES('cache','custom','','newapi',?,CURRENT_TIMESTAMP)")
        .bind(saved.to_string()).execute(&state.pool).await.unwrap().last_insert_rowid();
    let app = Router::new().route("/balance/:id",get(get_account_balance)).layer(Extension(state.clone()));
    for (query, failed) in [("",false),("?force=true",true),("",true)] {
        let req = Request::builder().uri(format!("/balance/{id}{query}")).body(Body::empty()).unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let body: Value = serde_json::from_slice(&to_bytes(res.into_body(),65536).await.unwrap()).unwrap();
        assert_eq!(body["balance"]["summary"], "42", "{body}");
        assert_eq!(body["balance"]["stale"], failed);
        assert_eq!(body["balance"]["refresh_failed"],failed);
        assert!(body["balance"]["cached_at"].as_u64().unwrap() > 1_000_000_000_000);
    }
}

#[tokio::test]
async fn account_balance_probe_slots_are_shared_and_background_never_waits() {
    let state = test_state().await;
    let first = state.balance_probe_slots.clone().try_acquire_owned().unwrap();
    let second = state.balance_probe_slots.clone().try_acquire_owned().unwrap();
    assert!(state.balance_probe_slots.clone().try_acquire_owned().is_err());
    drop(first);
    assert!(state.balance_probe_slots.clone().try_acquire_owned().is_ok());
    drop(second);
}

#[tokio::test]
async fn failed_first_probe_backs_off_but_never_crosses_providers() {
    let state = test_state().await;
    let saved = json!({"ok":false,"provider":"newapi","error":"previous failure"});
    let id = sqlx::query("INSERT INTO accounts(alias,provider_id,api_key,balance_provider,limits_cache,limits_cache_updated_at) VALUES('first','custom','','newapi',?,CURRENT_TIMESTAMP)")
        .bind(saved.to_string()).execute(&state.pool).await.unwrap().last_insert_rowid();
    let app = Router::new().route("/balance/:id",get(get_account_balance)).layer(Extension(state.clone()));
    for (provider, age, hit) in [("newapi",0,true), ("newapi",60,false), ("chatgpt",0,false)] {
        let mut entry = saved.clone();
        entry["provider"] = json!(provider);
        sqlx::query("UPDATE accounts SET limits_cache=?, limits_cache_updated_at=datetime(unixepoch()-?, 'unixepoch') WHERE id=?")
            .bind(entry.to_string()).bind(age).bind(id).execute(&state.pool).await.unwrap();
        let req = Request::builder().uri(format!("/balance/{id}")).body(Body::empty()).unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let body: Value = serde_json::from_slice(&to_bytes(res.into_body(),65536).await.unwrap()).unwrap();
        assert_eq!(body["balance"]["error"] == "previous failure", hit, "{body}");
        assert_eq!(body["balance"]["ok"], false);
        assert_eq!(body["balance"]["stale"], false);
    }
}

#[tokio::test]
async fn account_list_exposes_only_reusable_balance_snapshot_with_expiry_boundary() {
    use llmux_server::routes::accounts::{list_accounts, list_accounts_with_balance};
    let state = test_state().await;
    let valid = json!({"ok":true,"provider":"newapi","windows":[{"resets_at": 9999999999999u64}],"summary":"cached"});
    for (name, provider, age, cache) in [
        ("fresh", "newapi", 0, valid.clone()),
        ("failed_backoff", "newapi", 0, json!({"ok":false,"provider":"newapi","error":"limited"})),
        ("expired", "newapi", -301, valid.clone()),
        ("wrong_provider", "newapi", 0, json!({"ok":true,"provider":"other"})),
        ("disabled", "none", 0, valid.clone()),
    ] {
        sqlx::query("INSERT INTO accounts(alias,provider_id,api_key,balance_provider,limits_cache,limits_cache_updated_at) VALUES(?,'custom','',?,?,datetime('now', ?))")
            .bind(name).bind(provider).bind(cache.to_string()).bind(format!("{age} seconds"))
            .execute(&state.pool).await.unwrap();
    }
    let default_response = list_accounts(Extension(state.clone())).await;
    let default_body: Value = serde_json::from_slice(&to_bytes(default_response.into_body(), 65536).await.unwrap()).unwrap();
    assert!(default_body.as_array().unwrap().iter().all(|row| row.get("balance_snapshot").is_none()));
    let response = list_accounts_with_balance(Extension(state.clone()), axum::extract::Query(std::collections::HashMap::from([("include_balance".to_string(), "true".to_string())]))).await;
    let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 65536).await.unwrap()).unwrap();
    for name in ["fresh", "failed_backoff"] {
        let row = body.as_array().unwrap().iter().find(|r| r["alias"] == name).unwrap();
        let snapshot = &row["balance_snapshot"];
        assert!(snapshot.is_object(), "{name}: {row}");
        assert!(snapshot["balance"]["cached_at"].as_u64().unwrap() > 1_000_000_000_000);
        assert!(snapshot["valid_until_ms"].as_u64().unwrap() > snapshot["balance"]["cached_at"].as_u64().unwrap());
        assert!(snapshot["balance"]["ok"].is_boolean());
        assert_eq!(snapshot["updated_at"].as_u64().is_some(), true);
    }
    for name in ["expired", "wrong_provider", "disabled"] {
        let row = body.as_array().unwrap().iter().find(|r| r["alias"] == name).unwrap();
        assert!(row.get("balance_snapshot").is_none_or(Value::is_null), "{name}: {row}");
    }
}

#[tokio::test]
async fn alias_and_account_views_share_cache_state_without_exposing_balance_data() {
    use llmux_server::routes::{accounts::list_accounts, models::get_models_summary};
    let state = test_state().await;
    let cases = [
        ("fresh", "newapi", 0, json!({"ok":true,"provider":"newapi","windows":[{"group":"model","exceeded":true}]})),
        ("stale", "newapi", -301, json!({"ok":true,"provider":"newapi"})),
        ("refresh_failed", "newapi", -10, json!({"ok":true,"provider":"newapi","refresh_failed":true})),
        ("failed", "newapi", -2, json!({"ok":false,"provider":"newapi"})),
        ("unknown", "newapi", 0, json!({"ok":true,"provider":"other"})),
        ("disabled", "none", 0, json!({"ok":true,"provider":"newapi"})),
    ];
    for (name, kind, age, mut cache) in cases {
        cache["summary"] = json!("private-balance");
        sqlx::query("INSERT INTO accounts(alias,provider_id,api_key,balance_provider,limits_cache,limits_cache_updated_at,is_active) VALUES(?,'custom','',?,?,datetime('now', ?),1)")
            .bind(name).bind(kind).bind(cache.to_string()).bind(format!("{age} seconds")).execute(&state.pool).await.unwrap();
    }
    for response in [list_accounts(Extension(state.clone())).await, get_models_summary(Extension(state), Query(CompactQuery::default())).await] {
        assert_eq!(response.status(), 200);
        let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 65536).await.unwrap()).unwrap();
        let rows = body.as_array().or_else(|| body["accounts"].as_array()).unwrap();
        assert_eq!(rows.len(), 6);
        for row in rows {
            assert_eq!(row["balance_status"], row["alias"]);
            assert_eq!(row["is_active"], 1);
            assert!(!row.to_string().contains("private-balance"));
        }
    }
}
