//! HTTP 200 也可能是**失败的回合**。
//!
//! codex 私有后端对容量错误就是这么报的：
//! `200 {"status":"failed","error":{"code":"server_is_overloaded",...}}`。
//! 修复前 llmux 只看状态行：
//!   * Anthropic / Chat 入口把它转成 `content: []` + `end_turn` 的「成功」空回复；
//!   * `usage_logs` 记 `success=1`；
//!   * 聚合路由还会给这个候选记一次成功。
//!
//! 现在三个非流式 Responses 上游分支都必须把这种 body 当失败：试下一个账户，
//! 耗尽后把上游原话报成 502。流式入口由各自的 converter / 记账处理
//! （`response.failed` 必须落成 `upstream failed: <原因>`，不是 `truncated`）。

use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use serde_json::{json, Value};

const FAILURE_CODE: &str = "server_is_overloaded";
const FAILURE_MESSAGE: &str = "Our servers are currently overloaded. Please try again later.";

/// 只有备用模型成功；其余模型按协议返回 HTTP 200 错误体。
async fn spawn_failed_body_upstream() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = axum::Router::new().fallback(|uri: axum::http::Uri, axum::Json(body): axum::Json<Value>| async move {
        axum::Json(if body["model"] == "backup" {
            json!({"error":null,"choices":[{"message":{"role":"assistant","content":"backup succeeded"},"finish_reason":"stop"}]})
        } else if uri.path().ends_with("/messages") {
            json!({"type":"error","error":{"type":"overloaded_error","message":FAILURE_MESSAGE}})
        } else if uri.path().ends_with("/chat/completions") {
            json!({"error":{"code":FAILURE_CODE,"message":FAILURE_MESSAGE}})
        } else {
            json!({"object":"response","status":"failed","error":{"code":FAILURE_CODE,"message":FAILURE_MESSAGE}})
        })
    });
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

async fn call(app: axum::Router, cookie: &str, method: Method, path: &str, body: Value) -> (StatusCode, String) {
    let req = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, "Bearer sk-failed-body")
        .header(header::COOKIE, cookie)
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = llmux_server::test_request(app, req).await;
    let status = resp.status();
    let raw = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8_lossy(&raw).to_string())
}

/// 建账户 + 一条普通别名，返回 (app, cookie, account_id)。
async fn setup_ordinary(upstream: &str, multi: bool) -> (axum::Router, String, i64, sqlx::SqlitePool) {
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, ?)")
        .bind("failed-body")
        .bind("sk-failed-body")
        .bind("*")
        .execute(&state.pool)
        .await
        .unwrap();
    let cookie = login(app.clone()).await;

    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/accounts")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::COOKIE, &cookie)
        .body(Body::from(
            json!({
                "alias": "codex-upstream",
                "provider_id": "openai",
                "api_key": "sk-upstream",
                "base_url": multi.then_some(upstream),
                "responses_endpoint": upstream,
                "chat_endpoint": multi.then_some(upstream),
                "messages_endpoint": multi.then_some(upstream),
                "default_protocol": "responses",
                "skip_validation": true,
            })
            .to_string(),
        ))
        .unwrap();
    let resp = llmux_server::test_request(app.clone(), req).await;
    let status = resp.status();
    let raw = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    assert!(status.is_success(), "create account failed: {status}\n{}", String::from_utf8_lossy(&raw));
    let created: Value = serde_json::from_slice(&raw).unwrap();
    let id = created["id"].as_i64().expect("account id");

    sqlx::query(
        "INSERT INTO model_aliases (alias, target_model, provider_id, account_ids, upstream_api) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind("astra")
    .bind("gpt-6.2-astra")
    .bind("")
    .bind(format!("[{id}]"))
    .bind("responses")
    .execute(&state.pool)
    .await
    .unwrap();

    (app, cookie, id, state.pool)
}

async fn setup_aggregate(upstream: &str) -> (axum::Router, String, sqlx::SqlitePool, i64) {
    let (app, cookie, id, pool) = setup_ordinary(upstream, false).await;
    // 直接走管理 API 建聚合别名（与生产同一条校验路径）。
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/aggregate-aliases")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::COOKIE, &cookie)
        .body(Body::from(
            json!({
                "alias": "astra-agg",
                "upstream_api": "responses",
                "interval_secs": 300,
                "candidates": [{"account_id": id, "model": "first"}, {"account_id": id, "model": "gpt-6.2-astra"}],
            })
            .to_string(),
        ))
        .unwrap();
    let resp = llmux_server::test_request(app.clone(), req).await;
    let status = resp.status();
    let raw = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    assert!(
        status.is_success(),
        "create aggregate alias failed: {status}\n{}",
        String::from_utf8_lossy(&raw)
    );
    (app, cookie, pool, id)
}

fn assert_failure_passthrough(label: &str, status: StatusCode, raw: &str) {
    assert_eq!(
        status,
        StatusCode::BAD_GATEWAY,
        "{label}: 上游 HTTP 200 + 失败 body 必须变成 502，不能是空成功\nraw={raw}"
    );
    assert!(
        raw.contains(FAILURE_CODE) || raw.contains(FAILURE_MESSAGE),
        "{label}: 必须把上游真实原因报出来\nraw={raw}"
    );
}

/// 普通别名（单账户 dispatcher / `Back::ChatFromResponses` + `MessagesFromResponses`）。
#[tokio::test]
async fn failed_body_from_responses_upstream_is_an_error_not_an_empty_success() {
    let upstream = spawn_failed_body_upstream().await;
    let (app, cookie, _, _) = setup_ordinary(&upstream, false).await;

    for (path, body) in [
        (
            "/v1/chat/completions",
            json!({"model": "astra", "messages": [{"role": "user", "content": "hi"}], "stream": false}),
        ),
        (
            "/v1/messages",
            json!({"model": "astra", "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]}),
        ),
        (
            "/v1/responses",
            json!({"model": "astra", "input": "hi", "stream": false}),
        ),
    ] {
        let (status, raw) = call(app.clone(), &cookie, Method::POST, path, body).await;
        assert_failure_passthrough(path, status, &raw);
    }
}

/// 聚合别名（aggregate dispatcher）：必须记候选失败并继续，耗尽后同样报上游原话。
#[tokio::test]
async fn aggregate_candidate_with_failed_body_is_marked_failed() {
    let upstream = spawn_failed_body_upstream().await;
    let (app, cookie, pool, id) = setup_aggregate(&upstream).await;

    for (path, body) in [
        (
            "/v1/chat/completions",
            json!({"model": "astra-agg", "messages": [{"role": "user", "content": "hi"}], "stream": false}),
        ),
        (
            "/v1/messages",
            json!({"model": "astra-agg", "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]}),
        ),
    ] {
        let (status, raw) = call(app.clone(), &cookie, Method::POST, path, body).await;
        assert_failure_passthrough(path, status, &raw);
    }

    let rows = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let rows = sqlx::query_as::<_, (i64, String, i64)>(
                "SELECT account_id, model, candidate_idx FROM usage_logs WHERE aggregate_alias='astra-agg' AND success=0"
            ).fetch_all(&pool).await.unwrap();
            if rows.len() >= 2 { break rows; }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    assert_eq!(rows, vec![(id, "gpt-6.2-astra".to_owned(), 1); 2]);
}

#[tokio::test]
async fn chat_and_messages_errors_cannot_be_converted_to_success() {
    let upstream = spawn_failed_body_upstream().await;
    let (app, cookie, id, pool) = setup_ordinary(&upstream, true).await;
    let mut failures = Vec::new();
    for protocol in ["chat", "messages"] {
        sqlx::query("UPDATE accounts SET messages_endpoint=?, responses_endpoint=NULL WHERE id=?")
            .bind((protocol == "messages").then_some(&upstream)).bind(id).execute(&pool).await.unwrap();
        let ordinary = format!("ordinary-{protocol}");
        let aggregate = format!("aggregate-{protocol}");
        sqlx::query("INSERT INTO model_aliases(alias,target_model,provider_id,account_ids,upstream_api) VALUES (?, 'mock', '', ?, ?)")
            .bind(&ordinary).bind(json!([id]).to_string()).bind(protocol).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO aggregate_aliases(alias,candidates,upstream_api) VALUES (?,?,?)")
            .bind(&aggregate).bind(json!([{"account_id":id,"model":"mock"}]).to_string()).bind(protocol).execute(&pool).await.unwrap();
        for alias in [ordinary, aggregate] {
            let (status, raw) = call(app.clone(), &cookie, Method::POST, "/v1/messages",
                json!({"model":alias,"max_tokens":16,"messages":[{"role":"user","content":"hi"}]})).await;
            if status != StatusCode::BAD_GATEWAY || !raw.contains(FAILURE_MESSAGE) {
                failures.push(format!("{alias}: {status} {raw}"));
            }
        }
    }
    sqlx::query("UPDATE accounts SET messages_endpoint=NULL WHERE id=?").bind(id).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO aggregate_aliases(alias,candidates,upstream_api) VALUES ('with-backup',?,'chat')")
        .bind(json!([{"account_id":id,"model":"mock"},{"account_id":id,"model":"backup"}]).to_string())
        .execute(&pool).await.unwrap();
    let (status, raw) = call(app, &cookie, Method::POST, "/v1/messages",
        json!({"model":"with-backup","max_tokens":16,"messages":[{"role":"user","content":"hi"}]})).await;
    if status != StatusCode::OK || !raw.contains("backup succeeded") {
        failures.push(format!("fallback: {status} {raw}"));
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[tokio::test]
async fn automatic_protocol_retry_requires_definite_rejection() {
    let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = axum::Router::new().fallback(move |uri: axum::http::Uri, axum::Json(body): axum::Json<Value>| {
        let seen = seen.clone();
        async move {
            let model = body["model"].as_str().unwrap().to_string();
            seen.lock().unwrap().push((model.clone(),uri.path().to_string()));
            if model == "backup" || uri.path().ends_with("/chat/completions") {
                return (StatusCode::OK, axum::Json(json!({"choices":[{"message":{"role":"assistant","content":"converted"},"finish_reason":"stop"}]})));
            }
            let mut result = json!({"error":{"code":"ModelProtocolUnsupported","message":"not available"}});
            let status = match model.as_str() {
                "charged" => { result["usage"] = json!({"input_tokens":17,"output_tokens":2}); StatusCode::BAD_REQUEST },
                "ambiguous" => StatusCode::BAD_GATEWAY,
                "shell" => { result = json!({}); StatusCode::OK },
                "unknown" => StatusCode::OK,
                _ => StatusCode::BAD_REQUEST,
            };
            (status,axum::Json(result))
        }
    });
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap(); });
    let (app, cookie, id, pool) = setup_ordinary(&format!("http://{addr}"), true).await;
    for model in ["charged", "ambiguous", "unknown", "shell", "definite"] {
        let alias = format!("auto-{model}");
        sqlx::query("INSERT INTO aggregate_aliases(alias,candidates,upstream_api) VALUES (?,?,'messages')")
            .bind(&alias).bind(json!([{"account_id":id,"model":model},{"account_id":id,"model":"backup"}]).to_string())
            .execute(&pool).await.unwrap();
        for n in 0..2 {
            calls.lock().unwrap().clear();
            let (status, raw) = call(app.clone(), &cookie, Method::POST, "/v1/messages",
                json!({"model":alias,"max_tokens":16,"messages":[{"role":"user","content":"hi"}]})).await;
            let observed = calls.lock().unwrap().clone();
            assert!(observed.iter().all(|(m,_)| m == model),"{observed:?}");
            if model == "definite" {
                assert_eq!(status,StatusCode::OK,"{raw}");
                assert!(raw.contains("converted"));
                assert_eq!(observed.len(), 2-n,"{observed:?}");
                assert!(observed.last().unwrap().1.ends_with("/chat/completions"));
            } else {
                assert!(!status.is_success(),"{raw}");
                assert_eq!(observed.len(),1,"{observed:?}");
            }
        }
    }
    let rows = sqlx::query_as::<_, (i64, String, i64, i64, String)>(
        "SELECT account_id,model,input_tokens,output_tokens,protocol_path FROM usage_logs WHERE aggregate_alias='auto-charged' AND success=0 AND candidate_idx=0"
    ).fetch_all(&pool).await.unwrap();
    assert_eq!(rows, vec![(id, "charged".into(), 17, 2, "Messages → Messages".into()); 2]);
}
