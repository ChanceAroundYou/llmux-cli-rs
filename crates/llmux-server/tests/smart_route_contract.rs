//! Bounded smart aggregate routing contract:
//! shadow by default (observation only), explicit `LLMUX_SMART_ROUTING=live`
//! override only after the existing adaptive split triggers, lock/protocol/
//! cooldown constraints, and `/api/models/summary` route_decisions invalidation.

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
    *perf_global().lock().unwrap() = PerfRegistry::new();
}

fn seed_perf(samples: u64, speed: f64) {
    let mut reg = PerfRegistry::new();
    let base = Instant::now() - Duration::from_secs(120);
    // Primary: stable 500ms/40tps baseline, then a 40-second 3000ms/8tps
    // degradation burst => severity above spill start.
    for i in 0..60 {
        reg.record(1, "m0", 500.0, Some(40.0), base + Duration::from_secs(i));
    }
    for i in 0..40 {
        reg.record(
            1,
            "m0",
            3000.0,
            Some(8.0),
            base + Duration::from_secs(60 + i),
        );
    }
    // Secondary (original adaptive spill target) is healthy but slower.
    for i in 0..20 {
        reg.record(
            2,
            "m1",
            900.0,
            Some(30.0),
            base + Duration::from_secs(80 + i),
        );
    }
    // Tertiary is the fastest fresh candidate smart routing should suggest.
    for i in 0..samples {
        reg.record(
            3,
            "m2",
            300.0,
            Some(speed),
            base + Duration::from_secs(80 + i),
        );
    }
    *perf_global().lock().unwrap() = reg;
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

async fn chat(app: &axum::Router, key: &str, model: &str) -> String {
    chat_with_cache(app, key, model, "default").await
}

async fn chat_with_cache(app: &axum::Router, key: &str, model: &str, cache: &str) -> String {
    let req = Request::builder()
        .method(Method::POST)
        .uri("/v1/chat/completions")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {key}"))
        .body(Body::from(
            json!({
                "model": model,
                "prompt_cache_key": cache,
                "messages": [{"role": "user", "content": "SMART-ROUTE-CONTRACT-PROMPT"}],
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

#[tokio::test]
async fn shadow_default_live_opt_in_lock_invalidation_and_summary_contract() {
    let _guard = env_lock().lock().unwrap();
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
            "adaptive_max_spill_pct": 90
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{saved:?}");
    seed_perf(20, 80.0);

    // Default/shadow: wait for a real adaptive spill to the original backup
    // (candidate 1 / SECONDARY). Smart suggestion is candidate 2 / TERTIARY,
    // but dispatch must remain unchanged and never hit TERTIARY.
    let mut shadow_response = None;
    for _ in 0..32 {
        let text = chat(&app, key, "smart-route").await;
        assert_ne!(text, "TERTIARY", "shadow mode must not alter dispatch");
        if text == "SECONDARY" {
            shadow_response = Some(text);
            break;
        }
    }
    assert_eq!(shadow_response.as_deref(), Some("SECONDARY"));
    let shadow = decision_for(&app, &cookie, "smart-route")
        .await
        .expect("latest route decision");
    assert_eq!(shadow["range"], Value::Null, "no invented keys");
    assert_eq!(shadow["mode"], "shadow");
    assert_eq!(shadow["gate"], "qualified");
    assert_eq!(shadow["shadow_stats"]["qualified"], 1);
    assert_eq!(shadow["shadow_stats"]["different"], 1);
    assert_eq!(shadow["shadow_stats"]["compared"], 1);
    assert_eq!(shadow["strategy"], "adaptive");
    assert_eq!(shadow["reason"], "spill");
    assert_eq!(shadow["selected_index"], 2, "shadow selection is the suggestion");
    assert_eq!(shadow["planned_index"], 1, "actual plan exposes original spill target");
    assert_ne!(shadow["selected_index"], shadow["planned_index"]);
    assert!(shadow["active_index"] == 0);
    assert!(shadow["reason_text"].as_str().unwrap().contains("影子"));
    assert!(shadow["observed_at"].as_i64().is_some());
    let candidates = shadow["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 3);
    let shadow_candidate = candidates.iter().find(|c| c["index"] == 2).unwrap();
    assert_eq!(shadow_candidate["selected"], true);
    assert_eq!(shadow_candidate["shadow"], true);
    assert_eq!(shadow_candidate["model"], "m2");
    assert_eq!(shadow_candidate["account_id"], tertiary);
    assert_eq!(shadow_candidate["account_alias"], "smart-t");
    assert!(shadow_candidate["metrics"]["ttft_ms"].as_f64().is_some());
    assert!(shadow_candidate["metrics"]["tokens_per_sec"].as_f64().is_some());
    assert!(shadow_candidate["missing_samples"].is_array());
    assert_eq!(
        candidates.iter().filter(|c| c["selected"] == true).count(),
        1
    );
    assert_eq!(candidates.iter().find(|c| c["index"] == 1).unwrap()["selected"], false);
    assert!(shadow["samples"].as_u64().is_some());
    assert!(shadow["missing_samples"].is_array());
    let serialized = shadow.to_string();
    assert!(!serialized.contains("SMART-ROUTE-CONTRACT-PROMPT"));

    // Explicit live opt-in overrides the adaptive backup (candidate 1) with
    // smart candidate 2 only when the spill triggers.
    std::env::set_var(smart_route::SMART_ROUTING_ENV, "live");
    for (samples, speed, expected) in [(4, 80.0, "insufficient_samples"), (20, 31.9, "low_gain")] {
        seed_perf(samples, speed);
        let mut observed = false;
        for _ in 0..32 {
            // Isolate affinity between fixtures: ~9% beats 8% jitter but not the 10% gate.
            let text = chat_with_cache(&app, key, "smart-route", expected).await;
            assert_ne!(text, "TERTIARY", "gate {expected} must keep original target");
            if text == "SECONDARY" {
                let d = decision_for(&app, &cookie, "smart-route").await.unwrap();
                assert_eq!(d["gate"], expected);
                assert_eq!(d["planned_index"], 1);
                assert_eq!(d["shadow_stats"], shadow["shadow_stats"]);
                observed = true;
                break;
            }
        }
        assert!(observed, "expected spill for {expected}");
    }
    seed_perf(20, 80.0);
    let mut live_response = None;
    for _ in 0..32 {
        let text = chat(&app, key, "smart-route").await;
        if text == "TERTIARY" {
            live_response = Some(text);
            break;
        }
        assert_ne!(text, "SECONDARY", "live smart routing should bypass slower backup");
    }
    assert_eq!(live_response.as_deref(), Some("TERTIARY"));
    let live = decision_for(&app, &cookie, "smart-route")
        .await
        .expect("live route decision");
    assert_eq!(live["mode"], "live");
    assert_eq!(live["reason"], "spill");
    assert_eq!(live["selected_index"], 2);
    assert_eq!(live["planned_index"], 2);
    assert_eq!(live["active_index"], 0, "smart routing never changes active");
    let live_candidates = live["candidates"].as_array().unwrap();
    assert_eq!(live_candidates.iter().find(|c| c["index"] == 2).unwrap()["selected"], true);
    assert_eq!(live_candidates.iter().find(|c| c["index"] == 1).unwrap()["selected"], false);
    assert!(live_candidates.iter().all(|c| c.get("shadow").is_none()));
    let row = aggregate_row(&app, &cookie, "smart-route").await;
    assert_eq!(row["active"], 0);
    assert_eq!(row["locked"], 0);

    // Lock invalidates the old decision and freezes routing to active only.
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
    for _ in 0..5 {
        assert_eq!(chat(&app, key, "smart-route").await, "PRIMARY");
    }
    let locked_decision = decision_for(&app, &cookie, "smart-route")
        .await
        .expect("locked route decision");
    assert_eq!(locked_decision["selected_index"], 0);
    assert_eq!(locked_decision["planned_index"], 0);
    assert_eq!(locked_decision["reason"], "primary");
    assert_eq!(locked_decision["candidates"].as_array().unwrap().len(), 3);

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

    std::env::remove_var(smart_route::SMART_ROUTING_ENV);
}
