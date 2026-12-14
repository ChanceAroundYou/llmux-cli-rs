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
        dots_auth_json: String::new(),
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

#[test]
fn migration_0042_normalizes_legacy_custom_provider_id() {
    // 生产账户 69 是旧 UI 建的：category=gemini-pro 但 provider_id=custom。
    // 迁移必须把它归一，否则拨测仍按 custom 走通用 Chat 路径。
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        llmux_core::db::init_db(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO accounts (alias, provider_id, api_key, category) \
             VALUES ('Gemini', 'custom', 'enc', 'gemini-pro')",
        )
        .execute(&pool)
        .await
        .unwrap();
        // init_db 已跑过一遍；再跑一次验证幂等。
        for _ in 0..2 {
            for stmt in llmux_core::db::MIGRATION_0042.split(';') {
                if !stmt.trim().is_empty() {
                    let _ = sqlx::query(stmt.trim()).execute(&pool).await;
                }
            }
        }
        let provider_id: String = sqlx::query_scalar(
            "SELECT provider_id FROM accounts WHERE alias = 'Gemini'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(provider_id, "gemini-pro");
    });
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
    // 让 `available_ids` 命中缓存，测试不向外网发 fetchAvailableModels。
    sqlx::query(
        "INSERT INTO account_model_cache (account_id, alias, models_json, updated_at) \
         VALUES (1, 'gp', '[{\"id\":\"gemini-4-neon\"}]', 0)",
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
    // usage_logs 要记实际发出去的模型（非家族名时就是请求名本身）。
    assert_eq!(req.upstream_model.as_deref(), Some(model));
    assert_eq!(req.logged_model("alias-name"), model);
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

#[tokio::test]
async fn family_name_selects_the_variant_from_the_requested_effort() {
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    llmux_core::db::init_db(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO accounts (alias, provider_id, api_key, category, gemini_project) \
         VALUES ('gp', 'gemini-pro', 'enc', 'gemini-pro', 'proj-1')",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO account_model_cache (account_id, alias, models_json, updated_at) VALUES \
         (1, 'gp', '[{\"id\":\"gemini-4-hydrogen-low\"},{\"id\":\"gemini-4-hydrogen-medium\"},{\"id\":\"gemini-4-hydrogen-high\"},{\"id\":\"gemini-4-hydrogen-xhigh\"},{\"id\":\"gemini-4-hydrogen-sonar\"}]', 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut account = gemini_pro_account();
    account.id = 1;

    // 请求 xhigh：选 -xhigh，并移除会给模型档位添乱的 thinkingBudget。
    let xhigh_body = serde_json::json!({
        "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
        "generationConfig": {"thinkingConfig": {"thinkingBudget": 32768, "includeThoughts": true}}
    });
    let req = llmux_core::code_assist::build_request(
        &pool,
        &account,
        "gemini-4-hydrogen",
        &xhigh_body,
        false,
    )
    .await
    .unwrap();
    assert_eq!(req.body["model"], "gemini-4-hydrogen-xhigh");
    // 记账必须拿到变体，而不是客户端请求的家族名。
    assert_eq!(
        req.upstream_model.as_deref(),
        Some("gemini-4-hydrogen-xhigh")
    );
    assert_eq!(
        req.logged_model("gemini-4-hydrogen"),
        "gemini-4-hydrogen-xhigh"
    );
    assert!(req.body["request"]["generationConfig"]["thinkingConfig"]["thinkingBudget"].is_null());
    assert_eq!(
        req.body["request"]["generationConfig"]["thinkingConfig"]["includeThoughts"],
        true
    );

    // 客户端完全没带 effort：默认 medium。
    let plain = serde_json::json!({
        "contents": [{"role": "user", "parts": [{"text": "hi"}]}]
    });
    let req = llmux_core::code_assist::build_request(
        &pool,
        &account,
        "gemini-4-hydrogen",
        &plain,
        true,
    )
    .await
    .unwrap();
    assert_eq!(req.body["model"], "gemini-4-hydrogen-medium");

    // 已经绑定了具体变体的别名不被改写。
    let req = llmux_core::code_assist::build_request(
        &pool,
        &account,
        "gemini-4-hydrogen-high",
        &xhigh_body,
        false,
    )
    .await
    .unwrap();
    assert_eq!(req.body["model"], "gemini-4-hydrogen-high");
    assert_eq!(
        req.body["request"]["generationConfig"]["thinkingConfig"]["thinkingBudget"],
        32768
    );

    // sonar 是独立模型，不参与档位切换。
    let req = llmux_core::code_assist::build_request(
        &pool,
        &account,
        "gemini-4-hydrogen-sonar",
        &xhigh_body,
        false,
    )
    .await
    .unwrap();
    assert_eq!(req.body["model"], "gemini-4-hydrogen-sonar");
}

#[tokio::test]
async fn unified_gemini_selects_family_by_effort_and_clamps_output() {
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    llmux_core::db::init_db(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO accounts (alias, provider_id, api_key, category, gemini_project) \
         VALUES ('gp', 'gemini-pro', 'enc', 'gemini-pro', 'proj-1')",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO account_model_cache (account_id, alias, models_json, updated_at) VALUES \
         (1, 'gp', '[{\"id\":\"gemini-4-hydrogen-low\"},{\"id\":\"gemini-4-hydrogen-medium\"},{\"id\":\"gemini-4-neon-medium\"},{\"id\":\"gemini-4-neon-high\"},{\"id\":\"gemini-4-carbon-high\"}]', 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut account = gemini_pro_account();
    account.id = 1;

    // none / 无预算 → hydrogen；1500 的小预算也落 hydrogen-low。
    for (budget, want_model) in [
        (None, "gemini-4-hydrogen-low"),
        (Some(0), "gemini-4-hydrogen-low"),
        (Some(1024), "gemini-4-hydrogen-low"),
        (Some(8192), "gemini-4-neon-medium"),
        (Some(16384), "gemini-4-neon-high"),
        (Some(32768), "gemini-4-carbon-high"),
    ] {
        let mut generation = serde_json::json!({"maxOutputTokens": 60000});
        if let Some(b) = budget {
            generation["thinkingConfig"] = serde_json::json!({"thinkingBudget": b});
        }
        let body = serde_json::json!({
            "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
            "generationConfig": generation,
        });
        for name in ["gemini", "gemini-4"] {
            let req = llmux_core::code_assist::build_request(&pool, &account, name, &body, false)
                .await
                .unwrap();
            assert_eq!(req.body["model"], want_model, "{name} budget={budget:?}");
            assert_eq!(
                req.body["request"]["generationConfig"]["maxOutputTokens"], 5000,
                "{name} budget={budget:?} 应钳制到统一上限"
            );
        }
    }

    // 更小的请求值不被改写（只压大值，不放大）。
    let small = serde_json::json!({
        "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
        "generationConfig": {"maxOutputTokens": 100, "thinkingConfig": {"thinkingBudget": 8192}}
    });
    let req = llmux_core::code_assist::build_request(&pool, &account, "gemini", &small, false)
        .await
        .unwrap();
    assert_eq!(req.body["request"]["generationConfig"]["maxOutputTokens"], 100);

    // 单族旧别名不吃统一钳制：hydrogen 家族请求保持客户端给的上限。
    let fam = serde_json::json!({
        "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
        "generationConfig": {"maxOutputTokens": 60000}
    });
    let req = llmux_core::code_assist::build_request(&pool, &account, "gemini-4-hydrogen", &fam, false)
        .await
        .unwrap();
    assert_eq!(req.body["request"]["generationConfig"]["maxOutputTokens"], 60000);
}
