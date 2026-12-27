//! Request attribution, stream performance samples and usage persistence.
use llmux_core::adapters;
use std::cell::RefCell;
use tokio::task_local;
use super::helpers::prune_old_bodies;

/// Client IP of the current request (set by RequestLogMiddleware's task-local).
/// Returns None outside a request context (background tasks, streams).
pub fn current_client_ip() -> Option<String> {
    crate::app::CLIENT_IP
        .try_with(|v| v.clone())
        .ok()
        .filter(|v| !v.is_empty())
}

/// Gateway key id of the current request (set by v1_auth_middleware's task-local).
/// Same caveat as `current_client_ip` — streams run inside `tokio::spawn`, which
/// does NOT inherit task-locals, so they must capture this at fn entry and pass
/// it down alongside the client IP.
pub fn current_api_key_id() -> Option<i64> {
    crate::app::API_KEY_ID.try_with(|v| *v).ok().flatten()
}

// 一条 usage 行对应的路由归属。requested_model 是客户端 body 里的 model（别名或裸模型），
// aggregate_alias 只有经聚合别名路由时才有值，candidate_idx 是当时的候选下标。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UsageAttribution {
    #[doc(hidden)]
    pub ticket: Option<UsageTicket>,
    pub requested_model: Option<String>,
    pub aggregate_alias: Option<String>,
    pub candidate_idx: Option<i64>,
    pub protocol_path: Option<String>,
    pub protocol_attempt: Option<(llmux_core::protocol::Protocol, String, std::time::Instant)>,
    /// `(system_hash, first_user_hash)`，仅 Messages 入口计算；见 `cache_attr`。
    /// 只用于 P2 命中归因日志，不落库。
    pub prefix_hashes: Option<(u64, u64)>,
    /// Adaptive aggregate sampling context. Defaults keep legacy callers and
    /// equality tests unchanged.
    pub adaptive_observation: bool,
    pub adaptive_prefix_hash: Option<u64>,
    pub adaptive_est_prompt_tokens: u32,
    pub adaptive_uncached_est_tokens: u32,
    pub adaptive_first_token_recorded: bool,
}

impl UsageAttribution {
    /// 当前请求的归属快照。与 API_KEY_ID 同样受 task-local 限制：流式路径在
    /// `tokio::spawn` 之后读到的是默认值，必须在 spawn 前捕获再传进去。
    pub fn current() -> Self {
        USAGE_ATTRIBUTION
            .try_with(|cell| cell.borrow().clone())
            .unwrap_or_default()
    }

    /// 聚合 dispatch 在选中候选时写入；同一请求后续的所有 usage 行都归属该候选。
    pub fn note_aggregate_candidate(alias: &str, idx: usize) {
        USAGE_ATTRIBUTION
            .try_with(|cell| {
                let mut attr = cell.borrow_mut();
                attr.aggregate_alias = Some(alias.to_string());
                attr.candidate_idx = Some(idx as i64);
            })
            .ok();
    }

    /// Record the adaptive first-frame / prompt context captured for a hit.
    pub fn note_adaptive_context(
        prefix_hash: Option<u64>,
        est_prompt_tokens: u32,
        uncached_est_tokens: u32,
        first_token_recorded: bool,
    ) {
        USAGE_ATTRIBUTION
            .try_with(|cell| {
                let mut attr = cell.borrow_mut();
                attr.adaptive_observation = true;
                attr.adaptive_prefix_hash = prefix_hash;
                attr.adaptive_est_prompt_tokens = est_prompt_tokens;
                attr.adaptive_uncached_est_tokens = uncached_est_tokens;
                attr.adaptive_first_token_recorded = first_token_recorded;
            })
            .ok();
    }
}

task_local! {
    /// 由四个协议入口 scope：客户端 body/path 里的 model/别名。用 RefCell 是因为
    /// 聚合 dispatch 要在同一次请求里逐轮更新候选下标，而 scope 本身不可变。
    pub static USAGE_ATTRIBUTION: RefCell<UsageAttribution>;
}

/// 协议入口的统一 scope 包装。requested_model 取客户端 body/path 里原始值，
/// 下游 dispatch 再通过 note_aggregate_candidate 补上聚合别名与候选下标。
/// prefix_hashes 只在 Messages 入口由 `cache_attr::hashes` 计算，其余入口传 None。
pub async fn with_usage_attribution<F: std::future::Future<Output = axum::response::Response>>(
    writer: UsageWriter,
    anthropic: bool,
    requested_model: Option<&str>,
    prefix_hashes: Option<(u64, u64)>,
    fut: F,
) -> F::Output {
    // Reserve before polling dispatch: a saturated writer must not cost an upstream call.
    let Some(ticket) = writer.reserve() else {
        return crate::middleware::send_error("Usage writer busy", "overloaded_error",
            axum::http::StatusCode::SERVICE_UNAVAILABLE, anthropic);
    };
    USAGE_ATTRIBUTION
        .scope(
            RefCell::new(UsageAttribution {
                requested_model: requested_model.map(str::to_string),
                prefix_hashes,
                ticket: Some(ticket),
                ..Default::default()
            }),
            fut,
        )
        .await
}

// Fire-and-forget variant — does not block the response path.
// Reads the request-scoped client IP from the task-local automatically.
#[allow(clippy::too_many_arguments)]
pub fn spawn_log_usage(
    pool: sqlx::SqlitePool,
    account: adapters::Account,
    model: String,
    provider_id: String,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_input_tokens: i64,
    cache_creation_input_tokens: i64,
    latency_ms: i64,
    success: bool,
    error_message: Option<String>,
    ttft_ms: Option<i64>,
    is_stream: bool,
    attribution: UsageAttribution,
) {
    spawn_log_usage_ip(
        pool, account, model, provider_id, input_tokens, output_tokens,
        cache_read_input_tokens, cache_creation_input_tokens, latency_ms,
        success, error_message, ttft_ms, is_stream, current_client_ip(),
        current_api_key_id(), attribution,
    );
}

// Same as spawn_log_usage but with an explicit client IP (needed by stream
// paths: tokio::spawn does not inherit the task-local).
#[allow(clippy::too_many_arguments)]
pub fn spawn_log_usage_ip(
    pool: sqlx::SqlitePool,
    account: adapters::Account,
    model: String,
    provider_id: String,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_input_tokens: i64,
    cache_creation_input_tokens: i64,
    latency_ms: i64,
    success: bool,
    error_message: Option<String>,
    ttft_ms: Option<i64>,
    is_stream: bool,
    client_ip: Option<String>,
    api_key_id: Option<i64>,
    attribution: UsageAttribution,
) {
    // 性能自适应分流的样本：只收**流式成功**请求（真实 TTFT + 解码吞吐）。
    // 非流式下 ttft 等于总耗时，与流式不可比，不纳入基线。
    if success && is_stream {
        if let Some(ttft) = ttft_ms {
            if let Some((target, upstream_model, started)) = &attribution.protocol_attempt {
                llmux_core::protocol::observe_protocol(&account, upstream_model, *target, true, *started);
            }
            let decode_ms = latency_ms.saturating_sub(ttft);
            let tps = (decode_ms >= 500 && output_tokens >= 8)
                .then(|| output_tokens as f64 / (decode_ms as f64 / 1000.0));
            let now = std::time::Instant::now();
            if let Ok(mut reg) = llmux_core::perf::global().lock() {
                if attribution.adaptive_observation {
                    // Adaptive aggregate streams are sampled by the stream
                    // tracker at terminal completion (first frame + decode TPS);
                    // avoid recording the same sample twice here.
                } else {
                    reg.record(account.id, &model, ttft as f64, tps, now);
                }
            }
        }
        if attribution.adaptive_observation {
            if let Some(prefix) = attribution.adaptive_prefix_hash {
                let warm_tokens =
                    (input_tokens + cache_read_input_tokens).clamp(0, i64::from(u32::MAX)) as u32;
                if warm_tokens > 0 {
                    if let Ok(mut aff) = llmux_core::session_affinity::global().lock() {
                        aff.mark_warm(account.id, prefix, warm_tokens, std::time::Instant::now());
                    }
                }
            }
        }
    }
    // P2：命中归因。prefix_hash 只有 Messages 入口会填，所以这行对
    // Chat / Responses / Gemini 入口保持静默。fork_off = 上次 total − 本次 reused，
    // 即「本请求 prompt 里此前已见过、却仍需重算」的 token 数；kind 见 cache_attr。
    if success {
        if let Some((system_hash, first_user_hash)) = attribution.prefix_hashes {
            let reused = cache_read_input_tokens;
            let total = input_tokens + cache_read_input_tokens + cache_creation_input_tokens;
            let hit = if total > 0 { reused as f64 * 100.0 / total as f64 } else { 0.0 };
            let (kind, fork_off) = super::cache_attr::observe(
                account.id,
                api_key_id,
                client_ip.as_deref(),
                (system_hash, first_user_hash),
                total,
                reused,
            );
            let key_id = api_key_id.map_or_else(|| "none".to_string(), |v| v.to_string());
            let ip = client_ip.as_deref().unwrap_or("none");
            tracing::info!(
                "[cache] model={} account={} account_id={} key_id={} ip={} sys={:x} u1={:x} prompt={} reused={} read={} hit={:.1}% fork_off={} kind={}",
                model,
                account.alias,
                account.id,
                key_id,
                ip,
                system_hash,
                first_user_hash,
                total,
                reused,
                input_tokens,
                hit,
                fork_off,
                kind.as_str(),
            );
        }
    }
    persist_usage(pool, account.id, model, provider_id, input_tokens, output_tokens,
        cache_read_input_tokens, cache_creation_input_tokens, latency_ms, success,
        error_message, ttft_ms, is_stream, client_ip, api_key_id, attribution);
}

pub(super) fn record_exhausted(pool: &sqlx::SqlitePool, account_id: i64, model: &str,
    latency_ms: i64, streaming: bool, error: String) {
    record_exhausted_with_usage(pool, account_id, model, latency_ms, streaming, error, (0, 0, 0, 0));
}

#[allow(clippy::too_many_arguments)]
pub fn record_exhausted_with_usage(pool: &sqlx::SqlitePool, account_id: i64, model: &str,
    latency_ms: i64, streaming: bool, error: String, usage: (i64, i64, i64, i64)) {
    persist_usage(pool.clone(), account_id, model.to_owned(), String::new(), usage.0, usage.1, usage.2, usage.3,
        latency_ms, false, Some(error), None, streaming, current_client_ip(), current_api_key_id(), UsageAttribution::current());
}

#[allow(clippy::too_many_arguments)]
fn persist_usage(
    pool: sqlx::SqlitePool,
    account_id: i64,
    model: String,
    provider_id: String,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_input_tokens: i64,
    cache_creation_input_tokens: i64,
    latency_ms: i64,
    success: bool,
    error_message: Option<String>,
    ttft_ms: Option<i64>,
    is_stream: bool,
    client_ip: Option<String>,
    api_key_id: Option<i64>,
    attribution: UsageAttribution,
) {
    let mut attribution = attribution;
    let ticket = attribution.ticket.take();
    let timestamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as i64;
    let row = UsageRow { pool, timestamp, account_id, model, provider_id, input_tokens, output_tokens,
        cache_read_input_tokens, cache_creation_input_tokens, latency_ms, success, error_message,
        ttft_ms, is_stream, client_ip, api_key_id, attribution };
    if let Some(ticket) = ticket {
        if let Some(permit) = ticket.0.lock().unwrap().take() {
            permit.send(Some(row));
        } else {
            tracing::error!("duplicate usage settlement suppressed");
        }
    } else {
        // Direct helper callers outside the HTTP scope have no application writer.
        tokio::spawn(async move { write_rows(&[row]).await; });
    }
}

use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

struct UsageRow {
    pool: sqlx::SqlitePool,
    timestamp: i64,
    account_id: i64,
    model: String,
    provider_id: String,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_input_tokens: i64,
    cache_creation_input_tokens: i64,
    latency_ms: i64,
    success: bool,
    error_message: Option<String>,
    ttft_ms: Option<i64>,
    is_stream: bool,
    client_ip: Option<String>,
    api_key_id: Option<i64>,
    attribution: UsageAttribution,
}

// A stream takes an attribution snapshot before spawning. Clones share one permit.
#[derive(Clone, Debug)]
pub struct UsageTicket(Arc<Mutex<Option<mpsc::OwnedPermit<Option<UsageRow>>>>>);
impl PartialEq for UsageTicket {
    fn eq(&self, other: &Self) -> bool { Arc::ptr_eq(&self.0, &other.0) }
}
impl Eq for UsageTicket {}

#[derive(Clone)]
pub struct UsageWriter {
    tx: mpsc::Sender<Option<UsageRow>>,
    done: tokio::sync::watch::Receiver<bool>,
}
impl Default for UsageWriter {
    fn default() -> Self { Self::new(1024) }
}
impl UsageWriter {
    fn new(capacity: usize) -> Self {
        let (tx, mut rx) = mpsc::channel(capacity);
        let (finished, done) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            let mut rows = Vec::with_capacity(32);
            while let Some(first) = rx.recv().await {
                let Some(row) = first else { rx.close(); continue };
                rows.push(row);
                while rows.len() < 32 {
                    match rx.try_recv() {
                        Ok(Some(row)) => rows.push(row),
                        Ok(None) => rx.close(),
                        Err(_) => break,
                    }
                }
                write_rows(&rows).await;
                rows.clear();
            }
            finished.send_replace(true);
        });
        Self { tx, done }
    }
    fn reserve(&self) -> Option<UsageTicket> {
        let permit = self.tx.clone().try_reserve_owned().ok()?;
        Some(UsageTicket(Arc::new(Mutex::new(Some(permit)))))
    }
    pub async fn shutdown(mut self) {
        let _ = self.tx.send(None).await;
        if self.done.wait_for(|done| *done).await.is_err() {
            tracing::error!("usage writer stopped unexpectedly");
        }
    }
}

async fn write_rows(rows: &[UsageRow]) {
    let pool = &rows[0].pool;
    for attempt in 0..=6 {
        match insert_batch(pool, rows).await {
            Ok(()) => break,
            Err(e) if attempt < 6 && sqlite_busy(&e) => {
                tokio::time::sleep(std::time::Duration::from_millis(20 << attempt)).await;
            }
            Err(e) => {
                tracing::error!(count = rows.len(), "usage batch failed: {e}");
                return;
            }
        }
    }
    prune_old_bodies(pool).await;
}

fn sqlite_busy(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(db) if db.code().and_then(|c| c.parse::<u32>().ok())
        .is_some_and(|code| matches!(code & 255, 5 | 6)))
}

async fn insert_batch(pool: &sqlx::SqlitePool, rows: &[UsageRow]) -> sqlx::Result<()> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    for UsageRow { timestamp, account_id, model, provider_id, input_tokens, output_tokens,
        cache_read_input_tokens, cache_creation_input_tokens, latency_ms, success, error_message,
        ttft_ms, is_stream, client_ip, api_key_id, attribution, .. } in rows {
        if *success {
            sqlx::query("DELETE FROM model_probe_suspensions WHERE account_id = ? AND model = ?")
                .bind(account_id).bind(model).execute(&mut *tx).await?;
        }
        sqlx::query("INSERT INTO usage_logs (timestamp, account_id, provider_id, model, input_tokens, output_tokens, cache_read_input_tokens, cache_creation_input_tokens, latency_ms, success, error_message, request_body, response_body, ttft_ms, is_stream, client_ip, is_test, api_key_id, requested_model, aggregate_alias, candidate_idx, protocol_path) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, NULL, ?, ?, ?, ?, ?, ?, ?, ?, ?)")
            .bind(timestamp).bind(account_id).bind(provider_id).bind(model)
            .bind(input_tokens).bind(output_tokens).bind(cache_read_input_tokens).bind(cache_creation_input_tokens)
            .bind(latency_ms).bind(if *success {1} else {0}).bind(error_message.as_deref())
            .bind(ttft_ms).bind(if *is_stream {1} else {0}).bind(client_ip.as_deref()).bind(0)
            .bind(api_key_id)
            .bind(attribution.requested_model.as_deref())
            .bind(attribution.aggregate_alias.as_deref())
            .bind(attribution.candidate_idx)
            .bind(attribution.protocol_path.as_deref())
            .execute(&mut *tx).await?;
    }
    tx.commit().await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn admission_precedes_dispatch_and_shutdown_waits_for_stream() {
        let state = crate::test_state().await;
        let writer = UsageWriter::new(1);
        let ticket = writer.reserve().unwrap();
        let response = with_usage_attribution(writer.clone(), false, None, None, async {
            panic!("dispatched without accounting capacity")
        }).await;
        assert_eq!(response.status(), 503);
        let drain = tokio::spawn(async move { writer.shutdown().await });
        tokio::task::yield_now().await;
        assert!(!drain.is_finished());
        let attr = UsageAttribution { ticket: Some(ticket), ..Default::default() };
        for _ in 0..2 {
            persist_usage(state.pool.clone(), 9, "test".into(), "mock".into(), 42, 1, 0, 0,
                10, true, None, None, true, None, None, attr.clone());
        }
        drain.await.unwrap();
        let rows: Vec<i64> = sqlx::query_scalar("SELECT input_tokens FROM usage_logs").fetch_all(&state.pool).await.unwrap();
        assert_eq!(rows, [42]);
    }
}
