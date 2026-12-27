//! Cross-layer contract: aggregate streaming must not promote a candidate on
//! HTTP 200 before the stream reaches a real successful terminal frame.
//!
//! Candidate 0 rejects every request with HTTP 400. Candidate 1 answers HTTP
//! 200 with a partial stream followed by `response.failed`. Three requests
//! exercise the full retry path; neither candidate has a successful terminal
//! stream, so aggregate `active_idx` must remain 0.

use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio_stream::wrappers::ReceiverStream;

const FAILURE_MESSAGE: &str = "stream failed after partial output";
const AGGREGATE_ALIAS: &str = "stream-failure-agg";

async fn spawn_upstream(completed: bool) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = axum::Router::new().route(
        "/responses",
        axum::routing::post(move |Json(body): Json<Value>| async move {
            match body["model"].as_str() {
                Some("candidate-v0") => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({"error": {"code":"server_is_overloaded", "message": "candidate v0 rejected"}})),
                )
                    .into_response(),
                Some("candidate-v1") => {
                    let sse = if completed {
                        concat!(
                            "event: response.created\n",
                            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"status\":\"in_progress\",\"output\":[]}}\n\n",
                            "event: response.output_text.delta\n",
                            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
                            "event: response.completed\n",
                            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"partial\"}]}],\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
                        )
                        .to_string()
                    } else {
                        format!(
                            concat!(
                                "event: response.created\n",
                                "data: {{\"type\":\"response.created\",\"response\":{{\"id\":\"resp_1\",\"status\":\"in_progress\",\"output\":[]}}}}\n\n",
                                "event: response.output_text.delta\n",
                                "data: {{\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}}\n\n",
                                "event: response.failed\n",
                                "data: {{\"type\":\"response.failed\",\"response\":{{\"id\":\"resp_1\",\"status\":\"failed\",\"error\":{{\"code\":\"server_is_overloaded\",\"message\":\"{}\"}}}}}}\n\n",
                            ),
                            FAILURE_MESSAGE
                        )
                    };
                    (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        sse,
                    )
                        .into_response()
                }
                other => (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": {"message": format!("unexpected model {other:?}")}})),
                )
                    .into_response(),
            }
        }),
    );
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://{addr}")
}

async fn login(app: axum::Router) -> String {
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"username": "admin", "password": "admin"}).to_string(),
        ))
        .unwrap();
    let resp = llmux_server::test_request(app, req).await;
    for val in resp.headers().get_all(header::SET_COOKIE) {
        if let Ok(s) = val.to_str() {
            if let Some(tok) = s.split(';').next() {
                if tok.starts_with("llmux_session=") {
                    return tok.to_string();
                }
            }
        }
    }
    panic!("login did not set llmux_session");
}

async fn api_post(app: axum::Router, cookie: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::COOKIE, cookie)
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = llmux_server::test_request(app, req).await;
    let status = resp.status();
    let raw = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&raw).unwrap_or(Value::Null))
}

async fn post_stream(app: axum::Router, cookie: &str, uri: &str, body: Value) -> (StatusCode, String) {
    let req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, "Bearer sk-stream-test")
        .header(header::COOKIE, cookie)
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = llmux_server::test_request(app, req).await;
    let status = resp.status();
    let raw = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8_lossy(&raw).to_string())
}

async fn active_idx(state: &llmux_server::AppState) -> i64 {
    sqlx::query_scalar("SELECT active_idx FROM aggregate_aliases WHERE alias = ?")
        .bind(AGGREGATE_ALIAS)
        .fetch_one(&state.pool)
        .await
        .unwrap()
}

async fn setup_aggregate(upstream: String) -> (axum::Router, String, llmux_server::AppState) {
    setup_with_state(upstream, llmux_server::test_state().await).await
}

async fn setup_with_state(upstream: String, state: llmux_server::AppState) -> (axum::Router, String, llmux_server::AppState) {
    let app = llmux_server::app(state.clone());
    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, ?)")
        .bind("stream-outcome")
        .bind("sk-stream-test")
        .bind("*")
        .execute(&state.pool)
        .await
        .unwrap();
    let cookie = login(app.clone()).await;

    let (status, created) = api_post(
        app.clone(),
        &cookie,
        "/api/accounts",
        json!({
            "alias": "stream-outcome-upstream",
            "provider_id": "openai",
            "api_key": "sk-upstream",
            "responses_endpoint": upstream,
            "default_protocol": "responses",
            "skip_validation": true,
        }),
    )
    .await;
    assert!(status.is_success(), "create account failed: {status} {created}");
    let account_id = created["id"].as_i64().expect("account id");

    let (status, created) = api_post(
        app.clone(),
        &cookie,
        "/api/aggregate-aliases",
        json!({
            "alias": AGGREGATE_ALIAS,
            "upstream_api": "responses",
            "interval_secs": 300,
            "candidates": [
                {"account_id": account_id, "model": "candidate-v0"},
                {"account_id": account_id, "model": "candidate-v1"},
            ],
        }),
    )
    .await;
    assert!(status.is_success(), "create aggregate failed: {status} {created}");
    assert_eq!(active_idx(&state).await, 0);
    assert_eq!(
        state.aggregate_router.lock().unwrap().get_active(AGGREGATE_ALIAS),
        0
    );
    (app, cookie, state)
}

/// Candidate 1 sends a partial chunk and then keeps the HTTP 200 stream open
/// forever. A client that disconnects after seeing the chunk must not count as
/// either a candidate success or a candidate failure.
async fn spawn_hanging_sse_upstream() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = axum::Router::new().route(
        "/responses",
        axum::routing::post(|Json(body): Json<Value>| async move {
            match body["model"].as_str() {
                Some("candidate-v0") => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({"error": {"code":"server_is_overloaded", "message": "candidate v0 rejected"}})),
                )
                    .into_response(),
                Some("candidate-v1") => {
                    let (tx, rx) = tokio::sync::mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(4);
                    tx.send(Ok(axum::body::Bytes::from_static(
                        concat!(
                            "event: response.created\n",
                            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_hang\",\"status\":\"in_progress\",\"output\":[]}}\n\n",
                            "event: response.output_text.delta\n",
                            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
                        )
                        .as_bytes(),
                    )))
                    .await
                    .ok();
                    tokio::spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_secs(120)).await;
                        drop(tx);
                    });
                    axum::response::Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "text/event-stream")
                        .body(Body::from_stream(ReceiverStream::new(rx)))
                        .unwrap()
                        .into_response()
                }
                other => (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": {"message": format!("unexpected model {other:?}")}})),
                )
                    .into_response(),
            }
        }),
    );
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://{addr}")
}

async fn messages_request() -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri("/v1/messages")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, "Bearer sk-stream-test")
        .body(Body::from(
            json!({
                "model": AGGREGATE_ALIAS,
                "max_tokens": 16,
                "stream": true,
                "messages": [{"role": "user", "content": "hi"}],
            })
            .to_string(),
        ))
        .unwrap()
}

/// A WAL writer holds the database across the terminal event, not setup or dispatch.
#[tokio::test]
async fn stream_settles_once_after_write_lock_and_next_request_recovers() {
    use std::time::Duration;
    use tokio::time::timeout;
    use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode};

    let path = std::env::temp_dir().join(format!("llmux-{}.db", uuid::Uuid::new_v4()));
    let options = SqliteConnectOptions::new().filename(path).create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal).busy_timeout(Duration::from_millis(25));
    let mut state = llmux_server::test_state().await;
    state.pool = sqlx::SqlitePool::connect_with(options).await.unwrap();
    llmux_core::db::init_db(&state.pool).await.unwrap();
    let (calls, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = axum::Router::new().route("/responses", axum::routing::post(move |Json(body): Json<Value>| {
        let calls = calls.clone();
        async move {
            let (tx, rx) = tokio::sync::mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(2);
            tx.send(Ok(axum::body::Bytes::from_static(b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hello\"}\n\n"))).await.unwrap();
            if body.to_string().contains("lock-contract-") {
                calls.send(tx).unwrap();
            }
            axum::response::Response::builder().header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from_stream(ReceiverStream::new(rx))).unwrap()
        }
    }));
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let (app, _, state) = setup_with_state(format!("http://{addr}"), state).await;
    let rows = || sqlx::query_as::<_, (i64, i64, i64)>(
        "SELECT success,input_tokens,output_tokens FROM usage_logs WHERE aggregate_alias=? AND is_test=0 ORDER BY id"
    ).bind(AGGREGATE_ALIAS).fetch_all(&state.pool);
    let mut expected = vec![];
    for tokens in [7, 11] {
        let mut req = messages_request().await;
        *req.body_mut() = Body::from(json!({"model":AGGREGATE_ALIAS,"max_tokens":16,"stream":true,
            "messages":[{"role":"user","content":format!("lock-contract-{tokens}")}]}).to_string());
        let response = tokio::spawn(llmux_server::test_request(app.clone(), req));
        let tx = timeout(Duration::from_secs(10), requests.recv()).await.unwrap().unwrap();
        let lock = if tokens == 7 { Some(state.pool.begin_with("BEGIN IMMEDIATE").await.unwrap()) } else { None };
        let event = json!({"type":"response.completed","response":{"id":"r","status":"completed",
            "output":[],"usage":{"input_tokens":tokens,"output_tokens":1}}});
        tx.send(Ok(format!("event: response.completed\ndata: {event}\n\n").into())).await.unwrap();
        drop(tx);
        timeout(Duration::from_secs(3), async {
            let response = response.await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let mut stream = response.into_body().into_data_stream();
            let mut text = String::new();
            while let Some(chunk) = stream.next().await {
                text.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
                if text.contains("message_stop") { break; }
            }
            assert!(text.contains("message_stop"), "{text}");
        }).await.expect("terminal event blocked by SQLite writer");
        if let Some(lock) = lock {
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert!(rows().await.unwrap().is_empty());
            lock.rollback().await.unwrap();
        }
        expected.push((1, tokens, 1));
        timeout(Duration::from_secs(5), async {
            loop {
                let actual = rows().await.unwrap();
                if actual.len() >= expected.len() { assert_eq!(actual, expected); break; }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.expect("usage did not settle after writer released");
        assert!(requests.try_recv().is_err(), "upstream replay");
    }
    server.abort();
}

/// Full HTTP path: Anthropic Messages ingress → aggregate candidate 0 (400) →
/// candidate 1 (200 SSE partial + `response.failed`) → Anthropic SSE output.
#[tokio::test]
async fn aggregate_stream_failure_after_http_200_never_promotes_candidate() {
    let upstream = spawn_upstream(false).await;
    let (app, cookie, state) = setup_aggregate(upstream).await;

    for attempt in 1..=3 {
        let (status, raw) = post_stream(
            app.clone(),
            &cookie,
            "/v1/messages",
            json!({
                "model": AGGREGATE_ALIAS,
                "max_tokens": 16,
                "stream": true,
                "messages": [{"role": "user", "content": "hi"}],
            }),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "attempt {attempt}: HTTP headers were committed by the failing stream\nraw={raw}"
        );
        assert!(
            raw.contains("partial"),
            "attempt {attempt}: partial output must still reach the client\nraw={raw}"
        );
        assert!(
            raw.contains("event: error"),
            "attempt {attempt}: response.failed must surface as an error event\nraw={raw}"
        );
        assert!(
            !raw.contains("\"stop_reason\":\"end_turn\""),
            "attempt {attempt}: failed stream must not synthesize a successful end_turn\nraw={raw}"
        );
        assert_eq!(
            active_idx(&state).await,
            0,
            "attempt {attempt}: failed streams must not persist an active migration"
        );
        assert_eq!(
            state.aggregate_router.lock().unwrap().get_active(AGGREGATE_ALIAS),
            0,
            "attempt {attempt}: failed streams must not move in-memory active"
        );
    }
}

/// Successful terminal (`response.completed`) still advances after the third
/// confirmation, proving the deferred tracker preserves normal promotion.
#[tokio::test]
async fn aggregate_stream_success_promotes_only_after_third_terminal_completion() {
    let upstream = spawn_upstream(true).await;
    let (app, cookie, state) = setup_aggregate(upstream).await;

    for attempt in 1..=3 {
        let (status, raw) = post_stream(
            app.clone(),
            &cookie,
            "/v1/messages",
            json!({
                "model": AGGREGATE_ALIAS,
                "max_tokens": 16,
                "stream": true,
                "messages": [{"role": "user", "content": "hi"}],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "attempt {attempt}: raw={raw}");
        assert!(raw.contains("partial"), "attempt {attempt}: raw={raw}");
        assert!(raw.contains("message_stop"), "attempt {attempt}: raw={raw}");
        let expected: usize = if attempt == 3 { 1 } else { 0 };
        assert_eq!(
            active_idx(&state).await,
            expected as i64,
            "attempt {attempt}: DB active migration"
        );
        assert_eq!(
            state.aggregate_router.lock().unwrap().get_active(AGGREGATE_ALIAS),
            expected,
            "attempt {attempt}: in-memory active migration"
        );
    }
}

/// Dropping the downstream stream after partial output must be classified as
/// cancellation: three cancelled requests cannot promote the candidate.
#[tokio::test]
async fn downstream_cancellation_does_not_promote_or_penalize_candidate() {
    let upstream = spawn_hanging_sse_upstream().await;
    let (app, _cookie, state) = setup_aggregate(upstream).await;

    for attempt in 1..=3 {
        let resp = llmux_server::test_request(app.clone(), messages_request().await).await;
        assert_eq!(resp.status(), StatusCode::OK, "attempt {attempt}");
        let mut frames = resp.into_body().into_data_stream();
        let first = tokio::time::timeout(std::time::Duration::from_secs(5), frames.next())
            .await
            .expect("first downstream frame before timeout")
            .expect("stream yielded at least one frame")
            .expect("frame read succeeded");
        assert!(
            String::from_utf8_lossy(&first).contains("event: message_start"),
            "attempt {attempt}: expected Anthropic SSE start, got {:?}",
            String::from_utf8_lossy(&first)
        );
        drop(frames);
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        assert_eq!(
            active_idx(&state).await,
            0,
            "attempt {attempt}: cancelled stream must not persist active migration"
        );
        assert_eq!(
            state.aggregate_router.lock().unwrap().get_active(AGGREGATE_ALIAS),
            0,
            "attempt {attempt}: cancelled stream must not move in-memory active"
        );
    }
}

/// Local resource/cancellation entry point: run with
/// cargo test --frozen -p llmux-server --test aggregate_stream_failure_contract mixed_slow
/// For peak RSS use /usr/bin/time -v on that command in an otherwise idle session.
#[tokio::test]
async fn mixed_slow_and_short_streams_release_cancelled_upstreams_without_replay() {
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
    use std::time::Duration;

    for concurrency in [2usize, 8] {
        let started = Arc::new(AtomicUsize::new(0));
        let released = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = axum::Router::new().route("/responses", axum::routing::post({
            let started = started.clone();
            let released = released.clone();
            move |Json(body): Json<Value>| {
                let started = started.clone();
                let released = released.clone();
                async move {
                    let payload = body.to_string();
                    let slow = payload.contains("slow-request");
                    let tokens = (1..=concurrency).find(|i| payload.contains(&format!("short-request-{i}!")));
                    if slow || tokens.is_some() {
                        started.fetch_add(1, Ordering::SeqCst);
                    }
                    let (tx, rx) = tokio::sync::mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(2);
                    tx.send(Ok(axum::body::Bytes::from_static(concat!(
                        "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r\",\"status\":\"in_progress\",\"output\":[]}}\n\n",
                        "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hello\"}\n\n",
                    ).as_bytes()))).await.unwrap();
                    tokio::spawn(async move {
                        if slow {
                            tx.closed().await;
                            released.fetch_add(1, Ordering::SeqCst);
                        } else {
                            let event = json!({"type":"response.completed","response":{
                                "id":"r","status":"completed","output":[{"type":"message","role":"assistant",
                                "content":[{"type":"output_text","text":"hello"}]}],
                                "usage":{"input_tokens":tokens.unwrap_or(0),"output_tokens":1}}});
                            let _ = tx.send(Ok(format!("event: response.completed\ndata: {event}\n\n").into())).await;
                        }
                    });
                    axum::response::Response::builder().header(header::CONTENT_TYPE, "text/event-stream")
                        .body(Body::from_stream(ReceiverStream::new(rx))).unwrap().into_response()
                }
            }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let (app, _, state) = setup_aggregate(format!("http://{addr}")).await;
        started.store(0, Ordering::SeqCst); // Exclude setup validation probes.
        let mut slow_streams = Vec::new();
        for _ in 0..concurrency {
            let req = Request::builder().method(Method::POST).uri("/v1/messages")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, "Bearer sk-stream-test")
                .body(Body::from(json!({"model": AGGREGATE_ALIAS, "max_tokens": 16, "stream": true,
                    "messages": [{"role": "user", "content": "slow-request"}]}).to_string())).unwrap();
            let response = llmux_server::test_request(app.clone(), req).await;
            assert_eq!(response.status(), StatusCode::OK);
            let mut stream = response.into_body().into_data_stream();
            tokio::time::timeout(Duration::from_secs(5), stream.next()).await.unwrap().unwrap().unwrap();
            slow_streams.push(stream);
        }
        let mut short = tokio::task::JoinSet::new();
        for i in 1..=concurrency {
            let app = app.clone();
            short.spawn(async move {
                let req = Request::builder().method(Method::POST).uri("/v1/messages")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, "Bearer sk-stream-test")
                    .body(Body::from(json!({"model": AGGREGATE_ALIAS, "max_tokens": 16, "stream": true,
                        "messages": [{"role": "user", "content": format!("short-request-{i}!")}]}).to_string())).unwrap();
                let response = llmux_server::test_request(app, req).await;
                assert_eq!(response.status(), StatusCode::OK);
                let raw = to_bytes(response.into_body(), usize::MAX).await.unwrap();
                let text = String::from_utf8(raw.to_vec()).unwrap();
                assert!(text.contains("hello") && text.contains("message_stop"), "{text}");
            });
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(result) = short.join_next().await { result.unwrap(); }
        }).await.expect("short streams blocked by slow streams");
        drop(slow_streams);
        tokio::time::timeout(Duration::from_secs(5), async {
            while released.load(Ordering::SeqCst) != concurrency { tokio::task::yield_now().await; }
        }).await.expect("cancelled upstream streams not released");
        // Distinct usage per short request catches a missing row masked by a duplicate.
        let expected: Vec<_> = (1..=concurrency as i64).map(|i| (1_i64, i, 1_i64)).collect();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let actual: Vec<(i64, i64, i64)> = sqlx::query_as(
                    "SELECT success,input_tokens,output_tokens FROM usage_logs \
                     WHERE aggregate_alias=? AND is_test=0 ORDER BY input_tokens"
                ).bind(AGGREGATE_ALIAS).fetch_all(&state.pool).await.unwrap();
                if actual.len() >= concurrency {
                    assert_eq!(actual, expected);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.expect("short stream usage did not settle");
        assert_eq!(started.load(Ordering::SeqCst), 2 * concurrency, "candidate replay");
        server.abort();
    }
}
