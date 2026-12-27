//! 每个上游节点（账户, 模型）的近期性能基线，供聚合别名的**性能自适应调度**使用。
//!
//! 采样分两段：流式首帧到达当场记 `record_first_token`，流正常完结记
//! `record_decode_tps`，首帧逃生超时记 `record_first_token_timeout`。
//! `fast_*` 是 30s 半衰期的近期 EWMA；`anchor_*` 是 2h 锚点，但只在健康样本上
//! 更新（热请求 TTFT / 足够高的 TPS），避免数小时拥塞把基线拖成「新常态」。
//! 进程启动时可由历史 `usage_logs` 健康窗口播种锚点；历史不足 50 条时退回
//! 中性先验并禁用 TPS 熔断，只保留首帧逃生。

use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// fast 窗口半衰期：约 30s 能把一次持续繁忙反映到 fast 上。
pub const FAST_HALF_LIFE: Duration = Duration::from_secs(30);
/// 锚点基线半衰期：数小时的拥塞不会把健康锚点拖成「新常态」。
pub const SLOW_HALF_LIFE: Duration = Duration::from_secs(2 * 60 * 60);
/// 两条 EWMA 都至少要有这么多样本才算数（冷启动不分流）。
pub const MIN_SAMPLES: u64 = 3;
/// 最近一次样本超过这么久 → 认为没有可信的近期数据，severity=1。
pub const STALE_AFTER: Duration = Duration::from_secs(600);
/// TTFT 的绝对差下限（ms）：低于它的小幅波动不算恶化。
pub const MIN_TTFT_DELTA_MS: f64 = 250.0;
/// tokens/s 的绝对差下限。
pub const MIN_TPS_DELTA: f64 = 2.0;

/// severity ≥ 它 → 进入分流（迟滞上沿，保留给旧统计/测试）。
pub const T_START: f64 = 1.8;
/// severity ≤ 它 → 停止分流（迟滞下沿）。
pub const T_STOP: f64 = 1.3;
/// severity ≥ 它 → 达到最大分流比例。
pub const T_FULL: f64 = 3.0;

/// 中性先验：没有足够历史数据时的热 TTFT / 解码 TPS。
pub const NEUTRAL_TTFT_MS: f64 = 3_500.0;
pub const NEUTRAL_TPS: f64 = 100.0;
/// 物理冷 prefill 参考吞吐（tok/s）。
pub const PREFILL_TOKENS_PER_SEC: f64 = 2_200.0;
/// 首帧逃生基础预算夹取范围。
pub const ESCAPE_BASE_MIN_MS: f64 = 15_000.0;
pub const ESCAPE_BASE_MAX_MS: f64 = 45_000.0;
/// 健康播种门槛与锚点更新门槛。
pub const SEED_MIN_SAMPLES: usize = 50;
pub const SEED_MIN_WINDOW_TPS: f64 = 25.0;
pub const SEED_MAX_WINDOW_TTFT_MS: f64 = 10_000.0;
pub const ANCHOR_TPS_UPDATE_RATIO: f64 = 1.15;

/// 单个指标的时间衰减 EWMA。
#[derive(Debug, Clone, Copy)]
struct Ewma {
    value: f64,
    last_at: Instant,
    n: u64,
}

impl Ewma {
    fn new() -> Self {
        Self {
            value: 0.0,
            last_at: Instant::now(),
            n: 0,
        }
    }

    fn seeded(value: f64, now: Instant) -> Self {
        Self {
            value,
            last_at: now,
            n: 1,
        }
    }

    fn update(&mut self, sample: f64, now: Instant, half_life: Duration) {
        if self.n == 0 || now <= self.last_at {
            self.value = sample;
        } else {
            let dt = now.duration_since(self.last_at).as_secs_f64();
            let hl = half_life.as_secs_f64().max(1.0);
            let alpha = 1.0 - 0.5f64.powf(dt / hl);
            self.value = alpha * sample + (1.0 - alpha) * self.value;
        }
        self.last_at = now;
        self.n += 1;
    }
}

pub const SWITCH_SAMPLES: usize = 5;

/// 一个 (account_id, model) 节点的滚动性能。
#[derive(Debug, Clone)]
pub struct NodePerf {
    /// Only the most recent complete observations are needed for the legacy switch gate.
    complete_at: std::collections::VecDeque<Instant>,
    fast_ttft: Option<Ewma>,
    /// 健康锚点：只在热缓存且低排队的请求上更新。
    anchor_warm_ttft: Option<Ewma>,
    /// 扣除物理 prefill 后的近期排队耗时（ms，30s EWMA）。
    fast_excess_queue: Option<Ewma>,
    fast_tps: Option<Ewma>,
    /// 健康 TPS 锚点：只在 tps ≥ effective_tps_trip × 1.15 时更新。
    anchor_tps: Option<Ewma>,
    last_sample_at: Option<Instant>,
    seeded_at: Option<Instant>,
    seeded: bool,
    /// 历史样本不足 50 条时关闭 TPS 熔断，只保留首帧逃生。
    tps_breaker_enabled: bool,
}

impl Default for NodePerf {
    fn default() -> Self {
        Self {
            complete_at: std::collections::VecDeque::new(),
            fast_ttft: None,
            anchor_warm_ttft: None,
            fast_excess_queue: None,
            fast_tps: None,
            anchor_tps: None,
            last_sample_at: None,
            seeded_at: None,
            seeded: false,
            tps_breaker_enabled: true,
        }
    }
}

/// Fresh, privacy-safe metrics for one upstream node used by smart routing.
/// `0`/`None` means there is no trustworthy recent sample for that metric.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PerfFreshView {
    pub complete_samples: usize,
    pub ttft_ms: Option<f64>,
    pub tokens_per_sec: Option<f64>,
    pub samples: u32,
}

impl PerfFreshView {
    pub fn has_any(&self) -> bool {
        self.ttft_ms.is_some() || self.tokens_per_sec.is_some()
    }
}

/// Structured health view consumed by the adaptive planner and circuit breaker.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NodeHealth {
    pub anchor_warm_ttft: Option<f64>,
    pub anchor_tps: Option<f64>,
    pub fast_ttft: Option<f64>,
    pub fast_excess_queue: Option<f64>,
    pub fast_tps: Option<f64>,
    pub fast_excess_samples: u64,
    pub fast_tps_samples: u64,
    pub tps_breaker_enabled: bool,
    pub effective_escape_base_ms: f64,
    pub effective_tps_trip: f64,
    pub effective_tps_recover: f64,
}

impl Default for NodeHealth {
    fn default() -> Self {
        let mut h = Self {
            anchor_warm_ttft: None,
            anchor_tps: None,
            fast_ttft: None,
            fast_excess_queue: None,
            fast_tps: None,
            fast_excess_samples: 0,
            fast_tps_samples: 0,
            tps_breaker_enabled: false,
            effective_escape_base_ms: ESCAPE_BASE_MIN_MS,
            effective_tps_trip: 25.0,
            effective_tps_recover: 30.0,
        };
        h.recompute_effective();
        h
    }
}

impl NodeHealth {
    fn recompute_effective(&mut self) {
        let anchor_ttft = self.anchor_warm_ttft.unwrap_or(NEUTRAL_TTFT_MS);
        self.effective_escape_base_ms =
            (3.0 * anchor_ttft).clamp(ESCAPE_BASE_MIN_MS, ESCAPE_BASE_MAX_MS);
        let anchor_tps = self.anchor_tps.unwrap_or(NEUTRAL_TPS);
        self.effective_tps_trip = (0.35 * anchor_tps).clamp(12.0, 25.0);
        self.effective_tps_recover = 18.0_f64.max(1.2 * self.effective_tps_trip);
    }
}

impl NodePerf {
    fn effective_tps_trip(&self) -> f64 {
        let anchor = self
            .anchor_tps
            .map(|e| e.value)
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(NEUTRAL_TPS);
        (0.35 * anchor).clamp(12.0, 25.0)
    }

    /// 记一条流式成功请求的完整样本（旧接口：等价于同时更新 fast 与锚点）。
    pub fn record(&mut self, ttft_ms: f64, tps: Option<f64>, now: Instant) {
        if !(ttft_ms.is_finite() && ttft_ms > 0.0) {
            return;
        }
        self.fast_ttft
            .get_or_insert_with(Ewma::new)
            .update(ttft_ms, now, FAST_HALF_LIFE);
        self.anchor_warm_ttft
            .get_or_insert_with(Ewma::new)
            .update(ttft_ms, now, SLOW_HALF_LIFE);
        if let Some(t) = tps.filter(|t| t.is_finite() && *t > 0.0) {
            if self.complete_at.len() == SWITCH_SAMPLES {
                self.complete_at.pop_front();
            }
            self.complete_at.push_back(now);
            self.fast_tps
                .get_or_insert_with(Ewma::new)
                .update(t, now, FAST_HALF_LIFE);
            self.anchor_tps
                .get_or_insert_with(Ewma::new)
                .update(t, now, SLOW_HALF_LIFE);
        }
        self.last_sample_at = Some(now);
    }

    /// 流式首帧到达当场采样 TTFT，并计算扣除物理 prefill 后的排队耗时。
    pub fn record_first_token(
        &mut self,
        ttft_ms: f64,
        uncached_est_tokens: u32,
        now: Instant,
    ) {
        if !(ttft_ms.is_finite() && ttft_ms > 0.0) {
            return;
        }
        let prefill_ms = f64::from(uncached_est_tokens) / (PREFILL_TOKENS_PER_SEC / 1000.0);
        let excess_queue_ms = (ttft_ms - prefill_ms).max(0.0);
        self.fast_ttft
            .get_or_insert_with(Ewma::new)
            .update(ttft_ms, now, FAST_HALF_LIFE);
        self.fast_excess_queue
            .get_or_insert_with(Ewma::new)
            .update(excess_queue_ms, now, FAST_HALF_LIFE);
        if uncached_est_tokens < 16_000 && excess_queue_ms < 10_000.0 {
            self.anchor_warm_ttft
                .get_or_insert_with(Ewma::new)
                .update(ttft_ms, now, SLOW_HALF_LIFE);
        }
        self.last_sample_at = Some(now);
    }

    /// 流式正常完结后的 decode TPS 采样。只有健康高吞吐才更新锚点。
    pub fn record_decode_tps(&mut self, tps: f64, now: Instant) {
        if !(tps.is_finite() && tps > 0.0) {
            return;
        }
        self.fast_tps
            .get_or_insert_with(Ewma::new)
            .update(tps, now, FAST_HALF_LIFE);
        if self.tps_breaker_enabled {
            let trip = self.effective_tps_trip();
            if tps >= trip * ANCHOR_TPS_UPDATE_RATIO {
                self.anchor_tps
                    .get_or_insert_with(Ewma::new)
                    .update(tps, now, SLOW_HALF_LIFE);
            }
        }
        if self.complete_at.len() == SWITCH_SAMPLES {
            self.complete_at.pop_front();
        }
        self.complete_at.push_back(now);
        self.last_sample_at = Some(now);
    }

    /// 流式首帧逃生超时：把放弃前的耗时折算进 fast 排队信号。
    pub fn record_first_token_timeout(
        &mut self,
        elapsed_ms: f64,
        uncached_est_tokens: u32,
        now: Instant,
    ) {
        if !(elapsed_ms.is_finite() && elapsed_ms > 0.0) {
            return;
        }
        let prefill_ms = f64::from(uncached_est_tokens) / (PREFILL_TOKENS_PER_SEC / 1000.0);
        let excess_queue_ms = (elapsed_ms - prefill_ms).max(0.0);
        self.fast_ttft
            .get_or_insert_with(Ewma::new)
            .update(elapsed_ms, now, FAST_HALF_LIFE);
        self.fast_excess_queue
            .get_or_insert_with(Ewma::new)
            .update(excess_queue_ms, now, FAST_HALF_LIFE);
        self.last_sample_at = Some(now);
    }

    /// 相对自身基线的恶化倍数。无数据 / 样本不足 / 数据过旧一律 1.0。
    pub fn severity(&self, now: Instant) -> f64 {
        let Some(last) = self.last_sample_at else {
            return 1.0;
        };
        if now.saturating_duration_since(last) > STALE_AFTER {
            return 1.0;
        }
        let mut sev = 1.0f64;
        if let (Some(f), Some(s)) = (self.fast_ttft.as_ref(), self.anchor_warm_ttft.as_ref()) {
            if f.n >= MIN_SAMPLES && s.n >= MIN_SAMPLES && s.value > 0.0 {
                if f.value - s.value >= MIN_TTFT_DELTA_MS {
                    sev = sev.max(f.value / s.value);
                }
            }
        }
        // tps 越小越糟：基线 / 近期。
        if let (Some(f), Some(s)) = (self.fast_tps.as_ref(), self.anchor_tps.as_ref()) {
            if f.n >= MIN_SAMPLES && s.n >= MIN_SAMPLES && f.value > 0.0 {
                if s.value - f.value >= MIN_TPS_DELTA {
                    sev = sev.max(s.value / f.value);
                }
            }
        }
        sev
    }

    /// 给状态展示用的快照（不是决策路径）。
    pub fn snapshot(&self) -> PerfSnapshot {
        PerfSnapshot {
            ttft_fast_ms: self.fast_ttft.map(|e| e.value),
            ttft_slow_ms: self.anchor_warm_ttft.map(|e| e.value),
            tps_fast: self.fast_tps.map(|e| e.value),
            tps_slow: self.anchor_tps.map(|e| e.value),
            samples: self.fast_ttft.map(|e| e.n).unwrap_or(0),
        }
    }

    fn fresh_metric(&self, metric: &Option<Ewma>, now: Instant) -> Option<f64> {
        let last = self.last_sample_at?;
        if now.saturating_duration_since(last) > STALE_AFTER {
            return None;
        }
        let metric = metric.as_ref()?;
        if now.saturating_duration_since(metric.last_at) > STALE_AFTER {
            return None;
        }
        (metric.n > 0 && metric.value.is_finite()).then_some(metric.value)
    }

    fn node_health(&self, now: Instant) -> NodeHealth {
        let anchor_warm_ttft = self
            .anchor_warm_ttft
            .map(|e| e.value)
            .filter(|v| v.is_finite() && *v > 0.0);
        let anchor_tps = self
            .anchor_tps
            .map(|e| e.value)
            .filter(|v| v.is_finite() && *v > 0.0);
        let mut health = NodeHealth {
            anchor_warm_ttft,
            anchor_tps,
            fast_ttft: self.fresh_metric(&self.fast_ttft, now),
            fast_excess_queue: self.fresh_metric(&self.fast_excess_queue, now),
            fast_tps: self.fresh_metric(&self.fast_tps, now),
            fast_excess_samples: self
                .fresh_metric(&self.fast_excess_queue, now)
                .map(|_| self.fast_excess_queue.map(|e| e.n).unwrap_or(0))
                .unwrap_or(0),
            fast_tps_samples: self
                .fresh_metric(&self.fast_tps, now)
                .map(|_| self.fast_tps.map(|e| e.n).unwrap_or(0))
                .unwrap_or(0),
            tps_breaker_enabled: self.tps_breaker_enabled,
            ..NodeHealth::default()
        };
        health.recompute_effective();
        health
    }
}

#[derive(Debug, Clone, Default)]
pub struct PerfSnapshot {
    pub ttft_fast_ms: Option<f64>,
    pub ttft_slow_ms: Option<f64>,
    pub tps_fast: Option<f64>,
    pub tps_slow: Option<f64>,
    pub samples: u64,
}

/// 统计页的只读实时视图。severity=None 表示样本不足或过期，UI 显示「无样本」，
/// 不把默认的 1.0（分流阈值里的「没恶化」）误当成实测健康。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PerfNodeView {
    pub account_id: i64,
    pub model: String,
    pub severity: Option<f64>,
    pub ttft_fast_ms: Option<f64>,
    pub ttft_slow_ms: Option<f64>,
    pub tps_fast: Option<f64>,
    pub tps_slow: Option<f64>,
    pub samples: u64,
    pub last_sample_age_secs: u64,
}

const MAX_NODES: usize = 4096;
const PRUNE_EVERY_OPS: u64 = 512;
const MAX_AGE: Duration = Duration::from_secs(60 * 60);
/// Seeded anchors must survive idle periods between bursts.
const SEED_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// One historical streaming sample used for startup seeding.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SeedSample {
    pub at_secs: i64,
    pub ttft_ms: f64,
    pub tps: f64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SeedStats {
    pub windows_total: usize,
    pub healthy_windows: usize,
    pub healthy_samples: usize,
    pub anchor_seeded: bool,
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(|a, b| a.total_cmp(b));
    let n = values.len();
    if n % 2 == 1 {
        values[n / 2]
    } else {
        (values[n / 2 - 1] + values[n / 2]) / 2.0
    }
}

/// (account_id, model) → NodePerf。
#[derive(Debug, Default)]
pub struct PerfRegistry {
    nodes: HashMap<(i64, String), NodePerf>,
    ops: u64,
}

impl PerfRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn touch(&mut self, now: Instant) {
        self.ops += 1;
        if self.ops % PRUNE_EVERY_OPS == 0 || self.nodes.len() > MAX_NODES {
            self.prune(now);
        }
    }

    pub fn record(&mut self, account_id: i64, model: &str, ttft_ms: f64, tps: Option<f64>, now: Instant) {
        let key = (account_id, model.to_string());
        self.nodes.entry(key).or_default().record(ttft_ms, tps, now);
        self.touch(now);
    }

    pub fn record_first_token(
        &mut self,
        account_id: i64,
        model: &str,
        ttft_ms: f64,
        uncached_est_tokens: u32,
        now: Instant,
    ) {
        let key = (account_id, model.to_string());
        self.nodes
            .entry(key)
            .or_default()
            .record_first_token(ttft_ms, uncached_est_tokens, now);
        self.touch(now);
    }

    pub fn record_decode_tps(&mut self, account_id: i64, model: &str, tps: f64, now: Instant) {
        let key = (account_id, model.to_string());
        self.nodes
            .entry(key)
            .or_default()
            .record_decode_tps(tps, now);
        self.touch(now);
    }

    pub fn record_first_token_timeout(
        &mut self,
        account_id: i64,
        model: &str,
        elapsed_ms: f64,
        uncached_est_tokens: u32,
        now: Instant,
    ) {
        let key = (account_id, model.to_string());
        self.nodes
            .entry(key)
            .or_default()
            .record_first_token_timeout(elapsed_ms, uncached_est_tokens, now);
        self.touch(now);
    }

    /// True when this node has neither seeded anchors nor live samples yet.
    pub fn needs_seeding(&self, account_id: i64, model: &str) -> bool {
        match self.nodes.get(&(account_id, model.to_string())) {
            None => true,
            Some(node) => !node.seeded && node.last_sample_at.is_none(),
        }
    }

    /// Seed healthy anchors from historical samples (7-day healthy windows).
    /// Healthy windows are 5-minute buckets whose median TPS ≥ 25 and median
    /// TTFT ≤ 10s. Fewer than 50 healthy samples fall back to neutral prior
    /// and disable the TPS breaker for this node.
    pub fn seed_node(
        &mut self,
        account_id: i64,
        model: &str,
        samples: &[SeedSample],
        now: Instant,
    ) -> SeedStats {
        let mut windows: BTreeMap<i64, Vec<(f64, f64)>> = BTreeMap::new();
        for s in samples {
            if s.ttft_ms.is_finite()
                && s.ttft_ms > 0.0
                && s.tps.is_finite()
                && s.tps > 0.0
            {
                windows
                    .entry(s.at_secs.div_euclid(300))
                    .or_default()
                    .push((s.ttft_ms, s.tps));
            }
        }
        let mut healthy_ttft = Vec::new();
        let mut healthy_tps = Vec::new();
        let mut healthy_windows = 0usize;
        for rows in windows.values() {
            let window_ttft: Vec<f64> = rows.iter().map(|(ttft, _)| *ttft).collect();
            let window_tps: Vec<f64> = rows.iter().map(|(_, tps)| *tps).collect();
            if median(window_ttft) <= SEED_MAX_WINDOW_TTFT_MS
                && median(window_tps) >= SEED_MIN_WINDOW_TPS
            {
                healthy_windows += 1;
                healthy_ttft.extend(rows.iter().map(|(ttft, _)| *ttft));
                healthy_tps.extend(rows.iter().map(|(_, tps)| *tps));
            }
        }
        let healthy_samples = healthy_ttft.len();
        let node = self.nodes.entry((account_id, model.to_string())).or_default();
        let anchor_seeded = healthy_samples >= SEED_MIN_SAMPLES;
        if anchor_seeded {
            node.anchor_warm_ttft = Some(Ewma::seeded(median(healthy_ttft), now));
            node.anchor_tps = Some(Ewma::seeded(median(healthy_tps), now));
            node.tps_breaker_enabled = true;
        } else {
            node.anchor_warm_ttft = Some(Ewma::seeded(NEUTRAL_TTFT_MS, now));
            node.anchor_tps = Some(Ewma::seeded(NEUTRAL_TPS, now));
            node.tps_breaker_enabled = false;
        }
        node.seeded = true;
        node.seeded_at = Some(now);
        self.touch(now);
        SeedStats {
            windows_total: windows.len(),
            healthy_windows,
            healthy_samples,
            anchor_seeded,
        }
    }

    pub fn node_health(&self, account_id: i64, model: &str, now: Instant) -> NodeHealth {
        self.nodes
            .get(&(account_id, model.to_string()))
            .map(|n| n.node_health(now))
            .unwrap_or_default()
    }

    pub fn effective_escape_base_ms(&self, account_id: i64, model: &str, now: Instant) -> f64 {
        self.node_health(account_id, model, now).effective_escape_base_ms
    }

    pub fn severity(&self, account_id: i64, model: &str, now: Instant) -> f64 {
        self.nodes
            .get(&(account_id, model.to_string()))
            .map(|n| n.severity(now))
            .unwrap_or(1.0)
    }

    /// Fresh performance view for smart routing (bounded to already-aggregated
    /// EWMA state; never returns raw samples). A metric is only reported once it
    /// has `MIN_SAMPLES` and its last sample is within `STALE_AFTER`.
    pub fn fresh_view(&self, account_id: i64, model: &str, now: Instant) -> PerfFreshView {
        let Some(node) = self.nodes.get(&(account_id, model.to_string())) else {
            return PerfFreshView::default();
        };
        if !node
            .last_sample_at
            .map(|t| now.saturating_duration_since(t) <= STALE_AFTER)
            .unwrap_or(false)
        {
            return PerfFreshView::default();
        }
        let recent = |metric: &Option<Ewma>| {
            metric.as_ref().and_then(|m| {
                (m.n >= MIN_SAMPLES
                    && now.saturating_duration_since(m.last_at) <= STALE_AFTER
                    && m.value.is_finite()
                    && m.value > 0.0)
                    .then_some(m.value)
            })
        };
        let ttft_ms = recent(&node.fast_ttft);
        let tokens_per_sec = recent(&node.fast_tps);
        let samples = node
            .fast_ttft
            .as_ref()
            .map(|m| m.n)
            .unwrap_or(0)
            .min(u64::from(u32::MAX)) as u32;
        PerfFreshView {
            complete_samples: node
                .complete_at
                .iter()
                .filter(|&&at| now.saturating_duration_since(at) <= STALE_AFTER)
                .count(),
            ttft_ms,
            tokens_per_sec,
            samples,
        }
    }

    /// Shadow ranking only: never reuse an old decode rate with a fresh TTFT.
    pub(crate) fn estimate_ms(&self, account_id: i64, model: &str, tokens: u32, now: Instant) -> Option<f64> {
        let node = self.nodes.get(&(account_id, model.to_string()))?;
        let recent = |metric: &Ewma| {
            metric.n >= MIN_SAMPLES
                && now.saturating_duration_since(metric.last_at) <= STALE_AFTER
                && metric.value.is_finite()
                && metric.value > 0.0
        };
        let ttft = node.fast_ttft.as_ref().filter(|m| recent(m))?.value;
        let tps = node.fast_tps.as_ref().filter(|m| recent(m))?.value;
        let cost = ttft + f64::from(tokens) * 1000.0 / tps;
        cost.is_finite().then_some(cost)
    }

    pub fn snapshot(&self, account_id: i64, model: &str) -> Option<PerfSnapshot> {
        self.nodes
            .get(&(account_id, model.to_string()))
            .map(NodePerf::snapshot)
    }

    /// 全量只读快照，供统计页展示实时性能。无样本 / 样本不足 3 / 过期节点
    /// 仍会出现在列表里（前端据此显示「无样本」），但 severity 为 None。
    pub fn snapshot_all(&self, now: Instant) -> Vec<PerfNodeView> {
        let mut out: Vec<PerfNodeView> = self
            .nodes
            .iter()
            .map(|((account_id, model), node)| {
                let snap = node.snapshot();
                let fresh = node
                    .last_sample_at
                    .map(|t| now.saturating_duration_since(t) <= STALE_AFTER)
                    .unwrap_or(false);
                let enough = snap.samples >= MIN_SAMPLES;
                PerfNodeView {
                    account_id: *account_id,
                    model: model.clone(),
                    severity: if fresh && enough {
                        Some(node.severity(now))
                    } else {
                        None
                    },
                    ttft_fast_ms: snap.ttft_fast_ms,
                    ttft_slow_ms: snap.ttft_slow_ms,
                    tps_fast: snap.tps_fast,
                    tps_slow: snap.tps_slow,
                    samples: snap.samples,
                    last_sample_age_secs: node
                        .last_sample_at
                        .map(|t| now.saturating_duration_since(t).as_secs())
                        .unwrap_or(u64::MAX),
                }
            })
            .collect();
        out.sort_by(|a, b| a.account_id.cmp(&b.account_id).then(a.model.cmp(&b.model)));
        out
    }

    fn retain_active(node: &NodePerf, now: Instant) -> bool {
        let live = node
            .last_sample_at
            .map(|t| now.saturating_duration_since(t) <= MAX_AGE)
            .unwrap_or(false);
        let seeded = node
            .seeded_at
            .map(|t| now.saturating_duration_since(t) <= SEED_RETENTION)
            .unwrap_or(false);
        live || seeded
    }

    /// 丢掉一小时没更新的未播种节点；超过硬上限时从最旧的开始删，保证内存有界。
    pub fn prune(&mut self, now: Instant) {
        self.nodes.retain(|_, n| Self::retain_active(n, now));
        if self.nodes.len() > MAX_NODES {
            let mut ages: Vec<((i64, String), Instant)> = self
                .nodes
                .iter()
                .map(|(k, n)| {
                    let at = n
                        .last_sample_at
                        .into_iter()
                        .chain(n.seeded_at)
                        .max()
                        .unwrap_or(now);
                    (k.clone(), at)
                })
                .collect();
            ages.sort_by_key(|(_, t)| *t);
            let drop_n = self.nodes.len() - MAX_NODES;
            for (k, _) in ages.into_iter().take(drop_n) {
                self.nodes.remove(&k);
            }
        }
    }
}

static GLOBAL: LazyLock<Mutex<PerfRegistry>> = LazyLock::new(|| Mutex::new(PerfRegistry::new()));

/// 进程级性能注册表。热路径只做一次 `HashMap` 查找 + 短暂加锁，无 IO。
pub fn global() -> &'static Mutex<PerfRegistry> {
    &GLOBAL
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch_samples_require_recent_paired_observations() {
        let mut reg = PerfRegistry::new();
        let start = Instant::now();
        for i in 0..6 {
            reg.record(1, "m", 300., Some(40.), start + Duration::from_secs(i));
        }
        let cutoff = start + STALE_AFTER + Duration::from_secs(1);
        assert_eq!(reg.fresh_view(1, "m", cutoff).complete_samples, 5);
        let now = cutoff + Duration::from_secs(1);
        reg.record(1, "m", 200., None, now);
        reg.record(1, "m", 200., Some(f64::NAN), now);
        assert_eq!(reg.fresh_view(1, "m", now).complete_samples, 4);
        reg.record(1, "m", 200., Some(30.), now);
        assert_eq!(reg.fresh_view(1, "m", now).complete_samples, 5);
    }

    fn ewma(value: f64, n: u64, now: Instant) -> Ewma {
        Ewma {
            value,
            last_at: now,
            n,
        }
    }

    #[test]
    fn cold_start_severity_is_one() {
        let now = Instant::now();
        let n = NodePerf::default();
        assert_eq!(n.severity(now), 1.0);
    }

    #[test]
    fn severity_tracks_ttft_spike() {
        let now = Instant::now();
        let mut n = NodePerf::default();
        n.fast_ttft = Some(ewma(2000.0, 5, now));
        n.anchor_warm_ttft = Some(ewma(500.0, 50, now));
        n.last_sample_at = Some(now);
        assert!((n.severity(now) - 4.0).abs() < 1e-9);
    }

    #[test]
    fn severity_tracks_tps_drop() {
        let now = Instant::now();
        let mut n = NodePerf::default();
        n.fast_ttft = Some(ewma(500.0, 5, now));
        n.anchor_warm_ttft = Some(ewma(500.0, 50, now));
        n.fast_tps = Some(ewma(8.0, 5, now));
        n.anchor_tps = Some(ewma(40.0, 50, now));
        n.last_sample_at = Some(now);
        assert!((n.severity(now) - 5.0).abs() < 1e-9);
    }

    fn node_with_ttft_samples(fast: f64, fast_n: u64, anchor: f64, now: Instant) -> NodePerf {
        let mut node = NodePerf::default();
        node.fast_ttft = Some(ewma(fast, fast_n, now));
        node.anchor_warm_ttft = Some(ewma(anchor, 50, now));
        node.last_sample_at = Some(now);
        node
    }

    #[test]
    fn absolute_delta_guard_ignores_micro_noise() {
        let now = Instant::now();
        assert_eq!(node_with_ttft_samples(70.0, 5, 40.0, now).severity(now), 1.0);
    }

    #[test]
    fn insufficient_samples_is_one() {
        let now = Instant::now();
        assert_eq!(node_with_ttft_samples(2000.0, 2, 500.0, now).severity(now), 1.0);
    }

    #[test]
    fn stale_samples_disable_severity() {
        let now = Instant::now();
        let mut n = NodePerf::default();
        n.fast_ttft = Some(ewma(2000.0, 5, now));
        n.anchor_warm_ttft = Some(ewma(500.0, 50, now));
        n.last_sample_at = Some(now - STALE_AFTER - Duration::from_secs(1));
        assert_eq!(n.severity(now), 1.0);
    }

    #[test]
    fn ewma_converges_to_repeated_sample() {
        let mut e = Ewma::new();
        let mut now = Instant::now();
        for _ in 0..200 {
            now += Duration::from_secs(1);
            e.update(100.0, now, FAST_HALF_LIFE);
        }
        assert!((e.value - 100.0).abs() < 1e-6);
    }

    #[test]
    fn registry_prunes_and_caps() {
        let mut r = PerfRegistry::new();
        let now = Instant::now();
        for i in 0..(MAX_NODES + 10) {
            r.record(i as i64, "m", 100.0, None, now);
        }
        assert!(r.nodes.len() <= MAX_NODES);
        // 一小时前的未播种节点会被 prune 掉。
        r.record(1, "old", 100.0, None, now - MAX_AGE - Duration::from_secs(10));
        r.prune(now);
        assert!(!r.nodes.contains_key(&(1, "old".to_string())));
    }

    #[test]
    fn first_token_sampling_records_excess_queue_and_warm_anchor() {
        let mut reg = PerfRegistry::new();
        let now = Instant::now();
        // 20k uncached at 2200 tok/s = ~9.1s prefill; 10s TTFT => excess ~0.9s.
        reg.record_first_token(1, "m", 10_000.0, 20_000, now);
        let h = reg.node_health(1, "m", now);
        assert!(h.fast_ttft.is_some());
        assert!(h.fast_excess_queue.unwrap() < 1_000.0);
        // Not warm enough to move the warm anchor.
        assert!(h.anchor_warm_ttft.is_none());
        // Warm healthy request updates the anchor.
        reg.record_first_token(1, "m", 1_200.0, 4_000, now);
        let h = reg.node_health(1, "m", now);
        assert!(h.anchor_warm_ttft.is_some());
        assert!(h.effective_escape_base_ms >= ESCAPE_BASE_MIN_MS);
    }

    #[test]
    fn anchor_tps_ignores_congested_samples() {
        let mut reg = PerfRegistry::new();
        let now = Instant::now();
        reg.record_decode_tps(1, "m", 45.0, now);
        let h = reg.node_health(1, "m", now);
        assert!((h.anchor_tps.unwrap() - 45.0).abs() < 1e-9);
        for i in 1..10 {
            reg.record_decode_tps(1, "m", 8.0, now + Duration::from_secs(i * 30));
        }
        let h = reg.node_health(1, "m", now + Duration::from_secs(300));
        assert!((h.anchor_tps.unwrap() - 45.0).abs() < 1e-6);
        assert!((h.fast_tps.unwrap() - 8.0).abs() < 1.0);
        assert!(h.fast_tps.unwrap() < h.effective_tps_trip);
    }

    #[test]
    fn seed_uses_only_healthy_windows_and_disables_tps_breaker_below_threshold() {
        let mut reg = PerfRegistry::new();
        let now = Instant::now();
        let mut samples = Vec::new();
        for i in 0..60 {
            samples.push(SeedSample {
                at_secs: i * 3,
                ttft_ms: 1_000.0 + (i % 5) as f64 * 100.0,
                tps: 42.0 + (i % 7) as f64,
            });
        }
        // One congested window must not pollute the anchors.
        for i in 0..20 {
            samples.push(SeedSample {
                at_secs: 10_000 + i * 3,
                ttft_ms: 40_000.0,
                tps: 4.0,
            });
        }
        let stats = reg.seed_node(7, "m", &samples, now);
        assert_eq!(stats.windows_total, 2);
        assert_eq!(stats.healthy_windows, 1);
        assert_eq!(stats.healthy_samples, 60);
        assert!(stats.anchor_seeded);
        let h = reg.node_health(7, "m", now);
        assert!(h.tps_breaker_enabled);
        assert!(h.anchor_warm_ttft.unwrap() < 2_000.0);
        assert!(h.anchor_tps.unwrap() > 40.0);
        assert!((h.effective_tps_trip - 15.0).abs() < 1.0);

        let mut reg2 = PerfRegistry::new();
        let few: Vec<SeedSample> = samples.into_iter().take(10).collect();
        let stats = reg2.seed_node(8, "m", &few, now);
        assert!(!stats.anchor_seeded);
        let h = reg2.node_health(8, "m", now);
        assert!(!h.tps_breaker_enabled);
        assert_eq!(h.anchor_warm_ttft, Some(NEUTRAL_TTFT_MS));
        assert_eq!(h.anchor_tps, Some(NEUTRAL_TPS));
        assert!(reg2.needs_seeding(8, "m") == false);
    }

    #[test]
    fn flush_warm_anchor_keeps_floor_and_cap() {
        assert_eq!(NodeHealth::default().effective_escape_base_ms, ESCAPE_BASE_MIN_MS);
        let mut h = NodeHealth {
            anchor_warm_ttft: Some(20_000.0),
            ..NodeHealth::default()
        };
        h.recompute_effective();
        assert_eq!(h.effective_escape_base_ms, ESCAPE_BASE_MAX_MS);
        let mut h = NodeHealth {
            anchor_tps: Some(20.0),
            ..NodeHealth::default()
        };
        h.recompute_effective();
        assert_eq!(h.effective_tps_trip, 12.0);
        assert_eq!(h.effective_tps_recover, 18.0);
    }
}
