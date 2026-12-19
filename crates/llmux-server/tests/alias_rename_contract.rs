//! 别名**原子改名**、同名冲突与跨类型覆盖的合约测试。
//!
//! 钉住的行为：
//!   1. 普通别名 / 聚合别名编辑 POST 带 `id`（前端编辑语义）：改 `alias` 是同一行
//!      `UPDATE`，rowid 不变；旧名字消失、新名字出现，不是「插一条新的、旧的留着」。
//!   2. 改名不丢授权：`api_keys.allowed_models` 里的旧名同步改成新名（保持顺序去重）。
//!   3. 改名不静默破坏引用：聚合候选的 `via_alias` / `via_aggregate`、纯重定向普通
//!      别名的 `target_model` 在同一事务里迁移到新名。
//!   4. 冲突判定在事务里先于任何写入：普通↔普通 / 聚合↔聚合同名 409 `alias_name_taken`；
//!      跨类型（普通↔聚合）仍需 `confirm`，未确认 409 `alias_conflict`，确认后覆盖。
//!   5. 聚合别名兼容旧契约：无 `id` 且不带 `create` 仍按同名更新既有行；
//!      `create: true` 显式创建遇到同名聚合别名回 409 而不是静默更新。
//!   6. `id` 不存在回 404，不静默新建。
//!   7. 聚合改名保留 `id` / `active_idx` / `locked`，并失效内存路由与缓存。
//!
//! 测试只连本地（不可达的 127.0.0.1:9 用于跳过上游拨测），不访问外部网络。

use axum::{
    body::{to_bytes, Body},
    http::{header, Method, Request, StatusCode},
};
use llmux_server::routes::models::aliases::skip_alias_verify_for_test;
use serde_json::{json, Value};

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
    let mut builder = Request::builder().method(method.clone()).uri(uri);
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
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn api_post(
    app: &axum::Router,
    cookie: &str,
    uri: &str,
    body: Value,
) -> (StatusCode, Value) {
    api(app, cookie, Method::POST, uri, Some(body)).await
}

async fn create_account(app: &axum::Router, cookie: &str, alias: &str) -> i64 {
    let (st, body) = api_post(
        app,
        cookie,
        "/api/accounts",
        json!({
            "alias": alias,
            "provider_id": "openai",
            "api_key": "sk-mock",
            "base_url": "http://127.0.0.1:9/fast",
            "chat_endpoint": "http://127.0.0.1:9/fast",
            "default_protocol": "chat",
            "skip_validation": true,
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    body["id"].as_i64().expect("account id")
}

async fn create_alias(
    app: &axum::Router,
    cookie: &str,
    alias: &str,
    target_model: &str,
    account_ids: Vec<i64>,
) -> (StatusCode, Value) {
    api_post(
        app,
        cookie,
        "/api/models/aliases",
        json!({
            "alias": alias,
            "target_model": target_model,
            "account_ids": account_ids,
            "provider_id": "openai",
            "upstream_api": "chat",
        }),
    )
    .await
}

async fn aliases(app: &axum::Router, cookie: &str) -> Vec<Value> {
    let (st, body) = api(app, cookie, Method::GET, "/api/models/aliases", None).await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    body.as_array().cloned().unwrap_or_default()
}

fn find_alias<'a>(list: &'a [Value], name: &str) -> Option<&'a Value> {
    list.iter().find(|a| a["alias"] == name)
}

async fn add_api_key(state: &llmux_server::AppState, name: &str, allowed: &str) {
    sqlx::query("INSERT INTO api_keys (name, key, allowed_models) VALUES (?, ?, ?)")
        .bind(name)
        .bind(format!("sk-{name}"))
        .bind(allowed)
        .execute(&state.pool)
        .await
        .unwrap();
}

async fn allowed_models(state: &llmux_server::AppState, name: &str) -> String {
    sqlx::query_scalar::<_, String>("SELECT allowed_models FROM api_keys WHERE name = ?")
        .bind(name)
        .fetch_one(&state.pool)
        .await
        .unwrap()
}

async fn aggregate_row_candidates(
    state: &llmux_server::AppState,
    alias: &str,
) -> Vec<Value> {
    let raw: String = sqlx::query_scalar("SELECT candidates FROM aggregate_aliases WHERE alias = ?")
        .bind(alias)
        .fetch_one(&state.pool)
        .await
        .unwrap();
    serde_json::from_str(&raw).unwrap()
}

#[tokio::test]
async fn ordinary_alias_rename_is_atomic_and_preserves_authorization_and_references() {
    skip_alias_verify_for_test(true);
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    let cookie = login(&app).await;
    let acct = create_account(&app, &cookie, "rename-acct").await;

    let (st, body) = create_alias(&app, &cookie, "old", "m-old", vec![acct]).await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    let old_id = find_alias(&aliases(&app, &cookie).await, "old").unwrap()["id"]
        .as_i64()
        .unwrap();

    add_api_key(&state, "key-multi", r#"["old","other"]"#).await;
    add_api_key(&state, "key-only", r#"["old"]"#).await;

    // 纯重定向普通别名（无 provider/account）：target_model 指向 old。
    let (st, body) = api_post(
        &app,
        &cookie,
        "/api/models/aliases",
        json!({"alias": "redir", "target_model": "old"}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");

    // 聚合别名引用普通别名 old（保存时拍平，同时记 via_alias provenance）。
    let (st, body) = api_post(
        &app,
        &cookie,
        "/api/aggregate-aliases",
        json!({
            "alias": "agref",
            "candidates": [{"alias": "old"}],
            "upstream_api": "chat",
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    let cands = aggregate_row_candidates(&state, "agref").await;
    assert_eq!(cands[0]["via_alias"], "old", "{cands:?}");

    // 改名 old -> fresh：同一行 UPDATE（id 不变），旧行消失。
    let (st, body) = api_post(
        &app,
        &cookie,
        "/api/models/aliases",
        json!({
            "id": old_id,
            "alias": "fresh",
            "target_model": "m-old",
            "account_ids": [acct],
            "provider_id": "openai",
            "upstream_api": "chat",
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");

    let list = aliases(&app, &cookie).await;
    assert!(find_alias(&list, "old").is_none(), "旧名字应已消失：{list:?}");
    let fresh = find_alias(&list, "fresh").expect("新名字应存在");
    assert_eq!(fresh["id"].as_i64(), Some(old_id), "改名必须保留同一 rowid");
    assert_eq!(
        list.iter().filter(|a| a["alias"] == "fresh").count(),
        1,
        "改名不能留下重复行：{list:?}"
    );

    // 授权迁移：旧名替换为新名，其它条目不丢、不重复。
    let multi: Vec<String> =
        serde_json::from_str(&allowed_models(&state, "key-multi").await).unwrap();
    assert_eq!(multi, vec!["fresh".to_string(), "other".to_string()]);
    let only: Vec<String> =
        serde_json::from_str(&allowed_models(&state, "key-only").await).unwrap();
    assert_eq!(only, vec!["fresh".to_string()]);

    // 引用迁移：纯重定向 target_model 与聚合候选 via_alias 都跟着改名。
    let redir_target: String =
        sqlx::query_scalar("SELECT target_model FROM model_aliases WHERE alias = 'redir'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(redir_target, "fresh");
    let cands = aggregate_row_candidates(&state, "agref").await;
    assert_eq!(cands[0]["via_alias"], "fresh", "{cands:?}");
    assert_eq!(cands[0]["model"], "m-old", "绑定没变，候选快照应一致：{cands:?}");

    // --- 冲突都在事务内、先于写入 ---
    let (st, body) = create_alias(&app, &cookie, "blocker", "m-blocker", vec![acct]).await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    let blocker_id = find_alias(&aliases(&app, &cookie).await, "blocker").unwrap()["id"]
        .as_i64()
        .unwrap();

    let (st, body) = api_post(
        &app,
        &cookie,
        "/api/models/aliases",
        json!({
            "id": old_id,
            "alias": "blocker",
            "target_model": "m-fresh",
            "account_ids": [acct],
            "provider_id": "openai",
        }),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{body:?}");
    assert_eq!(body["code"], "alias_name_taken");
    assert_eq!(body["conflict"], "ordinary");
    assert_eq!(body["existing_id"].as_i64(), Some(blocker_id));
    let list = aliases(&app, &cookie).await;
    assert_eq!(find_alias(&list, "fresh").expect("fresh")["id"].as_i64(), Some(old_id));
    assert_eq!(find_alias(&list, "fresh").expect("fresh")["target_model"], "m-old");
    assert_eq!(find_alias(&list, "blocker").expect("blocker")["target_model"], "m-blocker");
    assert_eq!(
        serde_json::from_str::<Vec<String>>(&allowed_models(&state, "key-only").await).unwrap(),
        vec!["fresh".to_string()],
        "冲突失败不能留下半改的授权"
    );

    // 新名字属于聚合别名：未确认 409，且两边都完好。
    let (st, body) = api_post(
        &app,
        &cookie,
        "/api/models/aliases",
        json!({
            "id": old_id,
            "alias": "agref",
            "target_model": "m-fresh",
            "account_ids": [acct],
            "provider_id": "openai",
        }),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{body:?}");
    assert_eq!(body["code"], "alias_conflict");
    assert_eq!(body["conflict"], "aggregate");
    assert!(find_alias(&aliases(&app, &cookie).await, "fresh").is_some());
    assert_eq!(
        aggregate_row_candidates(&state, "agref").await[0]["via_alias"],
        "fresh"
    );

    // Force the final write to fail after removal of the conflicting aggregate.
    sqlx::query("CREATE TRIGGER reject_rename BEFORE UPDATE OF alias ON model_aliases
                 WHEN NEW.alias = 'agref' BEGIN SELECT RAISE(ABORT, 'test rollback'); END")
        .execute(&state.pool).await.unwrap();
    let grants = || async {
        sqlx::query_as::<_, (i64, String)>("SELECT id, allowed_models FROM api_keys ORDER BY id")
            .fetch_all(&state.pool).await.unwrap()
    };
    let before = grants().await;
    let (status, _) = api_post(&app, &cookie, "/api/models/aliases", json!({
        "id": old_id, "alias": "agref", "target_model": "m-fresh",
        "account_ids": [acct], "provider_id": "openai", "confirm": true
    })).await;
    assert!(status.is_server_error(), "{status}");
    assert_eq!(grants().await, before);
    assert_eq!(aggregate_row_candidates(&state, "agref").await[0]["via_alias"], "fresh");
    assert_eq!(find_alias(&aliases(&app, &cookie).await, "fresh").unwrap()["id"], old_id);
    sqlx::query("DROP TRIGGER reject_rename").execute(&state.pool).await.unwrap();

    // 带 confirm 的跨类型覆盖：普通别名改名到聚合名，聚合被删，授权同步到新名。
    let (st, body) = api_post(
        &app,
        &cookie,
        "/api/models/aliases",
        json!({
            "id": old_id,
            "alias": "agref",
            "target_model": "m-fresh",
            "account_ids": [acct],
            "provider_id": "openai",
            "confirm": true,
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    let list = aliases(&app, &cookie).await;
    assert_eq!(find_alias(&list, "agref").expect("agref")["id"].as_i64(), Some(old_id));
    assert!(find_alias(&list, "fresh").is_none());
    let agg_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM aggregate_aliases WHERE alias = 'agref'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(agg_rows, 0, "确认覆盖后聚合别名应被删除");
    assert_eq!(
        serde_json::from_str::<Vec<String>>(&allowed_models(&state, "key-only").await).unwrap(),
        vec!["agref".to_string()]
    );
    assert_eq!(
        serde_json::from_str::<Vec<String>>(&allowed_models(&state, "key-multi").await).unwrap(),
        vec!["agref".to_string(), "other".to_string()]
    );

    // id 不存在：404，不静默新建。
    let (st, body) = api_post(
        &app,
        &cookie,
        "/api/models/aliases",
        json!({
            "id": 999999,
            "alias": "ghost",
            "target_model": "m",
        }),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{body:?}");
    assert_eq!(body["code"], "alias_not_found");
    assert!(find_alias(&aliases(&app, &cookie).await, "ghost").is_none());
}

#[tokio::test]
async fn aggregate_alias_rename_preserves_state_refs_and_compat_contract() {
    skip_alias_verify_for_test(true);
    let state = llmux_server::test_state().await;
    let app = llmux_server::app(state.clone());
    let cookie = login(&app).await;
    let a = create_account(&app, &cookie, "agg-rename-a").await;
    let b = create_account(&app, &cookie, "agg-rename-b").await;

    let candidates = json!([
        {"account_id": a, "model": "m-a", "upstream_api": "chat"},
        {"account_id": b, "model": "m-b", "upstream_api": "chat"},
    ]);
    let (st, body) = api_post(
        &app,
        &cookie,
        "/api/aggregate-aliases",
        json!({
            "alias": "aggOld",
            "candidates": candidates,
            "upstream_api": "chat",
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");

    let rows: Vec<(i64, String)> = sqlx::query_as("SELECT id, alias FROM aggregate_aliases")
        .fetch_all(&state.pool)
        .await
        .unwrap();
    let old_id = rows
        .iter()
        .find(|(_, name)| name == "aggOld")
        .map(|(id, _)| *id)
        .unwrap();

    // 模拟活跃位置 / 锁定 + 引用方 + 授权。
    sqlx::query("UPDATE aggregate_aliases SET active_idx = 1, locked = 1 WHERE id = ?")
        .bind(old_id)
        .execute(&state.pool)
        .await
        .unwrap();
    add_api_key(&state, "agg-key", r#"["aggOld","other"]"#).await;

    let (st, body) = api_post(
        &app,
        &cookie,
        "/api/models/aliases",
        json!({"alias": "redirAgg", "target_model": "aggOld"}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");

    let (st, body) = api_post(
        &app,
        &cookie,
        "/api/aggregate-aliases",
        json!({
            "alias": "aggRef",
            "candidates": [{"aggregate": "aggOld"}],
            "upstream_api": "chat",
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    let ref_cands = aggregate_row_candidates(&state, "aggRef").await;
    assert_eq!(ref_cands[0]["via_aggregate"], "aggOld", "{ref_cands:?}");

    // 改名 aggOld -> aggNew：id / active_idx / locked 保留，引用与授权迁移。
    let (st, body) = api_post(
        &app,
        &cookie,
        "/api/aggregate-aliases",
        json!({
            "id": old_id,
            "alias": "aggNew",
            "candidates": candidates,
            "upstream_api": "chat",
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");

    let row: (i64, String, i64, i64) = sqlx::query_as(
        "SELECT id, alias, active_idx, locked FROM aggregate_aliases WHERE alias = 'aggNew'",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(row.0, old_id, "聚合改名必须保留行 id");
    assert_eq!(row.2, 1, "active_idx 不能因改名归零");
    assert_eq!(row.3, 1, "锁定不能因改名丢失");
    let old_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM aggregate_aliases WHERE alias = 'aggOld'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(old_count, 0, "旧聚合名应消失");
    assert_eq!(
        serde_json::from_str::<Vec<String>>(&allowed_models(&state, "agg-key").await).unwrap(),
        vec!["aggNew".to_string(), "other".to_string()]
    );
    let redir_target: String =
        sqlx::query_scalar("SELECT target_model FROM model_aliases WHERE alias = 'redirAgg'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(redir_target, "aggNew");
    let ref_cands = aggregate_row_candidates(&state, "aggRef").await;
    assert_eq!(ref_cands[0]["via_aggregate"], "aggNew", "{ref_cands:?}");

    // 同类冲突：改名到另一条聚合别名 409，旧行不变。
    let (st, body) = api_post(
        &app,
        &cookie,
        "/api/aggregate-aliases",
        json!({
            "alias": "aggRef",
            "candidates": [{"account_id": a, "model": "m-a", "upstream_api": "chat"}],
            "upstream_api": "chat",
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    let ref_id: i64 = sqlx::query_scalar("SELECT id FROM aggregate_aliases WHERE alias = 'aggRef'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    let (st, body) = api_post(
        &app,
        &cookie,
        "/api/aggregate-aliases",
        json!({
            "id": old_id,
            "alias": "aggRef",
            "candidates": candidates,
            "upstream_api": "chat",
        }),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{body:?}");
    assert_eq!(body["code"], "alias_name_taken");
    assert_eq!(body["conflict"], "aggregate");
    assert_eq!(body["existing_id"].as_i64(), Some(ref_id));
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT alias FROM aggregate_aliases WHERE id = ?")
            .bind(old_id)
            .fetch_one(&state.pool)
            .await
            .unwrap(),
        "aggNew"
    );

    // 跨类型冲突：改名到普通别名未确认 409；确认后覆盖并删除普通别名。
    let (st, body) = create_alias(&app, &cookie, "ordBlock", "m-o", vec![a]).await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    let (st, body) = api_post(
        &app,
        &cookie,
        "/api/aggregate-aliases",
        json!({
            "id": old_id,
            "alias": "ordBlock",
            "candidates": candidates,
            "upstream_api": "chat",
        }),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{body:?}");
    assert_eq!(body["code"], "alias_conflict");
    assert_eq!(body["conflict"], "ordinary");
    assert!(find_alias(&aliases(&app, &cookie).await, "ordBlock").is_some());

    let (st, body) = api_post(
        &app,
        &cookie,
        "/api/aggregate-aliases",
        json!({
            "id": old_id,
            "alias": "ordBlock",
            "candidates": candidates,
            "upstream_api": "chat",
            "confirm": true,
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    assert!(find_alias(&aliases(&app, &cookie).await, "ordBlock").is_none());
    let final_row: (i64, String, i64, i64) = sqlx::query_as(
        "SELECT id, alias, active_idx, locked FROM aggregate_aliases WHERE id = ?",
    )
    .bind(old_id)
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(final_row, (old_id, "ordBlock".to_string(), 1, 1));

    // 显式 create：同名聚合别名必须 409，不能静默更新。
    let (st, body) = api_post(
        &app,
        &cookie,
        "/api/aggregate-aliases",
        json!({
            "alias": "ordBlock",
            "candidates": candidates,
            "upstream_api": "chat",
            "create": true,
        }),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{body:?}");
    assert_eq!(body["code"], "alias_name_taken");
    assert_eq!(body["conflict"], "aggregate");
    assert_eq!(body["existing_id"].as_i64(), Some(old_id));

    // 兼容旧契约：无 id 且不带 create 的同名 POST 仍更新既有行（rowid 不变）。
    let (st, body) = api_post(
        &app,
        &cookie,
        "/api/aggregate-aliases",
        json!({
            "alias": "ordBlock",
            "candidates": [{"account_id": a, "model": "m-a", "upstream_api": "chat"}],
            "upstream_api": "chat",
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body:?}");
    let updated_id: i64 =
        sqlx::query_scalar("SELECT id FROM aggregate_aliases WHERE alias = 'ordBlock'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(updated_id, old_id, "旧版无 id 更新不能换行 id");

    // id 不存在：404，不静默新建。
    let (st, body) = api_post(
        &app,
        &cookie,
        "/api/aggregate-aliases",
        json!({
            "id": 999999,
            "alias": "ghostAgg",
            "candidates": candidates,
            "upstream_api": "chat",
        }),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{body:?}");
    assert_eq!(body["code"], "aggregate_alias_not_found");
    let ghost: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM aggregate_aliases WHERE alias = 'ghostAgg'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(ghost, 0);
}
