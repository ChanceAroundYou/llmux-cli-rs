//! Adaptive aggregate live/shadow contract:
//! `adaptive_split=true` routes live by default; `LLMUX_SMART_ROUTING` only
//! degrades to observation-only (`shadow`/`off`/`0`/`false`); soft Open spills
//! to backups without moving active; concurrency overflow is observable; lock
//! and delete invalidate decisions; `/api/models/summary` route_decisions is
//! hash/metrics-only.

use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use axum::response::IntoResponse;
use serde_json::{json, Value};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use llmux_core::perf::{global as perf_global, PerfRegistry};
use llmux_core::smart_route;

fn env_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn clear_smart_state() {
    smart_route::invalidate_all();
    llmux_core::session_affinity::global()
        .lock()
        .unwrap()
        .clear();
    *perf_global().lock().unwrap() = PerfRegistry::new();
}

/// Legacy degraded EWMA seed: under the removed ratio split this would have
/// spilled requests. The adaptive planner must keep a Closed primary healthy
/// until an actual slow signal / breaker opens.
fn seed_degraded_primary(account_id: i64, model: &str) {
    let mut reg = perf_global().lock().unwrap();
    let base = Instant::now() - Duration::from_secs(120);
    for i in 0..60 {
        reg.record(account_id, model, 500.0, Some(40.0), base + Duration::from_secs(i));
    }
    for i in 0..40 {
        reg.record(
            account_id,
            model,
            3000.0,
            Some(8.0),
            base + Duration::from_secs(60 + i),
        );
    }
}

fn chat_body(text: &str) -> Value {
    json!({
        "id": "chatcmpl-smart",
        "object": "chat.completion",
        "created": 1,
        "model": "m",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": text},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 2, "completion_tokens": 2, "total_tokens": 4}
    })
}

async fn spawn_mock() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let make = |label: &'static str| {
        axum::routing::post(move |axum::Json(_body): axum::Json<Value>| async move {
            axum::Json(chat_body(label)).into_response()
        })
    };
    let router = axum::Router::new()
        .route("/primary/chat/completions", make("PRIMARY"))
        .route("/secondary/chat/completions", make("SECONDARY"))
        .route("/tertiary/chat/completions", make("TERTIARY"));
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    format!("http://{addr}")
}

async fn login(app: &axum::Router) -> String {
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"username": "admin", "password": "admin"}).to_string(),
        ))
        .unwrap();
    let resp = llmux_server::test_request(app.clone(), req).await;
    for val in resp.headers().get_all(header::SET_COOKIE) {
        if let Ok(s) = val.to_str() {
            if let Some(tok) = s.split(';').next() {
                if tok.starts_with("llmux_session=") {
                    return tok.to_string();
                }
            }
        }
    }
    panic!("no session cookie from login");
}

async fn api(
    app: &axum::Router,
    cookie: &str,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if body.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    let req = builder
        .header(header::COOKIE, cookie)
        .body(match body {
            Some(v) => Body::from(v.to_string()),
            None => Body::empty(),
        })
        .unwrap();
    let resp = llmux_server::test_request(app.clone(), req).await;
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn create_account(app: &axum::Router, cookie: &str, alias: &str, endpoint: &str) -> i64 {
    let (st, body) = api(
        app,
        cookie,
        Method::POST,
        "/api/accounts",
        Some(json!({
            "alias": alias,
            "provider_id": "openai",
            "api_key": "sk-mock",
            "base_url": endpoint,
            "chat_endpoint": endpoint,
            "default_protocol": "chat",
            "skip_validation": true,
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    body["id"].as_i64().expect("account id")
}

async fn aggregate_row(app: &axum::Router, cookie: &str, name: &str) -> Value {
    let (st, body) = api(app, cookie, Method::GET, "/api/aggregate-aliases", None).await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    body.as_array()
        .unwrap()
        .iter()
        .find(|a| a["alias"] == name)
        .cloned()
        .unwrap_or_else(|| panic!("aggregate alias {name} missing: {body:?}"))
}

async fn chat_prompt(app: &axum::Router, key: &str, model: &str, prompt: &str) -> String {
    let req = Request::builder()
        .method(Method::POST)
        .uri("/v1/chat/completions")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {key}"))
        .body(Body::from(
            json!({
                "model": model,
                "messages": [{"role": "user", "content": prompt}],
                "stream": false,
                "max_tokens": 1
            })
            .to_string(),
        ))
        .unwrap();
    let resp = llmux_server::test_request(app.clone(), req).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    body["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

async fn decisions(app: &axum::Router, cookie: &str) -> Vec<Value> {
    let (st, body) = api(app, cookie, Method::GET, "/api/models/summary", None).await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    body["route_decisions"]
        .as_array()
        .cloned()
        .unwrap_or_else(|| panic!("route_decisions must be a top-level array: {body:?}"))
}

async fn decision_for(app: &axum::Router, cookie: &str, alias: &str) -> Option<Value> {
    decisions(app, cookie)
        .await
        .into_iter()
        .find(|d| d["alias"] == alias)
}

fn open_primary(state: &llmux_server::AppState, account_id: i64, model: &str) {
    let now = Instant::now();
    state
        .aggregate_router
        .lock()
        .unwrap()
        .adaptive
        .circuit_mut(account_id, model, now)
        .open_from_closed(now);
}

#[tokio::test]
async fn adaptive_live_shadow_overflow_sticky_and_summary_contract() {
    let _guard = env_lock().lock().unwrap_or_else(|e| e.into_inner());
    clear_smart_state();
    std::env::remove_var(smart_route::SMART_ROUTING_ENV);

    let base = spawn_mock().await;
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    let key = "sk-smart-route-contract";
    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, ?)")
        .bind("smart-route-contract")
        .bind(key)
        .bind("*")
        .execute(&state.pool)
        .await
        .unwrap();
    let cookie = login(&app).await;

    let primary = create_account(&app, &cookie, "smart-p", &format!("{base}/primary")).await;
    let secondary = create_account(&app, &cookie, "smart-s", &format!("{base}/secondary")).await;
    let tertiary = create_account(&app, &cookie, "smart-t", &format!("{base}/tertiary")).await;

    let (st, saved) = api(
        &app,
        &cookie,
        Method::POST,
        "/api/aggregate-aliases",
        Some(json!({
            "alias": "smart-route",
            "candidates": [
                {"account_id": primary, "model": "m0"},
                {"account_id": secondary, "model": "m1"},
                {"account_id": tertiary, "model": "m2"}
            ],
            "interval_secs": 300,
            "upstream_api": "chat",
            "adaptive_split": true,
            "adaptive_max_spill_pct": 100
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{saved:?}");

    // 1) Default (env unset) is live adaptive: Closed primary receives traffic.
    let prompt = "SMART-ROUTE-CONTRACT-PROMPT";
    assert_eq!(chat_prompt(&app, key, "smart-route", prompt).await, "PRIMARY");
    let live = decision_for(&app, &cookie, "smart-route")
        .await
        .expect("latest route decision");
    let serialized = live.to_string();
    assert!(!serialized.contains(prompt), "decision must not retain prompt text");
    assert_eq!(live["mode"], "live");
    assert_eq!(live["strategy"], "adaptive");
    assert_eq!(live["reason"], "primary");
    assert!(live["reason_text"].as_str().unwrap().contains("主候选"));
    assert_eq!(live["active_index"], 0);
    assert_eq!(live["selected_index"], 0);
    assert_eq!(live["planned_index"], 0);
    assert!(live["observed_at"].as_i64().is_some());
    assert_eq!(live.get("range"), None, "no invented keys");
    assert_eq!(live.get("shadow_stats"), None, "no legacy shadow counters");
    assert_eq!(live.get("gate"), None, "no legacy ratio gate");
    let live_candidates = live["candidates"].as_array().unwrap();
    assert_eq!(live_candidates.len(), 3);
    assert!(live["samples"].as_u64().is_some());
    assert!(live["missing_samples"].is_array());
    for (idx, c) in live_candidates.iter().enumerate() {
        assert_eq!(c["index"], idx);
        assert_eq!(c["selected"], idx == 0);
        assert!(c.get("shadow").is_none(), "live must not mark shadow candidates");
        assert!(c["metrics"]["ttft_ms"].is_null() || c["metrics"]["ttft_ms"].is_number());
        assert!(c["metrics"]["tokens_per_sec"].is_null() || c["metrics"]["tokens_per_sec"].is_number());
        assert!(c["missing_samples"].is_array());
        assert_eq!(c["account_id"], json!([primary, secondary, tertiary][idx]));
        assert_eq!(
            c["account_alias"],
            json!(["smart-p", "smart-s", "smart-t"][idx])
        );
    }

    // Legacy severity degradation alone no longer causes ratio spills while Closed.
    seed_degraded_primary(primary, "m0");
    assert_eq!(chat_prompt(&app, key, "smart-route", prompt).await, "PRIMARY");
    let primary_decision = decision_for(&app, &cookie, "smart-route").await.unwrap();
    assert_eq!(primary_decision["reason"], "primary");
    assert_eq!(primary_decision["selected_index"], 0);

    // 2) Live Open circuit spills to backup #1 without moving active (no 3-confirm).
    open_primary(&state, primary, "m0");
    assert_eq!(chat_prompt(&app, key, "smart-route", prompt).await, "SECONDARY");
    let open = decision_for(&app, &cookie, "smart-route").await.unwrap();
    assert_eq!(open["mode"], "live");
    assert_eq!(open["reason"], "circuit_open");
    assert_eq!(open["active_index"], 0);
    assert_eq!(open["selected_index"], 1, "first neutral backup wins scoring");
    assert_eq!(open["planned_index"], 1);
    let open_candidates = open["candidates"].as_array().unwrap();
    assert_eq!(open_candidates.iter().find(|c| c["index"] == 1).unwrap()["selected"], true);
    assert_eq!(open_candidates.iter().find(|c| c["index"] == 0).unwrap()["selected"], false);
    let row = aggregate_row(&app, &cookie, "smart-route").await;
    assert_eq!(row["active"], 0);
    assert_eq!(row["locked"], 0);
    assert_eq!(row["degraded"], true);
    assert_eq!(row["circuit_state"], "open");
    assert!(row["circuit_open_remaining_secs"].as_u64().unwrap_or(0) > 0);
    assert_eq!(row["split_acc"], json!(0.0));

    // 3) Explicit shadow/off degrades to observation only: dispatch stays on the
    // unchanged base order (PRIMARY) while the decision surfaces the suggested
    // backup (candidate 1 / SECONDARY) for the dashboard.
    for mode_env in ["shadow", "off"] {
        std::env::set_var(smart_route::SMART_ROUTING_ENV, mode_env);
        assert_eq!(
            chat_prompt(&app, key, "smart-route", prompt).await,
            "PRIMARY",
            "{mode_env} must not alter dispatch"
        );
        let shadow = decision_for(&app, &cookie, "smart-route")
            .await
            .expect("shadow decision");
        assert_eq!(shadow["mode"], "shadow");
        assert_eq!(shadow["reason"], "circuit_open");
        assert_eq!(shadow["selected_index"], 1, "display selection is the suggestion");
        assert_eq!(shadow["planned_index"], 0, "actual plan stays on active");
        assert_eq!(shadow["active_index"], 0);
        assert!(shadow["reason_text"].as_str().unwrap().contains("影子"));
        let candidates = shadow["candidates"].as_array().unwrap();
        let suggested = candidates.iter().find(|c| c["index"] == 1).unwrap();
        assert_eq!(suggested["selected"], true);
        assert_eq!(suggested["shadow"], true);
        assert_eq!(
            candidates.iter().find(|c| c["index"] == 0).unwrap()["selected"],
            false
        );
        assert_eq!(
            candidates.iter().filter(|c| c["selected"] == true).count(),
            1
        );
        assert_eq!(shadow.get("shadow_stats"), None);
        assert_eq!(shadow.get("gate"), None);
    }

    // Explicit live/true/1 opt back into live dispatch (still Open → SECONDARY).
    for mode_env in ["live", "true", "1"] {
        std::env::set_var(smart_route::SMART_ROUTING_ENV, mode_env);
        assert_eq!(
            chat_prompt(&app, key, "smart-route", prompt).await,
            "SECONDARY",
            "{mode_env} should be live"
        );
        let d = decision_for(&app, &cookie, "smart-route").await.unwrap();
        assert_eq!(d["mode"], "live");
        assert_eq!(d["planned_index"], 1);
    }
    std::env::remove_var(smart_route::SMART_ROUTING_ENV);

    // 4) Successful backup completion pins a >=32k conversation; once primary is
    // Closed again, sticky backup beats primary while within the idle TTL.
    let big_prompt = format!("STICKY-BACKUP-{}", "X".repeat(120_000));
    assert_eq!(
        chat_prompt(&app, key, "smart-route", &big_prompt).await,
        "SECONDARY"
    );
    state.aggregate_router.lock().unwrap().adaptive.clear();
    let closed = aggregate_row(&app, &cookie, "smart-route").await;
    assert_eq!(closed["circuit_state"], "closed");
    assert_eq!(closed["degraded"], false);
    assert_eq!(chat_prompt(&app, key, "smart-route", &big_prompt).await, "SECONDARY");
    let sticky = decision_for(&app, &cookie, "smart-route").await.unwrap();
    assert_eq!(sticky["reason"], "sticky_backup");
    assert_eq!(sticky["mode"], "live");
    assert_eq!(sticky["active_index"], 0);
    assert_eq!(sticky["selected_index"], 1);
    assert_eq!(sticky["planned_index"], 1);

    // 5) Closed primary at soft inflight cap overflows to backup without opening
    // the breaker. Clear affinity so this is a fresh conversation.
    llmux_core::session_affinity::global().lock().unwrap().clear();
    let guards: Vec<_> = (0..4)
        .map(|_| smart_route::begin_in_flight(primary, "m0"))
        .collect();
    assert_eq!(
        smart_route::global_registry()
            .lock()
            .unwrap()
            .in_flight_count(primary, "m0"),
        4
    );
    assert_eq!(
        chat_prompt(&app, key, "smart-route", "OVERFLOW-FRESH-PROMPT").await,
        "SECONDARY"
    );
    let (code, history) = api(&app, &cookie, Method::GET, "/api/models/route-history", None).await;
    assert_eq!(code, StatusCode::OK);
    let rows = history.as_array().unwrap();
    assert!(rows.len() >= 2 && rows.len() <= 128);
    assert_eq!(rows[0]["alias"], "smart-route");
    assert_eq!(rows[0]["dispatch_status"], "response");
    assert!(rows[0].get("candidates").is_none());
    let overflow = decision_for(&app, &cookie, "smart-route").await.unwrap();
    assert_eq!(overflow["reason"], "concurrency_overflow");
    assert_eq!(overflow["planned_index"], 1);
    assert_eq!(overflow["active_index"], 0);
    drop(guards);
    let row = aggregate_row(&app, &cookie, "smart-route").await;
    assert_eq!(row["active"], 0);
    assert_eq!(row["circuit_state"], "closed");
    assert_eq!(row["degraded"], false);

    // 6) Lock disables the adaptive planner and invalidates the decision; even an
    // Open circuit no longer moves traffic or fails over.
    open_primary(&state, primary, "m0");
    let id = row["id"].clone();
    let (st, locked) = api(
        &app,
        &cookie,
        Method::POST,
        &format!("/api/aggregate-aliases/{}/lock", id),
        Some(json!({"locked": true})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{locked:?}");
    assert_eq!(decision_for(&app, &cookie, "smart-route").await, None);
    for _ in 0..3 {
        assert_eq!(
            chat_prompt(&app, key, "smart-route", "LOCKED-FRESH-PROMPT").await,
            "PRIMARY"
        );
    }
    let locked_decision = decision_for(&app, &cookie, "smart-route")
        .await
        .expect("locked route decision");
    assert_eq!(locked_decision["mode"], "live");
    assert_eq!(locked_decision["reason"], "primary");
    assert!(locked_decision["reason_text"].as_str().unwrap().contains("锁定"));
    assert_eq!(locked_decision["selected_index"], 0);
    assert_eq!(locked_decision["planned_index"], 0);
    assert_eq!(locked_decision["candidates"].as_array().unwrap().len(), 3);
    let row = aggregate_row(&app, &cookie, "smart-route").await;
    assert_eq!(row["locked"], json!(1));
    assert_eq!(row["active"], 0);

    // Delete invalidates the old decision too.
    let (st, deleted) = api(
        &app,
        &cookie,
        Method::DELETE,
        &format!("/api/aggregate-aliases/{}", id),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{deleted:?}");
    assert_eq!(decision_for(&app, &cookie, "smart-route").await, None);
}
