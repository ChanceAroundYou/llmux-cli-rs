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
pub async fn with_usage_attribution<F: std::future::Future>(
    requested_model: Option<&str>,
    prefix_hashes: Option<(u64, u64)>,
    fut: F,
) -> F::Output {
    USAGE_ATTRIBUTION
        .scope(
            RefCell::new(UsageAttribution {
                requested_model: requested_model.map(str::to_string),
                prefix_hashes,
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
    tokio::spawn(async move {
        let timestamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as i64;
        // 真实调用成功 → 解除「连续失败暂停自动拨测」。模型恢复后不必等冷却
        // 到期由自动探活去发现，用户跑通一次就恢复了。
        if success {
            llmux_core::probe::clear_suspension(&pool, account_id, &model).await;
        }
        let res = sqlx::query("INSERT INTO usage_logs (timestamp, account_id, provider_id, model, input_tokens, output_tokens, cache_read_input_tokens, cache_creation_input_tokens, latency_ms, success, error_message, request_body, response_body, ttft_ms, is_stream, client_ip, is_test, api_key_id, requested_model, aggregate_alias, candidate_idx, protocol_path) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, NULL, ?, ?, ?, ?, ?, ?, ?, ?, ?)")
            .bind(timestamp).bind(account_id).bind(&provider_id).bind(&model)
            .bind(input_tokens).bind(output_tokens).bind(cache_read_input_tokens).bind(cache_creation_input_tokens)
            .bind(latency_ms).bind(if success {1} else {0}).bind(error_message.as_deref())
            .bind(ttft_ms).bind(if is_stream {1} else {0}).bind(client_ip.as_deref()).bind(0)
            .bind(api_key_id)
            .bind(attribution.requested_model.as_deref())
            .bind(attribution.aggregate_alias.as_deref())
            .bind(attribution.candidate_idx)
            .bind(attribution.protocol_path.as_deref())
            .execute(&pool).await;
        if let Err(e) = res { tracing::error!("📊 Failed to insert usage log: {e}"); }
        prune_old_bodies(&pool).await;
    });
}
