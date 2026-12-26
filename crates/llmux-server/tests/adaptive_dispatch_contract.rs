//! Adaptive aggregate dispatch contract tests.
//!
//! Covers startup seeding / anchor anti-pollution, cross-ingress session
//! fingerprints and sticky backups with system-drift + explicit header,
//! sticky TTL + overflow backup ranking + warm caps, first-frame pin timing,
//! hard first-frame failures (3-confirm unchanged), HalfOpen trial lease
//! boundaries (success / TPS failure / timeout), first-frame escape across all
//! three ingresses with cold-prefix grace, and no first-frame gate for
//! non-streaming or last-candidate requests.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::{to_bytes, Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use serde_json::{json, Value};
use tokio_stream::wrappers::ReceiverStream;

use llmux_core::adaptive::CircuitState;
use llmux_core::perf::{global as perf_global, PerfRegistry};
use llmux_core::session_affinity::{self, analyze_request, hash_hint, Ingress};
use llmux_core::smart_route::{self, RouteDecisionReason};

static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const API_KEY: &str = "sk-adaptive-dispatch-contract";
const ENCRYPTED_KEY: &str =
    "v1:AAECAwQFBgcICQoLDA0ODw:AAECAwQFBgcICQoL:yWxN7JG6564tnEBFg3ruKLsWiIHeKag";

fn reset_globals() {
    smart_route::invalidate_all();
    session_affinity::global().lock().unwrap().clear();
    *perf_global().lock().unwrap() = PerfRegistry::new();
    std::env::remove_var(llmux_core::smart_route::SMART_ROUTING_ENV);
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[derive(Clone, Copy)]
enum Behavior {
    Json {
        marker: &'static str,
        prompt: i64,
        completion: i64,
        cached: i64,
        delay_ms: u64,
    },
    Sse {
        marker: &'static str,
        prompt: i64,
        completion: i64,
        cached: i64,
        first_delay_ms: u64,
        finish_delay_ms: u64,
    },
    SseError,
    SseMalformed,
    SseEof,
    Status(u16),
}

impl Behavior {
    fn json(marker: &'static str) -> Self {
        Self::Json {
            marker,
            prompt: 200,
            completion: 5,
            cached: 30,
            delay_ms: 0,
        }
    }

    fn json_delayed(marker: &'static str, delay_ms: u64) -> Self {
        Self::Json {
            marker,
            prompt: 200,
            completion: 5,
            cached: 30,
            delay_ms,
        }
    }

    fn sse(marker: &'static str) -> Self {
        Self::sse_full(marker, 200, 5, 30, 0, 0)
    }

    fn sse_full(
        marker: &'static str,
        prompt: i64,
        completion: i64,
        cached: i64,
        first_delay_ms: u64,
        finish_delay_ms: u64,
    ) -> Self {
        Self::Sse {
            marker,
            prompt,
            completion,
            cached,
            first_delay_ms,
            finish_delay_ms,
        }
    }
}

struct MockState {
    behaviors: Mutex<std::collections::HashMap<String, Behavior>>,
    hits: Mutex<std::collections::HashMap<String, u64>>,
}

impl MockState {
    fn new() -> Arc<Self> {
        let behaviors = std::collections::HashMap::new();
        let hits = std::collections::HashMap::new();
        Arc::new(Self {
            behaviors: Mutex::new(behaviors),
            hits: Mutex::new(hits),
        })
    }

    fn set(&self, label: &str, behavior: Behavior) {
        self.behaviors
            .lock()
            .unwrap()
            .insert(label.to_string(), behavior);
    }

    fn hits(&self, label: &str) -> u64 {
        self.hits
            .lock()
            .unwrap()
            .get(label)
            .copied()
            .unwrap_or(0)
    }
}

fn chat_completion_json(marker: &str, prompt: i64, completion: i64, cached: i64) -> Value {
    json!({
        "id": "chatcmpl-mock",
        "object": "chat.completion",
        "created": 1,
        "model": "m",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": marker},
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": prompt,
            "completion_tokens": completion,
            "total_tokens": prompt + completion,
            "prompt_tokens_details": {"cached_tokens": cached}
        }
    })
}

fn chat_stream_chunk(
    marker: Option<&str>,
    finish: Option<&str>,
    usage: Option<(i64, i64, i64)>,
) -> Value {
    let delta = match marker {
        Some(m) => json!({"content": m}),
        None => json!({}),
    };
    let mut value = json!({
        "id": "chatcmpl-mock",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "m",
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": finish
        }]
    });
    if let Some((prompt, completion, cached)) = usage {
        value["usage"] = json!({
            "prompt_tokens": prompt,
            "completion_tokens": completion,
            "total_tokens": prompt + completion,
            "prompt_tokens_details": {"cached_tokens": cached}
        });
    }
    value
}

async fn mock_handler(
    State(state): State<Arc<MockState>>,
    Path(label): Path<String>,
    body: Bytes,
) -> Response {
    let raw = String::from_utf8_lossy(&body);
    if raw.contains("Say exactly: OK") {
        return axum::Json(chat_completion_json("PROBE", 2, 2, 0)).into_response();
    }
    *state.hits.lock().unwrap().entry(label.clone()).or_insert(0) += 1;
    let behavior = state.behaviors.lock().unwrap().get(&label).copied();
    let Some(behavior) = behavior else {
        return Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Body::from("missing mock behavior"))
            .unwrap();
    };
    match behavior {
        Behavior::Json {
            marker,
            prompt,
            completion,
            cached,
            delay_ms,
        } => {
            let payload = serde_json::to_vec(&chat_completion_json(
                marker,
                prompt,
                completion,
                cached,
            ))
            .unwrap();
            if delay_ms == 0 {
                return (
                    [(header::CONTENT_TYPE, "application/json")],
                    payload,
                )
                    .into_response();
            }
            let (tx, rx) =
                tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                let _ = tx.send(Ok(Bytes::from(payload))).await;
            });
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from_stream(ReceiverStream::new(rx)))
                .unwrap()
        }
        Behavior::Sse {
            marker,
            prompt,
            completion,
            cached,
            first_delay_ms,
            finish_delay_ms,
        } => {
            let (tx, rx) =
                tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(16);
            tokio::spawn(async move {
                if first_delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(first_delay_ms)).await;
                }
                let first = format!(
                    "data: {}\n\n",
                    chat_stream_chunk(Some(marker), None, None)
                );
                if tx.send(Ok(Bytes::from(first))).await.is_err() {
                    return;
                }
                if finish_delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(finish_delay_ms)).await;
                }
                let finish = format!(
                    "data: {}\n\ndata: [DONE]\n\n",
                    chat_stream_chunk(
                        None,
                        Some("stop"),
                        Some((prompt, completion, cached))
                    )
                );
                let _ = tx.send(Ok(Bytes::from(finish))).await;
            });
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from_stream(ReceiverStream::new(rx)))
                .unwrap()
        }
        Behavior::SseError => {
            let (tx, rx) =
                tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
            tokio::spawn(async move {
                let frame = "data: {\"error\":{\"message\":\"mock stream error\"}}\n\n";
                let _ = tx.send(Ok(Bytes::from(frame))).await;
            });
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from_stream(ReceiverStream::new(rx)))
                .unwrap()
        }
        Behavior::SseMalformed => {
            let (tx, rx) =
                tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
            tokio::spawn(async move {
                let _ = tx.send(Ok(Bytes::from("data: {not-json}\n\n"))).await;
            });
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from_stream(ReceiverStream::new(rx)))
                .unwrap()
        }
        Behavior::SseEof => {
            let (tx, rx) =
                tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
            drop(tx);
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from_stream(ReceiverStream::new(rx)))
                .unwrap()
        }
        Behavior::Status(503) => Response::builder()
            .status(StatusCode::SERVICE_UNAVAILABLE)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"error":{"code":"server_is_overloaded","message":"capacity rejected"}}"#))
            .unwrap(),
        Behavior::Status(code) => Response::builder()
            .status(StatusCode::from_u16(code).unwrap())
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{\"error\":{\"message\":\"mock status error\"}}"))
            .unwrap(),
    }
}

async fn spawn_mock() -> (String, Arc<MockState>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mock = MockState::new();
    let router = Router::new()
        .route("/:label/chat/completions", post(mock_handler))
        .with_state(mock.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (format!("http://{addr}"), mock)
}

async fn insert_account(state: &llmux_server::AppState, alias: &str, endpoint: &str) -> i64 {
    let result = sqlx::query(
        "INSERT INTO accounts \
         (alias, provider_id, api_key, base_url, chat_endpoint, default_protocol, \
          is_active, weight, openai_compatible, category) \
         VALUES (?, 'openai', ?, ?, ?, 'chat', 1, 1, 1, 'custom')",
    )
    .bind(alias)
    .bind(ENCRYPTED_KEY)
    .bind(endpoint)
    .bind(endpoint)
    .execute(&state.pool)
    .await
    .unwrap();
    result.last_insert_rowid()
}

async fn insert_aggregate(
    state: &llmux_server::AppState,
    alias: &str,
    candidates: &[(i64, &str)],
    timeout_secs: Option<i64>,
) {
    let candidates: Vec<Value> = candidates
        .iter()
        .map(|(account_id, model)| json!({"account_id": account_id, "model": model}))
        .collect();
    sqlx::query(
        "INSERT INTO aggregate_aliases \
         (alias, candidates, interval_secs, upstream_api, first_byte_timeout_secs, \
          active_idx, locked, adaptive_split, adaptive_max_spill_pct) \
         VALUES (?, ?, 300, 'chat', ?, 0, 0, 1, 100)",
    )
    .bind(alias)
    .bind(serde_json::to_string(&candidates).unwrap())
    .bind(timeout_secs)
    .execute(&state.pool)
    .await
    .unwrap();
}

struct Ctx {
    state: llmux_server::AppState,
    app: Router,
    base: String,
    mock: Arc<MockState>,
    primary: i64,
    backup: i64,
}

async fn setup() -> Ctx {
    let (base, mock) = spawn_mock().await;
    mock.set("primary", Behavior::json("PRIMARY"));
    mock.set("backup", Behavior::json("BACKUP"));
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, ?)")
        .bind("adaptive-dispatch-contract")
        .bind(API_KEY)
        .bind("*")
        .execute(&state.pool)
        .await
        .unwrap();
    let primary = insert_account(&state, "primary", &format!("{base}/primary")).await;
    let backup = insert_account(&state, "backup", &format!("{base}/backup")).await;
    Ctx {
        state,
        app,
        base,
        mock,
        primary,
        backup,
    }
}

fn chat_body(model: &str, prompt: &str, stream: bool) -> Value {
    chat_body_with_system(model, None, prompt, stream)
}

fn chat_body_with_system(
    model: &str,
    system: Option<&str>,
    prompt: &str,
    stream: bool,
) -> Value {
    let mut messages = Vec::new();
    if let Some(system) = system {
        messages.push(json!({"role": "system", "content": system}));
    }
    messages.push(json!({"role": "user", "content": prompt}));
    json!({
        "model": model,
        "messages": messages,
        "stream": stream,
        "max_tokens": 16
    })
}

fn messages_body(
    model: &str,
    system: Option<&str>,
    prompt: &str,
    stream: bool,
) -> Value {
    let mut body = json!({
        "model": model,
        "max_tokens": 16,
        "stream": stream,
        "messages": [{"role": "user", "content": prompt}]
    });
    if let Some(system) = system {
        body["system"] = json!(system);
    }
    body
}

fn responses_body(
    model: &str,
    instructions: Option<&str>,
    prompt: &str,
    stream: bool,
) -> Value {
    let mut body = json!({
        "model": model,
        "stream": stream,
        "input": [{"role": "user", "content": prompt}]
    });
    if let Some(instructions) = instructions {
        body["instructions"] = json!(instructions);
    }
    body
}

fn v1_request(
    uri: &str,
    body: &Value,
    extra_headers: &[(&str, &str)],
) -> Request<Body> {
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {API_KEY}"));
    for (name, value) in extra_headers {
        builder = builder.header(*name, *value);
    }
    builder.body(Body::from(body.to_string())).unwrap()
}

async fn send_json(
    app: &Router,
    uri: &str,
    body: &Value,
    extra_headers: &[(&str, &str)],
) -> Response {
    llmux_server::test_request(app.clone(), v1_request(uri, body, extra_headers)).await
}

async fn response_text(resp: Response) -> (StatusCode, String) {
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

fn decision(alias: &str) -> Option<llmux_core::smart_route::RouteDecision> {
    smart_route::global_registry()
        .lock()
        .unwrap()
        .decision_for(alias)
        .cloned()
}

fn circuit_status(
    state: &llmux_server::AppState,
    account_id: i64,
    model: &str,
) -> llmux_core::adaptive::CircuitStatus {
    let now = Instant::now();
    state
        .aggregate_router
        .lock()
        .unwrap()
        .adaptive
        .circuit_status(account_id, model, now)
}

fn open_primary_now(state: &llmux_server::AppState, account_id: i64, model: &str) {
    let now = Instant::now();
    state
        .aggregate_router
        .lock()
        .unwrap()
        .adaptive
        .circuit_mut(account_id, model, now)
        .open_from_closed(now);
}

fn open_primary_past(
    state: &llmux_server::AppState,
    account_id: i64,
    model: &str,
    secs_ago: u64,
) {
    let now = Instant::now();
    let old = now - Duration::from_secs(secs_ago);
    state
        .aggregate_router
        .lock()
        .unwrap()
        .adaptive
        .circuit_mut(account_id, model, old)
        .open_from_closed(old);
}

async fn insert_usage_row(
    state: &llmux_server::AppState,
    account_id: i64,
    model: &str,
    timestamp: i64,
    ttft_ms: Option<i64>,
    latency_ms: i64,
    output_tokens: i64,
    is_stream: i64,
    success: i64,
) {
    sqlx::query(
        "INSERT INTO usage_logs \
         (timestamp, account_id, provider_id, model, input_tokens, output_tokens, \
          latency_ms, success, ttft_ms, is_stream) \
         VALUES (?, ?, 'openai', ?, 0, ?, ?, ?, ?, ?)",
    )
    .bind(timestamp)
    .bind(account_id)
    .bind(model)
    .bind(output_tokens)
    .bind(latency_ms)
    .bind(success)
    .bind(ttft_ms)
    .bind(is_stream)
    .execute(&state.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn startup_seeding_and_anchor_anti_pollution() {
    let _guard = TEST_LOCK.lock().await;
    reset_globals();
    let ctx = setup().await;

    // Candidate 0: 50 healthy samples in one 5-minute bucket plus 60 polluted
    // samples in another bucket. Only the healthy bucket may seed anchors.
    let now_ms = now_ms();
    let now_sec = now_ms / 1000;
    let healthy_base_sec = (now_sec / 300 - 3) * 300;
    let polluted_base_sec = healthy_base_sec + 300;
    for i in 0..50 {
        insert_usage_row(
            &ctx.state,
            ctx.primary,
            "seed-ok",
            (healthy_base_sec + i) * 1000,
            Some(500),
            1500,
            100,
            1,
            1,
        )
        .await;
    }
    for i in 0..60 {
        insert_usage_row(
            &ctx.state,
            ctx.primary,
            "seed-ok",
            (polluted_base_sec + i) * 1000,
            Some(30_000),
            31_000,
            10,
            1,
            1,
        )
        .await;
    }

    // Candidate 1: 40 valid healthy samples; if any SQL filter leaks, the
    // invalid rows below would push the count past the 50-sample threshold.
    for i in 0..40 {
        insert_usage_row(
            &ctx.state,
            ctx.primary,
            "seed-neutral",
            (healthy_base_sec + i) * 1000,
            Some(500),
            1500,
            100,
            1,
            1,
        )
        .await;
    }
    for i in 0..20 {
        insert_usage_row(
            &ctx.state,
            ctx.primary,
            "seed-neutral",
            now_ms - 8 * 86_400_000 - i * 1000,
            Some(500),
            1500,
            100,
            1,
            1,
        )
        .await;
    }
    for i in 0..10 {
        insert_usage_row(
            &ctx.state,
            ctx.primary,
            "seed-neutral",
            (healthy_base_sec + 40 + i) * 1000,
            Some(500),
            1500,
            100,
            0,
            1,
        )
        .await;
        insert_usage_row(
            &ctx.state,
            ctx.primary,
            "seed-neutral",
            (healthy_base_sec + 50 + i) * 1000,
            Some(500),
            1500,
            100,
            1,
            0,
        )
        .await;
        insert_usage_row(
            &ctx.state,
            ctx.primary,
            "seed-neutral",
            (healthy_base_sec + 60 + i) * 1000,
            Some(500),
            1500,
            7,
            1,
            1,
        )
        .await;
        insert_usage_row(
            &ctx.state,
            ctx.primary,
            "seed-neutral",
            (healthy_base_sec + 70 + i) * 1000,
            Some(500),
            700,
            100,
            1,
            1,
        )
        .await;
        insert_usage_row(
            &ctx.state,
            ctx.primary,
            "seed-neutral",
            (healthy_base_sec + 80 + i) * 1000,
            None,
            1500,
            100,
            1,
            1,
        )
        .await;
    }

    insert_aggregate(
        &ctx.state,
        "seed-alias",
        &[(ctx.primary, "seed-ok"), (ctx.primary, "seed-neutral")],
        None,
    )
    .await;

    let body = chat_body("seed-alias", "SEEDING TRIGGER", false);
    let resp = send_json(&ctx.app, "/v1/chat/completions", &body, &[]).await;
    let (status, raw) = response_text(resp).await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    assert!(raw.contains("PRIMARY"), "{raw}");

    let now = Instant::now();
    {
        let reg = perf_global().lock().unwrap();
        let ok = reg.node_health(ctx.primary, "seed-ok", now);
        assert!(
            (ok.anchor_warm_ttft.unwrap() - 500.0).abs() < 1.0,
            "{ok:?}"
        );
        assert!((ok.anchor_tps.unwrap() - 100.0).abs() < 1.0, "{ok:?}");
        assert!(ok.tps_breaker_enabled);
        let neutral = reg.node_health(ctx.primary, "seed-neutral", now);
        assert!(
            (neutral.anchor_warm_ttft.unwrap() - 3500.0).abs() < 1.0,
            "{neutral:?}"
        );
        assert!(
            (neutral.anchor_tps.unwrap() - 100.0).abs() < 1.0,
            "{neutral:?}"
        );
        assert!(!neutral.tps_breaker_enabled);
    }

    // Contaminated live samples must not move seeded anchors.
    {
        let mut reg = perf_global().lock().unwrap();
        let now = Instant::now();
        reg.record_first_token(ctx.primary, "seed-ok", 30_000.0, 1_000, now);
        reg.record_decode_tps(ctx.primary, "seed-ok", 5.0, now);
    }
    {
        let reg = perf_global().lock().unwrap();
        let now = Instant::now();
        let ok = reg.node_health(ctx.primary, "seed-ok", now);
        assert!(
            (ok.anchor_warm_ttft.unwrap() - 500.0).abs() < 1.0,
            "slow sample polluted anchor: {ok:?}"
        );
        assert!(
            (ok.anchor_tps.unwrap() - 100.0).abs() < 1.0,
            "slow TPS polluted anchor: {ok:?}"
        );
        assert!(ok.fast_ttft.unwrap() > 20_000.0);
    }

    // Simulated process restart: a fresh PerfRegistry seeds again from the DB.
    *perf_global().lock().unwrap() = PerfRegistry::new();
    let resp = send_json(&ctx.app, "/v1/chat/completions", &body, &[]).await;
    let (status, raw) = response_text(resp).await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    let reg = perf_global().lock().unwrap();
    let now = Instant::now();
    let ok = reg.node_health(ctx.primary, "seed-ok", now);
    assert!((ok.anchor_warm_ttft.unwrap() - 500.0).abs() < 1.0);
    assert!((ok.anchor_tps.unwrap() - 100.0).abs() < 1.0);
    assert!(ok.tps_breaker_enabled);
    let neutral = reg.node_health(ctx.primary, "seed-neutral", now);
    assert!((neutral.anchor_warm_ttft.unwrap() - 3500.0).abs() < 1.0);
    assert!(!neutral.tps_breaker_enabled);
}

#[tokio::test]
async fn session_fingerprint_cross_ingress_sticky_and_system_drift() {
    let _guard = TEST_LOCK.lock().await;
    reset_globals();

    // Core: three ingress shapes collapse to the same first-turn prefix hash.
    let system = "SHARED SYSTEM PROMPT";
    let prompt = "SHARED USER PROMPT";
    let empty_headers = HeaderMap::new();
    let chat = chat_body_with_system("m", Some(system), prompt, false);
    let messages = messages_body("m", Some(system), prompt, false);
    let responses = responses_body("m", Some(system), prompt, false);
    let a_chat = analyze_request(Ingress::ChatCompletions, &empty_headers, &chat);
    let a_msg = analyze_request(Ingress::Messages, &empty_headers, &messages);
    let a_resp = analyze_request(Ingress::Responses, &empty_headers, &responses);
    assert_eq!(a_chat.prefix_hash, a_msg.prefix_hash);
    assert_eq!(a_chat.prefix_hash, a_resp.prefix_hash);
    assert_eq!(a_chat.first_user_hash, a_msg.first_user_hash);
    assert_eq!(a_chat.first_user_hash, a_resp.first_user_hash);
    assert_eq!(a_chat.conv_hash, a_resp.conv_hash);
    assert!(a_chat.prefix_hash.is_some());
    assert_eq!(a_chat.explicit_session, None);

    let mut header_map = HeaderMap::new();
    header_map.insert("x-session-id", HeaderValue::from_static("SESSION-ABC"));
    let with_header = analyze_request(Ingress::ChatCompletions, &header_map, &chat);
    assert!(with_header.explicit_session.is_some());
    assert_eq!(with_header.conv_hash, with_header.explicit_session);
    assert_eq!(with_header.prefix_hash, a_chat.prefix_hash);

    let mut body_explicit = chat.clone();
    body_explicit["session_id"] = json!("BODY-SESSION-1");
    let body_session = analyze_request(
        Ingress::ChatCompletions,
        &empty_headers,
        &body_explicit,
    );
    assert!(body_session.explicit_session.is_some());

    let mut static_user = chat.clone();
    static_user["user"] = json!("alice");
    assert_eq!(
        analyze_request(Ingress::ChatCompletions, &empty_headers, &static_user)
            .explicit_session,
        None
    );
    static_user["user_id"] = json!("alice");
    assert_eq!(
        analyze_request(Ingress::ChatCompletions, &empty_headers, &static_user)
            .explicit_session,
        None
    );
    static_user["user_id"] = json!("session_alice");
    assert!(
        analyze_request(Ingress::ChatCompletions, &empty_headers, &static_user)
            .explicit_session
            .is_some()
    );

    let ctx = setup().await;
    let large = format!("STICKY SHARED PREFIX\n{}", "Z".repeat(130_000));
    insert_aggregate(
        &ctx.state,
        "sticky-a",
        &[(ctx.primary, "m-fp-0"), (ctx.backup, "m-fp-1")],
        None,
    )
    .await;
    open_primary_now(&ctx.state, ctx.primary, "m-fp-0");

    // First request fails over while primary is Open; the backup completion
    // writes the session pin.
    let chat_big = chat_body_with_system("sticky-a", Some(system), &large, false);
    let resp = send_json(&ctx.app, "/v1/chat/completions", &chat_big, &[]).await;
    let (status, raw) = response_text(resp).await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    assert!(raw.contains("BACKUP"), "{raw}");
    let d = decision("sticky-a").unwrap();
    assert_eq!(d.reason, RouteDecisionReason::CircuitOpen);
    assert_eq!(d.selected_index, Some(1));
    let analysis_chat = analyze_request(Ingress::ChatCompletions, &empty_headers, &chat_big);
    let pin = session_affinity::global()
        .lock()
        .unwrap()
        .lookup_pin("sticky-a", &analysis_chat, Instant::now())
        .expect("backup completion must pin session");
    assert_eq!(pin.account_id, ctx.backup);
    assert_eq!(pin.model_hash, hash_hint(b"m-fp-1"));
    assert_eq!(session_affinity::global().lock().unwrap().pin_count(), 2);

    // Clear soft circuit; sticky backup persists across Messages and Responses.
    ctx.state.aggregate_router.lock().unwrap().adaptive.clear();
    let primary_hits = ctx.mock.hits("primary");
    let backup_hits = ctx.mock.hits("backup");

    let msg_big = messages_body("sticky-a", Some(system), &large, false);
    let resp = send_json(&ctx.app, "/v1/messages", &msg_big, &[]).await;
    let (status, raw) = response_text(resp).await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    assert!(raw.contains("BACKUP"), "{raw}");
    let d = decision("sticky-a").unwrap();
    assert_eq!(d.reason, RouteDecisionReason::StickyBackup);
    assert_eq!(d.selected_index, Some(1));
    assert_eq!(ctx.mock.hits("primary"), primary_hits);
    assert_eq!(ctx.mock.hits("backup"), backup_hits + 1);

    let resp_big = responses_body("sticky-a", Some(system), &large, false);
    let resp = send_json(&ctx.app, "/v1/responses", &resp_big, &[]).await;
    let (status, raw) = response_text(resp).await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    assert!(raw.contains("BACKUP"), "{raw}");
    let d = decision("sticky-a").unwrap();
    assert_eq!(d.reason, RouteDecisionReason::StickyBackup);
    assert_eq!(ctx.mock.hits("primary"), primary_hits);
    assert_eq!(ctx.mock.hits("backup"), backup_hits + 2);

    // System drift keeps the same first user message and still hits the pin.
    let drift = chat_body_with_system("sticky-a", Some("DIFFERENT SYSTEM"), &large, false);
    let resp = send_json(&ctx.app, "/v1/chat/completions", &drift, &[]).await;
    let (status, raw) = response_text(resp).await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    assert!(raw.contains("BACKUP"), "{raw}");
    let d = decision("sticky-a").unwrap();
    assert_eq!(d.reason, RouteDecisionReason::StickyBackup);
    assert_eq!(ctx.mock.hits("primary"), primary_hits);

    // A brand-new small prompt has no pin and goes to the healthy primary.
    let small = chat_body("sticky-a", "BRAND NEW TINY PROMPT", false);
    let resp = send_json(&ctx.app, "/v1/chat/completions", &small, &[]).await;
    let (status, raw) = response_text(resp).await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    assert!(raw.contains("PRIMARY"), "{raw}");
    let d = decision("sticky-a").unwrap();
    assert_eq!(d.reason, RouteDecisionReason::Primary);
    assert_eq!(d.selected_index, Some(0));
    assert_eq!(ctx.mock.hits("primary"), primary_hits + 1);

    // Explicit session header pins once and wins across different prompts and
    // ingresses (even when the prefix hash changes).
    session_affinity::global().lock().unwrap().clear();
    insert_aggregate(
        &ctx.state,
        "sticky-hdr",
        &[(ctx.primary, "m-hdr-0"), (ctx.backup, "m-hdr-1")],
        None,
    )
    .await;
    open_primary_now(&ctx.state, ctx.primary, "m-hdr-0");
    let prompt_a = format!("EXPLICIT PROMPT A\n{}", "R".repeat(130_000));
    let body_a = chat_body("sticky-hdr", &prompt_a, false);
    let headers = [("x-session-id", "EXPLICIT-SESSION-1")];
    let resp = send_json(&ctx.app, "/v1/chat/completions", &body_a, &headers).await;
    let (status, raw) = response_text(resp).await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    assert!(raw.contains("BACKUP"), "{raw}");
    let d = decision("sticky-hdr").unwrap();
    assert_eq!(d.reason, RouteDecisionReason::CircuitOpen);
    let hdr_map = {
        let mut h = HeaderMap::new();
        h.insert(
            "x-session-id",
            HeaderValue::from_static("EXPLICIT-SESSION-1"),
        );
        h
    };
    let analysis_a = analyze_request(Ingress::ChatCompletions, &hdr_map, &body_a);
    {
        let aff = session_affinity::global().lock().unwrap();
        assert_eq!(aff.pin_count(), 1, "explicit session stores one pin");
        let pin = aff
            .lookup_pin("sticky-hdr", &analysis_a, Instant::now())
            .expect("explicit pin");
        assert_eq!(pin.account_id, ctx.backup);
    }
    ctx.state.aggregate_router.lock().unwrap().adaptive.clear();
    let hdr_primary_hits = ctx.mock.hits("primary");
    let hdr_backup_hits = ctx.mock.hits("backup");
    let prompt_b = format!("EXPLICIT PROMPT B\n{}", "S".repeat(130_000));
    let body_b = messages_body("sticky-hdr", None, &prompt_b, false);
    let resp = send_json(&ctx.app, "/v1/messages", &body_b, &headers).await;
    let (status, raw) = response_text(resp).await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    assert!(raw.contains("BACKUP"), "{raw}");
    let d = decision("sticky-hdr").unwrap();
    assert_eq!(d.reason, RouteDecisionReason::StickyBackup);
    assert_eq!(ctx.mock.hits("primary"), hdr_primary_hits);
    assert_eq!(ctx.mock.hits("backup"), hdr_backup_hits + 1);
}

#[tokio::test]
async fn sticky_ttl_overflow_backup_ranking_and_warm_caps() {
    let _guard = TEST_LOCK.lock().await;
    reset_globals();
    let ctx = setup().await;
    let b1 = insert_account(&ctx.state, "b1", &format!("{}/b1", ctx.base)).await;
    let b2 = insert_account(&ctx.state, "b2", &format!("{}/b2", ctx.base)).await;
    ctx.mock.set("primary", Behavior::json("PRIMARY"));
    ctx.mock.set("b1", Behavior::json("B1"));
    ctx.mock.set("b2", Behavior::json("B2"));

    // Cold overflow (cap 4): prefer fast backup b2 over slow b1.
    insert_aggregate(
        &ctx.state,
        "ov-cold",
        &[
            (ctx.primary, "cold-0"),
            (b1, "cold-1"),
            (b2, "cold-2"),
        ],
        None,
    )
    .await;
    {
        let mut reg = perf_global().lock().unwrap();
        let now = Instant::now();
        reg.record_first_token(b1, "cold-1", 8000.0, 0, now);
        reg.record_first_token(b2, "cold-2", 500.0, 0, now);
    }
    let guards: Vec<_> = (0..4)
        .map(|_| smart_route::begin_in_flight(ctx.primary, "cold-0"))
        .collect();
    let body = chat_body("ov-cold", "COLD OVERFLOW PROMPT", false);
    let resp = send_json(&ctx.app, "/v1/chat/completions", &body, &[]).await;
    let (status, raw) = response_text(resp).await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    assert!(raw.contains("B2"), "{raw}");
    let d = decision("ov-cold").unwrap();
    assert_eq!(d.reason, RouteDecisionReason::ConcurrencyOverflow);
    assert_eq!(d.selected_index, Some(2));
    assert_eq!(d.active_index, Some(0));
    assert_eq!(ctx.state.aggregate_router.lock().unwrap().get_active("ov-cold"), 0);
    drop(guards);

    // Warm overflow: cap rises to 6 only when the primary prefix is warm.
    insert_aggregate(
        &ctx.state,
        "ov-warm",
        &[
            (ctx.primary, "warm-0"),
            (b1, "warm-1"),
            (b2, "warm-2"),
        ],
        None,
    )
    .await;
    {
        let mut reg = perf_global().lock().unwrap();
        let now = Instant::now();
        reg.record_first_token(b1, "warm-1", 8000.0, 0, now);
        reg.record_first_token(b2, "warm-2", 500.0, 0, now);
    }
    let warm_body = chat_body("ov-warm", "WARM OVERFLOW PROMPT", false);
    let warm_analysis = analyze_request(
        Ingress::ChatCompletions,
        &HeaderMap::new(),
        &warm_body,
    );
    session_affinity::global().lock().unwrap().mark_warm(
        ctx.primary,
        warm_analysis.prefix_hash.unwrap(),
        1000,
        Instant::now(),
    );
    let guards5: Vec<_> = (0..5)
        .map(|_| smart_route::begin_in_flight(ctx.primary, "warm-0"))
        .collect();
    let resp = send_json(&ctx.app, "/v1/chat/completions", &warm_body, &[]).await;
    let (status, raw) = response_text(resp).await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    assert!(raw.contains("PRIMARY"), "{raw}");
    let d = decision("ov-warm").unwrap();
    assert_eq!(d.reason, RouteDecisionReason::Primary);
    assert_eq!(d.selected_index, Some(0));
    drop(guards5);
    let primary_hits_before = ctx.mock.hits("primary");
    let guards6: Vec<_> = (0..6)
        .map(|_| smart_route::begin_in_flight(ctx.primary, "warm-0"))
        .collect();
    let resp = send_json(&ctx.app, "/v1/chat/completions", &warm_body, &[]).await;
    let (status, raw) = response_text(resp).await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    assert!(raw.contains("B2"), "{raw}");
    let d = decision("ov-warm").unwrap();
    assert_eq!(d.reason, RouteDecisionReason::ConcurrencyOverflow);
    assert_eq!(d.selected_index, Some(2));
    assert_eq!(ctx.mock.hits("primary"), primary_hits_before);
    drop(guards6);

    // Sticky backup TTL: 600s while Closed/idle, 1800s while degraded/overflow.
    insert_aggregate(
        &ctx.state,
        "ttl",
        &[(ctx.primary, "ttl-0"), (b1, "ttl-1"), (b2, "ttl-2")],
        None,
    )
    .await;
    {
        let mut reg = perf_global().lock().unwrap();
        let now = Instant::now();
        reg.record_first_token(b1, "ttl-1", 8000.0, 0, now);
        reg.record_first_token(b2, "ttl-2", 500.0, 0, now);
    }
    let large = format!("TTL STICKY LARGE PROMPT\n{}", "L".repeat(130_000));
    let ttl_body = chat_body("ttl", &large, false);
    let ttl_analysis = analyze_request(
        Ingress::ChatCompletions,
        &HeaderMap::new(),
        &ttl_body,
    );
    assert!(ttl_analysis.est_prompt_tokens >= 32_000);
    session_affinity::global().lock().unwrap().pin_session(
        "ttl",
        &ttl_analysis,
        b2,
        "ttl-2",
        Instant::now() - Duration::from_secs(1200),
    );
    let primary_hits = ctx.mock.hits("primary");
    let b2_hits = ctx.mock.hits("b2");
    let resp = send_json(&ctx.app, "/v1/chat/completions", &ttl_body, &[]).await;
    let (status, raw) = response_text(resp).await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    assert!(raw.contains("PRIMARY"), "{raw}");
    let d = decision("ttl").unwrap();
    assert_eq!(d.reason, RouteDecisionReason::Primary);
    assert_eq!(ctx.mock.hits("primary"), primary_hits + 1);

    // Open primary: 1800s TTL accepts the 1200s-old pin.
    open_primary_now(&ctx.state, ctx.primary, "ttl-0");
    session_affinity::global().lock().unwrap().pin_session(
        "ttl",
        &ttl_analysis,
        b2,
        "ttl-2",
        Instant::now() - Duration::from_secs(1200),
    );
    let primary_hits = ctx.mock.hits("primary");
    let b2_hits_before = ctx.mock.hits("b2");
    let resp = send_json(&ctx.app, "/v1/chat/completions", &ttl_body, &[]).await;
    let (status, raw) = response_text(resp).await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    assert!(raw.contains("B2"), "{raw}");
    let d = decision("ttl").unwrap();
    assert_eq!(d.reason, RouteDecisionReason::StickyBackup);
    assert_eq!(d.selected_index, Some(2));
    assert_eq!(ctx.mock.hits("primary"), primary_hits);
    assert_eq!(ctx.mock.hits("b2"), b2_hits_before + 1);
    assert_eq!(ctx.state.aggregate_router.lock().unwrap().get_active("ttl"), 0);

    // Closed + cold overflow still gets the degraded 1800s TTL.
    ctx.state.aggregate_router.lock().unwrap().adaptive.clear();
    {
        let mut aff = session_affinity::global().lock().unwrap();
        aff.clear();
        aff.pin_session(
            "ttl",
            &ttl_analysis,
            b2,
            "ttl-2",
            Instant::now() - Duration::from_secs(1200),
        );
    }
    let ttl_guards: Vec<_> = (0..4)
        .map(|_| smart_route::begin_in_flight(ctx.primary, "ttl-0"))
        .collect();
    let primary_hits = ctx.mock.hits("primary");
    let b2_hits_before = ctx.mock.hits("b2");
    let resp = send_json(&ctx.app, "/v1/chat/completions", &ttl_body, &[]).await;
    let (status, raw) = response_text(resp).await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    assert!(raw.contains("B2"), "{raw}");
    let d = decision("ttl").unwrap();
    assert_eq!(d.reason, RouteDecisionReason::StickyBackup);
    assert_eq!(d.selected_index, Some(2));
    assert_eq!(ctx.mock.hits("primary"), primary_hits);
    assert_eq!(ctx.mock.hits("b2"), b2_hits_before + 1);
    drop(ttl_guards);
    let _ = b2_hits;
}

#[tokio::test]
async fn pin_and_warm_written_on_first_frame_then_accounting_overwrites() {
    let _guard = TEST_LOCK.lock().await;
    reset_globals();
    let ctx = setup().await;
    ctx.mock.set(
        "primary",
        Behavior::sse_full("PRIMARY", 200, 5, 30, 0, 2000),
    );
    ctx.mock.set("backup", Behavior::sse("BACKUP"));
    insert_aggregate(
        &ctx.state,
        "pin-stream",
        &[(ctx.primary, "m-pin-0"), (ctx.backup, "m-pin-1")],
        None,
    )
    .await;

    let stream_body = chat_body("pin-stream", "PIN STREAM PROMPT", true);
    let stream_analysis = analyze_request(
        Ingress::ChatCompletions,
        &HeaderMap::new(),
        &stream_body,
    );
    let prefix = stream_analysis.prefix_hash.unwrap();
    let est = stream_analysis.est_prompt_tokens;
    assert_ne!(est, 200);

    let resp = send_json(&ctx.app, "/v1/chat/completions", &stream_body, &[]).await;
    assert_eq!(resp.status(), StatusCode::OK);
    // Response headers/first frame returned before the stream finishes; the
    // first-frame hook must already have pinned the primary and pre-updated
    // the prefix balance.
    {
        let aff = session_affinity::global().lock().unwrap();
        let now = Instant::now();
        let pin = aff
            .lookup_pin("pin-stream", &stream_analysis, now)
            .expect("pin written at first frame");
        assert_eq!(pin.account_id, ctx.primary);
        assert_eq!(pin.model_hash, hash_hint(b"m-pin-0"));
        let warm = aff
            .lookup_warm(ctx.primary, prefix, now)
            .expect("warm pre-updated at first frame");
        assert_eq!(warm.cached_tokens, est);
    }
    let (status, raw) = response_text(resp).await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    assert!(raw.contains("PRIMARY"), "{raw}");
    let mut warm_after = 0;
    for _ in 0..50 {
        if let Some(rec) = session_affinity::global()
            .lock()
            .unwrap()
            .lookup_warm(ctx.primary, prefix, Instant::now())
        {
            warm_after = rec.cached_tokens;
            if warm_after == 200 {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(warm_after, 200, "real usage must overwrite pre-update estimate");

    // Non-streaming success writes pin + warm balance synchronously.
    session_affinity::global().lock().unwrap().clear();
    ctx.mock.set("primary", Behavior::json("PRIMARY"));
    let nonstream_body = chat_body("pin-stream", "PIN NONSTREAM PROMPT", false);
    let nonstream_analysis = analyze_request(
        Ingress::ChatCompletions,
        &HeaderMap::new(),
        &nonstream_body,
    );
    let resp = send_json(&ctx.app, "/v1/chat/completions", &nonstream_body, &[]).await;
    let (status, raw) = response_text(resp).await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    assert!(raw.contains("PRIMARY"), "{raw}");
    {
        let aff = session_affinity::global().lock().unwrap();
        let now = Instant::now();
        let pin = aff
            .lookup_pin("pin-stream", &nonstream_analysis, now)
            .expect("nonstream pin");
        assert_eq!(pin.account_id, ctx.primary);
        let warm = aff
            .lookup_warm(
                ctx.primary,
                nonstream_analysis.prefix_hash.unwrap(),
                now,
            )
            .expect("nonstream warm");
        assert_eq!(warm.cached_tokens, 200);
    }

    // Explicit capacity rejection falls back and pins only the backup.
    session_affinity::global().lock().unwrap().clear();
    ctx.mock.set("primary", Behavior::Status(503));
    ctx.mock.set("backup", Behavior::sse("BACKUP"));
    insert_aggregate(
        &ctx.state,
        "pin-fail",
        &[(ctx.primary, "m-pfail-0"), (ctx.backup, "m-pfail-1")],
        None,
    )
    .await;
    let fail_body = chat_body("pin-fail", "PIN FAIL PROMPT", true);
    let fail_analysis = analyze_request(
        Ingress::ChatCompletions,
        &HeaderMap::new(),
        &fail_body,
    );
    let resp = send_json(&ctx.app, "/v1/chat/completions", &fail_body, &[]).await;
    let (status, raw) = response_text(resp).await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    assert!(raw.contains("BACKUP"), "{raw}");
    {
        let aff = session_affinity::global().lock().unwrap();
        let pin = aff
            .lookup_pin("pin-fail", &fail_analysis, Instant::now())
            .expect("backup pin after fallback");
        assert_eq!(pin.account_id, ctx.backup);
        assert_eq!(pin.model_hash, hash_hint(b"m-pfail-1"));
    }
    {
        let router = ctx.state.aggregate_router.lock().unwrap();
        let hist = router.candidate_history("pin-fail", 2);
        assert_eq!(hist[0].last_status, Some(false));
        assert_eq!(hist[1].last_status, Some(true));
    }

    // Exhausting both candidates leaves no pin behind.
    session_affinity::global().lock().unwrap().clear();
    ctx.mock.set("backup", Behavior::Status(500));
    insert_aggregate(
        &ctx.state,
        "pin-all-fail",
        &[(ctx.primary, "m-afail-0"), (ctx.backup, "m-afail-1")],
        None,
    )
    .await;
    let all_fail_body = chat_body("pin-all-fail", "PIN ALL FAIL PROMPT", true);
    let all_fail_analysis = analyze_request(
        Ingress::ChatCompletions,
        &HeaderMap::new(),
        &all_fail_body,
    );
    let resp = send_json(&ctx.app, "/v1/chat/completions", &all_fail_body, &[]).await;
    let (status, _) = response_text(resp).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    {
        let aff = session_affinity::global().lock().unwrap();
        assert!(aff
            .lookup_pin("pin-all-fail", &all_fail_analysis, Instant::now())
            .is_none());
        assert_eq!(aff.pin_count(), 0);
    }
}

#[tokio::test]
async fn first_frame_hard_failures_keep_hard_three_confirm_and_exhaustion() {
    let _guard = TEST_LOCK.lock().await;
    reset_globals();
    let ctx = setup().await;

    ctx.mock.set("primary", Behavior::Status(503));
    ctx.mock.set("backup", Behavior::sse("BACKUP"));
    insert_aggregate(
        &ctx.state,
        "ff-err",
        &[(ctx.primary, "ffe-0"), (ctx.backup, "ffe-1")],
        None,
    )
    .await;

    for attempt in 1..=3u8 {
        let body = chat_body("ff-err", &format!("FF THREE CONFIRM {attempt}"), true);
        let resp = send_json(&ctx.app, "/v1/chat/completions", &body, &[]).await;
        let (status, raw) = response_text(resp).await;
        assert_eq!(status, StatusCode::OK, "attempt={attempt} {raw}");
        assert!(raw.contains("BACKUP"), "attempt={attempt} {raw}");
        let (active, pending, confirm) = {
            let router = ctx.state.aggregate_router.lock().unwrap();
            let entry = router.entries.get("ff-err").expect("ff-err entry");
            (entry.active, entry.pending_target, entry.confirm_count)
        };
        let hist = ctx
            .state
            .aggregate_router
            .lock()
            .unwrap()
            .candidate_history("ff-err", 2);
        assert_eq!(hist[0].last_status, Some(false), "attempt={attempt}");
        assert_eq!(hist[1].last_status, Some(true), "attempt={attempt}");
        if attempt < 3 {
            assert_eq!(active, 0, "attempt={attempt}");
            assert_eq!(pending, Some(1), "attempt={attempt}");
            assert_eq!(confirm, attempt, "attempt={attempt}");
        } else {
            assert_eq!(active, 1, "three hard failures must still migrate active");
            let stored: i64 = sqlx::query_scalar(
                "SELECT active_idx FROM aggregate_aliases WHERE alias = 'ff-err'",
            )
            .fetch_one(&ctx.state.pool)
            .await
            .unwrap();
            assert_eq!(stored, 1);
        }
    }

    for (alias, behavior, primary_model, backup_model) in [
        ("ff-malformed", Behavior::SseMalformed, "ffm-0", "ffm-1"),
        ("ff-eof", Behavior::SseEof, "ffeof-0", "ffeof-1"),
    ] {
        ctx.mock.set("primary", behavior);
        ctx.mock.set("backup", Behavior::sse("BACKUP"));
        insert_aggregate(
            &ctx.state,
            alias,
            &[
                (ctx.primary, primary_model),
                (ctx.backup, backup_model),
            ],
            None,
        )
        .await;
        let body = chat_body(alias, &format!("HARD FAIL {alias}"), true);
        let before = (ctx.mock.hits("primary"), ctx.mock.hits("backup"));
        let resp = send_json(&ctx.app, "/v1/chat/completions", &body, &[]).await;
        let (status, raw) = response_text(resp).await;
        assert_eq!((ctx.mock.hits("primary"), ctx.mock.hits("backup")), (before.0 + 1, before.1));
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{alias}: {raw}");
        assert!(!raw.contains("BACKUP"), "{alias}: {raw}");
        let hist = ctx
            .state
            .aggregate_router
            .lock()
            .unwrap()
            .candidate_history(alias, 2);
        assert_eq!(hist[0].last_status, Some(false), "{alias}");
        assert_eq!(hist[1].last_status, None, "{alias}");
    }

    // SSE error stops dispatch -> 502 and no pin.
    session_affinity::global().lock().unwrap().clear();
    ctx.mock.set("primary", Behavior::SseError);
    ctx.mock.set("backup", Behavior::Status(500));
    insert_aggregate(
        &ctx.state,
        "ff-allfail",
        &[(ctx.primary, "ffaf-0"), (ctx.backup, "ffaf-1")],
        None,
    )
    .await;
    let body = chat_body("ff-allfail", "FF ALL FAIL", true);
    let analysis = analyze_request(Ingress::ChatCompletions, &HeaderMap::new(), &body);
    let before = (ctx.mock.hits("primary"), ctx.mock.hits("backup"));
    let resp = send_json(&ctx.app, "/v1/chat/completions", &body, &[]).await;
    let (status, _) = response_text(resp).await;
    assert_eq!((ctx.mock.hits("primary"), ctx.mock.hits("backup")), (before.0 + 1, before.1));
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    {
        let aff = session_affinity::global().lock().unwrap();
        assert!(aff
            .lookup_pin("ff-allfail", &analysis, Instant::now())
            .is_none());
        assert_eq!(aff.pin_count(), 0);
    }

    // First-frame timeout returns 502 without sending to the backup
    // instead of hanging or falsely succeeding.
    ctx.mock.set(
        "primary",
        Behavior::sse_full("PRIMARY", 200, 5, 30, 20_000, 0),
    );
    ctx.mock.set("backup", Behavior::Status(500));
    insert_aggregate(
        &ctx.state,
        "ff-exhaust",
        &[(ctx.primary, "ffx-0"), (ctx.backup, "ffx-1")],
        Some(1),
    )
    .await;
    let body = chat_body("ff-exhaust", "FF EXHAUSTED BACKUP", true);
    let analysis = analyze_request(Ingress::ChatCompletions, &HeaderMap::new(), &body);
    let started = Instant::now();
    let before = (ctx.mock.hits("primary"), ctx.mock.hits("backup"));
    let resp = send_json(&ctx.app, "/v1/chat/completions", &body, &[]).await;
    let (status, _) = response_text(resp).await;
    assert_eq!((ctx.mock.hits("primary"), ctx.mock.hits("backup")), (before.0 + 1, before.1));
    let elapsed = started.elapsed();
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(
        elapsed >= Duration::from_millis(800) && elapsed < Duration::from_secs(5),
        "escape timeout should fire at ~1s, elapsed={elapsed:?}"
    );
    let d = decision("ff-exhaust").unwrap();
    assert_eq!(d.reason, RouteDecisionReason::FirstTokenEscape);
    {
        let aff = session_affinity::global().lock().unwrap();
        assert!(aff.lookup_pin("ff-exhaust", &analysis, Instant::now()).is_none());
        assert_eq!(aff.pin_count(), 0);
    }
    let status = circuit_status(&ctx.state, ctx.primary, "ffx-0");
    assert_eq!(status.state, CircuitState::Closed);
    let hist = ctx
        .state
        .aggregate_router
        .lock()
        .unwrap()
        .candidate_history("ff-exhaust", 2);
    assert_ne!(hist[0].last_status, Some(false));
    assert_eq!(ctx.state.aggregate_router.lock().unwrap().get_active("ff-exhaust"), 0);
}

#[tokio::test]
async fn half_open_trial_lease_success_tps_failure_and_timeout() {
    let _guard = TEST_LOCK.lock().await;
    reset_globals();
    let ctx = setup().await;

    // Non-streaming requests never consume a HalfOpen trial lease.
    ctx.mock.set("primary", Behavior::json("PRIMARY"));
    ctx.mock.set("backup", Behavior::json("BACKUP"));
    insert_aggregate(
        &ctx.state,
        "ho-nonstream",
        &[(ctx.primary, "hon-0"), (ctx.backup, "hon-1")],
        None,
    )
    .await;
    open_primary_past(&ctx.state, ctx.primary, "hon-0", 91);
    let body = chat_body("ho-nonstream", "HALF OPEN NONSTREAM", false);
    let resp = send_json(&ctx.app, "/v1/chat/completions", &body, &[]).await;
    let (status, raw) = response_text(resp).await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    assert!(raw.contains("BACKUP"), "{raw}");
    let d = decision("ho-nonstream").unwrap();
    assert_eq!(d.reason, RouteDecisionReason::CircuitOpen);
    assert_eq!(d.selected_index, Some(1));
    let status = circuit_status(&ctx.state, ctx.primary, "hon-0");
    assert_eq!(status.state, CircuitState::Open);
    assert_eq!(status.open_remaining_secs, 0);
    assert_eq!(ctx.mock.hits("primary"), 0);
    assert_eq!(ctx.mock.hits("backup"), 1);

    // Single streaming trial lease: concurrent second stream stays on backup;
    // first stream settles Completed -> Closed.
    ctx.mock.set(
        "primary",
        Behavior::sse_full("PRIMARY", 200, 5, 30, 0, 2000),
    );
    ctx.mock.set("backup", Behavior::sse("BACKUP"));
    insert_aggregate(
        &ctx.state,
        "ho-success",
        &[(ctx.primary, "hos-0"), (ctx.backup, "hos-1")],
        None,
    )
    .await;
    open_primary_past(&ctx.state, ctx.primary, "hos-0", 91);
    let backup_before_success = ctx.mock.hits("backup");
    let body1 = chat_body("ho-success", "HALF OPEN SUCCESS ONE", true);
    let resp1 = send_json(&ctx.app, "/v1/chat/completions", &body1, &[]).await;
    assert_eq!(resp1.status(), StatusCode::OK);
    let d1 = decision("ho-success").unwrap();
    assert_eq!(d1.reason, RouteDecisionReason::HalfOpenTrial);
    assert_eq!(d1.selected_index, Some(0));
    let mid = circuit_status(&ctx.state, ctx.primary, "hos-0");
    assert_eq!(mid.state, CircuitState::HalfOpen);
    assert_eq!(ctx.mock.hits("primary"), 1);

    let body2 = chat_body("ho-success", "HALF OPEN SUCCESS TWO", true);
    let resp2 = send_json(&ctx.app, "/v1/chat/completions", &body2, &[]).await;
    let (status2, raw2) = response_text(resp2).await;
    assert_eq!(status2, StatusCode::OK, "{raw2}");
    assert!(raw2.contains("BACKUP"), "{raw2}");
    let d2 = decision("ho-success").unwrap();
    assert_eq!(d2.reason, RouteDecisionReason::CircuitOpen);
    assert_eq!(d2.selected_index, Some(1));
    assert_eq!(
        ctx.mock.hits("primary"),
        1,
        "a live HalfOpen lease must block a second primary trial"
    );
    assert_eq!(ctx.mock.hits("backup"), backup_before_success + 1);

    let (status1, raw1) = response_text(resp1).await;
    assert_eq!(status1, StatusCode::OK, "{raw1}");
    assert!(raw1.contains("PRIMARY"), "{raw1}");
    let mut final_status = circuit_status(&ctx.state, ctx.primary, "hos-0");
    for _ in 0..50 {
        final_status = circuit_status(&ctx.state, ctx.primary, "hos-0");
        if final_status.state == CircuitState::Closed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(final_status.state, CircuitState::Closed, "{final_status:?}");
    assert_eq!(final_status.consecutive_opens, 0);

    ctx.mock.set("primary", Behavior::sse("PRIMARY"));
    let body3 = chat_body("ho-success", "HALF OPEN SUCCESS THREE", true);
    let resp3 = send_json(&ctx.app, "/v1/chat/completions", &body3, &[]).await;
    let (status3, raw3) = response_text(resp3).await;
    assert_eq!(status3, StatusCode::OK, "{raw3}");
    assert!(raw3.contains("PRIMARY"), "{raw3}");
    let d3 = decision("ho-success").unwrap();
    assert_eq!(d3.reason, RouteDecisionReason::Primary);
    assert_eq!(d3.selected_index, Some(0));
    assert_eq!(ctx.mock.hits("primary"), 2);

    // HalfOpen trial that completes with decode TPS below recovery threshold
    // reopens with an escalated 180s cooldown.
    ctx.mock.set(
        "primary",
        Behavior::sse_full("PRIMARY", 200, 12, 30, 0, 1200),
    );
    ctx.mock.set("backup", Behavior::sse("BACKUP"));
    insert_aggregate(
        &ctx.state,
        "ho-tps",
        &[(ctx.primary, "hot-0"), (ctx.backup, "hot-1")],
        None,
    )
    .await;
    open_primary_past(&ctx.state, ctx.primary, "hot-0", 91);
    let backup_before_tps = ctx.mock.hits("backup");
    let body = chat_body("ho-tps", "HALF OPEN TPS TRY", true);
    let resp = send_json(&ctx.app, "/v1/chat/completions", &body, &[]).await;
    let (status, raw) = response_text(resp).await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    assert!(raw.contains("PRIMARY"), "{raw}");
    let failed = circuit_status(&ctx.state, ctx.primary, "hot-0");
    assert_eq!(failed.state, CircuitState::Open, "{failed:?}");
    assert_eq!(failed.consecutive_opens, 2, "{failed:?}");
    assert!(
        failed.open_remaining_secs >= 170 && failed.open_remaining_secs <= 180,
        "{failed:?}"
    );
    assert_eq!(ctx.state.aggregate_router.lock().unwrap().get_active("ho-tps"), 0);

    let body2 = chat_body("ho-tps", "HALF OPEN TPS NEXT", true);
    let resp2 = send_json(&ctx.app, "/v1/chat/completions", &body2, &[]).await;
    let (status2, raw2) = response_text(resp2).await;
    assert_eq!(status2, StatusCode::OK, "{raw2}");
    assert!(raw2.contains("BACKUP"), "{raw2}");
    let d2 = decision("ho-tps").unwrap();
    assert_eq!(d2.reason, RouteDecisionReason::CircuitOpen);
    assert_eq!(d2.selected_index, Some(1));
    assert_eq!(ctx.mock.hits("backup"), backup_before_tps + 1);

    // HalfOpen trial timeout settles as failure with the same escalation.
    ctx.mock.set(
        "primary",
        Behavior::sse_full("PRIMARY", 200, 5, 30, 20_000, 0),
    );
    ctx.mock.set("backup", Behavior::sse("BACKUP"));
    insert_aggregate(
        &ctx.state,
        "ho-timeout",
        &[(ctx.primary, "hotmo-0"), (ctx.backup, "hotmo-1")],
        Some(1),
    )
    .await;
    open_primary_past(&ctx.state, ctx.primary, "hotmo-0", 91);
    let body = chat_body("ho-timeout", "HALF OPEN TIMEOUT TRY", true);
    let started = Instant::now();
    let before = (ctx.mock.hits("primary"), ctx.mock.hits("backup"));
    let resp = send_json(&ctx.app, "/v1/chat/completions", &body, &[]).await;
    let (status, raw) = response_text(resp).await;
    assert_eq!((ctx.mock.hits("primary"), ctx.mock.hits("backup")), (before.0 + 1, before.1));
    let elapsed = started.elapsed();
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{raw}");
    assert!(!raw.contains("BACKUP"), "{raw}");
    assert!(
        elapsed >= Duration::from_millis(800) && elapsed < Duration::from_secs(5),
        "elapsed={elapsed:?}"
    );
    let timed_out = circuit_status(&ctx.state, ctx.primary, "hotmo-0");
    assert_eq!(timed_out.state, CircuitState::Open, "{timed_out:?}");
    assert_eq!(timed_out.consecutive_opens, 2, "{timed_out:?}");
    assert!(
        timed_out.open_remaining_secs >= 170 && timed_out.open_remaining_secs <= 180,
        "{timed_out:?}"
    );
    assert_eq!(ctx.state.aggregate_router.lock().unwrap().get_active("ho-timeout"), 0);
    let d = decision("ho-timeout").unwrap();
    assert_eq!(d.reason, RouteDecisionReason::FirstTokenEscape);
}

#[tokio::test]
async fn first_frame_escape_three_ingresses_and_cold_prefix_grace() {
    let _guard = TEST_LOCK.lock().await;
    reset_globals();
    let ctx = setup().await;
    ctx.mock.set(
        "primary",
        Behavior::sse_full("PRIMARY", 200, 5, 30, 20_000, 0),
    );
    ctx.mock.set("backup", Behavior::sse("BACKUP"));

    insert_aggregate(
        &ctx.state,
        "esc-chat",
        &[(ctx.primary, "esc-chat-0"), (ctx.backup, "esc-chat-1")],
        None,
    )
    .await;
    insert_aggregate(
        &ctx.state,
        "esc-messages",
        &[(ctx.primary, "esc-msg-0"), (ctx.backup, "esc-msg-1")],
        None,
    )
    .await;
    insert_aggregate(
        &ctx.state,
        "esc-responses",
        &[(ctx.primary, "esc-resp-0"), (ctx.backup, "esc-resp-1")],
        None,
    )
    .await;
    insert_aggregate(
        &ctx.state,
        "esc-grace",
        &[(ctx.primary, "esc-grace-0"), (ctx.backup, "esc-grace-1")],
        Some(16),
    )
    .await;

    let app_chat = ctx.app.clone();
    let app_msg = ctx.app.clone();
    let app_resp = ctx.app.clone();
    let app_grace = ctx.app.clone();
    let chat = async move {
        let body = chat_body("esc-chat", "ESCAPE CHAT SMALL PROMPT", true);
        let resp = send_json(&app_chat, "/v1/chat/completions", &body, &[]).await;
        response_text(resp).await
    };
    let messages = async move {
        let body = messages_body("esc-messages", None, "ESCAPE MESSAGES SMALL PROMPT", true);
        let resp = send_json(&app_msg, "/v1/messages", &body, &[]).await;
        response_text(resp).await
    };
    let responses = async move {
        let body = responses_body(
            "esc-responses",
            None,
            "ESCAPE RESPONSES SMALL PROMPT",
            true,
        );
        let resp = send_json(&app_resp, "/v1/responses", &body, &[]).await;
        response_text(resp).await
    };
    let grace_prompt = format!("ESCAPE GRACE COLD PREFIX\n{}", "G".repeat(140_000));
    let grace = async move {
        let body = chat_body("esc-grace", &grace_prompt, true);
        let resp = send_json(&app_grace, "/v1/chat/completions", &body, &[]).await;
        response_text(resp).await
    };
    let started = Instant::now();
    let (r_chat, r_msg, r_resp, r_grace) =
        tokio::join!(chat, messages, responses, grace);
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_secs(15),
        "escape must actually wait for the budget, elapsed={elapsed:?}"
    );

    for (label, (status, raw)) in [
        ("esc-chat", r_chat),
        ("esc-messages", r_msg),
        ("esc-responses", r_resp),
        ("esc-grace", r_grace),
    ] {
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{label}: {raw}");
        assert!(!raw.contains("BACKUP"), "{label}: {raw}");
    }
    assert_eq!(ctx.mock.hits("primary"), 4);
    assert_eq!(ctx.mock.hits("backup"), 0);

    for (alias, model) in [
        ("esc-chat", "esc-chat-0"),
        ("esc-messages", "esc-msg-0"),
        ("esc-responses", "esc-resp-0"),
    ] {
        let d = decision(alias).unwrap_or_else(|| panic!("{alias} decision"));
        assert_eq!(d.reason, RouteDecisionReason::FirstTokenEscape, "{alias}");
        assert!(!d.reason_text.contains("切换到"));
        let wire = serde_json::to_value(&d).unwrap();
        assert_eq!(wire["dispatch_status"], "failed");
        assert_eq!(wire["actual_index"], 0);
        assert!(
            d.reason_text.contains("流式首帧超时"),
            "{alias}: {}",
            d.reason_text
        );
        let status = circuit_status(&ctx.state, ctx.primary, model);
        assert_eq!(status.state, CircuitState::Open, "{alias}: {status:?}");
        assert_eq!(status.consecutive_opens, 1, "{alias}: {status:?}");
        assert!(status.open_remaining_secs > 0, "{alias}: {status:?}");
        let router = ctx.state.aggregate_router.lock().unwrap();
        assert_eq!(router.get_active(alias), 0, "{alias}");
        let hist = router.candidate_history(alias, 2);
        assert_ne!(
            hist[0].last_status,
            Some(false),
            "{alias}: first-frame escape must not record a hard failure"
        );
        let entry = router.entries.get(alias).expect("entry after timeout");
        assert_eq!(entry.confirm_count, 0, "{alias}");
        assert_eq!(entry.pending_target, None, "{alias}");
    }

    // Cold-prefix grace: a 16s escape cap fires far before base+prefill, so the
    // circuit stays Closed and the timed-out request is not replayed.
    let d_grace = decision("esc-grace").unwrap();
    assert_eq!(d_grace.reason, RouteDecisionReason::FirstTokenEscape);
    assert!(d_grace.reason_text.contains("流式首帧超时"));
    let grace_status = circuit_status(&ctx.state, ctx.primary, "esc-grace-0");
    assert_eq!(
        grace_status.state,
        CircuitState::Closed,
        "cold-prefix grace must not open the circuit: {grace_status:?}"
    );
    assert_eq!(grace_status.consecutive_opens, 0);
    {
        let router = ctx.state.aggregate_router.lock().unwrap();
        assert_eq!(router.get_active("esc-grace"), 0);
        let hist = router.candidate_history("esc-grace", 2);
        assert_ne!(hist[0].last_status, Some(false));
        let entry = router.entries.get("esc-grace").expect("grace entry");
        assert_eq!(entry.confirm_count, 0);
        assert_eq!(entry.pending_target, None);
    }
}

#[tokio::test]
async fn non_stream_and_last_candidate_are_not_gated() {
    let _guard = TEST_LOCK.lock().await;
    reset_globals();
    let ctx = setup().await;

    // Last viable candidate: backup is in traffic cooldown, so has_later is
    // false and the slow primary stream must not be first-frame gated even
    // though the aggregate timeout is 2s.
    ctx.mock.set(
        "primary",
        Behavior::sse_full("PRIMARY", 200, 5, 30, 2500, 0),
    );
    ctx.mock.set("backup", Behavior::sse("BACKUP"));
    insert_aggregate(
        &ctx.state,
        "last-only",
        &[(ctx.primary, "last-m"), (ctx.backup, "last-m")],
        Some(2),
    )
    .await;
    sqlx::query(
        "INSERT INTO model_probe_suspensions (account_id, model, traffic_suspended_until) \
         VALUES (?, ?, ?)",
    )
    .bind(ctx.backup)
    .bind("last-m")
    .bind(now_ms() + 600_000)
    .execute(&ctx.state.pool)
    .await
    .unwrap();
    let body = chat_body("last-only", "LAST CANDIDATE STREAM PROMPT", true);
    let started = Instant::now();
    let resp = send_json(&ctx.app, "/v1/chat/completions", &body, &[]).await;
    let (status, raw) = response_text(resp).await;
    let elapsed = started.elapsed();
    assert_eq!(status, StatusCode::OK, "{raw}");
    assert!(raw.contains("PRIMARY"), "{raw}");
    assert!(
        elapsed >= Duration::from_millis(2200),
        "last candidate must not escape at the 2s timeout, elapsed={elapsed:?}"
    );
    assert_eq!(ctx.mock.hits("primary"), 1);
    assert_eq!(ctx.mock.hits("backup"), 0);
    let d = decision("last-only").unwrap();
    assert_eq!(serde_json::to_value(&d).unwrap()["dispatch_status"], "stream_completed");
    assert_eq!(d.reason, RouteDecisionReason::Primary);
    assert_eq!(d.selected_index, Some(0));
    let status = circuit_status(&ctx.state, ctx.primary, "last-m");
    assert_eq!(status.state, CircuitState::Closed);

    // Non-streaming never has a first-frame gate: headers are immediate and
    // body arrives after 2.5s while the alias timeout is 2s -> success.
    ctx.mock.set("primary", Behavior::json_delayed("PRIMARY", 2500));
    ctx.mock.set("backup", Behavior::json("BACKUP"));
    insert_aggregate(
        &ctx.state,
        "nonstream-nogate",
        &[(ctx.primary, "ns-m"), (ctx.backup, "ns-m")],
        Some(2),
    )
    .await;
    let body = chat_body("nonstream-nogate", "NONSTREAM NO GATE PROMPT", false);
    let started = Instant::now();
    let resp = send_json(&ctx.app, "/v1/chat/completions", &body, &[]).await;
    let (status, raw) = response_text(resp).await;
    let elapsed = started.elapsed();
    assert_eq!(status, StatusCode::OK, "{raw}");
    assert!(raw.contains("PRIMARY"), "{raw}");
    assert!(
        elapsed >= Duration::from_millis(2200),
        "non-stream body must be allowed past the 2s timeout, elapsed={elapsed:?}"
    );
    assert_eq!(ctx.mock.hits("backup"), 0);
    let d = decision("nonstream-nogate").unwrap();
    assert_eq!(d.reason, RouteDecisionReason::Primary);
    assert_eq!(d.selected_index, Some(0));
    let status = circuit_status(&ctx.state, ctx.primary, "ns-m");
    assert_eq!(status.state, CircuitState::Closed);
    let health = perf_global()
        .lock()
        .unwrap()
        .node_health(ctx.primary, "ns-m", Instant::now());
    assert!(
        health.fast_ttft.is_none(),
        "non-streaming success must not record TTFT samples: {health:?}"
    );
}

#[tokio::test]
async fn adaptive_quota_moves_only_the_exhausted_model_and_keeps_it_as_fallback() {
    let _guard = TEST_LOCK.lock().await;
    reset_globals();
    let ctx = setup().await;
    let balance = llmux_core::balance::chatgpt_result(&json!({
        "rate_limit":{"primary_window":{"used_percent":99.5}},
        "additional_rate_limits":[{"limit_name":"limited", "rate_limit":{"primary_window":{"used_percent":100}}}]
    }));
    sqlx::query("UPDATE accounts SET balance_provider='codex', limits_cache=?, limits_cache_updated_at=datetime('now') WHERE id=?")
        .bind(balance.to_string()).bind(ctx.primary).execute(&ctx.state.pool).await.unwrap();
    for (alias, model, expected) in [("quota-low", "limited", "BACKUP"), ("quota-ok", "other", "PRIMARY"), ("quota-retry", "limited", "PRIMARY")] {
        if alias == "quota-retry" { ctx.mock.set("backup", Behavior::Status(503)); }
        insert_aggregate(&ctx.state, alias, &[(ctx.primary, model), (ctx.backup, model)], None).await;
        let resp = send_json(&ctx.app, "/v1/chat/completions", &chat_body(alias, "quota check", false), &[]).await;
        let (status, raw) = response_text(resp).await;
        assert_eq!(status, StatusCode::OK, "{raw}");
        assert!(raw.contains(expected), "{alias}: {raw}");
        if alias == "quota-retry" {
            let d = serde_json::to_value(decision(alias).unwrap()).unwrap();
            assert_eq!(d["planned_index"], 1);
            assert_eq!(d["actual_index"], 0);
            assert_eq!(d["dispatch_status"], "response");
        }
        if alias == "quota-low" {
            assert_eq!(ctx.mock.hits("primary"), 0);
            let d = serde_json::to_value(decision(alias).unwrap()).unwrap();
            assert_eq!(d["reason"], "quota_preference");
            assert_eq!(d["candidates"][0]["quota"], "model_exhausted");
            assert_eq!(d["candidates"][1]["quota"], "unknown");
        }
    }
    assert_eq!(ctx.mock.hits("backup"), 2);
    assert_eq!(ctx.mock.hits("primary"), 2);
}
