use axum::body::Body;
use http::{header, Method, Request, StatusCode};
use serde_json::{json, Value};

fn extract_session_cookie(response: &axum::response::Response) -> Option<String> {
    for val in response.headers().get_all(header::SET_COOKIE) {
        if let Ok(s) = val.to_str() {
            if s.starts_with("llmux_session=") {
                let token = s.split(';').next().unwrap_or("").trim().to_string();
                if !token.is_empty() {
                    return Some(token);
                }
            }
        }
    }
    None
}

async fn login_and_get_cookie(app: &axum::Router, _state: &llmux_server::app::AppState) -> Option<String> {
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::json!({"username":"admin","password":"admin"}).to_string()))
        .unwrap();
    let resp = llmux_server::test_request(app.clone(), req).await;
    extract_session_cookie(&resp)
}

async fn request_json(method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    // auto-authenticate for /api/* (except login/health/v1)
    let needs_auth = path.starts_with("/api/") && !path.starts_with("/api/auth/login") && !path.starts_with("/api/health");
    let cookie = if needs_auth { login_and_get_cookie(&app, &state).await } else { None };
    let mut builder = Request::builder().method(method.clone()).uri(path);
    if body.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    if let Some(c) = cookie {
        builder = builder.header(header::COOKIE, c);
    }
    let request = builder
        .body(match body {
            Some(value) => Body::from(value.to_string()),
            None => Body::empty(),
        })
        .unwrap();

    let response = llmux_server::test_request(app, request).await;
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn request_text(method: Method, path: &str) -> (StatusCode, String, Option<String>) {
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state);
    let request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .unwrap();
    let response = llmux_server::test_request(app, request).await;
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    (status, text, content_type)
}

#[tokio::test]
async fn api_read_routes_match_gateway_empty_placeholder_shapes() {
    let cases = [
        ("/api/health", json!([])),
        ("/api/settings", json!({})),
        (
            "/api/export",
            json!({"version": 1, "accounts": [], "aliases": [], "keys": [], "settings": []}),
        ),
        ("/api/accounts", json!([])),
        ("/api/keys", json!([])),
        // /api/models/available returns { data, stale, cached_at } — check shape below
        ("/api/models/available", json!({"data": []})),
        ("/api/models/aliases", json!([])),
        ("/api/models/health", json!([])),
        (
            "/api/models/test-queue/status",
            // scope 标识队列由哪个拨测入口发起，前端据此把进度归到对应按钮
            json!({"isRunning": false, "total": 0, "current": 0, "progress": 0, "scope": ""}),
        ),
        (
            "/api/activity",
            json!({"entries": [], "totalRequests": 0, "successCount": 0}),
        ),
        // /api/system/tools and claude-settings tested separately - depend on host state
        ("/api/system/claude-backups", json!([])),
    ];

    for (path, expected) in cases {
        let (status, body) = request_json(Method::GET, path, None).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        if path == "/api/models/available" {
            // Response is { data, stale, cached_at }
            assert!(body["data"].is_array(), "{path}: data must be array");
            assert!(body["stale"].is_boolean(), "{path}: stale must be bool");
        } else {
            assert_eq!(body, expected, "{path}");
        }
    }
}

/// 价目接口：0027 种入的 7 个「查不到报价」模型必须出现且是 manual；
/// 手工定价的必填校验必须回网关错误形状（而不是 500）。
#[tokio::test]
async fn model_prices_routes_expose_seed_rows_and_validate_manual_pricing() {
    let (status, body) = request_json(Method::GET, "/api/model-prices", None).await;
    assert_eq!(status, StatusCode::OK);
    let prices = body["prices"].as_array().expect("prices array");
    assert_eq!(prices.len(), 7, "应列出 7 个手工 0 价模型");
    assert!(
        prices.iter().all(|p| p["source"] == "manual"),
        "种入的行必须都是 manual（刷新不可覆盖）"
    );
    assert!(body["unpriced"].is_array());

    let (status, body) = request_json(Method::PUT, "/api/model-prices", Some(json!({}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, json!({ "error": "modelId is required" }));

    let (status, body) =
        request_json(Method::PUT, "/api/model-prices", Some(json!({ "modelId": "gpt-4o" }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, json!({ "error": "inputPrice and outputPrice are required" }));

    let (status, body) = request_json(
        Method::PUT,
        "/api/model-prices",
        Some(json!({ "modelId": "gpt-4o", "inputPrice": 0.000001, "outputPrice": 0.000002 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "success": true }));
}

#[tokio::test]
async fn api_write_routes_validate_required_fields_and_return_gateway_shapes() {
    let (status, body) = request_json(Method::POST, "/api/auth/web-session", Some(json!({}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, json!({"error": "Missing token or provider"}));

    let (status, body) = request_json(Method::POST, "/api/accounts", Some(json!({}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        json!({"error": "Missing required fields: alias, provider_id"})
    );

    let (status, body) =
        request_json(Method::POST, "/api/keys", Some(json!({"name": "test"}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["success"], true);
    assert!(body["key"].as_str().unwrap().starts_with("sk-llmux-"));

    let (status, body) =
        request_json(Method::PUT, "/api/settings", Some(json!({"port": "3000"}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"success": true}));

    let (status, body) = request_json(Method::POST, "/api/import", Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({"success": true, "imported": {"accounts": 0, "aliases": 0, "keys": 0}})
    );

    let (status, body) = request_json(Method::POST, "/api/models/test", Some(json!({}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, json!({"error": "No model provided"}));

    let (status, body) = request_json(
        Method::POST,
        "/api/models/test-all",
        Some(json!({"models": []})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({"success": true, "message": "Queue started", "total": 0})
    );
}

#[tokio::test]
async fn v1_routes_are_authenticated_placeholders_with_legacy_error_shape() {
    for path in ["/v1/chat/completions", "/v1/messages"] {
        let (status, body) = request_json(Method::POST, path, Some(json!({"model": "demo"}))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        assert_eq!(
            body,
            json!({"error": {"message": "Missing API Key. Gateway is locked.", "type": "authentication_error", "code": "401"}}),
            "{path}"
        );
    }

    let (status, body) = request_json(Method::GET, "/v1/models", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["type"], "authentication_error");

    let (status, body) = request_json(Method::GET, "/v1/models", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], "401");
}

#[tokio::test]
async fn v1_models_reports_context_length_from_table_cache_and_unknown() {
    let state = llmux_server::test_state().await;

    // Unlock the gateway with an API key
    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES ('test', 'sk-test', '*')")
        .execute(&state.pool)
        .await
        .unwrap();

    // Alias resolved via built-in table
    sqlx::query(
        "INSERT INTO model_aliases (alias, target_model, provider_id) VALUES ('g', 'gpt-4o', 'openai')",
    )
    .execute(&state.pool)
    .await
    .unwrap();
    // Alias resolved via cached upstream model list
    sqlx::query(
        "INSERT INTO model_aliases (alias, target_model, provider_id) VALUES ('x', 'custom-100k', 'acme')",
    )
    .execute(&state.pool)
    .await
    .unwrap();
    // Alias with no known context
    sqlx::query(
        "INSERT INTO model_aliases (alias, target_model, provider_id) VALUES ('u', 'mystery-model', 'acme')",
    )
    .execute(&state.pool)
    .await
    .unwrap();

    {
        let mut cache = state.models_cache.lock().unwrap();
        *cache = Some(llmux_server::app::ModelsCache {
            data: vec![serde_json::json!({
                "id": "custom-100k",
                "object": "model",
                "created": 0,
                "owned_by": "acme",
                "context_length": 100_000,
            })],
            created_at: 0,
            refreshing: false,
        });
    }

    let app = llmux_server::app(state);
    let request = Request::builder()
        .method(Method::GET)
        .uri("/v1/models")
        .header(header::AUTHORIZATION, "Bearer sk-test")
        .body(Body::empty())
        .unwrap();
    let response = llmux_server::test_request(app, request).await;
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();

    assert_eq!(status, StatusCode::OK);
    let models = body["data"].as_array().unwrap();
    let by_id: std::collections::HashMap<&str, &Value> = models
        .iter()
        .map(|m| (m["id"].as_str().unwrap(), m))
        .collect();
    assert_eq!(by_id["g"]["context_length"], json!(128_000), "{body}");
    assert_eq!(by_id["x"]["context_length"], json!(100_000), "{body}");
    assert!(by_id["u"].get("context_length").is_none(), "{body}");
}

/// Claude Desktop's gateway mode authenticates with `Authorization: Bearer`
/// and may omit `anthropic-version`, but still parses the Anthropic model-list
/// envelope. Header sniffing used to hand it an OpenAI-shaped list, which it
/// silently dropped ("Model discovery: found 0 models") despite HTTP 200.
#[tokio::test]
async fn v1_models_item_carries_both_anthropic_and_openai_fields() {
    use http::header;
    let state = llmux_server::test_state().await;
    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES ('test', 'sk-test', '*')")
        .execute(&state.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO model_aliases (alias, target_model, provider_id) VALUES ('g', 'gpt-4o', 'openai')",
    )
    .execute(&state.pool)
    .await
    .unwrap();

    let app = llmux_server::app(state);
    for variant in [
        vec![
            (header::AUTHORIZATION.as_str(), "Bearer sk-test"),
            ("anthropic-version", "2023-06-01"),
        ],
        vec![(header::AUTHORIZATION.as_str(), "Bearer sk-test")],
        vec![("x-api-key", "sk-test")],
    ] {
        let mut builder = Request::builder().method(Method::GET).uri("/v1/models");
        for (name, value) in &variant {
            builder = builder.header(*name, *value);
        }
        let request = builder.body(Body::empty()).unwrap();
        let response = llmux_server::test_request(app.clone(), request).await;
        assert_eq!(response.status(), StatusCode::OK, "{variant:?}");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();

        assert_eq!(body["object"], json!("list"), "{variant:?}: {body}");
        assert_eq!(body["has_more"], json!(false), "{variant:?}: {body}");
        assert_eq!(body["first_id"], json!("g"), "{variant:?}: {body}");
        assert_eq!(body["last_id"], json!("g"), "{variant:?}: {body}");

        let item = &body["data"][0];
        assert_eq!(item["type"], json!("model"), "{variant:?}: {body}");
        assert_eq!(item["id"], json!("g"), "{variant:?}: {body}");
        assert_eq!(item["display_name"], json!("g"), "{variant:?}: {body}");
        assert!(item["created_at"].is_string(), "{variant:?}: {body}");
        assert_eq!(item["object"], json!("model"), "{variant:?}: {body}");
        assert_eq!(item["owned_by"], json!("llmux"), "{variant:?}: {body}");
        assert!(item["created"].is_u64(), "{variant:?}: {body}");
    }
}

/// Desktop 的模型选择器硬过滤掉 id 不含 claude/anthropic 的条目，所以单独给它
/// `/{base}/cc/v1/models`；普通 `/v1/models` 必须保持裸别名不受影响。
#[tokio::test]
async fn desktop_mount_prefixes_model_ids_while_the_default_mount_does_not() {
    use http::header;
    let state = llmux_server::test_state().await;
    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES ('test', 'sk-test', '*')")
        .execute(&state.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO model_aliases (alias, target_model, provider_id) VALUES ('d4', 'deepseek-chat', 'deepseek')",
    )
    .execute(&state.pool)
    .await
    .unwrap();

    let app = llmux_server::app(state);
    for (path, want_id) in [("/v1/models", "d4"), ("/cc/v1/models", "claude-d4")] {
        let request = Request::builder()
            .method(Method::GET)
            .uri(path)
            .header(header::AUTHORIZATION, "Bearer sk-test")
            .body(Body::empty())
            .unwrap();
        let response = llmux_server::test_request(app.clone(), request).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["data"][0]["id"], json!(want_id), "{path}: {body}");
        // 选择器显示的是 display_name，两种情况都该是裸别名
        assert_eq!(body["data"][0]["display_name"], json!("d4"), "{path}: {body}");
    }
}

#[tokio::test]
async fn unknown_api_routes_return_gateway_not_found_error_without_spa_fallback() {
    let (status, body) = request_json(Method::GET, "/api/does-not-exist", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        body,
        json!({"error": {"message": "Not Found", "type": "not_found", "code": "404"}})
    );
}

#[tokio::test]
async fn stats_logs_accepts_numeric_success_flag() {
    // The UI sends success=0/1 — serde bool would reject these with 400.
    for flag in ["0", "1"] {
        let (status, body) = request_json(
            Method::GET,
            &format!("/api/stats/logs?limit=50&offset=0&start=0&success={flag}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "success={flag}: {body}");
        assert!(body["logs"].is_array(), "success={flag}: {body}");
        assert!(body["total"].is_i64() || body["total"].is_u64(), "success={flag}: {body}");
    }
}

#[tokio::test]
async fn activity_detail_returns_captured_bodies_and_404() {
    use http::header;
    // Missing id → 404
    let (status, body) = request_json(Method::GET, "/api/activity/99999", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "Activity not found");

    // Insert a row carrying captured request/response bodies (RETURNING avoids
    // cross-connection last_insert_rowid issues in the pool).
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO usage_logs (timestamp, account_id, provider_id, model, input_tokens, output_tokens, latency_ms, success, error_message, request_body, response_body, is_test) \
         VALUES (?, NULL, ?, ?, ?, ?, ?, ?, NULL, ?, ?, 0) RETURNING id",
    )
    .bind(1_700_000_000_000i64)
    .bind("openai")
    .bind("gpt-4o")
    .bind(10i64)
    .bind(5i64)
    .bind(123i64)
    .bind(1i64)
    .bind(r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}]}"#)
    .bind(r#"{"choices":[{"message":{"content":"hello"}}]}"#)
    .fetch_one(&state.pool)
    .await
    .unwrap();

    let login_req = Request::builder()
        .method(Method::POST)
        .uri("/api/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({"username":"admin","password":"admin"}).to_string(),
        ))
        .unwrap();
    let login_resp = llmux_server::test_request(app.clone(), login_req).await;
    let cookie = extract_session_cookie(&login_resp).expect("session cookie");

    let req = Request::builder()
        .method(Method::GET)
        .uri(format!("/api/activity/{id}"))
        .header(header::COOKIE, cookie)
        .body(Body::empty())
        .unwrap();
    let resp = llmux_server::test_request(app, req).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["id"].as_i64(), Some(id));
    assert_eq!(body["model"], "gpt-4o");
    assert_eq!(body["success"], 1);
    assert_eq!(
        body["request_body"],
        r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}]}"#
    );
    assert_eq!(body["response_body"], r#"{"choices":[{"message":{"content":"hello"}}]}"#);
}

/// `?part=` 分段读取：body 放大后单条可达数 MB，一次全量返回会让详情弹窗首屏卡住。
/// 不带 part 的旧行为由上一个用例守住，这里只验证分段与续拉。
#[tokio::test]
async fn activity_detail_serves_body_in_char_safe_chunks() {
    use http::header;
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    // 故意含多字节字符，验证按 char 而非 byte 切分（byte 切会切碎 UTF-8）
    let long = "中文abc".repeat(2000);
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO usage_logs (timestamp, account_id, provider_id, model, input_tokens, output_tokens, latency_ms, success, error_message, request_body, response_body, is_test) \
         VALUES (?, NULL, ?, ?, 0, 0, 1, 1, NULL, NULL, NULL, 0) RETURNING id",
    )
    .bind(1_700_000_000_000i64)
    .bind("openai")
    .bind("gpt-4o")
    .fetch_one(&state.pool)
    .await
    .unwrap();

    // 8098c61 起库里不再存 body，`?part=` 走本地日志（helpers::read_body_from_local_logs）。
    // 所以要钉的性质是「从日志取出的 body 按 char 边界切分」，喂给路由的必须是一行日志。
    // LOG_DIR 是进程级 env，这里照 admin_env_credentials 的做法单独隔离，用完还原。
    let prev_log_dir = std::env::var("LOG_DIR").ok();
    let log_dir = std::env::temp_dir().join("llmux-char-chunk-test");
    std::fs::create_dir_all(&log_dir).unwrap();
    std::fs::write(
        log_dir.join("llmux.log.70-01-01"),
        format!("[01-01 00:00:00] full request body (gpt-4o): {long}\n"),
    )
    .unwrap();
    std::env::set_var("LOG_DIR", &log_dir);

    let login_req = Request::builder()
        .method(Method::POST)
        .uri("/api/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({"username":"admin","password":"admin"}).to_string(),
        ))
        .unwrap();
    let login_resp = llmux_server::test_request(app.clone(), login_req).await;
    let cookie = extract_session_cookie(&login_resp).expect("session cookie");

    async fn get(uri: String, app: axum::Router, cookie: String) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(Method::GET)
            .uri(uri)
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .unwrap();
        let resp = llmux_server::test_request(app, req).await;
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice::<Value>(&bytes).unwrap())
    }

    // 第一段
    let (st, first) = get(
        format!("/api/activity/{id}?part=request&limit=1000"),
        app.clone(),
        cookie.clone(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(first["part"], "request");
    assert_eq!(first["offset"], 0);
    assert_eq!(first["total"], long.len());
    let chunk = first["chunk"].as_str().unwrap();
    // limit 以**字符**计（保证 UTF-8 完整），故字节数可大于 limit：
    // "中文abc" 每 6 字符含 6 字节，1000 字符 = 1803 字节。
    assert!(!chunk.is_empty(), "首段不得为空");
    assert!(
        chunk.len() <= 1803,
        "字节数应恰为 1000 个字符的宽度，超出说明切分没按 char 边界：{}",
        chunk.len()
    );
    assert_eq!(chunk.chars().count(), 1000, "应恰好切出 limit 个字符");
    assert!(long.starts_with(chunk), "首段必须是原文的前缀");

    // 用 next_offset 续拉，直到 eof；所有片段拼起来 === 原文
    let mut acc = String::new();
    let mut offset = 0usize;
    loop {
        let (st, r) = get(
            format!("/api/activity/{id}?part=request&offset={offset}&limit=1000"),
            app.clone(),
            cookie.clone(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        acc.push_str(r["chunk"].as_str().unwrap());
        if r["eof"] == true {
            assert!(r["next_offset"].is_null(), "eof 后不应再给 next_offset");
            break;
        }
        offset = r["next_offset"].as_u64().unwrap() as usize;
    }
    assert_eq!(acc, long, "按 next_offset 逐段拼接必须还原出完整原文");

    // response 为 NULL 时不炸
    let (st, empty) = get(
        format!("/api/activity/{id}?part=response"),
        app.clone(),
        cookie.clone(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(empty["total"], 0);
    assert_eq!(empty["eof"], true);
    assert_eq!(empty["chunk"], "");

    // 未知 part → 400
    let (st, bad) = get(format!("/api/activity/{id}?part=nope"), app, cookie).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(bad["error"].as_str().unwrap(), "unknown part: nope");

    match prev_log_dir {
        Some(v) => std::env::set_var("LOG_DIR", v),
        None => std::env::remove_var("LOG_DIR"),
    }
    let _ = std::fs::remove_dir_all(&log_dir);
}

#[tokio::test]
async fn root_ui_and_non_api_paths_use_spa_fallback() {
    for path in ["/", "/ui", "/ui/", "/dashboard/settings"] {
        let (status, text, content_type) = request_text(Method::GET, path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(
            text.contains("<html") || text.contains("<!doctype html"),
            "{path}: {text}"
        );
        assert!(
            content_type.unwrap_or_default().starts_with("text/html"),
            "{path}"
        );
    }
}

#[tokio::test]
async fn system_tools_returns_expected_structure() {
    let (status, body) = request_json(Method::GET, "/api/system/tools", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_object(), "expected object, got {:?}", body);
    for key in &["vscode", "claude", "gemini", "opencode", "codex"] {
        let val = body.get(key);
        assert!(val.is_some(), "missing key {}", key);
        assert!(val.unwrap().is_boolean(), "key {} should be boolean", key);
    }
    assert_eq!(body.as_object().unwrap().len(), 5);
}

#[tokio::test]
async fn system_claude_settings_returns_valid_structure() {
    let (status, body) = request_json(Method::GET, "/api/system/claude-settings", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.get("exists").is_some());
    assert!(body.get("settings").is_some());
}

#[tokio::test]
async fn server_rejects_alias_forced_protocol_unsupported_by_bound_account() {
    use http::header;
    // Share one state/app (request_json makes a fresh DB+master_key per call, which would
    // drop the created account). Build once and issue both requests on the same app.
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());

    // Login once to get a session cookie for /api/* routes
    let login_req = Request::builder()
        .method(Method::POST)
        .uri("/api/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({"username":"admin","password":"admin"}).to_string(),
        ))
        .unwrap();
    let login_resp = llmux_server::test_request(app.clone(), login_req).await;
    let cookie = extract_session_cookie(&login_resp).expect("session cookie");

    let post = |app: axum::Router, cookie: &str, uri: &str, body: Value| {
        let req = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, cookie)
            .body(Body::from(body.to_string()))
            .unwrap();
        async move {
            let resp = llmux_server::test_request(app, req).await;
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            (status, value)
        }
    };

    // Create an account that only supports chat (responses/messages endpoints null)
    let (create_status, create_body) = post(
        app.clone(),
        &cookie,
        "/api/accounts",
        json!({
            "alias": "chatonly",
            "provider_id": "openai",
            "api_key": "sk-test-chatonly",
            "chat_endpoint": "https://api.openai.com/v1/chat/completions",
            "responses_endpoint": null,
            "messages_endpoint": null,
            "default_protocol": "chat",
            "skip_validation": true,
        }),
    )
    .await;
    assert_eq!(create_status, StatusCode::OK, "{:?}", create_body);
    let acct_id = create_body["id"].as_i64().expect("account id");

    // Binding an alias that forces responses to a chat-only account used to be
    // rejected with 409. Since 2026-08 forced modes no longer reject unsupported
    // accounts (UI warns per account; runtime skips them) — save must succeed.
    let (status, body) = post(
        app.clone(),
        &cookie,
        "/api/models/aliases",
        json!({
            "alias": "respforced",
            "target_model": "gpt-4o",
            "account_ids": [acct_id],
            "upstream_api": "responses",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "forced-mode save must pass, got {:?}", body);
}

/// 绑定 codex 账户的别名：无论客户端传什么 upstream_api，存下来都是
/// responses —— codex 上游只有一种形状，留个 /chat 只会让每轮拨测报一次
/// 「配置可能写错了」。运行时 (protocol::target_protocol) 也会兜底，这里是把
/// 错误挡在写入侧，让库里的状态与行为一致。
#[tokio::test]
async fn alias_bound_to_codex_account_stores_responses_whatever_was_sent() {
    use http::header;
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());

    let login_req = Request::builder()
        .method(Method::POST)
        .uri("/api/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({"username":"admin","password":"admin"}).to_string(),
        ))
        .unwrap();
    let login_resp = llmux_server::test_request(app.clone(), login_req).await;
    let cookie = extract_session_cookie(&login_resp).expect("session cookie");

    let create_req = Request::builder()
        .method(Method::POST)
        .uri("/api/accounts")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::COOKIE, &cookie)
        .body(Body::from(
            json!({
                "alias": "codex-alias",
                "provider_id": "codex",
                "api_key": "unused",
                "skip_validation": true,
                "category": "codex",
            })
            .to_string(),
        ))
        .unwrap();
    let create_resp = llmux_server::test_request(app.clone(), create_req).await;
    let bytes = axum::body::to_bytes(create_resp.into_body(), usize::MAX).await.unwrap();
    let created: Value = serde_json::from_slice(&bytes).unwrap();
    let acct_id = created["id"].as_i64().expect("account id");

    let alias_req = Request::builder()
        .method(Method::POST)
        .uri("/api/models/aliases")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::COOKIE, &cookie)
        .body(Body::from(
            json!({
                "alias": "codex-alias-probe",
                "target_model": "gpt-6-luna",
                "account_ids": [acct_id],
                "upstream_api": "chat",
            })
            .to_string(),
        ))
        .unwrap();
    let alias_resp = llmux_server::test_request(app.clone(), alias_req).await;
    assert_eq!(alias_resp.status(), StatusCode::OK);

    let stored: String =
        sqlx::query_scalar("SELECT upstream_api FROM model_aliases WHERE alias = ?")
            .bind("codex-alias-probe")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(stored, "responses", "codex 别名不该留下 /chat");
}

#[tokio::test]
async fn codex_account_can_be_created_without_api_key_but_custom_still_requires_one() {
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    let cookie = login_and_get_cookie(&app, &state).await.expect("session cookie");

    let request = |body: Value| {
        Request::builder()
            .method(Method::POST)
            .uri("/api/accounts")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, &cookie)
            .body(Body::from(body.to_string()))
            .unwrap()
    };

    let codex = llmux_server::test_request(app.clone(), request(json!({
        "alias": "codex-no-key",
        "provider_id": "codex",
        "category": "codex",
    }))).await;
    assert_eq!(codex.status(), StatusCode::OK);
    let data: Value = serde_json::from_slice(&axum::body::to_bytes(codex.into_body(), usize::MAX).await.unwrap()).unwrap();
    let id = data["id"].as_i64().unwrap();
    let stored: String = sqlx::query_scalar("SELECT api_key FROM accounts WHERE id = ?")
        .bind(id).fetch_one(&state.pool).await.unwrap();
    assert_eq!(llmux_core::crypto::decrypt_api_key(&stored, &state.master_key).unwrap(), "");

    let custom = llmux_server::test_request(app, request(json!({
        "alias": "custom-no-key",
        "provider_id": "custom",
    }))).await;
    assert_eq!(custom.status(), StatusCode::BAD_REQUEST);
}

/// Loopback HTTP mock: records request path + Authorization header, answers a
/// fixed JSON body. Kept local to the test process (127.0.0.1), never external.
async fn spawn_balance_mock(
    body: &'static str,
) -> (String, std::sync::Arc<tokio::sync::Mutex<Vec<(String, Option<String>)>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let recorder = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let sink = recorder.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let sink = sink.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or_default()
                    .to_string();
                let authorization = request.lines().find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("authorization")
                        .then(|| value.trim().to_string())
                });
                sink.lock().await.push((path, authorization));
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (format!("http://{addr}"), recorder)
}

/// New API 的余额上游路由由**凭据来源**决定，而不是凭据长什么样：
/// 只有 API key 的账户查令牌配额，配了 balance_auth 的账户查钱包 —— 即使 API key
/// 不带 `sk-` 前缀、用户令牌反而带。旧实现按 `sk-` 前缀猜，会把前者打成钱包路由。
#[tokio::test]
async fn newapi_balance_route_picks_endpoint_from_credential_source() {
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    let cookie = login_and_get_cookie(&app, &state).await.expect("session cookie");

    let create = |body: Value| {
        Request::builder()
            .method(Method::POST)
            .uri("/api/accounts")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, &cookie)
            .body(Body::from(body.to_string()))
            .unwrap()
    };

    // API key only → token quota route.
    let (api_key_base, api_key_hits) = spawn_balance_mock(
        r#"{"code":true,"message":"ok","data":{"total_available":1200,"total_used":800,"unlimited_quota":false}}"#,
    )
    .await;
    let created = llmux_server::test_request(app.clone(), create(json!({
        "alias": "newapi-key-only",
        "provider_id": "custom",
        "api_key": "plain-account-key",
        "chat_endpoint": format!("{api_key_base}/v1"),
        "balance_provider": "newapi",
        "skip_validation": true,
        "category": "custom",
    }))).await;
    assert_eq!(created.status(), StatusCode::OK);
    let created: Value =
        serde_json::from_slice(&axum::body::to_bytes(created.into_body(), usize::MAX).await.unwrap()).unwrap();
    let id = created["id"].as_i64().unwrap();
    let balance = llmux_server::test_request(app.clone(), Request::builder()
        .uri(format!("/api/accounts/{id}/balance"))
        .header(header::COOKIE, &cookie)
        .body(Body::empty()).unwrap()).await;
    assert_eq!(balance.status(), StatusCode::OK);
    let value: Value =
        serde_json::from_slice(&axum::body::to_bytes(balance.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(value["balance"]["ok"], true, "{value}");
    let hits = api_key_hits.lock().await.clone();
    let hit = hits.iter().find(|(path, _)| path.contains("/api/usage/token/")).unwrap_or_else(|| panic!("no token usage request: {hits:?}"));
    assert_eq!(hit.1.as_deref(), Some("Bearer plain-account-key"));
    assert!(!hits.iter().any(|(path, _)| path.contains("/api/user/self")), "key-only account must not probe the wallet: {hits:?}");

    // balance_auth (user access token) → wallet route, even though the account key has an sk- prefix.
    let (wallet_base, wallet_hits) = spawn_balance_mock(
        r#"{"success":true,"data":{"quota":2500000,"used_quota":500000}}"#,
    )
    .await;
    let created = llmux_server::test_request(app.clone(), create(json!({
        "alias": "newapi-with-auth",
        "provider_id": "custom",
        "api_key": "sk-account-key",
        "balance_auth": "user-pat",
        "chat_endpoint": format!("{wallet_base}/v1"),
        "balance_provider": "new-api",
        "skip_validation": true,
        "category": "custom",
    }))).await;
    assert_eq!(created.status(), StatusCode::OK);
    let created: Value =
        serde_json::from_slice(&axum::body::to_bytes(created.into_body(), usize::MAX).await.unwrap()).unwrap();
    let id = created["id"].as_i64().unwrap();
    let balance = llmux_server::test_request(app, Request::builder()
        .uri(format!("/api/accounts/{id}/balance"))
        .header(header::COOKIE, &cookie)
        .body(Body::empty()).unwrap()).await;
    assert_eq!(balance.status(), StatusCode::OK);
    let value: Value =
        serde_json::from_slice(&axum::body::to_bytes(balance.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(value["balance"]["ok"], true, "{value}");
    let hits = wallet_hits.lock().await.clone();
    let hit = hits.iter().find(|(path, _)| path.contains("/api/user/self")).unwrap_or_else(|| panic!("no wallet request: {hits:?}"));
    assert_eq!(hit.1.as_deref(), Some("Bearer user-pat"));
    assert!(!hits.iter().any(|(path, _)| path.contains("/api/usage/token/")), "balance_auth account must not probe token quota: {hits:?}");
}

#[tokio::test]
async fn newapi_balance_provider_aliases_are_validated_on_create_and_update() {
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    let cookie = login_and_get_cookie(&app, &state).await.expect("session cookie");

    let create = |balance_provider: &str| {
        Request::builder()
            .method(Method::POST)
            .uri("/api/accounts")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, &cookie)
            .body(Body::from(json!({
                "alias": format!("newapi-alias-{balance_provider}"),
                "provider_id": "custom",
                "api_key": "sk-test",
                "chat_endpoint": "http://127.0.0.1:9/v1",
                "balance_provider": balance_provider,
                "skip_validation": true,
                "category": "custom",
            }).to_string()))
            .unwrap()
    };

    let created = llmux_server::test_request(app.clone(), create("new_api")).await;
    assert_eq!(created.status(), StatusCode::OK);
    let created: Value =
        serde_json::from_slice(&axum::body::to_bytes(created.into_body(), usize::MAX).await.unwrap()).unwrap();
    let id = created["id"].as_i64().unwrap();

    let updated = llmux_server::test_request(app.clone(), Request::builder()
        .method(Method::PUT)
        .uri(format!("/api/accounts/{id}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::COOKIE, &cookie)
        .body(Body::from(json!({"balance_provider": "new-api"}).to_string())).unwrap()).await;
    assert_eq!(updated.status(), StatusCode::OK);

    let rejected = llmux_server::test_request(app, create("newapi-bogus")).await;
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn codex_account_key_endpoint_returns_empty_string_for_empty_key() {    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    let cookie = login_and_get_cookie(&app, &state).await.expect("session cookie");
    let create = llmux_server::test_request(app.clone(), Request::builder()
        .method(Method::POST).uri("/api/accounts")
        .header(header::CONTENT_TYPE, "application/json").header(header::COOKIE, &cookie)
        .body(Body::from(json!({"alias":"codex-empty-key","provider_id":"codex","category":"codex","api_key":""}).to_string())).unwrap()).await;
    assert_eq!(create.status(), StatusCode::OK);
    let data: Value = serde_json::from_slice(&axum::body::to_bytes(create.into_body(), usize::MAX).await.unwrap()).unwrap();
    let key = llmux_server::test_request(app, Request::builder().uri(format!("/api/accounts/{}/key", data["id"].as_i64().unwrap())).header(header::COOKIE, cookie).body(Body::empty()).unwrap()).await;
    assert_eq!(key.status(), StatusCode::OK);
    let value: Value = serde_json::from_slice(&axum::body::to_bytes(key.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(value["key"], "");
}

/// zen_free 账户的上游地址同样由代码固定（sidecar 前缀），三列都钉成同一个
/// 地址：sidecar 实现了三种形状，哪种能通是 per-model 的。客户端传什么都不生效 ——
/// zen 账户地址自配（spec 选了"账户自配"）：服务端不覆盖客户端传的端点，
/// 与 codex 的钉死正相反。spec §2：应用范围由 category 唯一决定。
#[tokio::test]
async fn zen_account_endpoints_are_user_configured_not_pinned() {
    use http::header;
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());

    let login_req = Request::builder()
        .method(Method::POST)
        .uri("/api/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({"username":"admin","password":"admin"}).to_string(),
        ))
        .unwrap();
    let login_resp = llmux_server::test_request(app.clone(), login_req).await;
    let cookie = extract_session_cookie(&login_resp).expect("session cookie");

    let create_req = Request::builder()
        .method(Method::POST)
        .uri("/api/accounts")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::COOKIE, &cookie)
        .body(Body::from(
            json!({
                "alias": "zen-native",
                "provider_id": "zen",
                "api_key": "oc-test",
                "base_url": "https://opencode.ai/zen/v1",
                "chat_endpoint": "https://opencode.ai/zen/v1",
                "default_protocol": "chat",
                "skip_validation": true,
                "category": "zen",
            })
            .to_string(),
        ))
        .unwrap();
    let create_resp = llmux_server::test_request(app.clone(), create_req).await;
    assert_eq!(create_resp.status(), StatusCode::OK);

    let list_req = Request::builder()
        .method(Method::GET)
        .uri("/api/accounts")
        .header(header::COOKIE, &cookie)
        .body(Body::empty())
        .unwrap();
    let list_resp = llmux_server::test_request(app.clone(), list_req).await;
    let bytes = axum::body::to_bytes(list_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let accounts: Value = serde_json::from_slice(&bytes).unwrap();
    let acct = accounts
        .as_array()
        .and_then(|a| a.iter().find(|a| a["alias"] == "zen-native"))
        .expect("account zen-native must exist");

    // 客户端传的地址原样保留 —— zen 不钉常量。
    assert_eq!(acct["base_url"], "https://opencode.ai/zen/v1");
    assert_eq!(acct["category"], "zen");
}

#[tokio::test]
async fn account_create_syncs_chat_endpoint_into_base_url() {
    use http::header;
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());

    // Login once to get a session cookie for /api/* routes
    let login_req = Request::builder()
        .method(Method::POST)
        .uri("/api/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({"username":"admin","password":"admin"}).to_string(),
        ))
        .unwrap();
    let login_resp = llmux_server::test_request(app.clone(), login_req).await;
    let cookie = extract_session_cookie(&login_resp).expect("session cookie");

    // Create an account with chat_endpoint only (the UI's single endpoint field).
    // category=custom：这条测的是「base_url 镜像 chat_endpoint」的普通账户规则，
    // codex 账户的端点由代码钉死（见 codex_account_endpoints_are_pinned_to_the_fixed_backend）。
    let create_req = Request::builder()
        .method(Method::POST)
        .uri("/api/accounts")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::COOKIE, &cookie)
        .body(Body::from(
            json!({
                "alias": "ep-sync",
                "provider_id": "custom",
                "api_key": "sk-test-ep-sync",
                "chat_endpoint": "http://127.0.0.1:9/v1",
                "default_protocol": "chat",
                "skip_validation": true,
                "category": "custom",
            })
            .to_string(),
        ))
        .unwrap();
    let create_resp = llmux_server::test_request(app.clone(), create_req).await;
    assert_eq!(create_resp.status(), StatusCode::OK);

    // Read the account back: base_url must mirror chat_endpoint (0012 unification).
    let list_req = Request::builder()
        .method(Method::GET)
        .uri("/api/accounts")
        .header(header::COOKIE, &cookie)
        .body(Body::empty())
        .unwrap();
    let list_resp = llmux_server::test_request(app.clone(), list_req).await;
    let bytes = axum::body::to_bytes(list_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let accounts: Value = serde_json::from_slice(&bytes).unwrap();
    let acct = accounts
        .as_array()
        .and_then(|a| a.iter().find(|a| a["alias"] == "ep-sync"))
        .expect("account ep-sync must exist");
    assert_eq!(
        acct["base_url"], "http://127.0.0.1:9/v1",
        "base_url must mirror chat_endpoint, got {:?}",
        acct["base_url"]
    );
    assert_eq!(acct["chat_endpoint"], "http://127.0.0.1:9/v1");
    assert_eq!(acct["category"], "custom");
}

/// codex 账户的上游地址由代码固定：客户端传什么端点都覆盖，库里不留旧值。
/// 回归（2026-10-13）：退役 sidecar 的 `http://codex-api:18080/v1` 曾留在库里，
/// 拨测照它去打一个不存在的容器。
#[tokio::test]
async fn codex_account_endpoints_are_pinned_to_the_fixed_backend() {
    use http::header;
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());

    let login_req = Request::builder()
        .method(Method::POST)
        .uri("/api/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({"username":"admin","password":"admin"}).to_string(),
        ))
        .unwrap();
    let login_resp = llmux_server::test_request(app.clone(), login_req).await;
    let cookie = extract_session_cookie(&login_resp).expect("session cookie");

    let create_req = Request::builder()
        .method(Method::POST)
        .uri("/api/accounts")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::COOKIE, &cookie)
        .body(Body::from(
            json!({
                "alias": "codex-pinned",
                "provider_id": "codex",
                "api_key": "unused",
                "base_url": "http://codex-api:18080/v1",
                "chat_endpoint": "http://codex-api:18080/v1",
                "responses_endpoint": "http://codex-api:18080/v1",
                "default_protocol": "chat",
                "skip_validation": true,
                "category": "codex",
            })
            .to_string(),
        ))
        .unwrap();
    let create_resp = llmux_server::test_request(app.clone(), create_req).await;
    assert_eq!(create_resp.status(), StatusCode::OK);

    let list_req = Request::builder()
        .method(Method::GET)
        .uri("/api/accounts")
        .header(header::COOKIE, &cookie)
        .body(Body::empty())
        .unwrap();
    let list_resp = llmux_server::test_request(app.clone(), list_req).await;
    let bytes = axum::body::to_bytes(list_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let accounts: Value = serde_json::from_slice(&bytes).unwrap();
    let acct = accounts
        .as_array()
        .and_then(|a| a.iter().find(|a| a["alias"] == "codex-pinned"))
        .expect("account codex-pinned must exist");

    let fixed = "https://chatgpt.com/backend-api/codex";
    assert_eq!(acct["base_url"], fixed, "client-supplied URL must be replaced");
    assert_eq!(acct["responses_endpoint"], fixed);
    assert_eq!(acct["default_protocol"], "responses");
    assert!(
        acct["chat_endpoint"].is_null(),
        "codex has no chat protocol, got {:?}",
        acct["chat_endpoint"]
    );
}


#[tokio::test]
async fn ui_auth_login_and_me_and_logout_gate() {
    use http::header;
    // unauthorized without cookie — use raw request to avoid auto-login helper
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    let req = http::Request::builder().method(http::Method::GET).uri("/api/settings").body(axum::body::Body::empty()).unwrap();
    let resp = llmux_server::test_request(app.clone(), req).await;
    assert_eq!(resp.status(), http::StatusCode::UNAUTHORIZED);

    // health is whitelisted
    let req = http::Request::builder().method(http::Method::GET).uri("/api/health").body(axum::body::Body::empty()).unwrap();
    let resp = llmux_server::test_request(app.clone(), req).await;
    assert_eq!(resp.status(), http::StatusCode::OK);

    // login success sets cookie
    let req = http::Request::builder().method(http::Method::POST).uri("/api/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(r#"{"username":"admin","password":"admin"}"#)).unwrap();
    let resp = llmux_server::test_request(app.clone(), req).await;
    assert_eq!(resp.status(), http::StatusCode::OK);
    let cookie = extract_session_cookie(&resp).expect("set-cookie");
    assert!(cookie.starts_with("llmux_session="));

    // me with cookie
    let req = http::Request::builder().method(http::Method::GET).uri("/api/auth/me")
        .header(header::COOKIE, cookie.clone()).body(axum::body::Body::empty()).unwrap();
    let resp = llmux_server::test_request(app.clone(), req).await;
    assert_eq!(resp.status(), http::StatusCode::OK);

    // logout clears
    let req = http::Request::builder().method(http::Method::POST).uri("/api/auth/logout")
        .header(header::COOKIE, cookie.clone()).body(axum::body::Body::empty()).unwrap();
    let resp = llmux_server::test_request(app.clone(), req).await;
    assert_eq!(resp.status(), http::StatusCode::OK);

    // after logout, old cookie rejected
    let req = http::Request::builder().method(http::Method::GET).uri("/api/settings")
        .header(header::COOKIE, cookie).body(axum::body::Body::empty()).unwrap();
    let resp = llmux_server::test_request(app, req).await;
    assert_eq!(resp.status(), http::StatusCode::UNAUTHORIZED);

    // wrong password
    let state2 = llmux_server::test_state().await;
    let app2 = llmux_server::app(state2);
    let req = http::Request::builder().method(http::Method::POST).uri("/api/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(r#"{"username":"admin","password":"wrong"}"#)).unwrap();
    let resp = llmux_server::test_request(app2, req).await;
    assert_eq!(resp.status(), http::StatusCode::UNAUTHORIZED);
}


/// 队列要记住是哪个拨测入口起的（`scope`），前端刷新页面后才能把进度归到正确
/// 的按钮上 —— 这正是「点了一键拨测只显示 0/4 然后什么都不跑」的根因：
/// 客户端丢了 runningScope，就不会再轮询服务端状态。
#[tokio::test]
async fn test_queue_status_reports_and_validates_scope() {
    use http::header;

    // 每个用例都用全新的 state：空 models 的队列也会先置 is_running，紧接着
    // 由 spawn 的任务清掉，共用一个 app 会和下一次 start 抢跑（409）。
    async fn start_and_read_scope(scope: Option<Value>) -> Value {
        let state = llmux_server::test_state().await;
        let app = llmux_server::app(state.clone());
        let login_req = Request::builder()
            .method(Method::POST)
            .uri("/api/auth/login")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({"username":"admin","password":"admin"}).to_string(),
            ))
            .unwrap();
        let cookie =
            extract_session_cookie(&llmux_server::test_request(app.clone(), login_req).await)
                .expect("session cookie");

        let mut payload = json!({"models": []});
        if let Some(s) = scope {
            payload["scope"] = s;
        }
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/models/test-all")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, cookie.clone())
            .body(Body::from(payload.to_string()))
            .unwrap();
        let resp = llmux_server::test_request(app.clone(), req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let req = Request::builder()
            .method(Method::GET)
            .uri("/api/models/test-queue/status")
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .unwrap();
        let resp = llmux_server::test_request(app, req).await;
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice::<Value>(&bytes).unwrap()
    }

    // 合法 scope 原样记录
    for want in ["aliases", "aggregates", "models"] {
        let s = start_and_read_scope(Some(json!(want))).await;
        assert_eq!(s["scope"], json!(want));
    }
    // 未给 scope / 未知 scope 一律回落到 "models"，不写脏值
    assert_eq!(start_and_read_scope(None).await["scope"], json!("models"));
    assert_eq!(
        start_and_read_scope(Some(json!("../../etc/passwd"))).await["scope"],
        json!("models")
    );
}

/// 管理员账号：默认 admin/admin 可登录；改密需要当前密码；改完旧的失效、新的生效。
#[tokio::test]
async fn admin_credentials_change_requires_current_password_and_takes_effect() {
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());

    // 默认凭据可登录（口令来自 DB 无记录时的 fallback，不再硬编码在源码里）。
    assert!(
        login_and_get_cookie(&app, &state).await.is_some(),
        "默认 admin/admin 应能登录"
    );

    // 未认证：不带 Cookie 改密 → 401
    let anon = Request::builder()
        .method(Method::POST)
        .uri("/api/auth/credentials")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({"current_password":"admin","new_password":"newpass"}).to_string()))
        .unwrap();
    assert_eq!(
        llmux_server::test_request(app.clone(), anon).await.status(),
        StatusCode::UNAUTHORIZED,
        "没有会话不能改密"
    );

    // 已认证但当前密码错 → 401
    // 注意：必须打在自己这个 app/state 上 —— request_json 会另建一份内存库，
    // 那样改密落库落到别处，后面查 admin_credentials 自然查不到。
    let cookie = login_and_get_cookie(&app, &state).await.expect("session cookie");
    let call = |path: &'static str, body: Value, cookie: Option<String>| {
        let app = app.clone();
        async move {
            let mut builder = Request::builder()
                .method(Method::POST)
                .uri(path)
                .header(header::CONTENT_TYPE, "application/json");
            if let Some(c) = cookie {
                builder = builder.header(header::COOKIE, c);
            }
            let req = builder.body(Body::from(body.to_string())).unwrap();
            let resp = llmux_server::test_request(app, req).await;
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            (status, serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null))
        }
    };

    let (status, body) = call(
        "/api/auth/credentials",
        json!({"current_password":"wrong","new_password":"newpass"}),
        Some(cookie.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"], json!("Current password is incorrect"));

    // 正确改密 → 200
    let (status, body) = call(
        "/api/auth/credentials",
        json!({"current_password":"admin","username":"ops","new_password":"newpass"}),
        Some(cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "改密应成功: {body}");
    assert_eq!(body["username"], json!("ops"));

    // 库里只存哈希，不存明文
    let stored: String =
        sqlx::query_scalar("SELECT password_hash FROM admin_credentials WHERE id = 1")
            .fetch_one(&state.pool)
            .await
            .expect("credentials row");
    assert!(!stored.contains("newpass"), "不得存明文");
    assert!(llmux_core::crypto::verify_password("newpass", &stored));

    // 旧凭据失效、新凭据可用
    let try_login = |user: &str, pass: &str| {
        let app = app.clone();
        let user = user.to_string();
        let pass = pass.to_string();
        async move {
            let req = Request::builder()
                .method(Method::POST)
                .uri("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({"username": user, "password": pass}).to_string()))
                .unwrap();
            llmux_server::test_request(app, req).await.status()
        }
    };
    assert_eq!(try_login("admin", "admin").await, StatusCode::UNAUTHORIZED, "旧凭据应失效");
    assert_eq!(try_login("ops", "newpass").await, StatusCode::OK, "新凭据应可用");
}

/// `/api/health` 的字段名契约。
///
/// 这个字段曾经叫 `lastSuccess`，装的却是成功**次数**而非时间戳 —— 看到
/// `free: lastSuccess 40` 的人（包括我自己）必然读成「40 秒前刚成功过」。
/// 现在叫 `successCount`。改名本身没有功能风险，**风险在改名之后**：将来
/// 有人再改回去、或 UI 那边开始读它，两边对不上且没有任何测试会红。
///
/// 所以这个测试的职责不是「验证数值对」，而是**把字段名钉死**，外加守住
/// 「绝不能再出现一个看起来像时间戳的计数字段」。
#[tokio::test]
async fn health_reports_success_count_under_a_non_timestamp_name() {
    let state = llmux_server::test_state().await;
    // 塞一个账户 + 3 条 usage_logs（2 成功 1 失败）→ 成功率 66.7% = degraded。
    sqlx::query(
        "INSERT INTO accounts (id, alias, provider_id, api_key, is_active) \
         VALUES (9001, 'probe-acct', 'test', 'k', 1)",
    )
    .execute(&state.pool)
    .await
    .unwrap();
    for (ok, is_test) in [(1, 0), (1, 0), (0, 1)] {
        sqlx::query(
            "INSERT INTO usage_logs (timestamp, account_id, provider_id, model, \
               input_tokens, output_tokens, latency_ms, success, is_test) \
             VALUES (?, 9001, 'test', 'm', 1, 1, 10, ?, ?)",
        )
        .bind(1_700_000_000_000i64)
        .bind(ok)
        .bind(is_test)
        .execute(&state.pool)
        .await
        .unwrap();
    }

    let app = llmux_server::app(state);
    let req = Request::builder()
        .method(Method::GET)
        .uri("/api/health")
        .body(Body::empty())
        .unwrap();
    let resp = llmux_server::test_request(app, req).await;
    assert_eq!(resp.status(), StatusCode::OK);

    let body = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    let rows: Value = serde_json::from_slice(&body).unwrap();
    let row = rows
        .as_array()
        .and_then(|a| a.iter().find(|r| r["id"] == "acc_9001"))
        .unwrap_or_else(|| panic!("刚插入的账户应出现在 health 结果里，实际: {rows}"));

    assert_eq!(row["successCount"], json!(2), "2 条成功");
    assert_eq!(row["totalChecks"], json!(3), "3 条拨测+流量都计入");
    assert_eq!(row["status"], json!("degraded"), "66.7% 落在 degraded 档");
    assert!(
        row.get("lastSuccess").is_none(),
        "lastSuccess 必须已被 successCount 取代 —— 它装的是次数不是时间戳，\
         名字会让每个读它的人误读一遍"
    );
}

/// 在**已有的** state 上发一次 /api/* 请求。
///
/// 不能直接用 request_json —— 它自己 new 一个 test_state()，播种和查询会落到
/// 两个不同的内存库，查询看到的是空库，断言会莫名其妙地空。
async fn request_json_on(
    state: &llmux_server::app::AppState,
    method: Method,
    path: &str,
) -> (StatusCode, Value) {
    let app = llmux_server::app(state.clone());
    let cookie = login_and_get_cookie(&app, state).await;
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::COOKIE, cookie.expect("登录必须拿到 cookie"))
        .body(Body::empty())
        .unwrap();
    let response = llmux_server::test_request(app, request).await;
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// 播种 + 查询要落在**同一个**内存库。
///
/// `test_state()` 走 `SqlitePool::connect("sqlite::memory:")`，池里有多条连接，
/// 而 SQLite 的裸 `:memory:` **每条连接都是一个独立的库**。用默认池时「播种后能读到」
/// 只是因为连接恰好被复用 —— 换个时序就读到另一个空库，测试会变成随机的绿/红。
/// `cache=shared` + max_connections(1) 把这件事变成确定的。
///
/// ⚠️ **`name` 必须每个测试各不相同**。具名内存库（`file:x?mode=memory&cache=shared`）
/// 是**进程级共享**的：4 个测试都传同一个名字时，它们会往同一张 usage_logs 里插行，
/// 于是「不带 key_id 应返回 2 行」的兼容护栏读到 4/6/8 行而随机失败（实测 5 连跑 1 红）。
/// 传各自的名字 → 各用各的库，与并行无关。
///
/// 只给下面这组测试用，不动 test_state() 本身 —— 另有 19 个测试在用它，
/// 而它们全是单次请求、碰不到这个问题。
async fn shared_state(name: &str) -> llmux_server::app::AppState {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!("sqlite:file:{name}?mode=memory&cache=shared"))
        .await
        .expect("connect shared in-memory db");
    llmux_core::db::init_db(&pool)
        .await
        .expect("init shared in-memory db");
    llmux_server::app::AppState {
        pool,
        ..llmux_server::test_state().await
    }
}

// ── 按网关密钥筛选统计 ─────────────────────────────────────────────
//
// 0026 才给 usage_logs 加的 api_key_id，而过滤是**静默**的：拼错 WHERE 不报错，
// 只少返回或多返回行。所以这三组断言不是「测一下」，是唯一能钉住它的东西。
//
// 每组都插两把密钥、每把各一行，再按其中一把筛 —— 只插一行的话，
// 「过滤压根没生效」也会让 total 恰好等于期望值，测不出东西。

/// 插两把密钥，各自带一条 usage_logs 行。返回两个 key id。
async fn seed_two_keys_with_logs(state: &llmux_server::app::AppState) -> (i64, i64) {
    let mut ids = Vec::new();
    for (name, key, model, input) in [
        ("alpha", "sk-alpha", "model-alpha", 10i64),
        ("beta", "sk-beta", "model-beta", 999),
    ] {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, '*') RETURNING id",
        )
        .bind(name)
        .bind(key)
        .fetch_one(&state.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO usage_logs (timestamp, api_key_id, model, input_tokens, output_tokens, latency_ms, success, is_test) \
             VALUES (?, ?, ?, ?, 5, 10, 1, 0)",
        )
        .bind(1_700_000_000_000i64)
        .bind(id)
        .bind(model)
        .bind(input)
        .execute(&state.pool)
        .await
        .unwrap();
        ids.push(id);
    }
    (ids[0], ids[1])
}

#[tokio::test]
async fn stats_by_key_id_only_aggregates_that_keys_rows() {
    let state = shared_state("keyid_stats_by_key").await;
    let (alpha, _beta) = seed_two_keys_with_logs(&state).await;

    let (status, body) =
        request_json_on(&state, Method::GET, &format!("/api/stats?start=0&end=99999999999999&key_id={alpha}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // alpha 那行 input=10, beta 那行 input=999。筛 alpha 就绝不能是 999。
    assert_eq!(
        body["summary"]["total_input"], json!(10),
        "只该聚合 alpha 自己的行: {body}"
    );
    assert_eq!(body["summary"]["total_requests"], json!(1), "{body}");

    let models: Vec<&str> = body["byModel"]
        .as_array()
        .expect("byModel 是数组")
        .iter()
        .map(|m| m["model"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(models, vec!["model-alpha"], "byModel 也不该带出 beta: {body}");

    let timeseries = body["timeseries"].as_array().expect("timeseries 是数组");
    assert_eq!(timeseries.len(), 1, "{body}");
    assert_eq!(timeseries[0]["input"], json!(10), "{body}");
}

#[tokio::test]
async fn stats_logs_by_key_id_narrows_rows_and_total_together() {
    let state = shared_state("keyid_stats_logs").await;
    let (alpha, _beta) = seed_two_keys_with_logs(&state).await;

    // get_detailed_logs 与 count_detailed_logs 是两份**独立**的 SQL ——
    // 只测行数会漏掉 total 仍按全量算的情况，分页条数就会自相矛盾。
    let (status, body) =
        request_json_on(&state, Method::GET, &format!("/api/stats/logs?start=0&end=99999999999999&key_id={alpha}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["logs"].as_array().map(|a| a.len()), Some(1), "{body}");
    assert_eq!(body["total"], json!(1), "count 必须跟着过滤一起收窄: {body}");
    assert_eq!(body["logs"][0]["model"], json!("model-alpha"), "{body}");
}

#[tokio::test]
async fn activity_by_key_id_excludes_other_keys_and_null_rows() {
    let state = shared_state("keyid_activity").await;
    let (alpha, _beta) = seed_two_keys_with_logs(&state).await;
    // 0026 之前的老行：api_key_id 为 NULL，任何密钥筛选都该排除它。
    sqlx::query(
        "INSERT INTO usage_logs (timestamp, api_key_id, model, input_tokens, output_tokens, latency_ms, success, is_test) \
         VALUES (?, NULL, 'model-legacy', 7, 0, 10, 1, 0)",
    )
    .bind(1_700_000_000_000i64)
    .execute(&state.pool)
    .await
    .unwrap();

    let (status, body) =
        request_json_on(&state, Method::GET, &format!("/api/activity?key_id={alpha}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let entries = body["entries"].as_array().expect("entries 是数组");
    // 库里共 3 行：alpha 的、beta 的、legacy 的。筛 alpha 只该剩 1 行；
    // 过滤整个失效时会是 3 行，所以这个 len 断言才是有牙齿的那个。
    assert_eq!(entries.len(), 1, "{body}");
    assert_eq!(entries[0]["model"], json!("model-alpha"), "{body}");

    // 同一批数据不加 key_id：必须三行都在。顺带守住「可选参数不改变旧行为」。
    let (status, all) = request_json_on(&state, Method::GET, "/api/activity").await;
    assert_eq!(status, StatusCode::OK, "{all}");
    assert_eq!(all["entries"].as_array().map(|a| a.len()), Some(3), "{all}");
}

#[tokio::test]
async fn stats_without_key_id_keeps_returning_every_row() {
    // 兼容护栏：不带 key_id 必须是旧行为（两把密钥的行都在），
    // 否则「加个可选参数」就悄悄改变了既有调用方看到的东西。
    let state = shared_state("keyid_no_filter").await;
    let _ = seed_two_keys_with_logs(&state).await;

    let (status, body) =
        request_json_on(&state, Method::GET, "/api/stats?start=0&end=99999999999999").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["summary"]["total_requests"], json!(2), "{body}");
    assert_eq!(body["summary"]["total_input"], json!(1009), "{body}");
}

/// `read_body_from_local_logs` 的截断判据：真正的边界是「已收集的部分能解析成
/// JSON」，不是「下一行以 `[` + 数字 开头」—— 美化过的 JSON body 里一行以 `[12,`
/// 开头是数组元素，按旧判据会截断成非法 JSON（详情页回退到原文片段）。
/// 第二条钉的是安全阀：非 JSON 的 body 最多收 100 行，不能把整个文件吞掉。
#[test]
fn log_body_reader_stops_at_json_boundaries_and_at_the_safety_valve() {
    let prev_log_dir = std::env::var("LOG_DIR").ok();

    // 1) JSON 边界
    let json_dir = std::env::temp_dir().join("llmux-json-boundary-test");
    std::fs::create_dir_all(&json_dir).unwrap();
    std::fs::write(
        json_dir.join("llmux.log.70-01-01"),
        "[70-01-01 00:00:00] full request body (gpt-4o): {\"messages\": [\n[12,34]\n]}\n",
    )
    .unwrap();
    std::env::set_var("LOG_DIR", &json_dir);
    let body = llmux_server::routes::v1::helpers::read_body_from_local_logs(1_700_000_000_000, "gpt-4o", "request")
        .expect("body should be found");
    let parsed: Value = serde_json::from_str(&body).expect("body 必须是完整 JSON，不是被截断的片段");
    assert_eq!(parsed["messages"].as_array().unwrap().len(), 1, "{body}");

    // 2) 安全阀（单独目录：函数扫 LOG_DIR 下所有文件，同目录会互相污染）
    let junk_dir = std::env::temp_dir().join("llmux-safety-valve-test");
    std::fs::create_dir_all(&junk_dir).unwrap();
    let junk = (0..300).map(|i| format!("junk line {i}")).collect::<Vec<_>>().join("\n");
    std::fs::write(
        junk_dir.join("llmux.log.70-01-02"),
        format!("[70-01-02 00:00:00] full request body (gpt-4o): {junk}\n"),
    )
    .unwrap();
    std::env::set_var("LOG_DIR", &junk_dir);
    let capped = llmux_server::routes::v1::helpers::read_body_from_local_logs(1_700_000_000_000, "gpt-4o", "request")
        .expect("body should be found");
    assert!(
        capped.lines().count() <= 101,
        "安全阀应封顶 100 行，实际收了 {} 行",
        capped.lines().count()
    );

    match prev_log_dir {
        Some(v) => std::env::set_var("LOG_DIR", v),
        None => std::env::remove_var("LOG_DIR"),
    }
    let _ = std::fs::remove_dir_all(&json_dir);
    let _ = std::fs::remove_dir_all(&junk_dir);
}
