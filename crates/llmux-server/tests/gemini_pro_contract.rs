use axum::body::Body;
use http::{header, Method, Request, StatusCode};
use serde_json::{json, Value};

fn cookie_from(resp: &axum::response::Response) -> Option<String> {
    for val in resp.headers().get_all(header::SET_COOKIE) {
        if let Ok(s) = val.to_str() {
            if s.starts_with("llmux_session=") {
                return Some(s.split(';').next().unwrap_or("").to_string());
            }
        }
    }
    None
}

async fn login(app: &axum::Router) -> String {
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"username":"admin","password":"admin"}).to_string(),
        ))
        .unwrap();
    cookie_from(&llmux_server::test_request(app.clone(), req).await).expect("login cookie")
}

async fn call(
    app: &axum::Router,
    cookie: &str,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut b = Request::builder().method(method).uri(uri).header(header::COOKIE, cookie);
    if body.is_some() {
        b = b.header(header::CONTENT_TYPE, "application/json");
    }
    let req = b
        .body(body.map(|v| Body::from(v.to_string())).unwrap_or_else(Body::empty))
        .unwrap();
    let resp = llmux_server::test_request(app.clone(), req).await;
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn create_gemini_account(app: &axum::Router, cookie: &str, alias: &str) -> i64 {
    let (status, v) = call(
        app,
        cookie,
        Method::POST,
        "/api/accounts",
        Some(json!({
            "alias": alias,
            "provider_id": "gemini-pro",
            "category": "gemini-pro",
            "skip_validation": true,
            // 故意不传 api_key：OAuth 凭据由登录/导入端点写，不由账户表单写。
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    v["id"].as_i64().expect("account id")
}

#[tokio::test]
async fn gemini_pro_account_can_be_created_without_api_key_and_never_reveals_one() {
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state);
    let cookie = login(&app).await;
    let id = create_gemini_account(&app, &cookie, "gp-create").await;

    let (status, list) = call(&app, &cookie, Method::GET, "/api/accounts", None).await;
    assert_eq!(status, StatusCode::OK);
    let row = list
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == id)
        .expect("created account in list");
    assert_eq!(row["category"], "gemini-pro");
    assert_eq!(row["gemini_configured"], false);
    assert_eq!(
        row["chat_endpoint"],
        "https://daily-cloudcode-pa.googleapis.com/v1internal",
        "端点必须钉死在 Antigravity，忽略用户输入"
    );

    let (status, key) = call(
        &app,
        &cookie,
        Method::GET,
        &format!("/api/accounts/{id}/key"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(key["key"], "");
}

#[tokio::test]
async fn gemini_login_start_and_state_mismatch_are_safe() {
    std::env::set_var("GEMINI_OAUTH_CLIENT_ID", "test-client");
    std::env::set_var("GEMINI_OAUTH_CLIENT_SECRET", "test-secret");
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state);
    let cookie = login(&app).await;
    let id = create_gemini_account(&app, &cookie, "gp-login").await;

    let (status, start) = call(
        &app,
        &cookie,
        Method::POST,
        "/api/system/gemini-login",
        Some(json!({"account_id": id})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{start}");
    let sid = start["session_id"].as_str().unwrap().to_string();
    let auth_url = start["auth_url"].as_str().unwrap();
    assert!(auth_url.contains("code_challenge_method=S256"));
    assert!(auth_url.contains("access_type=offline"));
    // 会话视图不得回显 verifier / code / token。
    let text = start.to_string();
    assert!(!text.contains("code_verifier"));
    assert!(!text.contains("refresh_token"));
    assert!(!text.contains("access_token"));

    let (status, bad) = call(
        &app,
        &cookie,
        Method::POST,
        "/api/system/gemini-login/complete",
        Some(json!({"session_id": sid, "state": "wrong", "code": "4/xxx"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");

    let (status, cancelled) = call(
        &app,
        &cookie,
        Method::POST,
        "/api/system/gemini-login-cancel",
        Some(json!({"session_id": sid})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cancelled["session"]["status"], "failed");
}

#[tokio::test]
async fn login_endpoints_reject_non_gemini_pro_accounts() {
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state);
    let cookie = login(&app).await;
    let (status, account) = call(
        &app,
        &cookie,
        Method::POST,
        "/api/accounts",
        Some(json!({
            "alias": "plain",
            "provider_id": "custom",
            "api_key": "x",
            "chat_endpoint": "http://127.0.0.1:9/v1",
            "skip_validation": true,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{account}");
    let id = account["id"].as_i64().unwrap();

    let (status, _) = call(
        &app,
        &cookie,
        Method::POST,
        "/api/system/gemini-login",
        Some(json!({"account_id": id})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = call(
        &app,
        &cookie,
        Method::POST,
        "/api/system/gemini-login/import",
        Some(json!({"account_id": id, "oauth_creds_json": "{}"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn import_rejects_missing_refresh_token_before_any_network_call() {
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state);
    let cookie = login(&app).await;
    let id = create_gemini_account(&app, &cookie, "gp-import").await;

    let (status, v) = call(
        &app,
        &cookie,
        Method::POST,
        "/api/system/gemini-login/import",
        Some(json!({
            "account_id": id,
            "oauth_creds_json": {"access_token": "a"}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
    assert!(
        v.to_string().to_lowercase().contains("refresh_token"),
        "错误要说明缺 refresh_token：{v}"
    );
}