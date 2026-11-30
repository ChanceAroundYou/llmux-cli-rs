use llmux_core::adapters::Account;
use llmux_core::protocol::{endpoint_for, target_protocol, Protocol};

fn gemini_pro_account() -> Account {
    Account {
        id: 7,
        alias: "gp".into(),
        provider_id: "gemini-pro".into(),
        api_key: "access-token".into(),
        base_url: Some("https://stale.example/v1beta".into()),
        anthropic_base_url: None,
        is_active: 1,
        weight: 1,
        openai_compatible: 0,
        chat_endpoint: None,
        responses_endpoint: None,
        messages_endpoint: None,
        default_protocol: Some("chat".into()),
        balance_provider: String::new(),
        balance_auth: String::new(),
        codex_auth_json: String::new(),
        category: "gemini-pro".into(),
    }
}

#[test]
fn only_gemini_pro_category_selects_the_native_provider() {
    let a = gemini_pro_account();
    assert!(llmux_core::adapters::is_gemini_pro(&a));
    let mut plain = a.clone();
    plain.category = "custom".into();
    plain.provider_id = "gemini-pro".into();
    assert!(!llmux_core::adapters::is_gemini_pro(&plain));
}

#[test]
fn gemini_pro_is_chat_only_and_ignores_stale_base_url() {
    let a = gemini_pro_account();
    assert_eq!(
        target_protocol(Protocol::Messages, llmux_core::protocol::DownstreamMode::Messages, &a),
        Protocol::Chat
    );
    assert_eq!(
        endpoint_for(&a, Protocol::Chat),
        Some("https://daily-cloudcode-pa.googleapis.com/v1internal")
    );
    assert_eq!(endpoint_for(&a, Protocol::Responses), None);
    assert_eq!(endpoint_for(&a, Protocol::Messages), None);
}

#[tokio::test]
async fn antigravity_request_wraps_gemini_body_with_agent_identity() {
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    llmux_core::db::init_db(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO accounts (alias, provider_id, api_key, category, gemini_project) \
         VALUES ('gp', 'gemini-pro', 'enc', 'gemini-pro', 'proj-1')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut account = gemini_pro_account();
    account.id = 1;
    let gemini_body = serde_json::json!({
        "contents": [{"role": "user", "parts": [{"text": "hi"}]}]
    });
    let model = "gemini-4-neon";
    let req = llmux_core::code_assist::build_request(&pool, &account, model, &gemini_body, false)
        .await
        .unwrap();
    assert_eq!(
        req.url,
        "https://daily-cloudcode-pa.googleapis.com/v1internal:generateContent"
    );
    assert_eq!(
        req.headers.get("authorization").map(String::as_str),
        Some("Bearer access-token")
    );
    assert_eq!(
        req.headers.get("user-agent").map(String::as_str),
        Some(llmux_core::gemini_auth::ANTIGRAVITY_USER_AGENT)
    );
    assert_eq!(req.body["model"], model);
    assert_eq!(req.body["project"], "proj-1");
    assert_eq!(req.body["userAgent"], "antigravity");
    assert_eq!(req.body["requestType"], "agent");
    assert_eq!(req.body["request"]["contents"], gemini_body["contents"]);
    assert_eq!(
        req.body["request"]["labels"]["model_enum"],
        "MODEL_PLACEHOLDER_M319"
    );
    assert!(req.body["request"]["sessionId"]
        .as_str()
        .is_some_and(|s| !s.is_empty()));
    assert!(req.body["requestId"]
        .as_str()
        .is_some_and(|s| s.starts_with("agent/")));
    assert!(req.body.get("user_prompt_id").is_none());

    let stream = llmux_core::code_assist::build_request(&pool, &account, model, &gemini_body, true)
        .await
        .unwrap();
    assert_eq!(
        stream.url,
        "https://daily-cloudcode-pa.googleapis.com/v1internal:streamGenerateContent?alt=sse"
    );
    assert_eq!(stream.body["requestType"], "agent");
}
