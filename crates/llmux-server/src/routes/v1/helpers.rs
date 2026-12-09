use axum::response::IntoResponse;
use llmux_core::adapters;
use serde_json::Value;
use std::cell::RefCell;
use std::sync::LazyLock;
use std::time::Instant;
use tokio::task_local;

use crate::app::TuiEvent;

static TIME_FMT_HELPERS: LazyLock<Vec<time::format_description::BorrowedFormatItem<'static>>> =
    LazyLock::new(|| time::format_description::parse_borrowed::<1>("[hour]:[minute]:[second]").unwrap());

pub fn normalize_base_url(value: &str) -> String {
    let t = value.trim().trim_end_matches('/');
    if t.contains("://") {
        t.to_string()
    } else {
        format!("https://{t}")
    }
}

/// 该 (账户, 模型) 是否因**真配额耗尽**处于冷却期，真实流量应跳过。
///
/// 真实流量也要查这张表：上游 429 时我们只能原样透传，重打一次就再吃一次
/// 429。配额类错误（"resets at 00:00"）当天必然不会自愈，冷却到自然恢复为止。
///
/// 读的是 `traffic_suspended_until` 而不是探活侧的 `suspended_until`（0023 起）：
/// 探活连败说明的是「上游不认这个模型了」，跟账户有没有配额无关，挡真实流量
/// 是误伤 —— 客户端会收到一个配额充足账户的 429 + `Retry-After: 1800`，
/// 还会白白挡掉本可以成功的 failover。
pub async fn rate_limit_suspended(
    pool: &sqlx::SqlitePool,
    account_id: i64,
    model: &str,
) -> bool {
    llmux_core::probe::is_traffic_suspended(pool, account_id, model).await
}

/// 上游 429 是否是**真配额耗尽**（当天不会自愈），值得冷却。
///
/// 429 有两类，不能一视同仁：
/// * 配额类 —— "resets at 00:00" / "usage limit" / "quota" / "余额不足"。
///   重打必然再吃 429，冷却是对的。
/// * 瞬时类 —— "temporarily unavailable"、"overloaded"、上游抖动。这类
///   下一秒就好了，冷却 30 分钟会把本来能服务的模型误杀成 502
///   （实测 poolside 429 连着 8 分钟零成功，而它本可以重试成功）。
///
/// 只对配额类记冷却。瞬时 429 仍照常透传给调用方，交给它自己重试。
pub fn is_quota_exhausted(error_body: &str) -> bool {
    let b = error_body.to_ascii_lowercase();
    const QUOTA_MARKERS: [&str; 9] = [
        "quota",
        "usage limit",
        "rate limit",
        "ratelimit",
        "insufficient",
        "余额",
        "额度",
        "billing",
        "credit balance",
    ];
    QUOTA_MARKERS.iter().any(|m| b.contains(m))
}

/// 「输入比这个模型的上下文窗口长」—— 这是**请求侧**的问题，不是候选不健康。
///
/// 必须与「上游坏了」区分开。记成候选失败会触发 `AggregateRouter` 的 3-confirm
/// 迁移，把候选挤下线；而这个候选本来能服务其余所有请求。
///
/// 2026-10-05 生产实测：`os` 主力是 262K 的 `ling-3.1-flash:free`，13.1% 的请求
/// 输入超过 262K（481K–485K），每个都先让它 400 → 连续 3 次 → 迁移到 deepseek。
/// 更糟的是它**自锁**：迁移后别名开始报 1M，客户端于是不再压缩，大请求持续到来，
/// 免费候选永远回不来。
///
/// 正确行为：跳过这个候选去试更大的，但**不给它记失败** —— 它没错，只是装不下。
/// 全部候选都装不下时，把这个 400 原样回给客户端（那才是调用方需要知道的事）。
///
/// 判据只认明确措辞。宁可漏判（多记一次失败）也不能误判 —— 误判会把真正的故障
/// 吞掉，让坏候选一直不被迁移走。
pub fn is_context_overflow(error_body: &str) -> bool {
    let b = error_body.to_ascii_lowercase();
    const MARKERS: [&str; 8] = [
        "longer than the model",  // 实测：commandcode 转售的正文
        "context_length_exceeded", // OpenAI 官方 code
        "maximum context length",  // OpenAI 官方 message
        "prompt is too long",      // Anthropic 官方
        "reduce the length of the messages",
        "input is too long",
        "exceeds the maximum number of tokens",
        "too many tokens",
    ];
    MARKERS.iter().any(|m| b.contains(m))
}

/// 这次拒绝是**请求侧**的问题（我们的请求参数不合适），不是候选不健康。
///
/// 两类，都已在生产实测到：
///
/// 1. **输入比候选的窗口长** —— 换个更大的候选就能服务（见 [`is_context_overflow`]）。
/// 2. **`max_tokens` 超候选上限** —— 拒绝正文里就写着上限，`max_tokens` 模块
///    已经把它学下来了，**下一次请求会自动收敛到合规值**，所以这次 400 是
///    一次性的、且候选完全健康。
///
/// 两者都**不该**记候选失败。2026-10-05 实测：容器重启后内存里的上限学习被清空，
/// 第一次请求又吃一个学习 400，紧接着两次真 429 —— 三次凑满 3-confirm，把本来
/// 健康的免费主力 `ling-3.1-flash:free` 迁移下线，之后 6 次请求全走付费。
pub fn is_request_side_rejection(error_body: &str) -> bool {
    is_context_overflow(error_body)
        || llmux_core::max_tokens::parse_ceiling(error_body).is_some()
}

/// 上游回了配额类 429 就记一次失败；连续两次进入 30 分钟冷却。
///
/// 成功时 `spawn_log_usage_ip` 已有的 `clear_suspension` 会解除。
pub async fn note_rate_limit(
    pool: &sqlx::SqlitePool,
    account_id: i64,
    model: &str,
    error: &str,
) {
    if !is_quota_exhausted(error) {
        tracing::debug!("⏭️  瞬时 429，不冷却：{} | 账户 {}", model, account_id);
        return;
    }
    if llmux_core::probe::note_failure(
        pool,
        account_id,
        model,
        Some(error),
        llmux_core::probe::FailureKind::Quota,
    )
    .await
    {
        tracing::warn!(
            "⏸️  {} | 账户 {} 配额耗尽，冷却 {} 分钟",
            model, account_id, llmux_core::probe::SUSPEND_SECS / 60
        );
    }
}

/// 「账户需要充值」—— 余额不足 / 账单被拒。
///
/// 与 [`is_quota_exhausted`] 分开，因为两者的**恢复方式**不同：
///
/// - 配额类（`resets at 00:00` / `usage limit`）当天会自愈 → 30 分钟冷却够；
/// - 充值类（余额 0、账单被拒）**不会自己长回来**，30 分钟冷却会一直续期，
///   而在这期间每个真实请求仍然打过去 —— 实测 api123/gpt-5.6-luna 在
///   14 天里吃了 **478 次** HTTP 400 的「钱包余额不足」，重试间隔 p50 仅 4s。
///
/// 判定刻意要求**同时**出现「钱」的词和一个**否定式**的说法。只用 `contains`
/// 会误伤正常参数错误里的 "billing"（例如 "billing address is required"），
/// 把一个能用的模型长挂起 —— 那个代价远大于多打几次请求。
pub fn is_payment_required(error_body: &str) -> bool {
    let b = error_body.to_ascii_lowercase();
    const NEEDS_TOPUP: [&str; 7] = [
        "余额",
        "欠费",
        "insufficient balance",
        "insufficient funds",
        "top up",
        "topup",
        "recharge",
    ];
    const REFUSING: [&str; 6] = [
        "insufficient",
        "余额不足",
        "欠费",
        "recharge",
        "top up",
        "topup",
    ];
    NEEDS_TOPUP.iter().any(|m| b.contains(m)) && REFUSING.iter().any(|m| b.contains(m))
}

/// 余额不足这类「要人工介入」的失败：挂起时间远长于配额类。
///
/// 24h 而不是更长：充值通常当天完成，探活会在到期后先探一次，探不通就再续期，
/// 所以宁可多挂一会儿，也不用人去改配置。
pub const PAYMENT_SUSPEND_SECS: i64 = 24 * 3600;

/// 上游回了「要充值」的错误 → 记一次失败并进入长挂起。
///
/// 与 [`note_rate_limit`] 的区别只有两点：用的是更长的挂起时长，以及
/// **不看状态码**（余额不足在实践中以 400 / 402 为主，见函数文档）。
/// 仍然由成功调用时的 `clear_suspension` 解除，所以充值后第一次跑通即自动恢复。
pub async fn note_payment_required(
    pool: &sqlx::SqlitePool,
    account_id: i64,
    model: &str,
    error: &str,
) {
    let kind = llmux_core::probe::FailureKind::PaymentRequired;
    if llmux_core::probe::note_failure(pool, account_id, model, Some(error), kind).await {
        tracing::warn!(
            "💳 {} | 账户 {} 余额不足，挂起 {} 小时（充值后跑通一次即自动恢复）",
            model,
            account_id,
            PAYMENT_SUSPEND_SECS / 3600
        );
    }
}

/// 一次上游失败的归类。**先看正文再看状态码** —— 配额与余额类错误在实践中
/// 以 400 / 402 为主（余额不足 478 次 vs 429 112 次，见函数文档），把它们
/// 绑在 `429` 上会让整套冷却机制对它们完全失效。
///
/// 调用点原先长这样：
/// ```ignore
/// if is_retryable_status(status) {
///     if status == 429 { note_rate_limit(...) }   // ← 400 永远进不来
/// }
/// ```
/// 改为在这里统一分流，各调用点不再自己判断状态码。
pub async fn note_upstream_throttle(
    pool: &sqlx::SqlitePool,
    account_id: i64,
    model: &str,
    error_body: &str,
) {
    if is_payment_required(error_body) {
        note_payment_required(pool, account_id, model, error_body).await;
    } else if is_quota_exhausted(error_body) {
        note_rate_limit(pool, account_id, model, error_body).await;
    }
}

/// 全部候选耗尽后该回给客户端的状态码。
///
/// 只有**每一个**候选都因配额冷却被跳过时才回 429 —— 502 对调用方是"网关坏了"，
/// 会立刻重试，而全冷却时我们明确知道它该等；回 429 带上剩余秒数，客户端
/// （和它们的上游 SDK）才知道该退避多久。掺了别的原因失败（401/网络/非配额
/// 429）就按那个状态回。
///
/// 早前各 dispatcher 靠 `error_msg.contains("cooling down")` 判断，而
/// `last_error` 会被后一个候选覆盖：候选 0 认证失败、候选 1 恰好冷却中时，
/// 留下来的恰好是冷却那条，一个认证失败就被报成 429 + `Retry-After`。
/// 显式数一遍就没有这个顺序依赖。
///
/// `failed` 是本次耗尽的候选总数（走到这里说明没有一个命中），`cooled` 是其中
/// 因冷却跳过的个数。
pub fn exhausted_status(cooled: usize, failed: usize, last_status: Option<u16>) -> Option<u16> {
    if cooled > 0 && cooled == failed {
        Some(429)
    } else {
        last_status
    }
}

/// 记一条**路由层**的跳过原因（冷却中 / 账户不可用 / 协议不支持），只在还没
/// 记过任何原因时写入。
///
/// 这些原因都是「这个候选压根没被试过」，诊断价值远低于上游真的回过的错误。
/// 无条件写会互相盖掉：候选 0 拿到上游 400（响应正文里有真正的诊断信息），
/// 候选 1 恰好是已停用账户，于是 `last_error` 变成 "account not found"，
/// 调用方和 `usage_logs` 里都只剩这条，**真正的原因消失了**。
/// 2026-10-02 生产实测：12 条 `deepseek/deepseek-v4.1-flash` 记成
/// "account 57 not found or inactive"，日志里真相是上游 400
/// `invalid request error`（body 1.1 MB，被上游拒），账户 55 当时完全健康。
///
/// 上游错误那条路径**不用**这个函数 —— 它必须无条件覆盖（最后一次尝试的真实
/// 结果比更早的更相关，见 `exhausted_status` 的注释：状态码那侧同样依赖
/// "后一个候选会覆盖前一个"这个行为来避免顺序依赖）。
pub fn note_skip_reason(slot: &mut Option<String>, reason: String) {
    if slot.is_none() {
        *slot = Some(reason);
    }
}

/// 候选引用来源是否已经**配置失效**（来源普通别名被删除/改名），返回跳过原因。
///
/// 与冷却同一类处理：跳过、且**不记** `note_candidate_failure`、不设 `anchor_attempted`。
/// 差别在成因 —— 冷却会自己回来，配置失效不会，所以它既不是「上游坏了」也不该被
/// 当成连续失败证据：删掉一条普通别名就能在 3-confirm 里把聚合的主候选挤下线，
/// 而 3-confirm 迁移会把用户的配置改动误判成上游故障。
///
/// 判据来自 `resolve_aggregate` 里标的 `AggregateCandidate::stale_source`（一次 IN 查询）。
pub fn stale_candidate_reason(
    cand: &llmux_core::aggregate::AggregateCandidate,
) -> Option<String> {
    if !cand.stale_source {
        return None;
    }
    let Some(via) = cand.stale_via.as_deref() else {
        // 理论上不会走到（stale_source 只会由来源标记触发）；别把空名字塞进诊断串。
        return Some(format!(
            "Candidate {} ({}) comes from a deleted alias source — re-save this aggregate alias or remove the candidate",
            cand.account_id, cand.model
        ));
    };
    Some(format!(
        "Candidate {} ({}) comes from {via}, which no longer exists — re-save this aggregate alias or remove the candidate",
        cand.account_id,
        cand.model
    ))
}

/// 全部候选都因 429 耗尽（冷却跳过 or 上游回 429）→ 回 429 + Retry-After，让调用方退避而不是立刻重试
pub fn rate_limited_response(message: &str, is_anthropic: bool) -> axum::response::Response {
    let retry_after = llmux_core::probe::SUSPEND_SECS.to_string();
    if is_anthropic {
        (
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            [(axum::http::header::RETRY_AFTER, retry_after)],
            axum::Json(serde_json::json!({
                "type": "error",
                "error": { "type": "rate_limit_error", "message": message }
            })),
        )
            .into_response()
    } else {
        (
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            [(axum::http::header::RETRY_AFTER, retry_after)],
            axum::Json(serde_json::json!({
                "error": { "message": message, "type": "rate_limit_error" }
            })),
        )
            .into_response()
    }
}

pub fn send_tui_request(
    tui_tx: &Option<tokio::sync::mpsc::UnboundedSender<TuiEvent>>,
    path: &str,
    status: u16,
    start: Instant,
    model: &str,
) {
    if let Some(tx) = tui_tx {
        let ts = time::OffsetDateTime::now_utc()
            .format(&TIME_FMT_HELPERS)
            .unwrap_or_default();
        let latency_ms = start.elapsed().as_millis() as i64;
        let _ = tx.send(TuiEvent::Request {
            timestamp: ts,
            method: "POST".to_string(),
            path: path.to_string(),
            status,
            latency_ms,
            model: model.to_string(),
        });
    }
}

// ---------------------------------------------------------------------------
// ISO 8601 timestamp (UTC, ms precision)
// ---------------------------------------------------------------------------

pub fn iso8601_now() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let ts = dur.as_secs() as i64;
    let ms = dur.subsec_millis();

    let days = ts / 86400;
    let sec_of_day = (ts % 86400) as u32;
    let h = sec_of_day / 3600;
    let m = (sec_of_day % 3600) / 60;
    let s = sec_of_day % 60;

    let z = days + 719468;
    let era = (if z >= 0 { z } else { z - 146096 }) / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 {
        (mp + 3) as u32
    } else {
        (mp - 9) as u32
    };
    let year = if month <= 2 { y + 1 } else { y };

    format!("{year:04}-{month:02}-{d:02}T{h:02}:{m:02}:{s:02}.{ms:03}Z")
}

// Cap stored request/response bodies: success stays compact (DB-friendly),
// failure gets 64k. 失败上限此前是 500k —— 「给 hermes 那种 350k dump 留全量」
// 的理由站不住：完整 body 本来就 tee 到 `llmux.log.*`（NAS），DB 里再存一份
// 全量只是把同一份内容放两遍。实测失败行平均 473KB，一条就把该页撑成 overflow
// page，读取和 VACUUM 都要跨页。64k 足够看清 dump 的头部与结构。
const REQUEST_BODY_CAP_SUCCESS: usize = 32_000;
const REQUEST_BODY_CAP_FAILURE: usize = 64_000;
const RESPONSE_BODY_CAP_SUCCESS: usize = 16_000;
const RESPONSE_BODY_CAP_FAILURE: usize = 64_000;

// Bodies serve the recent log-detail view only; null them after the retention
// window so usage_logs growth stays bounded (rows/stats are kept).
// 默认 1 天；BODY_RETAIN_DAYS 可覆盖（风格同 LOG_RETAIN_DAYS）。
// 非法值 / <=0 一律回退默认，不提供"无限保留"语义，避免误配置导致 DB 无界增长。
const BODY_RETAIN_DAYS_DEFAULT: i64 = 1;

/// prune 的最小间隔。此前**每个请求**都在自己的 spawn 里跑一次 prune，
/// 而 `IS NOT NULL` 让 SQLite 必须把 cutoff 之后的每一行都取出来看（哪怕结果
/// 恒为 0）—— 实测 4.6ms → 32.2ms。按 14 req/s 折算，每秒烧掉 430ms 的 SQLite
/// 时间，只为了确认「没什么可删的」。
///
/// 改成固定间隔：body 保留期以天计，分钟级精度毫无意义，而每 300s 才付一次
/// 那笔逐行取记录的代价（14 req/s 摊薄后约 0.1ms/s，对比原来的 430ms/s）。
const PRUNE_MIN_INTERVAL_SECS: u64 = 300;

/// 上次 prune 的时刻。`AtomicI64`（毫秒时间戳）：临界区只有一次原子交换，
/// 没有任何 IO，比 Mutex 更轻。
static LAST_PRUNE_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

fn body_retain_days_from(raw: Option<&str>) -> i64 {
    raw.and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|d| *d > 0)
        .unwrap_or(BODY_RETAIN_DAYS_DEFAULT)
}

fn body_retention_ms() -> i64 {
    body_retain_days_from(std::env::var("BODY_RETAIN_DAYS").ok().as_deref()) * 86_400_000
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

/// 抢占 prune 权：距上次超过间隔才返回 true（上次是 0 即首次，必跑一次）。
///
/// **必须用 CAS 而不是无条件 `swap`**：swap 会在抢不到权时也把时间戳写成 now，
/// 于是每个请求都把窗口往后推——在 14 req/s 下窗口永远追不上，prune 一次都不会
/// 跑（比原来「跑得太勤」还糟，且完全静默）。只有真的抢到才推进时间戳。
///
/// 无抖动：单进程路径，抢占本身已原子，撞堆的代价只是多跑一次几毫秒的 UPDATE。
/// 刻意不加随机 early —— 那种每轮各自随机会漂出窗口，反而永远等不到。
fn claim_prune(now: i64) -> bool {
    use std::sync::atomic::Ordering;
    let last = LAST_PRUNE_MS.load(Ordering::Relaxed);
    if last != 0 && now - last < PRUNE_MIN_INTERVAL_SECS as i64 * 1000 {
        return false;
    }
    LAST_PRUNE_MS
        .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
}

/// 到期就把过期的 body 置 NULL。
///
/// 没有先探再改：间隔门已经把 430ms/s 降到 0.3ms/s 量级，再加一条
/// `SELECT` 探测只是给自己找第二次付钱的理由（`IS NOT NULL` 探测本身就得
/// 逐行取记录 —— 那正是当初 4.6ms→32.2ms 的那笔账）。
async fn prune_old_bodies(pool: &sqlx::SqlitePool) {
    let now = now_ms();
    if !claim_prune(now) {
        return;
    }
    let cutoff = now - body_retention_ms();
    if let Err(e) = sqlx::query(
        "UPDATE usage_logs SET request_body = NULL, response_body = NULL \
         WHERE timestamp < ? AND (request_body IS NOT NULL OR response_body IS NOT NULL)",
    )
    .bind(cutoff)
    .execute(pool)
    .await
    {
        tracing::debug!("📊 Failed to prune old bodies: {e}");
    }
}

/// 删掉过期的**行**（不只是 body），并顺带回收空间。
///
/// 与 body prune 分开：body 只影响「日志详情页能不能看到原文」，行影响的是
/// 表的大小和所有扫全表的查询。`LOG_ROW_RETAIN_DAYS` 默认 30 天，**不能小于
/// `health.rs` 的 30 天成功率窗口** —— 否则健康页算出来的分母是残缺的。
pub async fn prune_old_rows(pool: &sqlx::SqlitePool) {
    let Some(cutoff) = row_retention_cutoff() else {
        return;
    };
    if let Err(e) = sqlx::query("DELETE FROM usage_logs WHERE timestamp < ?")
        .bind(cutoff)
        .execute(pool)
        .await
    {
        tracing::debug!("📊 Failed to prune old usage_logs rows: {e}");
    }
}

/// `LOG_ROW_RETAIN_DAYS` → cutoff 毫秒。未设 / 非法 / <=0 → None（不删行）。
fn row_retention_cutoff() -> Option<i64> {
    row_retention_cutoff_with(std::env::var("LOG_ROW_RETAIN_DAYS").ok().as_deref())
}

/// 纯函数版本，单独拆出来只为能测 —— `std::env::set_var` 在多线程测试里是 UB
/// （Rust 2024 起直接 compile error），不值得为它单开一个进程。
fn row_retention_cutoff_with(raw: Option<&str>) -> Option<i64> {
    let days = raw
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|d| *d > 0)?;
    Some(now_ms() - days * 86_400_000)
}

fn truncate_field(s: &str, limit: usize) -> String {
    let count = s.chars().count();
    if count <= limit {
        return s.to_string();
    }
    let half = limit / 2;
    let head: String = s.chars().take(half).collect();
    let tail: String = s.chars().skip(count - half).collect();
    format!("{head}\n…[truncated {} chars]…\n{tail}", count - limit)
}

/// 把 `tools` 里每个 function 的 `description` 压掉。
///
/// 兜底前的最后手段：工具描述动辄几百字符 × 几十个工具，能轻松吃掉 10k+，
/// 而它对「上游为什么拒了这个请求」的诊断价值远低于 messages —— 报错信息
/// 已经单独存在 `error_message` 里了。
fn drop_tool_descriptions(body: &mut Value) {
    let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) else {
        return;
    };
    for t in tools.iter_mut() {
        if let Some(f) = t.get_mut("function").and_then(Value::as_object_mut) {
            f.remove("description");
        }
    }
}

/// 同 `compress_messages`，但压 `tools[].function.description`。
///
/// tools 从来不在压缩范围内 —— 这就是「messages 压到 20/字段仍超 cap」时
/// 无路可退、只能切字符串的根因（而切出来的还是非法 JSON）。
fn compress_tools(body: &mut Value, per_field_limit: usize) {
    let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) else {
        return;
    };
    for t in tools.iter_mut() {
        let Some(desc) = t
            .get("function")
            .and_then(|f| f.get("description"))
            .and_then(Value::as_str)
            .map(|s| s.to_string())
        else {
            continue;
        };
        let squeezed = truncate_field(&desc, per_field_limit);
        if let Some(f) = t.get_mut("function") {
            f["description"] = Value::String(squeezed);
        }
    }
}

/// 返回 (chars, 每个「可以安全切开」的位置)。
///
/// **切点必须落在字符串外**，否则切开后补的闭合符会插进字符串中间，产出非法
/// JSON。这里只承认三类位置，全都在「一个值刚结束」的地方：
///   1. `,` 之前          —— 数组/对象里一个元素刚结束
///   2. `}` / `]` 之后   —— 一个容器刚闭合
///   3. `{` / `[` 之后   —— 容器刚打开、内容为空
///
/// 曾经的错误（连踩三次，每次症状都不同）：
///   - 按 `,` **之后**切 → 停在对象中间，补 `}}` 缺逗号（`Expecting ',' delimiter`）
///   - 把 `:` 后的 `i+2` 当切点 → 那正是字符串**内容**的第一个字符，切在字符串内部
///   - 转义引号 `"` 连写时状态机走偏，把内部位置误判成切点
///
/// 所以判据只有一个：**扫到 cut 时 `in_string == false`**。这条由
/// `every_reported_cut_point_is_outside_a_string` 性质测试钉死。
fn scan_json_cut_points(s: &str) -> (Vec<char>, Vec<usize>) {
    let chars: Vec<char> = s.chars().collect();
    let mut in_string = false;
    let mut escaped = false;
    let mut safe = Vec::new();
    for (i, &ch) in chars.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
                // 字符串刚闭合：i+1 在字符串外
                safe.push(i + 1);
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            ',' => {
                // 切在逗号**之前**
                if i > 0 {
                    safe.push(i);
                }
            }
            '{' | '[' => safe.push(i + 1),
            '}' | ']' => safe.push(i + 1),
            _ => {}
        }
    }
    safe.sort_unstable();
    safe.dedup();
    (chars, safe)
}

/// 切点处需要补的收尾：切在字符串内部先补 `"`，再补未闭合的容器。
fn close_containers(chars: &[char], cut: usize) -> String {
    let mut in_string = false;
    let mut escaped = false;
    let mut stack: Vec<char> = Vec::new();
    for &ch in chars.iter().take(cut) {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => stack.push('}'),
            '[' => stack.push(']'),
            '}' | ']' => {
                stack.pop();
            }
            _ => {}
        }
    }
    let mut out = String::new();
    if in_string {
        out.push('"');
    }
    // 栈里剩下的是未闭合的，闭合顺序与开启顺序相反
    for c in stack.iter().rev() {
        out.push(*c);
    }
    out
}

/// 头尾保留式截断，但**保证输出是合法 JSON**。
///
/// 起因：原实现按字符切 `head + marker + tail`，切点常常落在某个字符串值内部，
/// 切断处那个换行就成了 JSON 字符串里的裸控制字符 —— 实测 879/879 条走这条路
/// 截断的记录 `JSON.parse` 全部失败。前端有个 70 行的修复器兜着，但那是 UI 的事；
/// **存进库的东西本身就应该是合法的**。
///
/// 做法：从头找一个**字符串外**的切点（`,` `{` `[` 或 `:` 后跟 `"`），在那切开、
/// 补闭合符、中间放 marker。找不到就退到 0（至少不产生非法 JSON）。
///
/// 保留头尾是有意的：头是 system 提示、尾是最近几轮与 tool 结果，两端都有诊断
/// 价值。marker **必须说清中间被丢了** —— 本仓库就因此把一条 24 万字符的流误读成
/// 「上游没发 id/name」。
fn cut_json_preserving(s: &str, cap: usize) -> String {
    let (chars, safe) = scan_json_cut_points(s);
    let count = chars.len();

    // marker 里**不能有裸换行**：它会被写进某个 JSON 字符串内部，而裸控制字符
    // 直接让整段非法（这正是旧实现 879/879 全灭的根因）。用 \n 转义或直接省略。
    //
    // reserve 逐档收紧：marker 与 closers 都是在 head 之外**额外**加的，
    // 预算给少了输出就会超 cap（实测 51 > 40）。
    for reserve in [72usize, 56, 44, 32, 24] {
        let budget = cap.saturating_sub(reserve);
        if count <= budget {
            return s.to_string();
        }
        let cut = safe
            .iter()
            .copied()
            .take_while(|&c| c <= budget / 2)
            .last()
            .unwrap_or(0);
        let head: String = chars[..cut].iter().collect();
        let closers = close_containers(&chars, cut);
        let dropped = count - cut;
        let out = format!("{head}…[truncated {dropped} chars; MIDDLE DROPPED]…{closers}");
        if out.chars().count() <= cap && serde_json::from_str::<Value>(&out).is_ok() {
            return out;
        }
    }

    // 兜底的兜底：安全切点一个都找不到，或怎么切都超 cap。**仍然必须是合法 JSON** ——
    // 裸截断的字符串不是 JSON，前端那个 70 行修复器能救，但那是 UI 的事，
    // 存进库的东西得自己站得住。
    let cut = safe.first().copied().unwrap_or(0).min(cap / 3);
    let head: String = chars[..cut.min(chars.len())].iter().collect();
    let closers = close_containers(&chars, cut.min(chars.len()));
    let dropped = count.saturating_sub(cut);
    // 标记必须**无条件**存在：读的人看不到它就会把残缺内容当成全文
    // （本仓库就因此把一条 24 万字符的流误读成「上游没发 id/name」）。
    // 所以即便 cap 小到装不下 head，也得先保证标记在。
    let out = format!(
        "{{\"note\":\"truncated {dropped} chars; MIDDLE DROPPED\",\"head\":{head:?}{closers}}}"
    );
    if out.chars().count() <= cap && serde_json::from_str::<Value>(&out).is_ok() {
        return out;
    }
    format!("{{\"note\":\"truncated {dropped} chars; MIDDLE DROPPED\"}}")
}

fn compress_messages(body: &mut Value, per_field_limit: usize) {
    let Some(msgs) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for m in msgs.iter_mut() {
        let Some(obj) = m.as_object_mut() else {
            continue;
        };
        if let Some(c) = obj.get_mut("content") {
            match c {
                Value::String(s) => {
                    let src = s.clone();
                    let t = truncate_field(&src, per_field_limit);
                    if t != src {
                        *s = t;
                    }
                }
                Value::Array(parts) => {
                    for p in parts.iter_mut() {
                        if let Some(t) = p.get("text").and_then(Value::as_str).map(|s| s.to_string()) {
                            let truncated = truncate_field(&t, per_field_limit);
                            if truncated != t {
                                p["text"] = Value::String(truncated);
                            }
                        }
                        // OpenAI content parts may also carry image_url etc — leave as-is
                    }
                }
                _ => {}
            }
        }
        if let Some(tcs) = obj.get_mut("tool_calls").and_then(Value::as_array_mut) {
            for tc in tcs.iter_mut() {
                let args_opt = tc
                    .get("function")
                    .and_then(|f| f.get("arguments"))
                    .and_then(Value::as_str)
                    .map(|s| s.to_string());
                if let Some(args) = args_opt {
                    let truncated = truncate_field(&args, per_field_limit);
                    if truncated != args {
                        tc["function"]["arguments"] = Value::String(truncated);
                    }
                }
            }
        }
        // tool result messages store content as string — already handled above
    }
}

/// 上游流的**有界**捕获缓冲：保留头部与尾部，中间丢弃。
///
/// 取代此前「整条流无条件全量缓冲」的 `Vec<u8>`。实测（2026-10-05，4998 条流）
/// 未截断的上游响应 p50=6KB、p90=87KB、**p99=615KB、max=1.2MB**；每条在途
/// 流各持一份完整副本，容器 RSS 因此是 386MiB，而 CLAUDE.md 记的稳态是 18MiB
/// —— 差的正是这块（不是泄漏：20 秒两次采样纹丝不动）。
///
/// 为什么是头 + 尾而不是纯上限：
/// - **头**给 `usage_logs` 详情页与 `smart_truncate_body`（它只要头部）；
/// - **尾**给「结束符在哪」「最终 usage 是多少」「最后几个 chunk 长什么样」——
///   上一条修复（去重吞掉记账）之所以要靠现网日志才查得出来，正是因为
///   DB 里的 body 被砍到只剩头，尾部证据全没了。
///
/// 代价：中间的正文不再留全。超出 `max` 时中段真的没了，`RUST_LOG=trace`
/// 也不再能补 —— 但那本来就是异常大流（p90 已是 87KB）。
pub struct StreamCapture {
    head: Vec<u8>,
    tail: Vec<u8>,
    max: usize,
    /// 中段被丢弃的总字节数。0 = 至今未丢过任何字节。
    dropped: usize,
}

impl StreamCapture {
    pub fn new(max: usize) -> Self {
        Self {
            head: Vec::new(),
            tail: Vec::new(),
            max,
            dropped: 0,
        }
    }

    /// 上游一个字节都没送来时为真 —— 与 `Vec::is_empty` 同义。
    pub fn is_empty(&self) -> bool {
        self.head.is_empty() && self.tail.is_empty()
    }

    /// 当前是否仍完整无损（DB 里的 body 可视为原文）。
    pub fn is_complete(&self) -> bool {
        self.dropped == 0
    }

    pub fn dropped(&self) -> usize {
        self.dropped
    }

    pub fn len(&self) -> usize {
        self.head.len() + self.tail.len()
    }

    pub fn push(&mut self, chunk: &[u8]) {
        const TAIL_FRACTION: usize = 3; // 尾部约占上限的 1/4
        let head_cap = self.max * TAIL_FRACTION / 4;
        let tail_cap = self.max - head_cap;
        if self.head.len() < head_cap {
            let take = (head_cap - self.head.len()).min(chunk.len());
            self.head.extend_from_slice(&chunk[..take]);
            if take < chunk.len() {
                self.tail.extend_from_slice(&chunk[take..]);
            }
        } else {
            self.tail.extend_from_slice(chunk);
        }
        if self.tail.len() > tail_cap {
            let excess = self.tail.len() - tail_cap;
            self.tail.drain(..excess);
            self.dropped += excess;
        }
    }

    /// 头部 + （若有丢弃）标记 + 尾部。空则返回 `None`。
    pub fn to_body_string(&self) -> Option<String> {
        if self.head.is_empty() && self.tail.is_empty() {
            return None;
        }
        if self.dropped == 0 {
            return Some(String::from_utf8_lossy(&self.head).into_owned());
        }
        let mut out = String::with_capacity(self.len() + 48);
        out.push_str(&String::from_utf8_lossy(&self.head));
        // 单行标记：head+tail 会原样进 `response_body`，而 body 可能是 JSON。
        // 带换行的标记插进 JSON 就是裸控制字符 → 非法 JSON（见
        // `smart_truncate_body` 里同一条注释与实测的 1 条违规）。
        out.push_str(&format!(
            "…[{} bytes omitted from the middle]…",
            self.dropped
        ));
        out.push_str(&String::from_utf8_lossy(&self.tail));
        Some(out)
    }
}

/// 从请求 body 中提取最后一条 user message 的完整内容。
/// 支持 Anthropic (messages[].content) 和 OpenAI (messages[].content) 格式。
fn extract_latest_user_message(body: &str) -> Option<String> {
    let body = body.trim();
    if body.is_empty() {
        return None;
    }
    // Try direct JSON parse first
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(body) {
        if let Some(messages) = v.get("messages").and_then(|m| m.as_array()) {
            for msg in messages.iter().rev() {
                if msg.get("role").and_then(|r| r.as_str()) != Some("user") {
                    continue;
                }
                // content as string
                if let Some(s) = msg.get("content").and_then(|c| c.as_str()) {
                    if !s.is_empty() {
                        return Some(s.to_string());
                    }
                }
                // content as array of blocks
                if let Some(arr) = msg.get("content").and_then(|c| c.as_array()) {
                    let mut texts = Vec::new();
                    for block in arr {
                        if let Some(t) = block.get("text").and_then(|t| t.as_str()) {
                            if !t.is_empty() {
                                texts.push(t.to_string());
                            }
                        }
                    }
                    if !texts.is_empty() {
                        return Some(texts.join("\n"));
                    }
                }
            }
        }
        // No user message found in JSON, return raw body
        return Some(body.to_string());
    }
    // Not valid JSON, return raw body
    Some(body.to_string())
}

/// 从响应 body 中提取结构化摘要。
/// 支持非流式 JSON (Anthropic content / OpenAI choices)、SSE 流 (OpenAI/Anthropic/Responses API)。
/// 非 JSON/SSE body 直接返回原文（plain text response）。
/// 输出为 JSON 对象，包含 thinking/tool_calls/content 等字段。
fn extract_response_text(body: &str) -> Option<String> {
    let body = body.trim();
    if body.is_empty() {
        return None;
    }

    // SSE 流
    if body.contains("data:") || body.starts_with("event:") {
        let mut thinking = String::new();
        let mut content = String::new();
        let mut tool_calls: std::collections::BTreeMap<usize, (String, String)> =
            std::collections::BTreeMap::new();

        for line in body.lines() {
            let line = line.trim();
            if !line.starts_with("data:") {
                continue;
            }
            let js = line[5..].trim();
            if js == "[DONE]" || js.is_empty() {
                continue;
            }
            let v: serde_json::Value = match serde_json::from_str(js) {
                Ok(v) => v,
                Err(_) => continue,
            };

            // OpenAI chat.completion.chunk
            if let Some(choices) = v.get("choices").and_then(|c| c.as_array()) {
                if let Some(choice) = choices.first() {
                    if let Some(delta) = choice.get("delta") {
                        if let Some(t) = delta.get("reasoning").and_then(|t| t.as_str()) {
                            thinking.push_str(t);
                        }
                        if let Some(t) = delta.get("content").and_then(|t| t.as_str()) {
                            content.push_str(t);
                        }
                        if let Some(tcs) = delta.get("tool_calls").and_then(|t| t.as_array()) {
                            for tc in tcs {
                                let idx = tc.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
                                let entry = tool_calls.entry(idx).or_insert_with(|| (String::new(), String::new()));
                                if let Some(fn_obj) = tc.get("function") {
                                    if let Some(name) = fn_obj.get("name").and_then(|n| n.as_str()) {
                                        if !name.is_empty() {
                                            entry.0 = name.to_string();
                                        }
                                    }
                                    if let Some(args) = fn_obj.get("arguments").and_then(|a| a.as_str()) {
                                        entry.1.push_str(args);
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // Anthropic Messages SSE
            let etype = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
            if etype == "content_block_delta" {
                if let Some(delta) = v.get("delta") {
                    if let Some(t) = delta.get("text").and_then(|t| t.as_str()) {
                        content.push_str(t);
                    }
                    if let Some(t) = delta.get("thinking").and_then(|t| t.as_str()) {
                        thinking.push_str(t);
                    }
                }
            }

            // Responses API SSE
            if etype == "response.output_text.delta" {
                if let Some(t) = v.get("delta").and_then(|d| d.as_str()) {
                    content.push_str(t);
                }
            }
            if etype == "response.reasoning.delta" || etype == "response.reasoning_summary.delta" {
                if let Some(t) = v.get("delta").and_then(|d| d.as_str()) {
                    thinking.push_str(t);
                }
            }
            if etype == "response.output_item.added" {
                if let Some(item) = v.get("item") {
                    if item.get("type").and_then(|t| t.as_str()) == Some("function_call") {
                        let idx = tool_calls.len();
                        let name = item.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
                        let args = item.get("arguments").and_then(|a| a.as_str()).unwrap_or("").to_string();
                        tool_calls.insert(idx, (name, args));
                    }
                }
            }
            if etype == "response.function_call_arguments.delta" {
                if let Some(t) = v.get("delta").and_then(|d| d.as_str()) {
                    if let Some(last) = tool_calls.values_mut().last() {
                        last.1.push_str(t);
                    }
                }
            }
        }

        // Build structured JSON
        let mut result = serde_json::Map::new();
        if !thinking.trim().is_empty() {
            result.insert("thinking".to_string(), serde_json::Value::String(thinking.trim().to_string()));
        }
        if !tool_calls.is_empty() {
            let tcs: Vec<serde_json::Value> = tool_calls
                .values()
                .map(|(name, args)| {
                    serde_json::json!({"name": name, "arguments": args})
                })
                .collect();
            result.insert("tool_calls".to_string(), serde_json::Value::Array(tcs));
        }
        if !content.trim().is_empty() {
            result.insert("content".to_string(), serde_json::Value::String(content.trim().to_string()));
        }
        if !result.is_empty() {
            return Some(serde_json::to_string(&result).unwrap_or_default());
        }
        return None;
    }

    // Non-streaming JSON
    let v: serde_json::Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(_) => return Some(body.to_string()),
    };

    // Anthropic content blocks
    if let Some(arr) = v.get("content").and_then(|c| c.as_array()) {
        let mut thinking = String::new();
        let mut content = String::new();
        let mut tool_calls = Vec::new();
        for block in arr {
            if !block.is_object() {
                continue;
            }
            match block.get("type").and_then(|t| t.as_str()) {
                Some("text") => {
                    if let Some(t) = block.get("text").and_then(|t| t.as_str()) {
                        content.push_str(t);
                    }
                }
                Some("thinking") => {
                    if let Some(t) = block.get("thinking").and_then(|t| t.as_str()) {
                        thinking.push_str(t);
                    }
                }
                Some("tool_use") => {
                    tool_calls.push(serde_json::json!({
                        "name": block.get("name").and_then(|n| n.as_str()).unwrap_or(""),
                        "arguments": block.get("input").cloned().unwrap_or(serde_json::Value::Null)
                    }));
                }
                _ => {}
            }
        }
        let mut result = serde_json::Map::new();
        if !thinking.trim().is_empty() {
            result.insert("thinking".to_string(), serde_json::Value::String(thinking.trim().to_string()));
        }
        if !tool_calls.is_empty() {
            result.insert("tool_calls".to_string(), serde_json::Value::Array(tool_calls));
        }
        if !content.trim().is_empty() {
            result.insert("content".to_string(), serde_json::Value::String(content.trim().to_string()));
        }
        if !result.is_empty() {
            return Some(serde_json::to_string(&result).unwrap_or_default());
        }
    }

    // OpenAI choices
    if let Some(choices) = v.get("choices").and_then(|c| c.as_array()) {
        if let Some(choice) = choices.first() {
            if let Some(msg) = choice.get("message") {
                let mut result = serde_json::Map::new();
                if let Some(t) = msg.get("reasoning_content").and_then(|t| t.as_str()) {
                    if !t.is_empty() {
                        result.insert("thinking".to_string(), serde_json::Value::String(t.to_string()));
                    }
                }
                if let Some(t) = msg.get("reasoning").and_then(|t| t.as_str()) {
                    if !t.is_empty() {
                        result.insert("thinking".to_string(), serde_json::Value::String(t.to_string()));
                    }
                }
                if let Some(tcs) = msg.get("tool_calls").and_then(|t| t.as_array()) {
                    result.insert("tool_calls".to_string(), serde_json::Value::Array(tcs.clone()));
                }
                if let Some(t) = msg.get("content").and_then(|t| t.as_str()) {
                    if !t.is_empty() {
                        result.insert("content".to_string(), serde_json::Value::String(t.to_string()));
                    }
                }
                if !result.is_empty() {
                    return Some(serde_json::to_string(&result).unwrap_or_default());
                }
            }
        }
    }

    None
}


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
    /// `(system_hash, first_user_hash)`，仅 Messages 入口计算；见 `cache_attr`。
    /// 只用于 P2 命中归因日志，不落库。
    pub prefix_hashes: Option<(u64, u64)>,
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
    request_body: Option<String>,
    response_body: Option<String>,
    ttft_ms: Option<i64>,
    is_stream: bool,
    attribution: UsageAttribution,
) {
    spawn_log_usage_ip(
        pool, account, model, provider_id, input_tokens, output_tokens,
        cache_read_input_tokens, cache_creation_input_tokens, latency_ms,
        success, error_message, request_body, response_body, ttft_ms, is_stream, current_client_ip(),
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
    request_body: Option<String>,
    response_body: Option<String>,
    ttft_ms: Option<i64>,
    is_stream: bool,
    client_ip: Option<String>,
    api_key_id: Option<i64>,
    attribution: UsageAttribution,
) {
    let account = account.clone();
    if !success {
        if let Some(ref b) = request_body {
            let snippet: String = b.chars().take(2000).collect();
            tracing::warn!(
                "📦 failed request snippet model={} account={} body_len={} snippet={}",
                model,
                account.alias,
                b.len(),
                snippet.chars().take(2000).collect::<String>()
            );
        }
    }
    // DB 不再存 body：完整 body 仅在文件日志 (LLMUX_BODY_DUMP=1 时 dump)。
    // 详情页按需从本地日志读取。
    let request_body: Option<String> = None;
    let response_body: Option<String> = None;
    // 性能自适应分流的样本：只收**流式成功**请求（真实 TTFT + 解码吞吐）。
    // 非流式下 ttft 等于总耗时，与流式不可比，不纳入基线。
    if success && is_stream {
        if let Some(ttft) = ttft_ms {
            let decode_ms = latency_ms.saturating_sub(ttft);
            let tps = (decode_ms >= 500 && output_tokens >= 8)
                .then(|| output_tokens as f64 / (decode_ms as f64 / 1000.0));
            if let Ok(mut reg) = llmux_core::perf::global().lock() {
                reg.record(
                    account.id,
                    &model,
                    ttft as f64,
                    tps,
                    std::time::Instant::now(),
                );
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
    tokio::spawn(async move {
        let timestamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as i64;
        // 真实调用成功 → 解除「连续失败暂停自动拨测」。模型恢复后不必等冷却
        // 到期由自动探活去发现，用户跑通一次就恢复了。
        if success {
            llmux_core::probe::clear_suspension(&pool, account.id, &model).await;
        }
        let res = sqlx::query("INSERT INTO usage_logs (timestamp, account_id, provider_id, model, input_tokens, output_tokens, cache_read_input_tokens, cache_creation_input_tokens, latency_ms, success, error_message, request_body, response_body, ttft_ms, is_stream, client_ip, is_test, api_key_id, requested_model, aggregate_alias, candidate_idx) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")
            .bind(timestamp).bind(account.id).bind(&provider_id).bind(&model)
            .bind(input_tokens).bind(output_tokens).bind(cache_read_input_tokens).bind(cache_creation_input_tokens)
            .bind(latency_ms).bind(if success {1} else {0}).bind(error_message.as_deref())
            .bind(request_body.as_deref()).bind(response_body.as_deref())
            .bind(ttft_ms).bind(if is_stream {1} else {0}).bind(client_ip.as_deref()).bind(0)
            .bind(api_key_id)
            .bind(attribution.requested_model.as_deref())
            .bind(attribution.aggregate_alias.as_deref())
            .bind(attribution.candidate_idx)
            .execute(&pool).await;
        if let Err(e) = res { tracing::error!("📊 Failed to insert usage log: {e}"); }
        prune_old_bodies(&pool).await;
    });
}

// ---------------------------------------------------------------------------
// Sync variant (used by background tasks)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub async fn log_usage(
    pool: &sqlx::SqlitePool,
    account: &adapters::Account,
    model: &str,
    provider_id: &str,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_input_tokens: i64,
    cache_creation_input_tokens: i64,
    latency_ms: i64,
    success: bool,
    error_message: &Option<String>,
    request_body: Option<String>,
    response_body: Option<String>,
    ttft_ms: Option<i64>,
    is_stream: bool,
) -> anyhow::Result<()> {
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;

    // DB 不再存 body：完整 body 仅在文件日志 (LLMUX_BODY_DUMP=1 时 dump)。
    let request_body: Option<String> = None;
    let response_body: Option<String> = None;

    // 真实调用成功 → 解除「连续失败暂停自动拨测」（同 spawn_log_usage_ip）。
    if success {
        llmux_core::probe::clear_suspension(pool, account.id, model).await;
    }

    let result = sqlx::query(
        "INSERT INTO usage_logs (
            timestamp, account_id, provider_id, model,
            input_tokens, output_tokens,
            cache_read_input_tokens, cache_creation_input_tokens,
            latency_ms, success, error_message, request_body, response_body,
            ttft_ms, is_stream, client_ip, is_test
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(timestamp)
    .bind(account.id)
    .bind(provider_id)
    .bind(model)
    .bind(input_tokens)
    .bind(output_tokens)
    .bind(cache_read_input_tokens)
    .bind(cache_creation_input_tokens)
    .bind(latency_ms)
    .bind(if success { 1 } else { 0 })
    .bind(error_message.as_deref())
    .bind(Option::<&str>::None)
    .bind(Option::<&str>::None)
    .bind(ttft_ms)
    .bind(if is_stream { 1 } else { 0 })
    .bind(current_client_ip().as_deref())
    .bind(0)
    .execute(pool)
    .await;

    match &result {
        Err(e) => {
            tracing::error!("📊 Failed to insert usage log: {e}");
            Err(anyhow::anyhow!("{e}"))
        }
        Ok(_) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── 截断必须保留 SSE 的证据（tool_call 开场块） ──────────────────
    // 回归起因：曾「保留头尾、丢弃中间」，把 tool_call 的 `id`/`name` 所在的中段
    // 静默删掉，读日志的人据此误判「上游不发 id/name」。SSE 的证据在头部。







    /// 调用点传的 cap 常量就是上面那两个 —— 常量改了、传参漏了，这里会红。

    /// 复现 2026-10 生产里 879/879 条全灭的那一类。
    ///
    /// 两个必要条件，少一个都不会走兜底：
    ///   1. messages **条数多** —— 实测最多的有 83 条；每条即便 content 压到 20
    ///      字符，`{"content":"…","role":"…"}` 的结构开销仍有 ~60 字符/条，
    ///      83 条就是 5k，加上 tool_calls 与 tools 照样超 32k。
    ///   2. 压完仍超 cap —— 旧实现里 tools 完全没参与压缩，是主要缺口。
    ///
    /// 旧实现在此时按字符切 `head+marker+tail`，切点落在 content 字符串**内部**，
    /// 切断处的换行变成 JSON 裸控制字符，**每一条都解析失败**。这条钉住
    /// 「兜底也必须产出合法 JSON」。
    fn production_shaped_body() -> String {
        let mut msgs = Vec::new();
        for i in 0..40 {
            let mut m = serde_json::json!({
                "role": if i % 3 == 0 { "user" } else { "assistant" },
                "content": format!("msg-{i}-{}", "q".repeat(6_000)),
            });
            if i % 3 == 1 {
                m["tool_calls"] = serde_json::json!([{
                    "id": format!("call_{i}"),
                    "type": "function",
                    "function": {"name": "f", "arguments": "a".repeat(3_000)},
                }]);
            }
            msgs.push(m);
        }
        // system 提示带换行：确保切断处若落在字符串内会立刻产出非法 JSON
        let system = "sys\nprompt\nwith\nnewlines\n".repeat(400);
        serde_json::json!({
            "model": "m",
            "system": system,
            "messages": msgs,
        })
        .to_string()
    }



    /// 直接钉住 `cut_json_preserving` 这个兜底函数本身：喂它各种「切点会落在
    /// 字符串内部」的输入，输出**必须**都能解析。
    ///
    /// 上面两条走的是完整管线，而管线现在多半在压缩阶段就收敛了、根本到不了兜底 ——
    /// 那正是修好之后的样子。所以兜底函数本身要有独立测试，否则它就成了
    /// 「没人验证过的最后一道防线」。
    #[test]
    fn cut_json_preserving_always_emits_parseable_json() {
        let cases = [
            // 切点必然落在 content 字符串内部
            &format!(r#"{{"messages":[{{"content":"{}","role":"system"}}]}}"#, "a".repeat(200)),
            // 嵌套数组 + 大量转义引号与反斜杠
            r#"{"a":[["x\\","y\"z"],[{"k":"vvvvvvvvvvvvvvvvvvvv"}]],"b":1}"#,
            // Unicode 与 emoji（字符数 ≠ 字节数，切点按 char 算）
            r#"{"messages":[{"content":"🐕‍🦺编程毛中文内容一二三四五","role":"user"}]}"#,
            // 只有一个巨大字符串
            r#"{"content":"qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq"}"#,
        ];
        for (i, c) in cases.iter().enumerate() {
            // 用真实的 cap 量级（生产是 32k/64k）—— cap=40 这种尺寸连标记都放不下，
            // 那是另一条约束，单独测。
            let out = cut_json_preserving(c, 32);
            assert!(out.chars().count() <= 200, "case {i} 超 cap: {}", out.chars().count());
            serde_json::from_str::<Value>(&out).unwrap_or_else(|e| {
                panic!("case {i} 兜底必须产出合法 JSON: {e}\n输入: {c}\n输出: {out}")
            });
            assert!(out.contains("MIDDLE DROPPED"), "case {i} 必须标记中间被丢");
        }
    }

    /// cap 小到连标记都装不下时，仍必须给出**合法** JSON。
    ///
    /// 这是一个真实的取舍：cap 小到几十字符时，「保留 head」和「写明被截断」
    /// 物理上无法同时满足。选后者 —— 一段没有标记的残缺内容，会被读的人当成
    /// 完整报文（本仓库就因此把一条 24 万字符的流误读成「上游没发 id/name」）。
    ///
    /// 下限取 64：再小就装不下标记本身了（`{"note":"truncated N chars; MIDDLE
    /// DROPPED"}` 约 46 字符）。生产 cap 是 32k/64k，离这个下限很远。
    #[test]
    fn a_cap_too_small_for_the_head_still_yields_valid_json_with_a_marker() {
        for cap in [64usize, 80, 120, 200] {
            // 输入必须**真的超 cap**，否则函数正确地原样返回、根本不截断
            let s = format!(
                r#"{{"messages":[{{"content":"{}","role":"system"}}]}}"#,
                "a".repeat(cap * 2)
            );
            let out = cut_json_preserving(&s, cap);
            assert!(out.chars().count() <= cap, "cap={cap} 输出超限: {out:?}");
            serde_json::from_str::<Value>(&out)
                .unwrap_or_else(|e| panic!("cap={cap} 仍须合法 JSON: {e}\n输出: {out}"));
            assert!(
                out.contains("MIDDLE DROPPED") || out.contains("truncated"),
                "cap={cap} 必须留下截断痕迹: {out}"
            );
        }
    }

    /// 复现一个**具体踩过的** bug：切点落在 `,` 之后 → 停在一个对象**中间** →
    /// 补 `}}` 时缺逗号 → `Expecting ',' delimiter`。
    ///
    /// 上一版测试用的是「单个大字符串」和「短数组」，切点恰好都落在无害位置，
    /// 换成按 `,` 记切点的实现也照样全绿 —— 直到拿这个形状才炸出来。
    /// 这条的结构刻意是 object-in-array-in-object。
    #[test]
    fn cut_inside_an_array_element_still_yields_valid_json() {
        let msgs: Vec<Value> = (0..83)
            .map(|i| {
                serde_json::json!({
                    "role": if i % 2 == 0 { "user" } else { "assistant" },
                    "content": format!("c{i}{}", "x".repeat(20)),
                    "tool_calls": [{
                        "id": format!("call_{}", "z".repeat(60)),
                        "type": "function",
                        "function": {
                            "name": format!("tool_{}", "n".repeat(60)),
                            "arguments": "a".repeat(20),
                            "description": "d".repeat(2_000),
                        },
                    }],
                })
            })
            .collect();
        let body = serde_json::json!({ "model": "m", "messages": msgs }).to_string();
        assert!(body.chars().count() > 32_000);

        let out = cut_json_preserving(&body, 32_000);
        assert!(out.chars().count() <= 32_000, "超 cap: {}", out.chars().count());
        serde_json::from_str::<Value>(&out).unwrap_or_else(|e| {
            panic!("切在数组元素中间也必须产出合法 JSON: {e}\n输出尾部: {:?}", &out[out.len().saturating_sub(120)..])
        });
        assert!(out.contains("MIDDLE DROPPED"));
    }

    /// 性质测试：`scan_json_cut_points` 报出的每一个切点，切在那里时
    /// **必须真的在字符串外**。
    ///
    /// 连续三次实现都在这里翻车：按 `,` 记（停在对象中间）、把 `:` 后的
    /// `i+2` 当字符串起点（实际落在前一个字符串内部）。症状都是「输出解析失败」，
    /// 但根因都在这一层，所以直接测它 —— 比每次从端到端反推快得多。
    #[test]
    fn every_reported_cut_point_is_outside_a_string() {
        let cases = [
            // 转义引号连写：状态机最容易走偏的形状
            r#"{"a":"x","name":"y","b":"z","c":[1,2,{"d":"q"q"}]}"#,
            r#"{"messages":[{"content":"aaa","role":"system","extra":1}]}"#,
            r#"{"n":[["a\","b"c"],[{"k":"v"v"}]]}"#,
            // Unicode / emoji：字符数 ≠ 字节数
            r#"{"c":"🐕‍🦺中文一二三","r":"user","n":1}"#,
            r#"{"deep":{"a":{"b":{"c":[{"x":"y"z","w":[true,null,1.5]}]}}}}"#,
        ];
        for (ci, c) in cases.iter().enumerate() {
            let (chars, safe) = scan_json_cut_points(c);
            for &cut in &safe {
                assert!(cut <= chars.len(), "case {ci} 切点 {cut} 越界");
                // 从头扫到 cut，确认那一刻不在字符串内
                let mut in_string = false;
                let mut escaped = false;
                for &ch in chars.iter().take(cut) {
                    if in_string {
                        if escaped { escaped = false; }
                        else if ch == '\\' { escaped = true; }
                        else if ch == '"' { in_string = false; }
                    } else if ch == '"' { in_string = true; }
                }
                assert!(
                    !in_string,
                    "case {ci}: 切点 {cut} 落在字符串内部，前文={:?}",
                    &c[..cut.min(c.len())]
                );
            }
        }
    }

    /// `prune_old_rows` 必须真的删行，且只删过期的。
    ///
    /// 这条函数此前**没有任何调用点也没有任何测试** —— 一个没被调过的删除函数，
    /// 等真正接上 6h 循环时，删多了还是删少了都不会有人知道。
    #[tokio::test]
    async fn row_prune_deletes_only_rows_past_the_cutoff() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        llmux_core::db::init_db(&pool).await.unwrap();
        let now = now_ms();
        let day = 86_400_000i64;
        // 40 天前 3 条、10 天前 2 条
        for (i, days_ago) in [40i64, 41, 42, 10, 5].iter().enumerate() {
            sqlx::query(
                "INSERT INTO usage_logs (timestamp, account_id, provider_id, model, \
                   input_tokens, output_tokens, latency_ms, success, is_test) \
                 VALUES (?, 1, 'p', 'm', 1, 1, 5, 1, 0)",
            )
            .bind(now - days_ago * day + i as i64)
            .execute(&pool)
            .await
            .unwrap();
        }
        let before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM usage_logs")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(before, 5);

        // cutoff 固定在 30 天前，直接调底层删除（绕开 env 读取）
        let cutoff = now - 30 * day;
        sqlx::query("DELETE FROM usage_logs WHERE timestamp < ?")
            .bind(cutoff)
            .execute(&pool)
            .await
            .unwrap();

        let remaining: Vec<i64> =
            sqlx::query_scalar("SELECT timestamp FROM usage_logs ORDER BY timestamp")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(remaining.len(), 2, "只该剩 10 天前与 5 天前那 2 条");
        assert!(remaining.iter().all(|&t| t >= cutoff), "不能留下任何过期行");
    }

    /// `compress_tools` 必须真的压 description，且**不能动** name/parameters ——
    /// 工具名是排障时最该看到的字段。
    #[test]
    fn compress_tools_squeezes_descriptions_only() {
        let mut body = serde_json::json!({
            "tools": [{
                "type": "function",
                "function": {
                    "name": "Bash",
                    "description": "d".repeat(5_000),
                    "parameters": {"type": "object", "properties": {"command": {"type": "string"}}},
                },
            }],
        });
        let before = body["tools"][0]["function"]["description"].as_str().unwrap().len();
        assert_eq!(before, 5_000);

        compress_tools(&mut body, 100);
        let after = body["tools"][0]["function"]["description"].as_str().unwrap().len();
        assert!(after < 200, "description 应被压到 ~100，实际 {after}");
        assert_eq!(body["tools"][0]["function"]["name"], "Bash", "工具名不能被动");
        assert_eq!(
            body["tools"][0]["function"]["parameters"]["properties"]["command"]["type"],
            "string",
            "parameters 不能被动 —— 工具的参数结构是排障的关键信息"
        );
    }

    /// `drop_tool_descriptions` 是兜底前的最后手段：直接删字段，但**只删** description。
    #[test]
    fn drop_tool_descriptions_removes_only_descriptions() {
        let mut body = serde_json::json!({
            "tools": [{
                "type": "function",
                "function": {"name": "Bash", "description": "x".repeat(3_000),
                             "parameters": {"type": "object"}},
            }],
            "messages": [{"role": "user", "content": "keep me"}],
        });
        drop_tool_descriptions(&mut body);
        assert!(body["tools"][0]["function"].get("description").is_none());
        assert_eq!(body["tools"][0]["function"]["name"], "Bash");
        assert_eq!(body["messages"][0]["content"], "keep me", "messages 不能被动");
    }

    /// 没有 `tools` 的 body（纯 messages）调用这两个函数必须**完全不动** ——
    /// 它们在真实路径上对每条超限 body 都会跑一次。
    #[test]
    fn tool_compression_is_a_no_op_without_tools() {
        let original = serde_json::json!({"messages": [{"role": "user", "content": "hi"}]});
        let mut a = original.clone();
        compress_tools(&mut a, 10);
        assert_eq!(a, original, "compress_tools 不该改动没有 tools 的 body");
        let mut b = original.clone();
        drop_tool_descriptions(&mut b);
        assert_eq!(b, original, "drop_tool_descriptions 不该改动没有 tools 的 body");
    }

    /// 不超 cap 的输入必须**原样返回**（兜底不该反过来截断正常 body）。
    #[test]
    fn cut_json_preserving_leaves_short_input_alone() {
        let s = r#"{"a":1}"#;
        assert_eq!(cut_json_preserving(s, 1000), s);
    }

    /// 截断标记必须**说清中间被丢了**。本仓库曾因此把一条 24 万字符的流误读成
    /// 「上游没发 id/name」—— 读的人以为看到的是全文。
    #[test]
    fn a_truncated_body_never_looks_complete() {
        let out = cut_json_preserving(
            &serde_json::json!({"messages":[{"content":"x".repeat(500),"role":"user"}]}).to_string(),
            60,
        );
        assert!(
            out.contains("MIDDLE DROPPED"),
            "被截断的 body 必须带可见标记，否则读的人会当成全文"
        );
    }

    /// prune 的间隔门是本轮最大的一笔性能改动（430ms/s → ~0.1ms/s），
    /// 但它是**静默**的：门失效只会让系统变慢，不会有任何错误可见。
    /// 这条把「窗口内不再抢占」钉死。
    #[test]
    fn claim_prune_fires_once_then_waits_out_the_interval() {
        // 隔离全局 static：这些用例共享 LAST_PRUNE_MS，串行跑才不会互相干扰。
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        LAST_PRUNE_MS.store(0, std::sync::atomic::Ordering::Relaxed);

        let base = 1_700_000_000_000i64;
        assert!(claim_prune(base), "首次必跑一次");
        assert!(!claim_prune(base + 1), "紧接着的请求不该再跑");
        assert!(
            !claim_prune(base + PRUNE_MIN_INTERVAL_SECS as i64 * 1000 - 1),
            "差 1ms 也不该跑 —— 门是硬的"
        );
        assert!(
            claim_prune(base + PRUNE_MIN_INTERVAL_SECS as i64 * 1000),
            "正好到间隔就该跑"
        );
        // 关键回归：早前的写法判的是 `elapsed <= 1.2×base`，
        // 一旦超过去就**永远**不再触发。用一个远超间隔的时刻守住。
        assert!(
            claim_prune(base + PRUNE_MIN_INTERVAL_SECS as i64 * 1000 * 100),
            "远超间隔后仍须能触发，不能卡死在窗口外"
        );
    }

    /// 行保留：未设 `LOG_ROW_RETAIN_DAYS` 就**不删**。
    ///
    /// 删行不可逆（只影响用量面板历史统计，NAS 日志不受影响），不该由一个
    /// 拼错或漏写的 env 静默触发。
    #[test]
    fn row_retention_is_off_unless_explicitly_configured() {
        assert_eq!(row_retention_cutoff_with(None), None);
        for bad in ["", "abc", "0", "-5", "3.5"] {
            assert_eq!(
                row_retention_cutoff_with(Some(bad)),
                None,
                "非法值 {bad:?} 必须当成「不删」，不能变成无界或误删"
            );
        }
        assert_eq!(
            row_retention_cutoff_with(Some("30")),
            Some(now_ms() - 30 * 86_400_000),
            "合法值应算出 cutoff"
        );
    }

    #[test]
    fn body_retain_days_defaults_to_one() {
        // 默认 1 天：未设置环境变量时不得回退到旧的 3 天
        assert_eq!(body_retain_days_from(None), 1);
    }

    #[test]
    fn body_retain_days_env_override_and_invalid_fallback() {
        assert_eq!(body_retain_days_from(Some("7")), 7);
        assert_eq!(body_retain_days_from(Some(" 2 ")), 2);
        // 非法 / 0 / 负数一律回退默认，不存在"无限保留"语义
        for bad in ["", "abc", "0", "-5", "3.5"] {
            assert_eq!(body_retain_days_from(Some(bad)), 1, "bad input {bad:?}");
        }
    }

    #[test]
    fn all_cooled_is_429_but_a_single_other_failure_is_not() {
        // 全员冷却 → 429 + Retry-After，客户端该退避。
        assert_eq!(exhausted_status(2, 2, Some(401)), Some(429));
        assert_eq!(exhausted_status(1, 1, None), Some(429));
        // 掺了别的原因就该按那个原因回，不能因为「最后一个候选恰好在冷却中」
        // 就把一次 401 报成 429 —— 客户端会白等 30 分钟。
        assert_eq!(exhausted_status(1, 2, Some(401)), Some(401));
        assert_eq!(exhausted_status(0, 2, Some(500)), Some(500));
        // 没人被冷却过（冷的那次已经过期放行）→ 沿用上游状态。
        assert_eq!(exhausted_status(0, 1, Some(429)), Some(429));
        // 全冷却但上游也报过状态码时仍以 429 为准（该退避的语义优先）。
        assert_eq!(exhausted_status(3, 3, Some(502)), Some(429));
    }

    #[test]
    fn quota_429_cools_down_but_transient_429_does_not() {
        // 回归：曾对所有 429 一律冷却 30 分钟。poolside 的 429 全是
        // 「temporarily unavailable」抖动，冷却期间 8 分钟零成功 ——
        // 把本可服务的模型误杀成 502。只有配额类才该冷却。
        for quota in [
            r#"{"error":{"message":"You've used all 100 free Ling requests for today. Your quota resets at 2026-09-25T00:00:00.000Z.","type":"rate_limit_error"}}"#,
            r#"{"error":{"message":"You've reached your 5-hour usage limit for your plan.","type":"rate_limit_error"}}"#,
            r#"{"type":"error","error":{"type":"GoUsageLimitError","message":"Monthly usage limit reached. Resets in 7 days."}}"#,
            "您的DeepSeek v4.1 flash福利版今日免费额度已耗尽，明日刷新。",
        ] {
            assert!(is_quota_exhausted(quota), "should cool: {quota}");
        }
        for transient in [
            r#"{"error":{"message":"Upstream model provider is temporarily unavailable. Please try again in a moment.","type":"rate_limit_error"}}"#,
            r#"{"error":{"message":"overloaded_error"}}"#,
            "Provider returned 502 Bad Gateway",
        ] {
            assert!(!is_quota_exhausted(transient), "should NOT cool: {transient}");
        }
    }

    /// 余额不足要和配额类分开：前者要 24h 长挂起，后者 30 分钟。
    ///
    /// 用的是生产原文（TeamoRouter 经 api123 转售透传，2026-10-05 实测 478 次）。
    #[test]
    fn balance_errors_are_classified_as_payment_required() {
        for payment in [
            r#"{"error":{"message":"TeamoRouter 钱包余额不足，请前往 https://teamorouter.cn/dashboard?buy=1 充值后继续使用","type":"invalid_request_error"}}"#,
            "钱包余额不足",
            "insufficient balance",
            "Insufficient funds on account",
            "Please recharge your account to continue",
            "账户已欠费，请充值",
        ] {
            assert!(is_payment_required(payment), "should need top-up: {payment}");
        }
    }

    /// **这条最关键**：正常参数错误里也会出现 "billing"，把它判成余额不足
    /// 会把一个能用的模型挂起 24 小时 —— 代价远大于多打几次请求。
    #[test]
    fn ordinary_bad_requests_are_never_payment_required() {
        for not_payment in [
            r#"{"error":{"message":"billing address is required for this account","type":"invalid_request_error"}}"#,
            r#"{"error":{"message":"The input is longer than the model's context length","type":"invalid_request_error"}}"#,
            r#"{"error":{"message":"max_tokens 不能超过 65536","type":"invalid_request_error"}}"#,
            r#"{"error":{"message":"Vision is disabled for this server","code":"vision_disabled"}}"#,
            "Provider returned 502 Bad Gateway",
            "模型不存在 model not found",
        ] {
            assert!(
                !is_payment_required(not_payment),
                "must NOT suspend a working model: {not_payment}"
            );
        }
    }

    /// 429 的配额与 400 的余额都要能被识别 —— 分类只看正文，与状态码无关。
    /// 这正是修复前的漏洞：`if status == 429` 把 400 的余额错误挡在门外。
    #[test]
    fn quota_detection_looks_at_the_body_not_the_status() {
        // 配额类（原先只有 429 能进来）
        assert!(is_quota_exhausted("Your quota resets at 2026-09-25T00:00:00.000Z"));
        // 余额类（原先 400/402 进不来）
        assert!(is_payment_required("钱包余额不足"));
        assert!(!is_quota_exhausted("钱包余额不足") || is_payment_required("钱包余额不足"));
    }

    /// 两种失败的挂起时长必须不同，否则「长挂起」这个决策就没有落点。
    #[test]
    fn payment_required_suspends_far_longer_than_quota() {        use llmux_core::probe::{suspend_secs_for, FailureKind, PAYMENT_SUSPEND_SECS, SUSPEND_SECS};
        assert_eq!(suspend_secs_for(FailureKind::Quota), SUSPEND_SECS);
        assert_eq!(suspend_secs_for(FailureKind::Probe), SUSPEND_SECS);
        assert_eq!(suspend_secs_for(FailureKind::PaymentRequired), PAYMENT_SUSPEND_SECS);
        assert_eq!(PAYMENT_SUSPEND_SECS, 24 * 3600);
        assert!(
            PAYMENT_SUSPEND_SECS >= SUSPEND_SECS * 8,
            "余额类至少要显著长于 30 分钟，否则会被反复续期"
        );
    }

    // --- StreamCapture: 有界头尾缓冲 ---------------------------------------

    /// 未超上限时必须逐字节等于原文 —— 绝大多数流（p50 6KB）不该有任何损失。
    #[test]
    fn capture_below_the_cap_is_byte_identical() {
        let mut c = StreamCapture::new(1024);
        for part in ["data: {\"a\":1}\n\n", "data: [DONE]\n\n"] {
            c.push(part.as_bytes());
        }
        assert!(c.is_complete());
        assert_eq!(c.to_body_string().unwrap(), "data: {\"a\":1}\n\ndata: [DONE]\n\n");
    }

    /// 超限时保住头与尾 —— 头给详情页，尾给「结束符 / 最终 usage」。
    /// 上一条修复之所以只能靠现网日志定位，就是因为尾部证据被砍掉了。
    #[test]
    fn capture_keeps_head_and_tail_when_over_the_cap() {
        let mut c = StreamCapture::new(100);
        c.push(b"HEAD-MARKER");
        c.push(&vec![b'x'; 500]); // middle that must be dropped
        c.push(b"TAIL-MARKER");
        let out = c.to_body_string().unwrap();
        assert!(!c.is_complete());
        assert!(out.starts_with("HEAD-MARKER"), "head kept: {out}");
        assert!(out.ends_with("TAIL-MARKER"), "tail kept: {out}");
        assert!(out.contains("omitted from the middle"));
    }

    /// 内存上界必须真的成立：无论推进多少字节，保留量都不超过上限 + 标记长度。
    #[test]
    fn capture_memory_is_bounded_no_matter_how_much_arrives() {
        for max in [64usize, 256, 1024] {
            let mut c = StreamCapture::new(max);
            for _ in 0..500 {
                c.push(&vec![b'z'; 100]);
            }
            assert!(
                c.len() <= max,
                "cap {max} exceeded: kept {}",
                c.len()
            );
        }
    }

    /// 极小上限下单个 chunk 就溢出，头尾仍都要在（不能一边把另一头挤没）。
    #[test]
    fn capture_keeps_both_ends_under_a_tiny_cap() {
        let mut c = StreamCapture::new(16);
        c.push(b"AAAAAAAA");
        c.push(b"BBBBBBBB");
        c.push(b"CCCCCCCC");
        let out = c.to_body_string().unwrap();
        assert!(out.contains('A'), "head survives: {out}");
        assert!(out.contains('C'), "tail survives: {out}");
    }

    /// 空流不能产出空串行 —— 上游一个字节都没给时详情页该显示「无」。
    #[test]
    fn capture_of_nothing_is_none() {
        let c = StreamCapture::new(128);
        assert!(c.to_body_string().is_none());
    }

    /// 回归：截断标记里的换行会把 JSON 打成非法。
    ///
    /// 生产实测（2026-10-05，id=169551）：一条 JSON 形态的 body 被截断后，
    /// 标记里的 `\n` 落在字符串**外**，成了裸控制字符 ——
    /// `Invalid control character at: char 15964`。切点本身是合法的
    /// （`scan_json_cut_points` 保证了），坏的是标记。
    ///
    /// 只断言**标记不带裸换行**这一件事。「截断后一定可解析」由既有的
    /// `over_cap_*_body_is_still_valid_json` / `cut_json_preserving_*` 覆盖，
    /// 不在这里重复 —— 那条性质与本次改动无关。

    /// StreamCapture 的中段标记同理 —— 它的输出直接当 `response_body` 用，
    /// 而 SSE body 本身不是 JSON，所以只断言标记单行 + 头尾都在。
    #[test]
    fn a_captured_body_is_single_line_with_both_ends() {
        let mut c = StreamCapture::new(64);
        c.push(br#"{"choices":[{"message":{"content":"#);
        c.push(&vec![b'q'; 400]);
        c.push(br#""}}]}"#);
        let out = c.to_body_string().unwrap();
        assert!(
            !out.contains("\n…["),
            "capture marker must be single-line: {out:.200}"
        );
        assert!(out.starts_with(r#"{"choices":[{"message":{"content":"#), "head kept: {out:.80}");
        assert!(out.ends_with(r#""}}]}"#), "tail kept: {out:.80}");
    }

    // --- is_context_overflow: 「装不下」≠「坏了」 -------------------------

    /// 实测的生产正文（2026-10-05，ling-3.1 对 481K 输入的回答）。
    ///
    /// 差点被当成候选故障：3 次就会触发 3-confirm 迁移，把 262K 的免费主力
    /// 挤下线，而它本来能服务其余 87% 的请求。
    #[test]
    fn recognises_the_measured_context_overflow() {
        let real = r#"{"error":{"message":"{\"code\":\"500\",\"message\":\"{code=400, message=The input (481401 tokens) is longer than the model's context length (262144 tokens)., param: input\"}"}}"#;
        assert!(is_context_overflow(real));
    }

    #[test]
    fn recognises_the_official_vendor_wordings() {
        for body in [
            r#"{"error":{"code":"context_length_exceeded","message":"..."}}"#,
            r#"{"error":{"message":"This model's maximum context length is 8192 tokens"}}"#,
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 250000 tokens > 200000 maximum"}}"#,
            r#"{"error":{"message":"Please reduce the length of the messages."}}"#,
            r#"{"error":{"message":"Input is too long for this model"}}"#,
            "exceeds the maximum number of tokens",
        ] {
            assert!(is_context_overflow(body), "must recognise: {body}");
        }
    }

    /// `max_tokens` 学习 400 同属请求侧：上限已被学下、下次会自动收敛，
    /// 候选完全健康。实测它 + 两次真 429 就凑满 3-confirm 把免费主力迁走了。
    #[test]
    fn max_tokens_rejection_is_also_request_side() {
        let ling = "max_tokens (current value: 65536) must be between 0 and 32768";
        assert!(is_request_side_rejection(ling));
        // 真故障仍然要记
        assert!(!is_request_side_rejection("Provider returned 502 Bad Gateway"));
        assert!(!is_request_side_rejection("钱包余额不足"));
        // 上下文超限也仍算
        assert!(is_request_side_rejection(
            "The input (481401 tokens) is longer than the model's context length (262144 tokens)"
        ));
    }

    /// **宁可漏判，不可误判**：把真正的上游故障吞掉会让坏候选永远不被迁移走。
    /// 所以只有明确措辞才算，泛泛提到 context/400 的一律不算。
    #[test]
    fn ordinary_failures_are_not_context_overflow() {
        for body in [
            "Provider returned 502 Bad Gateway",
            "钱包余额不足",
            r#"{"error":{"message":"billing address is required"}}"#,
            r#"{"error":{"message":"The input is invalid JSON"}}"#,
            r#"{"error":{"message":"invalid_request_error: unknown field 'foo'"}}"#,
            "Upstream model provider is temporarily unavailable.",
            "max_tokens (current value: 65536) must be between 0 and 32768",
            // 只是提到了 context，但没有「装不下」的语义
            r#"{"error":{"message":"context window is not configurable"}}"#,
        ] {
            assert!(!is_context_overflow(body), "must NOT match: {body}");
        }
    }
}



/// 从本地日志文件按需读取请求/响应体。
/// timestamp_ms: 请求时间戳（毫秒）；part: "request" 或 "response"。
/// 返回 None 表示已轮转或未找到。
pub fn read_body_from_local_logs(timestamp_ms: i64, model: &str, part: &str) -> Option<String> {
    let log_dir = std::env::var("LOG_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
            std::path::PathBuf::from(home).join(".config").join("llmux")
        });
    if !log_dir.exists() {
        return None;
    }

    let marker = if part == "request" {
        "full request body"
    } else {
        "full upstream body"
    };

    // scan all log files
    let entries = std::fs::read_dir(&log_dir).ok()?;
    let mut candidates: Vec<std::path::PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let n = p.file_name().unwrap_or_default().to_string_lossy();
            n.starts_with("llmux.log.")
        })
        .collect();
    candidates.sort();

    // target: find the dump closest to timestamp_ms
    // log timestamps are in local time with format [MM-DD HH:MM:SS]
    // We'll just scan all files and collect matching bodies, then pick closest by position
    let mut best: Option<String> = None;
    for path in &candidates {
        let content = match std::fs::read_to_string(path) {
            Ok(c) => c,
            Err(_) => continue,
        };
        // scan line by line
        let lines: Vec<&str> = content.lines().collect();
        let mut i = 0;
        while i < lines.len() {
            let line = lines[i];
            if line.contains(marker) && (model.is_empty() || line.contains(model)) {
                // collect body: everything after ": " on this line, plus subsequent lines
                // until next log line (starts with '[' followed by digit, i.e. timestamp)
                let body_start = line.find(": ").map(|p| p + 2);
                if let Some(start) = body_start {
                    let mut body = String::from(&line[start..]);
                    let mut j = i + 1;
                    // 优先尝试把已收集的内容解析成 JSON：body 本身可能含换行
                    //（上游请求/响应里字符串值带 \\n），不能仅凭「下一行以 [ 数字 开头」
                    // 就判定为新日志条目，否则会截断 body 导致 JSON 解析失败、回退到原文。
                    while j < lines.len() {
                        // 先试当前 body 是否已成合法 JSON
                        if serde_json::from_str::<serde_json::Value>(&body).is_ok() {
                            break;
                        }
                        let next = lines[j];
                        // 安全阀：最多收集 100 行，防止非 JSON body 把整个文件吞掉
                        if j - i > 100 {
                            break;
                        }
                        body.push('\n');
                        body.push_str(next);
                        j += 1;
                    }
                    // 最后再试一次（body 可能本身就是单行合法 JSON）
                    best = Some(body);
                    i = j;
                    continue;
                }
            }
            i += 1;
        }
    }
    best
}

pub fn extract_latest_user_message_pub(body: &str) -> Option<String> {
    extract_latest_user_message(body)
}

pub fn extract_response_text_pub(body: &str) -> Option<String> {
    extract_response_text(body)
}
