use axum::{
    body::Body,
    http::{HeaderMap, HeaderValue},
    response::{IntoResponse, Response},
    Extension,
};
use futures_util::StreamExt;
use serde_json::{json, Value};
use sqlx::Row;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use llmux_core::dispatcher::{get_accounts_by_ids, resolve_provider_type};

use crate::app::AppState;
use super::available::fetch_provider_models;

/// SSE stream: snapshot first, then one `account` event per upstream account.
pub async fn stream_available_models(
    Extension(state): Extension<AppState>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    let force = params.get("force").map(|v| v == "true").unwrap_or(false);
    // optional ?accounts=1,2,3 filter
    let filter_ids: Option<std::collections::HashSet<i64>> = params.get("accounts").and_then(|s| {
        if s.trim().is_empty() { return None; }
        let set: std::collections::HashSet<i64> = s.split(',').filter_map(|x| x.trim().parse().ok()).collect();
        if set.is_empty() { None } else { Some(set) }
    });

    let (tx, rx) = mpsc::channel::<Result<String, std::convert::Infallible>>(32);
    let state_task = state.clone();

    tokio::spawn(async move {
        // 1) snapshot from DB (fast)
        let (snapshot_data, per_account) = load_snapshot(&state_task.pool).await;
        let cached_at = per_account.iter().map(|p| p["updated_at"].as_i64().unwrap_or(0)).max().unwrap_or(0);
        let snap_payload = json!({ "data": snapshot_data, "per_account": per_account, "cached_at": cached_at, "stale": is_stale(&per_account) });
        let _ = tx.send(Ok(format!("event: snapshot\ndata: {}\n\n", snap_payload))).await;

        // 2) resolve accounts to refresh
        // 先只读 active id（不解密 API key），把 ?accounts= 过滤和缓存新鲜度都算完，
        // 再用 get_accounts_by_ids 加载真正要刷新的那几个账户。
        let active_ids: Vec<i64> = match sqlx::query(
            "SELECT id FROM accounts WHERE is_active = 1 AND COALESCE(category, '') NOT IN ('dots','zen_free','zen-free') ORDER BY weight DESC, id ASC",
        )
        .fetch_all(&state_task.pool)
        .await
        {
            Ok(rows) => rows
                .into_iter()
                .filter_map(|r| r.try_get::<i64, _>("id").ok())
                .collect(),
            Err(e) => {
                tracing::error!("stream: list accounts failed: {e}");
                let _ = tx.send(Ok(format!("event: error\ndata: {}\n\n", json!({"error": e.to_string()})))).await;
                let _ = tx.send(Ok("event: done\ndata: {\"total\":0}\n\n".to_string())).await;
                return;
            }
        };
        let now = now_secs();
        let cached_map: std::collections::HashMap<i64, (i64, Option<String>)> = if force {
            std::collections::HashMap::new()
        } else {
            let rows = sqlx::query("SELECT account_id, updated_at, error FROM account_model_cache")
                .fetch_all(&state_task.pool)
                .await
                .unwrap_or_default();
            rows.into_iter()
                .map(|r| {
                    let id: i64 = r.try_get("account_id").unwrap_or(0);
                    let ts: i64 = r.try_get("updated_at").unwrap_or(0);
                    let err: Option<String> = r.try_get("error").unwrap_or(None);
                    (id, (ts, err))
                })
                .collect()
        };
        let target_ids = select_refresh_target_ids(
            &active_ids,
            filter_ids.as_ref(),
            &cached_map,
            force,
            now,
        );
        if !force && target_ids.is_empty() {
            let _ = tx.send(Ok(format!("event: done\ndata: {}\n\n", json!({"total": 0, "skipped": true})))).await;
            return;
        }
        let accounts = match get_accounts_by_ids(&state_task.pool, &target_ids, &state_task.master_key).await {
            Ok(a) => a,
            Err(e) => {
                tracing::error!("stream: list accounts failed: {e}");
                let _ = tx.send(Ok(format!("event: error\ndata: {}\n\n", json!({"error": e.to_string()})))).await;
                let _ = tx.send(Ok("event: done\ndata: {\"total\":0}\n\n".to_string())).await;
                return;
            }
        };
        if !force && accounts.is_empty() {
            let _ = tx.send(Ok(format!("event: done\ndata: {}\n\n", json!({"total": 0, "skipped": true})))).await;
            return;
        }

        // 3) fetch per account with limited concurrency (4); 整批结束只刷一次全局缓存
        run_account_refreshes(state_task.clone(), accounts, tx.clone()).await;
        let _ = tx.send(Ok("event: done\ndata: {\"total\":1}\n\n".to_string())).await;
    });

    let stream = ReceiverStream::new(rx);
    let body = Body::from_stream(stream);
    let mut headers = HeaderMap::new();
    headers.insert("content-type", HeaderValue::from_static("text/event-stream"));
    headers.insert("cache-control", HeaderValue::from_static("no-cache"));
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    (headers, body).into_response()
}

/// 先按 `?accounts=` 过滤，再按缓存新鲜度过滤，并保持 `accounts` 的原始顺序
/// （weight DESC, id ASC）。这一步只处理 id，避免把注定不会刷新的账户也解密加载。
fn select_refresh_target_ids(
    active_ids: &[i64],
    filter_ids: Option<&std::collections::HashSet<i64>>,
    cached_map: &std::collections::HashMap<i64, (i64, Option<String>)>,
    force: bool,
    now: i64,
) -> Vec<i64> {
    active_ids
        .iter()
        .copied()
        .filter(|id| {
            if let Some(set) = filter_ids {
                if !set.contains(id) {
                    return false;
                }
            }
            if force {
                return true;
            }
            let (ts, err) = cached_map.get(id).cloned().unwrap_or((0, None));
            // 失败也写了 updated_at=now，只看时间戳会把「刚失败」当成「刚成功」，
            // 于是账户被自己的占位卡锁住 24 小时。判据收在 `cache_needs_refresh`。
            super::available::cache_needs_refresh(ts, err.as_deref(), now)
        })
        .collect()
}

/// 并发抓取这批账户；每完成一个账户立刻发 `account` 增量事件，整批全部结束后
/// 才重新加载一次数据库快照并刷新内存全局缓存（`models_cache`）。
async fn run_account_refreshes(
    state_task: AppState,
    targets: Vec<llmux_core::adapters::Account>,
    tx: mpsc::Sender<Result<String, std::convert::Infallible>>,
) {
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(4));
    let mut pending: futures_util::stream::FuturesUnordered<_> =
        futures_util::stream::FuturesUnordered::new();
    for account in targets {
        let state_c = state_task.clone();
        let tx_c = tx.clone();
        let sem_c = sem.clone();
        pending.push(async move {
            let _permit = sem_c.acquire().await.unwrap();
            let provider_type = resolve_provider_type(None, &account.provider_id);
            let (mut models, fetch_error) =
                fetch_provider_models(&state_c.pool, &account, &provider_type, &state_c.master_key).await;
            let now = now_secs();
            // ensure owned_by and handle empty -> placeholder
            let payload_models: Vec<Value>;
            if models.is_empty() {
                let mut ph = json!({
                    "id": super::available::placeholder_id(&account.alias),
                    "name": account.alias,
                    "object": "model",
                    "created": 0,
                    "owned_by": account.alias,
                });
                if let Some(ref e) = fetch_error {
                    ph["error"] = json!(e);
                }
                payload_models = vec![ph.clone()];
                // persist placeholder as single-item array so snapshot can reconstruct
                let j = serde_json::to_string(&payload_models).unwrap_or_else(|_| "[]".into());
                let _ = sqlx::query("INSERT OR REPLACE INTO account_model_cache (account_id, alias, models_json, error, updated_at) VALUES (?, ?, ?, ?, ?)")
                    .bind(account.id as i64).bind(&account.alias).bind(&j).bind(&fetch_error).bind(now)
                    .execute(&state_c.pool).await;
            } else {
                for m in &mut models {
                    if let Value::Object(obj) = m {
                        obj.insert("owned_by".to_string(), json!(account.alias));
                    }
                }
                // 禁用的模型留在列表里（前端灰卡显示），但打上 disabled 标记
                super::available::mark_disabled(&mut models, account.id as i64, &state_c.pool).await;
                payload_models = models.clone();
                let j = serde_json::to_string(&payload_models).unwrap_or_else(|_| "[]".into());
                let _ = sqlx::query("INSERT OR REPLACE INTO account_model_cache (account_id, alias, models_json, error, updated_at) VALUES (?, ?, ?, ?, ?)")
                    .bind(account.id as i64).bind(&account.alias).bind(&j).bind(&fetch_error).bind(now)
                    .execute(&state_c.pool).await;
            }
            let frame = json!({
                "account_id": account.id,
                "alias": account.alias,
                "models": payload_models,
                "error": fetch_error,
                "updated_at": now,
            });
            let _ = tx_c.send(Ok(format!("event: account\ndata: {}\n\n", frame))).await;
        });
    }
    let mut refreshed_any = false;
    while pending.next().await.is_some() {
        refreshed_any = true;
    }
    if refreshed_any {
        let snapshot = load_snapshot(&state_task.pool).await.0;
        if let Ok(mut c) = state_task.models_cache.lock() {
            *c = Some(crate::app::ModelsCache {
                data: snapshot,
                created_at: now_secs(),
                refreshing: false,
            });
        }
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs() as i64
}

async fn load_snapshot(pool: &sqlx::SqlitePool) -> (Vec<Value>, Vec<Value>) {
    let rows = sqlx::query("SELECT c.account_id, c.alias, c.models_json, c.error, c.updated_at, a.category, a.base_url, a.chat_endpoint, a.responses_endpoint, a.messages_endpoint, a.anthropic_base_url FROM account_model_cache c JOIN accounts a ON a.id = c.account_id AND a.is_active = 1 AND COALESCE(a.category, '') NOT IN ('dots','zen_free','zen-free') ORDER BY c.updated_at DESC")
        .fetch_all(pool).await.unwrap_or_default();
    let mut all: Vec<Value> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut per_account: Vec<Value> = Vec::new();
    let disabled = super::available::DisabledSnapshot::load(pool).await;
    for r in &rows {
        let account_id: i64 = r.try_get("account_id").unwrap_or(0);
        let alias: String = r.try_get("alias").unwrap_or_default();
        let category: String = r.try_get("category").unwrap_or_default();
        let j: String = r.try_get("models_json").unwrap_or_else(|_| "[]".into());
        let err: Option<String> = r.try_get("error").unwrap_or(None);
        let updated_at: i64 = r.try_get("updated_at").unwrap_or(0);
        let mut models: Vec<Value> = serde_json::from_str(&j).unwrap_or_default();
        let policy = super::retirement(&r);
        models.retain(|m| !policy.rejects(m["id"].as_str().unwrap_or_default()));
        if category == "gemini-pro" {
            models = llmux_core::gemini_catalog::collapse_family_rows(&models);
        }
        if let Some(flags) = &disabled { flags.apply(account_id, &mut models); }
        for m in &models {
            let id = m.get("id").and_then(Value::as_str).unwrap_or("");
            let key = format!("{}:{}", alias, id);
            if seen.insert(key) { all.push(m.clone()); }
        }
        per_account.push(json!({"account_id": account_id, "alias": alias, "updated_at": updated_at, "error": err, "count": models.len()}));
    }
    // merge custom alias models (not tied to a cache row)
    // 只补真的绑定了上游的别名 —— 纯重定向别名（provider_id 与 account_ids 都空）
    // 不对应任何上游模型，补进来只会造出 owned_by=custom 的幽灵卡片。判据见
    // `available::alias_model_rows`。
    for (model_id, provider) in super::available::alias_model_rows(pool).await {
        if model_id.is_empty() { continue; }
        let owned_by = if provider.is_empty() { "custom".to_string() } else { provider.clone() };
        let key = format!("{}:{}", owned_by, model_id);
        if seen.insert(key) {
            all.push(json!({"id": model_id, "object": "model", "created": 0, "owned_by": owned_by}));
        }
    }
    (all, per_account)
}

fn is_stale(per_account: &[Value]) -> bool {
    if per_account.is_empty() { return true; }
    let now = now_secs();
    // 与刷新判据同一口径：失败的行按短退避算「陈旧」，否则一次网络抖动会让面板
    // 顶着 24 小时的旧占位卡还自称「新鲜」。
    per_account.iter().any(|p| {
        super::available::cache_needs_refresh(
            p.get("updated_at").and_then(Value::as_i64).unwrap_or(0),
            p.get("error").and_then(Value::as_str),
            now,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn test_account(id: i64, alias: &str, base_url: &str) -> llmux_core::adapters::Account {
        llmux_core::adapters::Account {
            id,
            alias: alias.to_string(),
            provider_id: "custom".to_string(),
            api_key: "sk-test".to_string(),
            base_url: Some(base_url.to_string()),
            anthropic_base_url: None,
            is_active: 1,
            weight: 1,
            openai_compatible: 0,
            chat_endpoint: None,
            responses_endpoint: None,
            messages_endpoint: None,
            default_protocol: None,
            balance_provider: String::new(),
            balance_auth: String::new(),
            codex_auth_json: String::new(),
            category: "custom".to_string(),
        }
    }

    #[tokio::test]
    async fn model_fetches_share_four_slots_across_batches() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let state = crate::app::test_state().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let peak = Arc::new(AtomicUsize::new(0));
        let active = Arc::new(AtomicUsize::new(0));
        let measured = peak.clone();
        let server = tokio::spawn(async move {
            for _ in 0..12 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let active = active.clone();
                let peak = measured.clone();
                tokio::spawn(async move {
                    let mut buf = [0; 4096];
                    socket.read(&mut buf).await.unwrap();
                    peak.fetch_max(active.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\n{\"data\":[]}").await.unwrap();
                });
            }
        });
        let jobs = (0..12).map(|id| {
            let account = test_account(id, "test", &url);
            let pool = &state.pool;
            async move { fetch_provider_models(pool, &account, "custom", "").await }
        });
        tokio::time::timeout(Duration::from_secs(10), async {
            futures_util::future::join_all(jobs).await;
            server.await.unwrap();
        }).await.unwrap();
        let peak = peak.load(Ordering::SeqCst);
        println!("model refresh peak={peak}");
        assert!((1..=4).contains(&peak));
    }

    #[test]
    fn filters_stale_and_filtered_ids_before_loading_accounts() {
        let now = 1_800_000_000;
        let active = vec![50, 20, 40, 30, 10];
        let filter: HashSet<i64> = [20, 40, 30, 99].into_iter().collect();
        let cached: HashMap<i64, (i64, Option<String>)> = [
            (20, (now, None)),                                // 刚成功 → 不刷
            (40, (now - 3600, Some("old boom".into()))),       // 1h 前失败 → 短退避已过，重试
            (30, (now - 60, Some("fresh boom".into()))),      // 1m 前失败 → 5 分钟退避内，不刷
            // 10 缺缓存行 → missing，必须刷
        ]
        .into_iter()
        .collect();

        assert_eq!(
            select_refresh_target_ids(&active, Some(&filter), &cached, false, now),
            vec![40]
        );
        assert_eq!(
            select_refresh_target_ids(&[10, 20, 30], None, &cached, false, now),
            vec![10]
        );
        // force 跳过新鲜度判断，但仍先按 accounts 过滤并保留原顺序
        assert_eq!(
            select_refresh_target_ids(&active, Some(&filter), &cached, true, now),
            vec![20, 40, 30]
        );
    }

    #[tokio::test]
    async fn emits_each_account_before_refreshing_global_cache_once_per_batch() {
        let state = crate::app::test_state().await;
        {
            let mut c = state.models_cache.lock().unwrap();
            *c = Some(crate::app::ModelsCache {
                data: vec![json!("sentinel")],
                created_at: 42,
                refreshing: true,
            });
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await;
            let _ = release_rx.await;
            let body = r#"{"data":[{"id":"slow-model","object":"model"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        });

        sqlx::query(
            "INSERT INTO accounts (id, alias, provider_id, api_key, is_active, category) \
             VALUES (101, 'fast', 'custom', 'sk-test', 1, 'custom'), \
                    (102, 'slow', 'custom', 'sk-test', 1, 'custom')",
        )
        .execute(&state.pool)
        .await
        .unwrap();

        let fast = test_account(101, "fast", "http://127.0.0.1:9/v1");
        let slow = test_account(
            102,
            "slow",
            &format!("http://127.0.0.1:{}/v1", addr.port()),
        );
        let (tx, mut rx) = mpsc::channel(32);
        let state_run = state.clone();
        let run = tokio::spawn(async move {
            run_account_refreshes(state_run, vec![fast, slow], tx).await;
        });

        let first = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("first account event timed out")
            .expect("channel closed")
            .unwrap();
        assert!(first.contains("event: account"), "{first}");
        assert!(first.contains("\"alias\":\"fast\""), "{first}");
        // 慢账户还没完成：全局缓存必须仍是初始哨兵，不能在每个账户完成时就刷新
        {
            let c = state.models_cache.lock().unwrap();
            assert_eq!(
                c.as_ref().unwrap().data,
                vec![json!("sentinel")],
                "per-account completion must not refresh the global models cache"
            );
        }

        let _ = release_tx.send(());
        let second = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("second account event timed out")
            .expect("channel closed")
            .unwrap();
        assert!(second.contains("\"alias\":\"slow\""), "{second}");
        assert!(second.contains("slow-model"), "{second}");
        assert!(
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("channel did not close")
                .is_none(),
            "run_account_refreshes should close the stream sender when the batch finishes"
        );
        run.await.unwrap();
        server.await.unwrap();

        // 整批结束只合并刷新一次全局缓存：两账户的模型都在，哨兵已替换
        let c = state.models_cache.lock().unwrap();
        let cached = c.as_ref().unwrap();
        assert_ne!(cached.created_at, 42);
        let ids: Vec<&str> = cached
            .data
            .iter()
            .filter_map(|m| m.get("id").and_then(Value::as_str))
            .collect();
        assert!(ids.contains(&"slow-model"), "{ids:?}");
        let fast_placeholder = super::super::available::placeholder_id("fast");
        assert!(ids.contains(&fast_placeholder.as_str()), "{ids:?}");
    }
}
