//! codex 账户 provider_id 归一契约（2026-12-19 生产故障）。
//!
//! 钉的行为：UI 建账户固定发 `provider_id=custom`（accounts.tsx 硬编码），
//! 而模型加载 / 拨测 / codex_update 全按 `provider_id` 解析协议。`category=codex`
//! 不归一 → 账户被当 custom 打 `{base_url}/models`，chatgpt.com 回 401，
//! 表现为「Codex Zhihao 建好后一个模型都加载不出来」。转发路径认 category，
//! 所以只有这些按 provider_id 选路的路径会错 —— 混合态最难排查。
//!
//! 两层修复各钉一条：
//!   1. 保存侧：category=codex → provider_id 归一为 codex（入库即干净）；
//!   2. 读侧：历史混合行（provider_id=custom + category=codex）加载时归一，
//!      不要求用户重新保存。

use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use axum::response::IntoResponse;
use serde_json::{json, Value};

/// codex 私有后端 mock：`GET /models` 回非标形状 `{"models":[{slug,…}]}`。
/// 任何未匹配路径也回同一形状，防止 custom 路径打到真实网络时报错掩盖断言。
async fn spawn_codex_models_upstream() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = axum::Router::new().fallback(|| async {
        (
            StatusCode::OK,
            axum::Json(json!({
                "models": [{"slug": "gpt-test-codex", "context_window": 400000, "display_name": "GPT Test Codex"}],
            })),
        )
            .into_response()
    });
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://{addr}")
}

async fn login(app: &axum::Router) -> String {
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({"username": "admin", "password": "admin"}).to_string()))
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
    let mut builder = Request::builder().method(method.clone()).uri(uri);
    if body.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    builder = builder.header(header::COOKIE, cookie);
    let req = builder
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

/// 保存侧：category=codex + provider_id=custom 的创建请求，
/// 必须入库为 provider_id=codex，且模型经 codex 路径从 mock 后端加载出来。
/// 修复前：provider_type=custom → 打账户 base_url（真实 chatgpt.com）→ 401/空 →
/// modelCount=0，断言变红。
#[tokio::test]
async fn saving_a_codex_account_with_custom_provider_id_is_normalized() {
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    let cookie = login(&app).await;
    let upstream = spawn_codex_models_upstream().await;
    llmux_server::codex_update::set_codex_backend_base_for_test(Some(upstream));

    let (status, body) = api(
        &app,
        &cookie,
        Method::POST,
        "/api/accounts",
        Some(json!({
            "alias": "codex-prov-test",
            "provider_id": "custom",
            "category": "codex",
            "api_key": "",
            "base_url": "https://chatgpt.com/backend-api/codex",
            "default_protocol": "responses",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    assert_eq!(
        body["modelCount"], 1,
        "模型必须经 codex 路径从 mock 后端加载（修复前走 custom 路径拿不到）"
    );

    let (status, list) = api(&app, &cookie, Method::GET, "/api/accounts", None).await;
    assert_eq!(status, StatusCode::OK);
    let acct = list
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["alias"] == "codex-prov-test")
        .expect("created account missing from list");
    assert_eq!(acct["provider_id"], "codex", "入库必须是 codex，不能留下混合态");
}

/// 读侧：历史混合行（provider_id=custom + category=codex）不要求重新保存 ——
/// get_active_accounts 加载时归一 provider_id，按 provider_id 选路的路径
/// （模型加载 / 拨测 / codex_update）因此走 codex。
#[tokio::test]
async fn legacy_mixed_codex_row_is_normalized_on_load() {
    let state = llmux_server::test_state().await;
    // 直接造一行混合态历史数据（api_key 走真实加密，读侧要解密成功才会加载）。
    let enc = llmux_core::crypto::encrypt_api_key("sk-test", &state.master_key).unwrap();
    sqlx::query(
        "INSERT INTO accounts (alias, provider_id, api_key, base_url, is_active, category) \
         VALUES ('codex-legacy-mixed', 'custom', ?, 'https://chatgpt.com/backend-api/codex', 1, 'codex')",
    )
    .bind(enc)
    .execute(&state.pool)
    .await
    .unwrap();

    let accounts =
        llmux_core::dispatcher::get_active_accounts(&state.pool, None, &state.master_key)
            .await
            .unwrap();
    let acct = accounts
        .iter()
        .find(|a| a.alias == "codex-legacy-mixed")
        .expect("mixed codex row must load");
    assert_eq!(acct.provider_id, "codex");
    assert_eq!(
        llmux_core::dispatcher::resolve_provider_type(None, &acct.provider_id),
        "codex",
        "按 provider_id 选路必须解析成 codex"
    );
}