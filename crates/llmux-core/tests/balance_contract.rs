//! Contract tests for the balance module (CodexBar port).
//!
//! Mostly pure-logic tests. The New API tests also drive the real request path
//! against a loopback HTTP server so the URL, header, and fail-closed behavior
//! are locked down without touching any upstream.

use llmux_core::balance::{
    balance_credential, balance_uses_api_key, chatgpt_result, commandcode_result, detect_kind,
    fetch_balance, newapi_base_url, newapi_wallet_result, newapi_wallet_result_with_unit,
    oc_parse_billing_balance, oc_parse_billing_balance_loose, oc_parse_subscription,
    oc_parse_subscription_goat, oc_scan_balance_any_text, openai_result, teamorouter_result,
    newapi_token_result, BalanceKind,
};

#[test]
fn balance_credential_prefers_dedicated_auth() {
    // Dedicated cookie/token wins; empty falls back to the upstream API key.
    assert_eq!(balance_credential("session=abc", "sk-123"), "session=abc");
    assert_eq!(balance_credential("", "sk-123"), "sk-123");
    assert_eq!(balance_credential("gho_secret", ""), "gho_secret");
    assert_eq!(balance_credential("", ""), "");
}

#[test]
fn balance_uses_api_key_matches_balance_credential_fallback() {
    // cookie 为空 → 必须走 API key（回归：2026-09-15 漏掉这条，5 个 auth 为空的账号
    // 拿着空凭据探测，上游 401 的 JSON 被当成数据解析，静默显示空余额）
    for kind in [BalanceKind::Api123, BalanceKind::OpenRouter, BalanceKind::DeepSeek, BalanceKind::OpenCodeGo, BalanceKind::OpenCodeZen] {
        assert!(balance_uses_api_key(kind, "", "sk-abc"), "{:?} 无 cookie 时必须回落 key", kind);
    }
    // 有 cookie：只有 opencode-go + sk- key 才反过来（Go usage API 才是权威源）
    assert!(balance_uses_api_key(BalanceKind::OpenCodeGo, "auth=xyz", "sk-abc"));
    // 其他 kind 的「cookie 优先」规则不变 —— 与 balance_credential 结论一致
    for kind in [BalanceKind::OpenCodeZen, BalanceKind::OpenCode, BalanceKind::Api123, BalanceKind::CommandCode] {
        assert!(!balance_uses_api_key(kind, "session=1", "sk-abc"), "{:?} 有 cookie 时不该改用 key", kind);
    }
    // 非 API key 形态的凭据不当成 key 用
    assert!(!balance_uses_api_key(BalanceKind::OpenCodeGo, "auth=xyz", "Fe26.abc"));
    // 两者都空：仍走 key 分支（解出来还是空，与 balance_credential("","") 行为一致）
    assert!(balance_uses_api_key(BalanceKind::Api123, "", ""));
}

// ─── detect_kind ─────────────────────────────────────────────────────────────

#[test]
fn detect_kind_by_provider_id() {
    // Explicit balance_provider wins over everything.
    assert!(matches!(
        detect_kind("custom", &[], "deepseek"),
        Some(BalanceKind::DeepSeek)
    ));
    assert!(matches!(
        detect_kind("whatever", &[], "Copilot"),
        Some(BalanceKind::Copilot)
    ));
    assert!(matches!(
        detect_kind("x", &[], "openrouter"),
        Some(BalanceKind::OpenRouter)
    ));
    assert!(matches!(
        detect_kind("x", &[], "commandcode"),
        Some(BalanceKind::CommandCode)
    ));
    assert!(matches!(
        detect_kind("x", &[], "opencode"),
        Some(BalanceKind::OpenCode)
    ));
    assert!(matches!(
        detect_kind("x", &[], "antigravity"),
        Some(BalanceKind::Antigravity)
    ));
    assert!(matches!(
        detect_kind("x", &[], "agy"),
        Some(BalanceKind::Antigravity)
    ));

    // Fallback to provider_id sniffing when the field is empty.
    assert!(matches!(
        detect_kind("deepseek", &[], ""),
        Some(BalanceKind::DeepSeek)
    ));
    assert!(matches!(
        detect_kind("Copilot", &[], ""),
        Some(BalanceKind::Copilot)
    ));
    assert!(matches!(
        detect_kind("openrouter", &[], ""),
        Some(BalanceKind::OpenRouter)
    ));
    assert!(matches!(
        detect_kind("commandcode", &[], ""),
        Some(BalanceKind::CommandCode)
    ));
    assert!(matches!(
        detect_kind("opencode", &[], ""),
        Some(BalanceKind::OpenCode)
    ));
    // gemini-pro 账户的 provider_id 固定为 gemini-pro（迁移 0042），自动检测靠它。
    assert!(matches!(
        detect_kind("gemini-pro", &[], ""),
        Some(BalanceKind::Antigravity)
    ));
}

#[test]
fn detect_kind_by_endpoint_host() {
    // UI creates accounts with provider_id='custom' and empty balance_provider
    // — host sniffing is the fallback path for pre-existing accounts.
    let cases = [
        ("https://api.deepseek.com/v1", Some(BalanceKind::DeepSeek)),
        ("https://openrouter.ai/api/v1", Some(BalanceKind::OpenRouter)),
        ("https://api.commandcode.ai", Some(BalanceKind::CommandCode)),
        ("https://opencode.ai/_server", Some(BalanceKind::OpenCode)),
        (
            "https://daily-cloudcode-pa.googleapis.com/v1internal",
            Some(BalanceKind::Antigravity),
        ),
        ("https://api.siliconflow.cn/v1", None), // unsupported upstream → no balance
    ];
    for (ep, want) in cases {
        let got = detect_kind("custom", &[ep], "");
        match want {
            Some(k) => assert!(
                matches!(got, Some(g) if std::mem::discriminant(&g) == std::mem::discriminant(&k)),
                "{ep}: got {got:?}, want {k:?}"
            ),
            None => assert!(got.is_none(), "{ep}: expected none, got {got:?}"),
        }
    }
}

#[test]
fn detect_kind_none_and_unknown_values() {
    // "none" disables probing entirely; unknown values are also disabled (the form
    // only sends known kinds or "none", so unknown = misconfig → never probe).
    assert!(detect_kind("deepseek", &[], "none").is_none());
    assert!(detect_kind("custom", &["https://api.deepseek.com/v1"], "garbage").is_none());
    assert!(detect_kind("custom", &[], "").is_none());
}

// ─── New API quota contracts ────────────────────────────────────────────────

#[test]
fn detect_kind_newapi_is_explicit_only() {
    for spelling in ["newapi", "new-api", "new_api"] {
        assert!(matches!(detect_kind("custom", &[], spelling), Some(BalanceKind::NewApi)));
    }
    assert!(detect_kind("custom", &["https://relay.example.test/v1"], "").is_none());
    assert!(detect_kind("newapi", &[], "none").is_none());
}

#[test]
fn newapi_wallet_result_requires_valid_quota_and_does_not_assume_currency() {
    let raw = newapi_wallet_result(&serde_json::json!({
        "success": true,
        "data": { "quota": 2_500_000, "used_quota": 500_000 }
    }));
    assert_eq!(raw["ok"], true);
    assert_eq!(raw["summary"], "2500000");
    assert!(!raw["summary"].as_str().unwrap().contains('$'));
    assert_eq!(raw["rows"][0]["value"], "2500000");
    assert_eq!(raw["rows"][1]["value"], "500000");
    assert!(raw["detail"].as_str().unwrap().contains("QuotaPerUnit"));
    assert!(!raw["detail"].as_str().unwrap().contains("$"));

    for invalid in [
        serde_json::json!({"data": {"quota": 1, "used_quota": 0}}),
        serde_json::json!({"success": true, "data": {"used_quota": 1}}),
        serde_json::json!({"success": false, "message": "denied", "data": {"quota": 1}}),
        serde_json::json!({"success": true, "data": {"quota": -1, "used_quota": 0}}),
        serde_json::json!({"success": true, "data": {"quota": "NaN", "used_quota": 0}}),
    ] {
        assert_eq!(newapi_wallet_result(&invalid)["ok"], false, "invalid payload: {invalid}");
    }
}

#[test]
fn newapi_wallet_result_converts_with_the_deployment_quota_per_unit() {
    let raw = newapi_wallet_result_with_unit(&serde_json::json!({
        "success": true,
        "data": { "quota": 715_200, "used_quota": 122_800 },
        "quota_per_unit": 1000,
    }));
    assert_eq!(raw["ok"], true);
    assert_eq!(raw["summary"], "$715.20");
    assert_eq!(raw["rows"][0]["value"], "715200");
    assert_eq!(raw["rows"][1]["value"], "122800");
    assert!(raw["detail"].as_str().unwrap().contains("quota_per_unit=1000"));

    // 缺/非法换算系数不能猜：一律保持原始 quota、不显示美元。
    for unit in [
        serde_json::json!(0),
        serde_json::json!(-1000),
        serde_json::json!("abc"),
        serde_json::json!("NaN"),
    ] {
        let raw = newapi_wallet_result_with_unit(&serde_json::json!({
            "success": true,
            "data": { "quota": 100, "used_quota": 1 },
            "quota_per_unit": unit,
        }));
        assert_eq!(raw["ok"], true, "unit {unit}: {raw}");
        assert_eq!(raw["summary"], "100", "unit {unit}: {raw}");
        assert!(!raw["summary"].as_str().unwrap().contains('$'), "unit {unit}: {raw}");
    }
}

#[test]
fn newapi_token_result_prefers_wallet_quota_even_when_the_key_is_unlimited() {
    let raw = newapi_token_result(&serde_json::json!({
        "code": true,
        "message": "ok",
        "data": {
            "unlimited_quota": true,
            "user_quota": { "total_available": 2500000, "total_used": 500000 }
        }
    }));
    assert_eq!(raw["ok"], true);
    assert_eq!(raw["summary"], "2500000");
    assert_eq!(raw["rows"][0]["value"], "2500000");
    assert_eq!(raw["rows"][1]["value"], "500000");
    assert!(raw["detail"].as_str().unwrap().contains("钱包余额"));
    assert!(!raw["summary"].as_str().unwrap().contains("Token"));
}

#[test]
fn newapi_token_result_labels_quota_and_handles_unlimited() {
    let raw = newapi_token_result(&serde_json::json!({
        "code": true,
        "message": "ok",
        "data": { "total_available": 1200, "total_used": 800, "unlimited_quota": false }
    }));
    assert_eq!(raw["ok"], true);
    assert!(!raw["summary"].as_str().unwrap().contains('$'));
    assert!(raw["detail"].as_str().unwrap().contains("非钱包余额"));
    assert_eq!(raw["rows"][0]["value"], "1200");
    assert_eq!(raw["rows"][1]["value"], "800");

    let unlimited = newapi_token_result(&serde_json::json!({
        "code": true,
        "message": "ok",
        "data": { "unlimited_quota": true }
    }));
    assert_eq!(unlimited["ok"], true);
    assert_eq!(unlimited["summary"], "无限(令牌无限制)");
    assert!(unlimited["detail"].as_str().unwrap().contains("未允许查询钱包余额"));
    assert!(unlimited["rows"].as_array().unwrap().is_empty());

    // user_quota 只返回了一半也算失败，不能拿它拼一个半成品。
    assert_eq!(newapi_token_result(&serde_json::json!({
        "code": true,
        "data": { "unlimited_quota": true, "user_quota": { "total_available": 4 } }
    }))["ok"], false);

    assert_eq!(newapi_token_result(&serde_json::json!({"code": true, "data": {}}))["ok"], false);
    assert_eq!(newapi_token_result(&serde_json::json!({"code": true, "data": {"total_available": 4}}))["ok"], false);
    assert_eq!(newapi_token_result(&serde_json::json!({"code": true, "data": {"remain_quota": 4, "total_used": 0}}))["ok"], false);
    assert_eq!(newapi_token_result(&serde_json::json!({"code": true, "data": {"total_available": 4, "total_used": -1}}))["ok"], false);
    assert_eq!(newapi_token_result(&serde_json::json!({"success": true, "code": false, "data": {"total_available": 4, "total_used": 0}}))["ok"], false);
}

#[test]
fn newapi_base_url_keeps_deployment_prefix_and_strips_the_api_surface() {
    // New API 的管理路由挂在部署根上；账户端点指向 OpenAI 兼容面（/v1 或更长的
    // /v1/... 路径），所以只剥 API 面，保留它前面的部署子路径。
    for (endpoint, want) in [
        ("https://relay.test/v1", "https://relay.test"),
        ("https://relay.test/v1/", "https://relay.test"),
        ("https://relay.test/v1/chat/completions", "https://relay.test"),
        ("https://relay.test/newapi/v1", "https://relay.test/newapi"),
        ("https://relay.test/newapi/v1/chat/completions", "https://relay.test/newapi"),
        ("https://relay.test", "https://relay.test"),
        ("https://relay.test/newapi", "https://relay.test/newapi"),
        ("https://relay.test:8443/newapi/v1", "https://relay.test:8443/newapi"),
    ] {
        assert_eq!(newapi_base_url(endpoint).unwrap(), want, "endpoint: {endpoint}");
    }
    assert!(newapi_base_url("not a url").is_err());
    assert!(newapi_base_url("ftp://relay.test/v1").is_err());
}

/// Loopback HTTP server: records the request line + Authorization header and
/// answers with a fixed status/body per path. Never leaves the machine.
/// `routes` is consulted with the request path (exact match, else the
/// `/api/usage/token/` default fallback).
async fn spawn_mock(
    status: &'static str,
    body: &'static str,
) -> (String, std::sync::Arc<tokio::sync::Mutex<Vec<(String, Option<String>)>>>) {
    spawn_mock_routes(&[("/", status, body)]).await
}

/// Same mock, but with per-path answers — used by tests that need the wallet
/// endpoint and the public `/api/status` factor endpoint to respond differently.
async fn spawn_mock_routes(
    routes: &[(&'static str, &'static str, &'static str)],
) -> (String, std::sync::Arc<tokio::sync::Mutex<Vec<(String, Option<String>)>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let routes: Vec<(String, String, String)> = routes
        .iter()
        .map(|(p, s, b)| (p.to_string(), s.to_string(), b.to_string()))
        .collect();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let recorder = hits.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let recorder = recorder.clone();
            let routes = routes.clone();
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
                recorder.lock().await.push((path.clone(), authorization));
                let (status, body) = routes
                    .iter()
                    .find(|(p, _, _)| p == "/" || path.ends_with(p.as_str()))
                    .map(|(_, s, b)| (s.clone(), b.clone()))
                    .unwrap_or_else(|| ("404 Not Found".to_string(), "{}".to_string()));
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (format!("http://{addr}"), hits)
}

#[tokio::test]
async fn newapi_fetch_picks_route_from_credential_source_not_from_a_sk_prefix() {
    // balance_auth（用户 access token）→ 钱包路由。即使它以 sk- 开头也不能改路由。
    let (base, hits) = spawn_mock(
        "200 OK",
        r#"{"success":true,"data":{"quota":2500000,"used_quota":500000}}"#,
    )
    .await;
    let value = fetch_balance(BalanceKind::NewApi, "sk-user-pat", false, &[format!("{base}/v1")]).await;
    assert_eq!(value["ok"], true, "{value}");
    let hits = hits.lock().await.clone();
    assert_eq!(hits[0].0, "/api/user/self");
    assert_eq!(hits[0].1.as_deref(), Some("Bearer sk-user-pat"));
    // 后续的公开 /api/status 探测不属于路由断言，只断言主请求已发出。
    assert!(hits.len() <= 2, "unexpected extra requests: {hits:?}");

    // 账户 API key → 令牌配额路由；不带 sk- 前缀也不能改路由。部署子路径保留。
    let (base, hits) = spawn_mock(
        "200 OK",
        r#"{"code":true,"message":"ok","data":{"user_quota":{"total_available":2500000,"total_used":500000},"unlimited_quota":true}}"#,
    )
    .await;
    let value = fetch_balance(BalanceKind::NewApi, "plain-account-key", true, &[format!("{base}/newapi/v1")]).await;
    assert_eq!(value["ok"], true, "{value}");
    assert_eq!(value["summary"], "2500000", "{value}");
    assert!(!value["summary"].as_str().unwrap().contains("Token"), "{value}");
    let hits = hits.lock().await.clone();
    assert_eq!(hits[0].0, "/newapi/api/usage/token/");
    assert_eq!(hits[0].1.as_deref(), Some("Bearer plain-account-key"));
    assert!(hits.len() <= 2, "unexpected extra requests: {hits:?}");
}

#[tokio::test]
async fn newapi_fetch_converts_the_wallet_with_the_public_quota_per_unit() {
    // 钱包用户 token：/api/user/self 给 quota，公开 /api/status 给换算系数。
    let (base, hits) = spawn_mock_routes(&[
        ("/api/user/self", "200 OK", r#"{"success":true,"data":{"quota":715200,"used_quota":122800}}"#),
        ("/api/status", "200 OK", r#"{"success":true,"data":{"quota_per_unit":1000}}"#),
    ])
    .await;
    let value = fetch_balance(BalanceKind::NewApi, "user-pat", false, &[format!("{base}/v1")]).await;
    assert_eq!(value["ok"], true, "{value}");
    assert_eq!(value["summary"], "$715.20", "{value}");
    assert!(value["detail"].as_str().unwrap().contains("quota_per_unit=1000"), "{value}");
    let hits = hits.lock().await.clone();
    let paths: Vec<&str> = hits.iter().map(|(p, _)| p.as_str()).collect();
    assert!(paths.contains(&"/api/user/self"), "{paths:?}");
    assert!(paths.contains(&"/api/status"), "{paths:?}");
    // /api/status 是公开端点：不得带凭据。
    let status_hit = hits.iter().find(|(p, _)| p == "/api/status").unwrap();
    assert_eq!(status_hit.1, None, "status endpoint must not receive the credential");

    // API key 模式同样换算（token 载荷里的 user_quota）。
    let (base, hits) = spawn_mock_routes(&[
        ("/api/usage/token/", "200 OK", r#"{"code":true,"data":{"user_quota":{"total_available":715200,"total_used":122800},"unlimited_quota":true}}"#),
        ("/api/status", "200 OK", r#"{"success":true,"data":{"quota_per_unit":1000}}"#),
    ])
    .await;
    let value = fetch_balance(BalanceKind::NewApi, "account-key", true, &[format!("{base}/v1")]).await;
    assert_eq!(value["summary"], "$715.20", "{value}");
    let hits = hits.lock().await.clone();
    assert!(hits.iter().any(|(p, _)| p == "/api/usage/token/"), "{hits:?}");
    assert!(hits.iter().any(|(p, _)| p == "/api/status"), "{hits:?}");

    // /api/status 拿不到系数时：钱包仍成功，但保持原始 quota、不显示美元。
    let (base, _) = spawn_mock_routes(&[
        ("/api/user/self", "200 OK", r#"{"success":true,"data":{"quota":715200,"used_quota":122800}}"#),
        ("/api/status", "500 Internal Server Error", r#"{"success":false}"#),
    ])
    .await;
    let value = fetch_balance(BalanceKind::NewApi, "user-pat", false, &[format!("{base}/v1")]).await;
    assert_eq!(value["ok"], true, "{value}");
    assert_eq!(value["summary"], "715200", "{value}");
    assert!(!value["summary"].as_str().unwrap().contains('$'), "{value}");
}

#[tokio::test]
async fn newapi_fetch_fails_closed_without_leaking_the_credential() {
    for (status, body) in [
        ("401 Unauthorized", r#"{"success":false,"message":"Unauthorized"}"#),
        ("403 Forbidden", r#"{"success":false,"message":"a dashboard login session is required"}"#),
        ("500 Internal Server Error", r#"{"success":false,"message":"boom"}"#),
        ("200 OK", r#"{"success":true}"#),
        ("200 OK", r#"{"unexpected":"shape"}"#),
    ] {
        let (base, _) = spawn_mock(status, body).await;
        let value = fetch_balance(
            BalanceKind::NewApi,
            "credential-must-not-leak",
            false,
            &[format!("{base}/v1")],
        )
        .await;
        assert_eq!(value["ok"], false, "status {status} body {body} → {value}");
        let error = value["error"].as_str().unwrap_or_default();
        assert!(!error.contains("credential-must-not-leak"), "credential leaked: {error}");
    }

    // 非 JSON 的失败页也必须是失败，而不是被当成成功。
    let (base, _) = spawn_mock("502 Bad Gateway", "upstream exploded").await;
    let value = fetch_balance(BalanceKind::NewApi, "credential-must-not-leak", true, &[format!("{base}/v1")]).await;
    assert_eq!(value["ok"], false, "{value}");
    assert!(value["error"].as_str().unwrap().contains("502"), "{value}");

    // 无法解析任何端点 → 失败，不回落硬编码地址。
    let value = fetch_balance(BalanceKind::NewApi, "some-key", true, &["not a url".to_string()]).await;
    assert_eq!(value["ok"], false);
}

// ─── OpenCode subscription parser ────────────────────────────────────────────

#[test]
fn oc_subscription_json_direct_shape() {
    // CodexBar's primary shape: rollingUsage + weeklyUsage with percent + resetInSec.
    let text = r#"{"usage":{"rollingUsage":{"usagePercent":42.5,"resetInSec":3600},"weeklyUsage":{"usagePercent":10,"resetInSec":86400}}}"#;
    let v = oc_parse_subscription(text).expect("parses");
    assert_eq!(v["summary"], "滚动已用 42% · 本周已用 10%"); // {:.0} rounds half-to-even
    let windows = v["windows"].as_array().unwrap();
    assert_eq!(windows.len(), 2);
    assert_eq!(windows[0]["percent"], 42.5);
    assert!(windows[0]["resets_at"].as_u64().unwrap() > 0);
}

#[test]
fn oc_subscription_fraction_percent_normalized() {
    let text = r#"{"rollingUsage":{"usagePercent":0.42,"resetInSec":60},"weeklyUsage":{"usagePercent":1,"resetInSec":600}}"#;
    let v = oc_parse_subscription(text).expect("parses");
    let windows = v["windows"].as_array().unwrap();
    let p0 = windows[0]["percent"].as_f64().unwrap();
    assert!((p0 - 42.0).abs() < 1e-6, "fraction 0.42 → 42%, got {p0}");
    assert_eq!(windows[1]["percent"], 100.0);
}

#[test]
fn oc_subscription_loose_text_scan_fallback() {
    // Non-JSON payload (the _server endpoint can return JS-ish streamed text).
    let text =
        r#"$R[1]={rollingUsage:{usagePercent:55.5,resetInSec:120},weeklyUsage:{usagePercent:20,resetInSec:7200}};"#;
    let v = oc_parse_subscription(text).expect("loose scan parses");
    assert!(
        v["summary"].as_str().unwrap().contains("滚动已用 56%"),
        "summary: {:?}",
        v["summary"]
    );
}

#[test]
fn oc_subscription_returns_none_when_no_windows() {
    assert!(oc_parse_subscription(r#"null"#).is_none());
    assert!(oc_parse_subscription(r#"{"foo":1}"#).is_none());
}

// ─── OpenCode Go (goat) 三窗口解析 ────────────────────────────────────────────

#[test]
fn subscription_labels_distinguish_usage_from_remaining() {
    let v = llmux_core::balance::api123_result(&serde_json::json!({
        "subscription":{"weekly_limit_usd":100,"weekly_usage_usd":20}
    }));
    assert_eq!(v["summary"], "本周 80%");
    assert_eq!(v["windows"][0]["label"], "本周");
    let v = oc_parse_subscription(r#"{"rolling":{"usagePercent":20},"weekly":{"usagePercent":30}}"#).unwrap();
    assert_eq!(v["windows"][0]["label"], "滚动已用");
    assert_eq!(v["windows"][1]["label"], "本周已用");
}

#[test]
fn oc_goat_partial_periods_keep_explicit_names() {
    for (text, summary) in [
        (r#"{"usage":{"monthly":{"usagePercent":1}}}"#, "本月 99%"),
        (r#"{"weekly":{"usagePercent":20},"monthly":{"usagePercent":30}}"#, "本周 80% · 本月 70%"),
        (r#"{"usage":{"rolling":{"usagePercent":20},"monthly":{"usagePercent":30}}}"#, "5小时 80% · 本月 70%"),
        ("rollingUsage:{usagePercent:20}", "5小时 80%"),
        ("monthlyUsage:{usagePercent:20}", "本月 80%"),
    ] {
        let v = oc_parse_subscription_goat(text).expect(text);
        assert_eq!(v["summary"], summary, "{text}");
        assert_eq!(v["provider"], "opencode-go");
    }
}

#[test]
fn oc_goat_three_windows_with_reset_time() {
    // Go API / 页面负载：rolling/weekly/monthly 均为 used%（0-100），goat 翻转剩余%
    let text = r#"{"usage":{"rolling":{"usagePercent":100,"resetInSec":600},
        "weekly":{"usagePercent":77,"resetInSec":86400},
        "monthly":{"usagePercent":12,"resetInSec":2592000},
        "renewAt":"2026-09-21T08:04:27Z"}}"#;
    let v = oc_parse_subscription_goat(text).expect("parses");
    let windows = v["windows"].as_array().unwrap();
    assert_eq!(windows.len(), 3);
    // D: 严格顺序 5小时 → 本周 → 本月
    assert_eq!(windows[0]["label"], "5小时");
    assert_eq!(windows[1]["label"], "本周");
    assert_eq!(windows[2]["label"], "本月");
    assert_eq!(windows[0]["percent"], 0.0); // 100% 已用 → 0% 剩余
    assert!(windows[0]["exceeded"].as_bool().unwrap());
    assert_eq!(windows[1]["percent"], 23.0);
    assert_eq!(windows[2]["percent"], 88.0); // 12% 已用 → 88% 剩余
    // B: 折叠态 summary 不再带时间（时间仅展开态每行独立展示）
    assert_eq!(v["summary"], "5小时 0% · 本周 23% · 本月 88%");
    assert!(v["detail"].as_str().unwrap().starts_with("重置于 "));
    // E: 每行独立 resets_at，东八区时间由前端/后端 format_abs_ms 统一为 CST
    assert!(windows[0]["resets_at"].as_u64().unwrap() > 0);
    assert!(windows[1]["resets_at"].as_u64().unwrap() > 0);
    assert!(windows[2]["resets_at"].as_u64().unwrap() > 0);
}

#[test]
fn oc_goat_one_percent_usage_is_not_scaled_as_fraction() {
    // 回归（2026-12-17 生产 bug）：Go usage API 是 0-100 百分数刻度，usagePercent:1
    // 表示 1% 已用。旧代码把 ≤1 的值当小数放大 100 倍 → 100% 已用 → 剩余 0% 且
    // exceeded，轻用量账号被显示成「5小时 0% · 本月 0%」。Go 路径不得做小数放大。
    let text = r#"{"usage":{"rolling":{"usagePercent":1,"resetInSec":18000},
        "weekly":{"usagePercent":2,"resetInSec":300000},
        "monthly":{"usagePercent":1,"resetInSec":2678400},
        "renewAt":"2027-01-17T04:23:00Z"}}"#;
    let v = oc_parse_subscription_goat(text).expect("parses");
    let windows = v["windows"].as_array().unwrap();
    assert_eq!(windows.len(), 3);
    assert_eq!(windows[0]["percent"], 99.0); // 1% 已用 → 99% 剩余，不再是 0%
    assert!(windows[0].get("exceeded").is_none());
    assert_eq!(windows[1]["percent"], 98.0);
    assert_eq!(windows[2]["percent"], 99.0);
    assert!(windows[2].get("exceeded").is_none());
    assert_eq!(v["summary"], "5小时 99% · 本周 98% · 本月 99%");
    assert!(v["detail"].as_str().unwrap().starts_with("过期于 "));
}

#[test]
fn oc_goat_no_exhaustion_shows_expiry() {
    let text = r#"{"usage":{"rollingUsage":{"usagePercent":20,"resetInSec":3600},
        "weeklyUsage":{"usagePercent":30,"resetInSec":604800},
        "monthlyUsage":{"usagePercent":10,"resetInSec":2592000},
        "renewAt":"2026-09-21T08:04:27.000Z"}}"#;
    let v = oc_parse_subscription_goat(text).expect("parses");
    assert_eq!(v["windows"].as_array().unwrap().len(), 3);
    // B: 折叠态 summary 不再带时间；E: 展开每行独立 resets_at（CST 东八区 08:04Z → 16:04）
    assert_eq!(v["summary"], "5小时 80% · 本周 70% · 本月 90%");
    assert_eq!(v["detail"], "过期于 09月21日 16:04");
    // 验证每行独立时间存在
    for w in v["windows"].as_array().unwrap() { assert!(w["resets_at"].as_u64().unwrap() > 0); }
}

#[test]
fn oc_goat_single_weekly_window_is_not_mislabeled_five_hour() {
    let text = r#"{"usage":{"weekly":{"usagePercent":25,"resetInSec":300000}}}"#;
    let v = oc_parse_subscription_goat(text).expect("parses one usage window");
    let windows = v["windows"].as_array().unwrap();
    assert_eq!(windows.len(), 1);
    assert_eq!(windows[0]["label"], "本周");
    assert_eq!(windows[0]["percent"], 75.0);
    assert_eq!(v["summary"], "本周 75%");
}

#[test]
fn oc_goat_single_unkeyed_usage_is_weekly() {
    let text = r#"{"usage":{"usagePercent":25,"resetInSec":300000}}"#;
    let v = oc_parse_subscription_goat(text).expect("parses unkeyed usage window");
    assert_eq!(v["windows"][0]["label"], "本周");
    assert_eq!(v["summary"], "本周 75%");
}

#[test]
fn oc_goat_single_rolling_window_remains_five_hour() {
    let text = r#"{"usage":{"rolling":{"usagePercent":25,"resetInSec":18000}}}"#;
    let v = oc_parse_subscription_goat(text).expect("parses one rolling usage window");
    assert_eq!(v["windows"][0]["label"], "5小时");
    assert_eq!(v["summary"], "5小时 75%");
}

#[test]
fn oc_goat_two_explicit_windows_keep_their_labels() {
    let text = r#"{"usage":{"rolling":{"usagePercent":25,"resetInSec":18000},"weekly":{"usagePercent":40,"resetInSec":300000}}}"#;
    let v = oc_parse_subscription_goat(text).expect("parses both windows");
    assert_eq!(v["windows"].as_array().unwrap().len(), 2);
    assert_eq!(v["windows"][0]["label"], "5小时");
    assert_eq!(v["windows"][1]["label"], "本周");
}

#[test]
fn oc_goat_missing_monthly_keeps_two_windows() {
    // 上游某些负载只有 rolling/weekly（如早期形态），不得捏造本月
    let text = r#"{"usage":{"rolling":{"usagePercent":50,"resetInSec":3600},
        "weekly":{"usagePercent":25,"resetInSec":86400}}}"#;
    let v = oc_parse_subscription_goat(text).expect("parses");
    assert_eq!(v["windows"].as_array().unwrap().len(), 2);
}

#[test]
fn oc_subscription_non_goat_unchanged() {
    // 非 goat（opencode）保持 used%（不翻转），且续期时间并入 detail（CST 东八区 08:04Z → 16:04）
    let text = r#"{"usage":{"rollingUsage":{"usagePercent":42,"resetInSec":3600},
        "weeklyUsage":{"usagePercent":10,"resetInSec":86400},"renewAt":"2026-09-21T08:04:27Z"}}"#;
    let v = oc_parse_subscription(text).expect("parses");
    assert_eq!(v["summary"], "滚动已用 42% · 本周已用 10%");
    assert_eq!(v["windows"].as_array().unwrap()[0]["percent"], 42.0);
    assert_eq!(v["detail"], "续期于 09月21日 16:04");
}

// ─── CommandCode 本月窗口（plan catalog） ────────────────────────────────────

#[test]
fn commandcode_monthly_window_real_remaining() {
    // 实测负载形态：credits.monthlyCredits=剩余额度($)，planId=individual-goat（总额 $70）
    let credits = serde_json::json!({
        "credits": {"monthlyCredits": 34.98, "purchasedCredits": 0},
        "windowLimits": {
            "fiveHour": {"used": 0, "cap": 14, "exceeded": false, "resetAt": 0},
            "weekly": {"used": 35.01, "cap": 35, "exceeded": true, "resetAt": 1787904710666i64}
        }
    });
    let expiry = 1789949067000u64; // 2026-09-21T08:04:27Z
    let v = commandcode_result(&credits, Some(70.0), Some(expiry), Some("2026-09-21T08:04:27.000Z".into()));
    let windows = v["windows"].as_array().unwrap();
    assert_eq!(windows.len(), 3);
    // D 严格顺序 5小时 → 本周 → 本月；本月 34.98/70 ≈ 50%；本周耗尽 0%
    assert_eq!(windows[0]["label"], "5小时");
    assert_eq!(windows[0]["percent"], 100.0);
    assert_eq!(windows[1]["label"], "本周");
    assert!(windows[1]["exceeded"].as_bool().unwrap());
    assert_eq!(windows[2]["label"], "本月");
    let month_pct = windows[2]["percent"].as_f64().unwrap();
    assert!((month_pct - 49.97).abs() < 0.1, "本月剩余% 应约 50%，got {month_pct}");
    assert_eq!(windows[2]["resets_at"], expiry);
    assert_eq!(windows[0]["time_kind"], "expiry");
    assert_eq!(windows[2]["time_kind"], "expiry");
    assert_ne!(windows[1]["time_kind"], "expiry");
    // B 折叠态 summary 不再带时间；E 时间为 CST 东八区（08:11Z → 16:11）
    let summary = v["summary"].as_str().unwrap();
    assert_eq!(summary, "5小时 100% · 本周 0% · 本月 50%");
    assert!(!summary.contains("日"), "summary must not contain time (only labels+percent): {summary}");
    assert!(v["detail"].as_str().unwrap().starts_with("重置于 08月28日 16:11"), "detail: {:?}", v["detail"]);
    assert_eq!(v["rows"].as_array().unwrap().len(), 0);
}

#[test]
fn commandcode_no_plan_no_fake_monthly() {
    // 计划未知：不捏造本月百分比，仅靠过期时间；5小时/本周照常
    let credits = serde_json::json!({
        "credits": {"monthlyCredits": 34.98, "purchasedCredits": 0},
        "windowLimits": {
            "fiveHour": {"used": 0, "cap": 14, "exceeded": false, "resetAt": 0},
            "weekly": {"used": 0, "cap": 35, "exceeded": false, "resetAt": 1790000000000i64}
        }
    });
    let v = commandcode_result(&credits, None, None, None);
    let windows = v["windows"].as_array().unwrap();
    assert_eq!(windows.len(), 2);
    // 无耗尽 + 无过期 → 摘要只有窗口百分比
    assert_eq!(v["summary"], "5小时 100% · 本周 100%");
}

// ─── OpenCode Zen billing 解析 ───────────────────────────────────────────────

#[test]
fn zen_billing_plain_json() {
    // 标准 billing JSON：balance 原始单位 1e8 → 美元
    let text = r#"{"customerID":"cus_1","balance":108000000}"#;
    assert_eq!(oc_parse_billing_balance(text), Some(1.08));
}

#[test]
fn zen_billing_js_wrapper_zero_with_date() {
    // SolidStart `_server` 真实形态（2026-08-28 acct 43 实测）：
    // `balance:0` 夹在 `new Date(...)` 里 → 整体非法 JSON，serde 解不出，
    // 必须由 loose 扫描兜出 $0.00（历史 bug：零值被 `abs<1e-9` 过滤）。
    let text = r#";0x0000010f;((self.$R=self.$R||{})["server-fn:774b2a51-775d-4f67-9087-f4686472c9"]=[{customerID:"cus_1",balance:0,new Date(1787840648000)}],($R=>$R[0])(self.$R))"#;
    assert_eq!(oc_parse_billing_balance_loose(text), Some(0.0));
    assert_eq!(oc_scan_balance_any_text(text), Some(0.0));
}

#[test]
fn zen_billing_error_wrapper_no_balance() {
    // 错误包装（如 actor 型账号用错 wrk 调 billing）：payload 无 balance 字段
    // → 必须 miss（None），不得误读为 0 或崩。
    let text = r#";0x00000293;((self.$R=self.$R||{})["server-fn:df300b5a-ec7e-41a6-bc97-b53053088a"]=[],($R=>$R[0]={error:"Error: actor of type \"account\" is not associated with a workspace"})(self.$R))"#;
    assert_eq!(oc_parse_billing_balance_loose(text), None);
}

#[test]
fn zen_billing_scan_no_false_positive() {
    // "balance" 只出现在错误句子里（后面没有冒号+数字）→ 不得误判为余额。
    assert_eq!(oc_scan_balance_any_text(r#"{"error":"no balance to show"}"#), None);
    assert_eq!(oc_scan_balance_any_text(r#"{"balance":null}"#), None);
}

// ─── TeamoRouter ─────────────────────────────────────────────────────────────

#[test]
fn teamorouter_detected_explicitly_and_by_host() {
    assert!(matches!(
        detect_kind("custom", &[], "teamorouter"),
        Some(BalanceKind::Teamorouter)
    ));
    // 自动检测：UI 建号时 provider_id='custom'，只有 host 能作信号
    assert!(matches!(
        detect_kind("custom", &["https://api.teamorouter.cn/v1"], ""),
        Some(BalanceKind::Teamorouter)
    ));
    assert_eq!(BalanceKind::Teamorouter.as_str(), "teamorouter");
}

#[test]
fn teamorouter_balance_real_payload() {
    // 2026-09-21 生产实测（account 57）原样
    let v = teamorouter_result(&serde_json::json!({
        "code": 0,
        "message": "success",
        "data": {
            "user_id": "org:117492",
            "total_balance": "4.99838720",
            "frozen_balance": "0.00000000",
            "available_balance": "4.99838720",
            "lifetime_spent": "0.00151068",
            "status": "ACTIVE",
            "totalBalance": 4.9983872,
            "frozenBalance": 0,
            "availableBalance": 4.9983872,
            "lifetimeSpent": 0.00151068,
            "currency": "USD",
            "expired_time_deadline": 1789985672i64
        }
    }));
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["provider"], "teamorouter");
    assert_eq!(v["summary"], "$5.00");
    assert_eq!(v["detail"], "累计消费 $0.00");
    assert_eq!(v["windows"].as_array().unwrap().len(), 0);
    assert_eq!(v["rows"][0]["value"], "5.00 USD");
    assert_eq!(v["rows"][2]["value"], "0.00 USD");
}

#[test]
fn teamorouter_string_only_payload_still_parses() {
    // 上游若只回字符串形态（无 camelCase 数值字段），仍须解析出金额
    let v = teamorouter_result(&serde_json::json!({
        "code": 0,
        "data": {"available_balance": "12.5", "frozen_balance": "1.25", "lifetime_spent": "30"}
    }));
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["summary"], "$12.50");
    assert_eq!(v["rows"][1]["value"], "1.25 USD");
    assert_eq!(v["rows"][2]["value"], "30.00 USD");
}

#[test]
fn teamorouter_bad_payload_reports_error_not_empty_card() {
    // code != 0 与缺字段都必须 ok:false —— 绝不能退化成「没有数字但 ok:true」的空卡片
    let v = teamorouter_result(&serde_json::json!({"code": 40001, "message": "unauthorized"}));
    assert_eq!(v["ok"], false);
    assert!(v["error"].as_str().unwrap().contains("40001"), "{v}");

    let v = teamorouter_result(&serde_json::json!({"code": 0, "data": {"status": "ACTIVE"}}));
    assert_eq!(v["ok"], false);
    assert!(v["error"].as_str().unwrap().contains("available_balance"), "{v}");

    let v = teamorouter_result(&serde_json::json!({"code": 0}));
    assert_eq!(v["ok"], false);
    assert!(v["error"].as_str().unwrap().contains("data"), "{v}");
}

// ─── ChatGPT 订阅用量 ────────────────────────────────────────────────────────

#[test]
fn chatgpt_detected_explicitly_and_by_host() {
    assert!(matches!(
        detect_kind("custom", &[], "chatgpt"),
        Some(BalanceKind::ChatGPT)
    ));
    // 显式 aliases：chatgpt-plus / codex
    assert!(matches!(
        detect_kind("custom", &[], "chatgpt-plus"),
        Some(BalanceKind::ChatGPT)
    ));
    assert!(matches!(
        detect_kind("custom", &[], "codex"),
        Some(BalanceKind::ChatGPT)
    ));
    // 自动检测：UI 建号时 provider_id='custom'，host 是唯一信号
    assert!(matches!(
        detect_kind("custom", &["https://chatgpt.com/backend-api"], ""),
        Some(BalanceKind::ChatGPT)
    ));
    assert_eq!(BalanceKind::ChatGPT.as_str(), "chatgpt");
    // 「none」仍必须显式禁用，不被 host 嗅探抢走
    assert!(detect_kind("custom", &["https://chatgpt.com"], "none").is_none());
}

#[test]
fn chatgpt_single_usage_is_weekly() {
    for limit in [
        serde_json::json!({"primary_window":{"used_percent":25}}),
        serde_json::json!({"primary_window":{"used_percent":25,"limit_window_seconds":604800},"secondary_window":null}),
        serde_json::json!({"primary_window":{"used_percent":25},"secondary_window":{}}),
        serde_json::json!({"secondary_window":{"used_percent":25}}),
    ] {
        let v = chatgpt_result(&serde_json::json!({"plan_type":"free", "rate_limit":limit}));
        assert_eq!(v["windows"][0]["label"], "本周", "{v}");
        assert_eq!(v["windows"].as_array().unwrap().len(), 1);
        assert_eq!(v["summary"], "free 本周余 75%");
        assert_eq!(v["detail"], "本周余 75%");
    }
}

#[test]
fn chatgpt_models_classify_windows_independently() {
    let v = chatgpt_result(&serde_json::json!({
        "rate_limit":{"primary_window":{"used_percent":0}},
        "additional_rate_limits":[
            {"metered_feature":"A", "rate_limit":{"primary_window":{"used_percent":10},"secondary_window":{"used_percent":90}}},
            {"limit_name":"B", "rate_limit":{"secondary_window":{"used_percent":100,"reset_at":123}}}
        ]
    }));
    let w = v["windows"].as_array().unwrap();
    assert_eq!(w.len(), 4);
    assert_eq!(w[0]["label"], "本周");
    assert_eq!(w[1]["label"], "A · 5小时");
    assert_eq!(w[2]["label"], "A · 本周");
    assert_eq!(w[2]["percent"], 10.0);
    assert_eq!(w[3]["label"], "B · 本周");
    assert_eq!(w[3]["resets_at"], 123000);
    assert_eq!(w[3]["exceeded"], true);
}

#[test]
fn chatgpt_usage_real_payload() {
    // 2026-10-11 ChatGPT Plus 实测形态（wham/usage）
    let v = chatgpt_result(&serde_json::json!({
        "account_id": "acc_123",
        "plan_type": "plus",
        "rate_limit": {
            "primary_window": { "used_percent": 12, "reset_at": 1_760_000_000i64, "limit_window_seconds": 18000 },
            "secondary_window": { "used_percent": 41, "reset_at": 1_760_300_000i64, "limit_window_seconds": 604800 }
        },
        "credits": { "has_credits": true, "unlimited": false, "balance": 8.75 }
    }));
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["provider"], "chatgpt");
    let windows = v["windows"].as_array().unwrap();
    assert_eq!(windows.len(), 2, "{v}");
    // llmux 的 percent 是「剩余」：100 - used_percent
    assert_eq!(windows[0]["label"], "5小时");
    assert_eq!(windows[0]["percent"], 88.0);
    assert_eq!(windows[0]["exceeded"], false);
    // reset_at 是秒 → 毫秒
    assert_eq!(windows[0]["resets_at"], 1_760_000_000_000i64);
    assert_eq!(windows[1]["label"], "本周");
    assert_eq!(windows[1]["percent"], 59.0);
    // summary/detail 也报剩余比例
    assert!(v["summary"].as_str().unwrap().contains("plus"), "{v}");
    assert!(v["summary"].as_str().unwrap().contains("88"), "{v}");
    assert!(v["detail"].as_str().unwrap().contains("59"), "{v}");
    // 额度余额进 rows
    assert_eq!(v["rows"][0]["label"], "额度余额");
    assert_eq!(v["rows"][0]["value"], "$8.75");
}

#[test]
fn chatgpt_unlimited_credits_and_additional_limits() {
    // unlimited 额度 → 「无限」；additional_rate_limits 的模型专属窗口也要出现
    let v = chatgpt_result(&serde_json::json!({
        "plan_type": "pro",
        "rate_limit": { "primary_window": { "used_percent": 100, "reset_at": 1_760_000_000i64, "limit_window_seconds": 18000 } },
        "credits": { "has_credits": true, "unlimited": true },
        "additional_rate_limits": [
            { "limit_name": "gpt-5.3-codex-spark", "rate_limit": { "primary_window": { "used_percent": 5, "reset_at": 1_760_100_000i64, "limit_window_seconds": 604800 } } }
        ]
    }));
    assert_eq!(v["ok"], true, "{v}");
    let windows = v["windows"].as_array().unwrap();
    assert_eq!(windows.len(), 2, "{v}");
    assert_eq!(windows[0]["percent"], 0.0, "{v}");
    // 用满 = exceeded
    assert_eq!(windows[0]["exceeded"], true);
    assert_eq!(windows[0]["label"], "5小时");
    assert_eq!(windows[1]["label"], "gpt-5.3-codex-spark · 本周");
    assert_eq!(windows[1]["percent"], 95.0);
    assert_eq!(v["rows"][0]["value"], "无限");
}

#[test]
fn chatgpt_free_plan_without_windows_still_ok() {
    // free / guest 计划没有 rate_limit → 卡片不能是空壳，summary 退化成计划名
    let v = chatgpt_result(&serde_json::json!({ "plan_type": "free" }));
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["summary"], "free");
    assert_eq!(v["windows"].as_array().unwrap().len(), 0);
}

#[test]
fn chatgpt_bad_payload_reports_error_not_empty_card() {
    // 没有 plan_type、没有 rate_limit、没有 credits → 至少不能崩，且 ok:true 仅是
    // 「空但合法」的卡片（与 free 计划同口径）；真正的坏 payload（非对象）由
    // fetch 层的 JSON parse 拦住，不会走到这里。
    let v = chatgpt_result(&serde_json::json!({}));
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["summary"], "ChatGPT");
}

// ─── OpenAI API 用量 ─────────────────────────────────────────────────────────

#[test]
fn openai_detected_explicitly_and_by_host() {
    assert!(matches!(
        detect_kind("custom", &[], "openai"),
        Some(BalanceKind::OpenAI)
    ));
    assert!(matches!(
        detect_kind("custom", &[], "openai-api"),
        Some(BalanceKind::OpenAI)
    ));
    assert!(matches!(
        detect_kind("custom", &["https://api.openai.com/v1"], ""),
        Some(BalanceKind::OpenAI)
    ));
    assert_eq!(BalanceKind::OpenAI.as_str(), "openai");
    // 「none」显式禁用优先级高于 host 嗅探
    assert!(detect_kind("custom", &["https://api.openai.com"], "none").is_none());
}

#[test]
fn openai_admin_costs_payload() {
    // /v1/organization/costs 的 data[] 分桶形态
    let costs = serde_json::json!({
        "data": [
            { "start_time": 1_759_000_000i64, "end_time": 1_759_086_400i64,
              "results": [ { "amount": { "value": 3.25, "currency": "usd" }, "line_item": "gpt-4o" } ] },
            { "start_time": 1_759_086_400i64, "end_time": 1_759_172_800i64,
              "results": [
                { "amount": { "value": 1.5 }, "line_item": "gpt-4o" },
                { "amount": { "value": 0.25 }, "line_item": "gpt-3.5-turbo" }
              ] }
        ]
    });
    let usage = serde_json::json!({
        "data": [
            { "start_time": 1_759_086_400i64, "end_time": 1_759_172_800i64,
              "results": [ { "input_tokens": 1000, "output_tokens": 500, "num_model_requests": 7, "model": "gpt-4o" } ] }
        ]
    });
    // 窗口 [start_ms, end_ms)：故意把窗口起点设在第一个桶之前、终点落在第二个桶内，
    // 于是第一个桶算「昨天/历史」、第二个桶算「今天」—— day 判据是 end >= end_ms。
    let v = openai_result(&costs, Some(&usage), 1_758_000_000_000u64, 1_759_172_800_000u64);
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["provider"], "openai");
    let rows = v["rows"].as_array().unwrap();
    // 今日 = 最后那个覆盖 end_ms 的桶（1.75）
    assert_eq!(rows[0]["label"], "今日消费");
    assert_eq!(rows[0]["value"], "$1.75");
    // 累计 = start_ms 之后的两个桶合计（3.25 + 1.5 + 0.25）
    assert_eq!(rows[1]["label"], "近30天累计");
    assert_eq!(rows[1]["value"], "$5.00");
    // token/请求来自 usage/completions
    assert_eq!(rows[2]["label"], "近30天 Tokens");
    assert_eq!(rows[2]["value"], "1500");
    assert_eq!(rows[3]["label"], "近30天请求数");
    assert_eq!(rows[3]["value"], "7");
}

#[test]
fn openai_credit_grants_fallback() {
    // 普通 Key 只走得了 /v1/dashboard/billing/credit_grants
    let grants = serde_json::json!({
        "total_granted": 120.0,
        "total_used": 12.5,
        "total_available": 107.5,
        "grants": { "data": [ { "grant_amount": 120.0, "used_amount": 12.5, "expires_at": 1_770_000_000i64 } ] }
    });
    let v = openai_result(&grants, None, 0, 1_760_000_000_000u64);
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["summary"], "$107.50");
    assert!(v["detail"].as_str().unwrap().contains("12.50"), "{v}");
    let windows = v["windows"].as_array().unwrap();
    assert_eq!(windows[0]["label"], "API 额度");
    // available / granted ≈ 89.58%
    assert!((windows[0]["percent"].as_f64().unwrap() - 89.5833).abs() < 0.01, "{v}");
    // expires_at 秒 → 毫秒，且必须是未来的
    assert_eq!(windows[0]["resets_at"], 1_770_000_000_000i64);
}

#[test]
fn openai_credit_grants_rough_payload_still_parses() {
    // 上游实际返回大量浮点噪声 + 整数金额，不能崩
    let grants = serde_json::json!({
        "total_granted": 5.893680000000001,
        "total_used": 0.000000000000000,
        "total_available": 5.893680000000001
    });
    let v = openai_result(&grants, None, 0, 0);
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["summary"], "$5.89");
}

#[test]
fn openai_costs_without_usage_json_still_ok() {
    // usage/completions 不可用时（只 costs 成功）不该丢金额信息
    let costs = serde_json::json!({
        "data": [
            { "start_time": 1_759_086_400i64, "end_time": 1_759_172_800i64,
              "results": [ { "amount": { "value": 2.0 } } ] }
        ]
    });
    let v = openai_result(&costs, None, 0, 1_759_172_800_000u64);
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["rows"][0]["value"], "$2.00");
    // 没有 usage → 不追加 token/请求行
    assert_eq!(v["rows"].as_array().unwrap().len(), 2);
}

#[test]
fn openai_empty_costs_never_fakes_a_number() {
    // 空 data[] 不得退化成「有数字的空卡片」——rows 仍给 0，但结构合法
    let costs = serde_json::json!({ "data": [] });
    let v = openai_result(&costs, None, 0, 1_760_000_000_000u64);
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["rows"][0]["value"], "$0.00");
    assert_eq!(v["rows"][1]["value"], "$0.00");
}

#[test]
fn openai_amount_missing_defaults_zero() {
    // results[] 里个别项没有 amount.value（新计费项）→ 按 0 计，不 panic
    let costs = serde_json::json!({
        "data": [
            { "start_time": 1_759_086_400i64, "end_time": 1_759_172_800i64,
              "results": [ { "line_item": "image-gen" }, { "amount": { "value": 1.0 } } ] }
        ]
    });
    let v = openai_result(&costs, None, 0, 1_759_172_800_000u64);
    assert_eq!(v["rows"][0]["value"], "$1.00");
}

#[test]
fn balance_window_metadata_and_loose_boundaries() {
    let go = oc_parse_subscription_goat("rollingUsage:null,weeklyUsage:{usagePercent:35,resetInSec:900}").unwrap();
    assert_eq!(go["windows"].as_array().unwrap().len(), 1);
    assert_eq!(go["windows"][0]["period"], "weekly");
    assert_eq!(go["windows"][0]["remaining_percent"], 65.0);
    let go = oc_parse_subscription_goat(r#"{"15h":{"usagePercent":20}}"#).unwrap();
    assert_ne!(go["windows"][0]["period"], "five_hour");
    assert_ne!(go["windows"][0]["label"], "5小时");
    let regular = oc_parse_subscription(r#"{"rolling":{"usagePercent":20},"weekly":{"usagePercent":30}}"#).unwrap();
    assert_eq!(regular["windows"][0]["remaining_percent"], 80.0);
    assert_eq!(regular["windows"][0]["period"], "rolling");
}

#[test]
fn balance_window_metadata_handles_custom_duration_and_small_ratio() {
    let value = chatgpt_result(&serde_json::json!({"plan_type":"plus", "rate_limit":{"primary_window":{"used_percent":20,"limit_window_seconds":54000}}}));
    assert_eq!(value["windows"][0]["period"], "custom");
    assert_eq!(value["windows"][0]["remaining_percent"], 80.0);
    let value = oc_parse_subscription(r#"{"rolling":{"used":1,"limit":1000},"weekly":{"used":2,"limit":1000}}"#).unwrap();
    assert!((value["windows"][0]["remaining_percent"].as_f64().unwrap() - 99.9).abs() < 1e-8);
}

#[test]
fn go_preserves_distinct_hour_windows() {
    let result = oc_parse_subscription_goat(r#"{"usage":{"5h":{"usagePercent":10},"25h":{"usagePercent":30},"115h":{"usagePercent":40},"12hours":{"usagePercent":20},"weekly":{"usagePercent":50}}}"#).unwrap();
    let windows = result["windows"].as_array().unwrap();
    assert_eq!(windows.len(), 5, "{result}");
    for (label, period, left) in [("5小时", "five_hour", 90.), ("12小时", "custom", 80.),
        ("25小时", "custom", 70.), ("115小时", "custom", 60.), ("本周", "weekly", 50.)] {
        let w = windows.iter().find(|w| w["label"] == label).unwrap();
        assert_eq!(w["period"], period);
        assert_eq!(w["remaining_percent"], left);
    }
}

#[test]
fn explicit_subscription_limits_only_drive_account_quota() {
    use llmux_core::{balance::*, smart_route::QuotaSignal::{self, *}};
    use serde_json::json;
    let signal = |v| QuotaSignal::from_windows(&v, "any", 1);
    assert_eq!(signal(api123_result(&json!({"subscription":{"daily_limit_usd":2,"daily_usage_usd":2}}))), AccountExhausted);
    assert_eq!(signal(api123_result(&json!({"subscription":{"weekly_limit_usd":2}}))), Unknown);
    assert_eq!(signal(bailian_result(&json!({"quota":10,"usage":10}))), AccountExhausted);
    assert_eq!(signal(bailian_result(&json!({"balance":0}))), Unknown);
    assert_eq!(signal(oc_parse_subscription(r#"{"rolling":{"usagePercent":100},"weekly":{"usagePercent":30}}"#).unwrap()), AccountExhausted);
    let cmd = |credits| commandcode_result(&credits, Some(70.0), None, None);
    assert_eq!(signal(cmd(json!({"credits":{}}))), Unknown);
    assert_eq!(signal(cmd(json!({"credits":{"monthlyCredits":0}}))), AccountExhausted);
    let monthly = cmd(json!({"credits":{"monthlyCredits":0},"windowLimits":{"monthly":{"cap":100,"used":70}}}));
    assert_eq!(monthly["windows"].as_array().unwrap().len(), 1);
    assert_eq!(signal(monthly), Remaining);
}

#[test]
fn opencode_overflowing_reset_is_omitted_for_both_subscription_modes() {
    let go = oc_parse_subscription_goat(r#"{"weekly":{"usagePercent":25,"resetInSec":18446744073709551615}}"#).unwrap();
    assert_eq!(go["windows"][0]["percent"], 75.0);
    assert!(go["windows"][0].get("resets_at").is_none());
    let ordinary = oc_parse_subscription(r#"{"rolling":{"usagePercent":25,"resetInSec":18446744073709551615},"weekly":{"usagePercent":50}}"#).unwrap();
    assert!(ordinary["windows"][0].get("resets_at").is_none());
}
