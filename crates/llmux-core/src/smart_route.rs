//! Bounded smart routing decisions for aggregate aliases.
//!
//! Default mode is **shadow**: decisions are computed and exposed through
//! `/api/models/summary` (`route_decisions`) but never change dispatch.
//! `LLMUX_SMART_ROUTING=live` enables overriding the backup target, and only
//! after the existing adaptive split has triggered. Locked routes, stale
//! candidates, cooldown/failure/protocol-rejected candidates and spill caps
//! are always respected.
//!
//! Privacy boundary: this module accepts only pre-hashed request hints and
//! numeric aggregates. It never stores prompt text, session IDs, cache keys,
//! response bodies, or any raw request/response content.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::aggregate::CandidateHistory;
use crate::perf::PerfFreshView;

pub const SMART_ROUTING_ENV: &str = "LLMUX_SMART_ROUTING";

/// Hard caps for every per-process collection in the smart routing state.
pub const MAX_DECISION_ROUTES: usize = 256;
pub const MAX_DECISION_CANDIDATES: usize = 64;
pub const MAX_EVALUATED_CANDIDATES: usize = 16;
pub const MAX_AFFINITY_ENTRIES: usize = 2048;
pub const MAX_INFLIGHT_KEYS: usize = 512;
pub const AFFINITY_TTL: Duration = Duration::from_secs(30 * 60);
pub const BUCKET_COUNT: u8 = 16;

const DEFAULT_TTFT_MS: f64 = 2_000.0;
const DEFAULT_DECODE_MS: f64 = 8_000.0;
const OUTPUT_TOKENS_ESTIMATE: f64 = 512.0;
const JITTER_FRACTION: f64 = 0.08;
const SESSION_BONUS: f64 = 0.15;
const CACHE_BONUS: f64 = 0.08;
const SUCCESS_PENALTY_SCALE: f64 = 1.5;
const INFLIGHT_PENALTY_STEP: f64 = 0.15;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SmartRouteMode {
    Shadow,
    Live,
}

impl SmartRouteMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shadow => "shadow",
            Self::Live => "live",
        }
    }
}

/// Parse the explicit opt-in. Missing, `shadow`, `0`, `false`, `off`, and
/// unknown values all stay in shadow mode; only `live`/`1`/`true`/`on` enables
/// dispatch changes.
pub fn mode_from_value(raw: Option<&str>) -> SmartRouteMode {
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("live") | Some("1") | Some("true") | Some("on") => SmartRouteMode::Live,
        _ => SmartRouteMode::Shadow,
    }
}

pub fn configured_mode() -> SmartRouteMode {
    mode_from_value(std::env::var(SMART_ROUTING_ENV).ok().as_deref())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteStrategy {
    Direct,
    Fallback,
    Adaptive,
}

impl RouteStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Fallback => "fallback",
            Self::Adaptive => "adaptive",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteDecisionReason {
    Primary,
    Spill,
    Failover,
    Recovery,
    Unavailable,
    NoSample,
}

impl RouteDecisionReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Spill => "spill",
            Self::Failover => "failover",
            Self::Recovery => "recovery",
            Self::Unavailable => "unavailable",
            Self::NoSample => "no_sample",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteCandidateMetrics {
    pub ttft_ms: Option<f64>,
    pub tokens_per_sec: Option<f64>,
    /// 0..1, or null when there has been no recent traffic attempt.
    pub success_rate: Option<f64>,
    pub samples: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteDecisionCandidate {
    pub index: usize,
    pub account_id: Option<i64>,
    pub account_alias: Option<String>,
    pub model: String,
    /// Set only in shadow mode on the observation-only suggested backup.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shadow: Option<bool>,
    /// Planned target of this dispatch plan. NOT an upstream success claim.
    pub selected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metrics: Option<RouteCandidateMetrics>,
    /// Metric keys without fresh enough data; `[]` means complete.
    #[serde(default)]
    pub missing_samples: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct ShadowStats {
    pub spills: u64,
    pub compared: u64,
    pub different: u64,
    pub qualified: u64,
    pub estimated_saved_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwitchGate { SameTarget, InsufficientSamples, LowGain, Qualified }

// Use unadjusted latency for the gate: affinity, load and jitter influence
// ranking, but must never be reported as measured or predicted time saved.
fn estimate(view: PerfFreshView) -> Option<f64> {
    if view.complete_samples < crate::perf::SWITCH_SAMPLES { return None; }
    let ttft = view.ttft_ms?;
    let tps = view.tokens_per_sec?;
    if !(ttft > 0.0 && tps > 0.0 && tps.is_finite()) { return None; }
    let cost = ttft + OUTPUT_TOKENS_ESTIMATE * 1000.0 / tps;
    cost.is_finite().then_some(cost)
}

fn compare_backup(signals: &[CandidateSignals], original: usize, best: Option<usize>)
    -> (SwitchGate, Option<f64>)
{
    let cost = |i: usize| estimate(signals.get(i)?.performance);
    let Some(best) = best else { return (SwitchGate::InsufficientSamples, None); };
    let (Some(base), Some(next)) = (cost(original), cost(best)) else {
        return (SwitchGate::InsufficientSamples, None);
    };
    let gain = base - next;
    let gate = if original == best { SwitchGate::SameTarget }
        else if gain >= 250.0 && gain >= base * 0.10 { SwitchGate::Qualified }
        else { SwitchGate::LowGain };
    (gate, Some(gain))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteDecision {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shadow_stats: Option<ShadowStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate: Option<SwitchGate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_gain_ms: Option<f64>,
    pub alias: String,
    pub strategy: RouteStrategy,
    pub mode: SmartRouteMode,
    pub reason: RouteDecisionReason,
    pub reason_text: String,
    pub active_index: Option<usize>,
    /// Display selection: in live mode the planned dispatch target; in shadow
    /// mode the shadow-suggested target (`None` when no suggestion exists).
    /// This is a planning decision, not evidence that the upstream request
    /// succeeded.
    pub selected_index: Option<usize>,
    /// Actual dispatch-plan target in the current mode (before upstream
    /// outcome). In shadow mode this is the unchanged original plan target and
    /// can differ from `selected_index` (the shadow suggestion).
    pub planned_index: Option<usize>,
    pub candidates: Vec<RouteDecisionCandidate>,
    pub samples: Option<u32>,
    /// Metric keys missing for the planned target; `[]` means complete.
    #[serde(default)]
    pub missing_samples: Vec<String>,
    pub observed_at: i64,
}

/// Privacy-safe request hints. `session`/`cache`/`seed` are one-way hashes;
/// raw identifiers and content never enter the core registry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RequestHints {
    pub session: Option<u64>,
    pub cache: Option<u64>,
    pub bucket: u8,
    seed: u64,
}

impl RequestHints {
    pub const fn none() -> Self {
        Self { session: None, cache: None, bucket: 0, seed: 0 }
    }

    /// Build hints from already-hashed values. Hash `0` is treated as absent.
    /// `request_seed` deterministically assigns this request to a bucket and
    /// drives small per-candidate jitter so near-ties spread across candidates.
    pub fn new(session: Option<u64>, cache: Option<u64>, request_seed: u64) -> Self {
        let session = session.filter(|v| *v != 0);
        let cache = cache.filter(|v| *v != 0);
        let mixed = mix64(
            request_seed
                ^ session.unwrap_or(0).rotate_left(17)
                ^ cache.unwrap_or(0).rotate_left(41)
                ^ 0xA5A5_5A5A_C3C3_3C3C,
        );
        Self {
            session,
            cache,
            bucket: (mixed % BUCKET_COUNT as u64) as u8,
            seed: mixed,
        }
    }

    pub fn seed(&self) -> u64 {
        self.seed
    }
}

/// Stable one-way hash for an external identifier before it enters the core.
pub fn hash_hint(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    mix64(h ^ bytes.len() as u64)
}

fn mix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

fn model_hash(model: &str) -> u64 {
    hash_hint(model.as_bytes())
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CandidateAvailability {
    pub cooling_down: bool,
    pub protocol_ok: bool,
}

impl Default for CandidateAvailability {
    fn default() -> Self {
        Self { cooling_down: false, protocol_ok: true }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CandidateSignals {
    pub performance: PerfFreshView,
    pub history: CandidateHistory,
    pub availability: CandidateAvailability,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteCandidate<'a> {
    pub account_id: i64,
    pub account_alias: Option<&'a str>,
    pub model: &'a str,
    pub stale_source: bool,
}

pub struct RoutePlanInput<'a> {
    pub alias: &'a str,
    pub strategy: RouteStrategy,
    pub mode: SmartRouteMode,
    pub active: usize,
    pub locked: bool,
    pub recovery: bool,
    /// True only when the existing adaptive split produced a backup target.
    pub spill_triggered: bool,
    pub original_target: Option<usize>,
    pub candidates: &'a [RouteCandidate<'a>],
    pub signals: &'a [CandidateSignals],
    pub hints: RequestHints,
    pub observed_at: i64,
    pub now: Instant,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RoutePlan {
    pub decision: RouteDecision,
    /// Observation-only or live smart choice among downstream candidates.
    pub smart_target: Option<usize>,
    /// Shadow-mode suggestion (never applied to dispatch).
    pub shadow_target: Option<usize>,
    /// Live-mode override to apply only when the adaptive split triggered.
    pub live_target: Option<usize>,
    /// Target before any smart override (unchanged adaptive/fallback plan).
    pub original_plan_target: Option<usize>,
    /// Target the dispatch loop will actually start from in the current mode.
    pub planned_target: Option<usize>,
    /// Mode-aware display selection (`planned_target` live, `shadow_target` shadow).
    pub selected_index: Option<usize>,
}

type AffinityKey = (String, u64);

#[derive(Debug, Clone, Copy)]
struct AffinityRecord {
    candidate: usize,
    account_id: i64,
    model_hash: u64,
    last_used: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct InFlightKey {
    account_id: i64,
    model_hash: u64,
}

#[derive(Debug)]
pub struct SmartRouteRegistry {
    decisions: HashMap<String, RouteDecision>,
    sessions: HashMap<AffinityKey, AffinityRecord>,
    caches: HashMap<AffinityKey, AffinityRecord>,
    in_flight: HashMap<InFlightKey, u32>,
}

impl Default for SmartRouteRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl SmartRouteRegistry {
    pub fn new() -> Self {
        Self {
            decisions: HashMap::new(),
            sessions: HashMap::new(),
            caches: HashMap::new(),
            in_flight: HashMap::new(),
        }
    }

    pub fn decision_for(&self, alias: &str) -> Option<&RouteDecision> {
        self.decisions.get(alias)
    }

    pub fn decision_count(&self) -> usize {
        self.decisions.len()
    }

    pub fn session_affinity_count(&self) -> usize {
        self.sessions.len()
    }

    pub fn cache_affinity_count(&self) -> usize {
        self.caches.len()
    }

    pub fn in_flight_key_count(&self) -> usize {
        self.in_flight.len()
    }

    pub fn in_flight_count(&self, account_id: i64, model: &str) -> u32 {
        self.in_flight
            .get(&InFlightKey { account_id, model_hash: model_hash(model) })
            .copied()
            .unwrap_or(0)
    }

    fn acquire_inflight_key(&mut self, key: InFlightKey) -> bool {
        if let Some(count) = self.in_flight.get_mut(&key) {
            *count = count.saturating_add(1);
            return true;
        }
        if self.in_flight.len() >= MAX_INFLIGHT_KEYS {
            return false;
        }
        self.in_flight.insert(key, 1);
        true
    }

    fn release_inflight_key(&mut self, key: InFlightKey) {
        let Some(count) = self.in_flight.get_mut(&key) else {
            return;
        };
        if *count <= 1 {
            self.in_flight.remove(&key);
        } else {
            *count -= 1;
        }
    }

    /// Remove the latest decision and affinity state for one route. Called when
    /// an alias/aggregate is saved, rebound, renamed or deleted.
    pub fn invalidate_alias(&mut self, alias: &str) {
        self.decisions.remove(alias);
        self.sessions.retain(|(a, _), _| a != alias);
        self.caches.retain(|(a, _), _| a != alias);
    }

    /// Remove all decisions and affinity hints (account/config-wide changes).
    pub fn invalidate_all(&mut self) {
        self.decisions.clear();
        self.sessions.clear();
        self.caches.clear();
        self.in_flight.clear();
    }

    fn store_decision(&mut self, alias: &str, decision: RouteDecision) {
        if !self.decisions.contains_key(alias) && self.decisions.len() >= MAX_DECISION_ROUTES {
            let oldest = self
                .decisions
                .iter()
                .min_by(|a, b| {
                    a.1.observed_at
                        .cmp(&b.1.observed_at)
                        .then_with(|| a.0.cmp(b.0))
                })
                .map(|(k, _)| k.clone());
            if let Some(key) = oldest {
                self.decisions.remove(&key);
            }
        }
        self.decisions.insert(alias.to_string(), decision);
    }

    fn prune_affinity(map: &mut HashMap<AffinityKey, AffinityRecord>, now: Instant) {
        map.retain(|_, r| now.saturating_duration_since(r.last_used) <= AFFINITY_TTL);
        while map.len() >= MAX_AFFINITY_ENTRIES {
            let oldest = map
                .iter()
                .min_by(|a, b| {
                    a.1.last_used
                        .cmp(&b.1.last_used)
                        .then_with(|| a.0.cmp(&b.0))
                })
                .map(|(k, _)| k.clone());
            match oldest {
                Some(key) => {
                    map.remove(&key);
                }
                None => break,
            }
        }
    }

    fn record_affinity(
        map: &mut HashMap<AffinityKey, AffinityRecord>,
        key: Option<AffinityKey>,
        record: AffinityRecord,
        now: Instant,
    ) {
        let Some(key) = key else { return };
        Self::prune_affinity(map, now);
        map.insert(key, record);
    }

    fn lookup_affinity<'a>(
        map: &'a HashMap<AffinityKey, AffinityRecord>,
        key: Option<&AffinityKey>,
        now: Instant,
    ) -> Option<&'a AffinityRecord> {
        let key = key?;
        map.get(key)
            .filter(|r| now.saturating_duration_since(r.last_used) <= AFFINITY_TTL)
    }

    /// Compute and record the bounded route decision. `live_target` is only
    /// populated in live mode when the existing adaptive split triggered and a
    /// smart backup was chosen among eligible downstream candidates.
    pub fn plan(&mut self, input: RoutePlanInput<'_>) -> RoutePlan {
        let len = input.candidates.len();
        let active = input.active;
        let active_index = (len > 0 && active < len).then_some(active);

        let mut order: Vec<usize> = Vec::new();
        if len > 0 && active < len {
            if input.locked {
                order.push(active);
            } else {
                order.extend(active..len);
            }
        }

        let session_key = input
            .hints
            .session
            .map(|h| (input.alias.to_string(), h));
        let cache_key = input.hints.cache.map(|h| (input.alias.to_string(), h));

        let smart_target = if input.locked
            || !input.spill_triggered
            || len == 0
            || active + 1 >= len
        {
            None
        } else {
            let session_record = Self::lookup_affinity(&self.sessions, session_key.as_ref(), input.now);
            let cache_record = Self::lookup_affinity(&self.caches, cache_key.as_ref(), input.now);
            let mut best: Option<(usize, f64)> = None;
            for i in (active + 1..len).take(MAX_EVALUATED_CANDIDATES) {
                let candidate = &input.candidates[i];
                let signals = input.signals.get(i).copied().unwrap_or_default();
                if candidate.stale_source
                    || !signals.availability.protocol_ok
                    || signals.availability.cooling_down
                    || signals.history.last_status == Some(false)
                    || (signals.history.attempts > 0 && signals.history.successes == 0)
                    || !signals.performance.has_any()
                {
                    continue;
                }
                let mh = model_hash(candidate.model);
                let session_match = session_record
                    .map(|r| {
                        r.candidate == i
                            && r.account_id == candidate.account_id
                            && r.model_hash == mh
                    })
                    .unwrap_or(false);
                let cache_match = cache_record
                    .map(|r| {
                        r.candidate == i
                            && r.account_id == candidate.account_id
                            && r.model_hash == mh
                    })
                    .unwrap_or(false);
                let inflight = self
                    .in_flight
                    .get(&InFlightKey { account_id: candidate.account_id, model_hash: mh })
                    .copied()
                    .unwrap_or(0);
                let score = candidate_score(
                    signals.performance,
                    signals.history,
                    inflight,
                    session_match,
                    cache_match,
                    input.hints.seed,
                    i,
                    candidate.account_id,
                );
                if best.map(|(_, b)| score < b).unwrap_or(true) {
                    best = Some((i, score));
                }
            }
            best.map(|(i, _)| i)
        };

        let original_target = if !input.locked && input.spill_triggered {
            input
                .original_target
                .filter(|&t| t > active && t < len)
        } else {
            None
        };
        if let Some(target) = original_target {
            order.retain(|&x| x != target);
            order.insert(0, target);
        }

        let first_eligible = |order: &[usize]| {
            order.iter().copied().find(|&i| {
                let Some(candidate) = input.candidates.get(i) else {
                    return false;
                };
                let signals = input.signals.get(i).copied().unwrap_or_default();
                !candidate.stale_source
                    && signals.availability.protocol_ok
                    && !signals.availability.cooling_down
            })
        };
        let original_plan_target = first_eligible(&order);

        // Keep the counters on the existing bounded decision entry, so eviction
        // and configuration invalidation cannot leave orphaned statistics.
        let mut shadow_stats = self.decision_for(input.alias).and_then(|d| d.shadow_stats);
        let mut gate = None;
        let mut estimated_gain_ms = None;
        if let Some(original) = original_target.filter(|_| input.strategy == RouteStrategy::Adaptive) {
            let (result, gain) = compare_backup(input.signals, original, smart_target);
            gate = Some(result);
            estimated_gain_ms = gain;
            if input.mode == SmartRouteMode::Shadow {
                let stats = shadow_stats.get_or_insert_with(ShadowStats::default);
                stats.spills += 1;
                stats.compared += u64::from(gain.is_some());
                stats.different += u64::from(smart_target.is_some_and(|i| i != original));
                if result == SwitchGate::Qualified {
                    stats.qualified += 1;
                    stats.estimated_saved_ms = stats.estimated_saved_ms
                        .saturating_add(gain.unwrap_or_default().round() as u64);
                }
                // Sample cumulative counters only on real spills, never on ordinary requests.
                if stats.spills.is_power_of_two() || stats.spills % 100 == 0 {
                    tracing::info!(route = input.alias, spills = stats.spills,
                        compared = stats.compared, different = stats.different,
                        qualified = stats.qualified, estimated_saved_ms = stats.estimated_saved_ms,
                        "smart routing shadow totals");
                }
            }
        }
        let live_target = smart_target.filter(|_| input.mode == SmartRouteMode::Live
            && gate == Some(SwitchGate::Qualified));
        if let Some(target) = live_target {
            order.retain(|&x| x != target);
            order.insert(0, target);
        }
        let planned_target = first_eligible(&order);
        let shadow_target = if input.mode == SmartRouteMode::Shadow {
            smart_target
        } else {
            None
        };
        // Shadow mode exposes the observation-only recommendation as the UI
        // selection while `planned_index` preserves the unchanged dispatch
        // target. Live mode's selection is its planned dispatch target.
        let selected_index = match input.mode {
            SmartRouteMode::Shadow => shadow_target,
            SmartRouteMode::Live => planned_target,
        };

        let reason = if planned_target.is_none() {
            RouteDecisionReason::Unavailable
        } else if input.spill_triggered {
            if smart_target.is_some() {
                RouteDecisionReason::Spill
            } else {
                RouteDecisionReason::NoSample
            }
        } else if input.recovery && planned_target == active_index {
            RouteDecisionReason::Recovery
        } else if planned_target != active_index {
            RouteDecisionReason::Failover
        } else {
            RouteDecisionReason::Primary
        };

        let mut reason_text = reason_text(reason, input.mode, input.locked, input.strategy, smart_target);
        if let (SmartRouteMode::Shadow, false, Some(target)) =
            (input.mode, reason == RouteDecisionReason::Spill, smart_target)
        {
            reason_text.push_str(&format!("；影子建议备用候选 #{target}（仅观察，不改派发）"));
        }

        let mut display_indices: Vec<usize> = (0..len.min(MAX_DECISION_CANDIDATES)).collect();
        if let Some(sel) = selected_index {
            if sel < len && !display_indices.contains(&sel) {
                if display_indices.len() >= MAX_DECISION_CANDIDATES {
                    display_indices.pop();
                }
                display_indices.push(sel);
                display_indices.sort_unstable();
            }
        }

        let mut rendered_candidates = Vec::with_capacity(display_indices.len());
        let mut selected_signals = None;
        for i in display_indices {
            let Some(candidate) = input.candidates.get(i) else {
                continue;
            };
            let signals = input.signals.get(i).copied().unwrap_or_default();
            let missing = missing_keys(&signals.performance, &signals.history);
            if selected_index == Some(i) {
                selected_signals = Some((signals.performance, missing.clone()));
            }
            rendered_candidates.push(RouteDecisionCandidate {
                index: i,
                account_id: Some(candidate.account_id),
                account_alias: candidate.account_alias.map(ToOwned::to_owned),
                model: candidate.model.to_string(),
                shadow: (input.mode == SmartRouteMode::Shadow
                    && smart_target == Some(i))
                .then_some(true),
                selected: selected_index == Some(i),
                metrics: Some(RouteCandidateMetrics {
                    ttft_ms: signals.performance.ttft_ms,
                    tokens_per_sec: signals.performance.tokens_per_sec,
                    success_rate: signals.history.success_rate,
                    samples: Some(signals.performance.samples),
                }),
                missing_samples: missing,
            });
        }

        let (samples, missing_samples) = match selected_signals {
            Some((perf, missing)) => (Some(perf.samples), missing),
            None => (None, Vec::new()),
        };

        let decision = RouteDecision {
            shadow_stats, gate, original_index: original_target, estimated_gain_ms,
            alias: input.alias.to_string(),
            strategy: input.strategy,
            mode: input.mode,
            reason,
            reason_text,
            active_index,
            selected_index,
            planned_index: planned_target,
            candidates: rendered_candidates,
            samples,
            missing_samples,
            observed_at: input.observed_at,
        };

        if let Some(selected) = planned_target {
            if let Some(candidate) = input.candidates.get(selected) {
                let record = AffinityRecord {
                    candidate: selected,
                    account_id: candidate.account_id,
                    model_hash: model_hash(candidate.model),
                    last_used: input.now,
                };
                Self::record_affinity(&mut self.sessions, session_key, record, input.now);
                Self::record_affinity(&mut self.caches, cache_key, record, input.now);
            }
        }

        self.store_decision(input.alias, decision.clone());

        RoutePlan {
            decision,
            smart_target,
            shadow_target,
            live_target,
            original_plan_target,
            planned_target,
            selected_index,
        }
    }
}

fn reason_text(
    reason: RouteDecisionReason,
    mode: SmartRouteMode,
    locked: bool,
    strategy: RouteStrategy,
    smart_target: Option<usize>,
) -> String {
    match reason {
        RouteDecisionReason::Primary if locked => "路由已锁定：仅按当前主候选计划".to_string(),
        RouteDecisionReason::Primary => {
            if matches!(strategy, RouteStrategy::Adaptive) {
                "主候选健康，按主候选计划".to_string()
            } else {
                "按当前主候选计划".to_string()
            }
        }
        RouteDecisionReason::Spill if mode == SmartRouteMode::Shadow => {
            "原自适应分流已触发；影子智能建议在合格备用候选中选择（未改变实际派发）".to_string()
        }
        RouteDecisionReason::Spill => {
            "原自适应分流已触发；仅在满足样本和收益门槛时切换备用候选".to_string()
        }
        RouteDecisionReason::Failover => {
            "靠前候选不可用，计划故障转移到后续合格候选".to_string()
        }
        RouteDecisionReason::Recovery => {
            "主候选已从降级恢复，按主候选计划".to_string()
        }
        RouteDecisionReason::Unavailable => {
            "没有可计划的候选（失效、冷却、协议不支持或锁定）".to_string()
        }
        RouteDecisionReason::NoSample => {
            if let Some(target) = smart_target {
                format!("原自适应分流已触发；智能候选 #{target} 无可用覆盖，回退原分流计划")
            } else {
                "原自适应分流已触发，但合格备用候选缺少新鲜性能样本".to_string()
            }
        }
    }
}

fn missing_keys(performance: &PerfFreshView, history: &CandidateHistory) -> Vec<String> {
    let mut missing = Vec::new();
    if performance.ttft_ms.is_none() {
        missing.push("ttft_ms".to_string());
    }
    if performance.tokens_per_sec.is_none() {
        missing.push("tokens_per_sec".to_string());
    }
    if history.success_rate.is_none() {
        missing.push("success_rate".to_string());
    }
    missing
}

fn candidate_score(
    performance: PerfFreshView,
    history: CandidateHistory,
    in_flight: u32,
    session_match: bool,
    cache_match: bool,
    seed: u64,
    candidate_index: usize,
    account_id: i64,
) -> f64 {
    let ttft = performance
        .ttft_ms
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(DEFAULT_TTFT_MS);
    let decode = performance
        .tokens_per_sec
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|tps| OUTPUT_TOKENS_ESTIMATE / tps * 1000.0)
        .unwrap_or(DEFAULT_DECODE_MS);
    let mut cost = ttft + decode;

    let success_rate = history
        .success_rate
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(0.0, 1.0))
        .unwrap_or(1.0);
    cost *= 1.0 + (1.0 - success_rate) * SUCCESS_PENALTY_SCALE;

    let inflight_mult = 1.0 + (in_flight.min(8) as f64) * INFLIGHT_PENALTY_STEP;
    cost *= inflight_mult;

    let mut bonus = 0.0;
    if session_match {
        bonus += SESSION_BONUS;
    }
    if cache_match {
        bonus += CACHE_BONUS;
    }
    cost *= 1.0 - bonus.min(0.30);

    let jitter_input = seed
        ^ ((candidate_index as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15))
        ^ ((account_id as u64).wrapping_mul(0xD1B5_4A32_D192_ED03));
    let jitter = (mix64(jitter_input) as f64 / u64::MAX as f64) * JITTER_FRACTION;
    cost * (1.0 + jitter)
}

static GLOBAL: LazyLock<Arc<Mutex<SmartRouteRegistry>>> =
    LazyLock::new(|| Arc::new(Mutex::new(SmartRouteRegistry::new())));

pub fn global_registry() -> &'static Arc<Mutex<SmartRouteRegistry>> {
    &GLOBAL
}

/// Latest decision per route (bounded by `MAX_DECISION_ROUTES`), sorted by
/// alias for deterministic API output.
pub fn snapshot_decisions() -> Vec<RouteDecision> {
    let registry = GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut out: Vec<RouteDecision> = registry.decisions.values().cloned().collect();
    out.sort_by(|a, b| a.alias.cmp(&b.alias));
    out
}

pub fn invalidate_alias(alias: &str) {
    let mut registry = GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
    registry.invalidate_alias(alias);
}

pub fn invalidate_all() {
    let mut registry = GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
    registry.invalidate_all();
}

/// RAII in-flight guard. Tracks bounded per-(account, model) concurrency while
/// a provider request is awaiting headers/streaming, without retaining any
/// request content.
#[derive(Debug)]
pub struct InFlightGuard {
    registry: Arc<Mutex<SmartRouteRegistry>>,
    key: InFlightKey,
    armed: bool,
}

impl InFlightGuard {
    pub fn acquire(
        registry: Arc<Mutex<SmartRouteRegistry>>,
        account_id: i64,
        model: &str,
    ) -> Self {
        let key = InFlightKey { account_id, model_hash: model_hash(model) };
        let armed = {
            let mut state = registry.lock().unwrap_or_else(|e| e.into_inner());
            state.acquire_inflight_key(key)
        };
        Self { registry, key, armed }
    }

    pub fn is_tracked(&self) -> bool {
        self.armed
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut state = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        state.release_inflight_key(self.key);
    }
}

pub fn begin_in_flight(account_id: i64, model: &str) -> InFlightGuard {
    InFlightGuard::acquire(GLOBAL.clone(), account_id, model)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(account_id: i64, model: &str) -> RouteCandidate<'_> {
        RouteCandidate {
            account_id,
            account_alias: Some("acc"),
            model,
            stale_source: false,
        }
    }

    fn perf(ttft: f64, tps: f64) -> PerfFreshView {
        PerfFreshView { ttft_ms: Some(ttft), tokens_per_sec: Some(tps), complete_samples: 5, samples: 5 }
    }

    fn healthy_signals(ttft: f64, tps: f64) -> CandidateSignals {
        CandidateSignals {
            performance: perf(ttft, tps),
            history: CandidateHistory {
                last_status: Some(true),
                attempts: 5,
                successes: 5,
                success_rate: Some(1.0),
            },
            availability: CandidateAvailability::default(),
        }
    }

    #[test]
    fn env_mode_is_shadow_by_default_and_live_only_on_explicit_values() {
        assert_eq!(mode_from_value(None), SmartRouteMode::Shadow);
        for raw in ["", "shadow", "0", "false", "off", "no", "anything"] {
            assert_eq!(mode_from_value(Some(raw)), SmartRouteMode::Shadow, "{raw}");
        }
        for raw in ["live", "LIVE", " 1 ", "true", "true", "on"] {
            assert_eq!(mode_from_value(Some(raw)), SmartRouteMode::Live, "{raw}");
        }
    }

    #[test]
    fn shadow_never_overrides_and_exposes_observation_only_suggestion() {
        let mut registry = SmartRouteRegistry::new();
        let candidates = [candidate(1, "m0"), candidate(2, "m1"), candidate(3, "m2")];
        let signals = [
            healthy_signals(200.0, 100.0),
            healthy_signals(300.0, 90.0),
            healthy_signals(100.0, 200.0),
        ];
        let plan = registry.plan(RoutePlanInput {
            alias: "a",
            strategy: RouteStrategy::Adaptive,
            mode: SmartRouteMode::Shadow,
            active: 0,
            locked: false,
            recovery: false,
            spill_triggered: true,
            original_target: Some(1),
            candidates: &candidates,
            signals: &signals,
            hints: RequestHints::none(),
            observed_at: 10,
            now: Instant::now(),
        });
        assert_eq!(plan.live_target, None, "shadow must not change dispatch");
        assert_eq!(plan.smart_target, Some(2));
        assert_eq!(plan.shadow_target, Some(2));
        assert_eq!(plan.original_plan_target, Some(1));
        assert_eq!(plan.planned_target, Some(1), "actual plan stays original spill target");
        assert_ne!(plan.original_plan_target, plan.shadow_target, "test covers divergent suggestion");
        assert_eq!(plan.decision.selected_index, Some(2), "shadow selection is the suggestion");
        assert_eq!(plan.decision.planned_index, Some(1), "planned index exposes original dispatch target");
        assert_eq!(plan.decision.mode, SmartRouteMode::Shadow);
        assert_eq!(plan.decision.reason, RouteDecisionReason::Spill);
        let shadow: Vec<_> = plan
            .decision
            .candidates
            .iter()
            .filter(|c| c.shadow == Some(true))
            .collect();
        assert_eq!(shadow.len(), 1);
        assert_eq!(shadow[0].index, 2);
        assert!(shadow[0].selected);
        assert!(plan.decision.candidates.iter().all(|c| !c.selected || c.index == 2));
    }

    #[test]
    fn gain_gate_requires_absolute_savings_and_samples_on_both_sides() {
        let mut signals = [healthy_signals(500., 1024.), healthy_signals(300., 1024.)];
        assert_eq!(compare_backup(&signals, 0, Some(1)), (SwitchGate::LowGain, Some(200.)));
        signals[1].performance.ttft_ms = Some(250.);
        assert_eq!(compare_backup(&signals, 0, Some(1)), (SwitchGate::Qualified, Some(250.)));
        assert_eq!(compare_backup(&signals, 0, Some(0)), (SwitchGate::SameTarget, Some(0.)));
        signals[0].performance.complete_samples = 4;
        assert_eq!(compare_backup(&signals, 0, Some(1)), (SwitchGate::InsufficientSamples, None));
    }

    #[test]
    fn replay_shadow_then_live_with_sample_and_gain_gates() {
        let mut registry = SmartRouteRegistry::new();
        let candidates = [candidate(1, "main"), candidate(2, "backup"), candidate(3, "fast")];
        let mut replay = |alias: &str, mode, n, gain, spill: bool| {
            let mut signals = [healthy_signals(300., 30.), healthy_signals(2500., 1024.),
                               healthy_signals(2500. - gain, 1024.)];
            signals[2].performance.complete_samples = n;
            registry.plan(RoutePlanInput {
                alias, strategy: RouteStrategy::Adaptive, mode, active: 0, locked: false,
                recovery: false, spill_triggered: spill, original_target: spill.then_some(1),
                candidates: &candidates, signals: &signals, hints: RequestHints::none(),
                observed_at: 1, now: Instant::now(),
            })
        };
        use SmartRouteMode::{Shadow, Live};
        for (n, gain) in [(4, 1200.), (5, 280.), (5, 300.)] {
            assert_eq!(replay("a", Shadow, n, gain, true).planned_target, Some(1));
        }
        assert_eq!(replay("b", Shadow, 5, 300., true).decision.shadow_stats.unwrap().spills, 1);
        let stats = replay("a", Shadow, 5, 300., false).decision.shadow_stats.unwrap();
        assert_eq!((stats.spills, stats.compared, stats.different, stats.qualified, stats.estimated_saved_ms),
                   (3, 2, 3, 1, 300));
        assert_eq!(replay("a", Live, 4, 1200., true).live_target, None);
        assert_eq!(replay("a", Live, 5, 280., true).live_target, None);
        let live = replay("a", Live, 5, 300., true);
        assert_eq!(live.live_target, Some(2));
        assert_eq!(live.decision.shadow_stats, Some(stats));
        registry.invalidate_alias("a");
        assert!(registry.decision_for("a").is_none());
    }

    #[test]
    fn live_applies_only_when_spill_triggered() {
        let candidates = [candidate(1, "m0"), candidate(2, "m1"), candidate(3, "m2")];
        let signals = [
            healthy_signals(200.0, 100.0),
            healthy_signals(300.0, 90.0),
            healthy_signals(100.0, 200.0),
        ];
        let mut registry = SmartRouteRegistry::new();
        let no_spill = registry.plan(RoutePlanInput {
            alias: "a",
            strategy: RouteStrategy::Adaptive,
            mode: SmartRouteMode::Live,
            active: 0,
            locked: false,
            recovery: false,
            spill_triggered: false,
            original_target: None,
            candidates: &candidates,
            signals: &signals,
            hints: RequestHints::none(),
            observed_at: 1,
            now: Instant::now(),
        });
        assert_eq!(no_spill.live_target, None);
        assert_eq!(no_spill.decision.selected_index, Some(0));
        assert_eq!(no_spill.decision.reason, RouteDecisionReason::Primary);

        let spill = registry.plan(RoutePlanInput {
            alias: "a",
            strategy: RouteStrategy::Adaptive,
            mode: SmartRouteMode::Live,
            active: 0,
            locked: false,
            recovery: false,
            spill_triggered: true,
            original_target: Some(1),
            candidates: &candidates,
            signals: &signals,
            hints: RequestHints::none(),
            observed_at: 2,
            now: Instant::now(),
        });
        assert_eq!(spill.live_target, Some(2));
        assert_eq!(spill.original_plan_target, Some(1));
        assert_eq!(spill.planned_target, Some(2));
        assert_eq!(spill.decision.selected_index, Some(2));
        assert_eq!(spill.decision.planned_index, Some(2));
        assert_eq!(spill.decision.reason, RouteDecisionReason::Spill);
        assert!(spill.decision.candidates.iter().all(|c| !c.selected || c.index == 2));
    }

    #[test]
    fn live_is_disabled_when_locked_and_never_mutates_active() {
        let candidates = [candidate(1, "m0"), candidate(2, "m1"), candidate(3, "m2")];
        let signals = [
            healthy_signals(400.0, 50.0),
            healthy_signals(300.0, 90.0),
            healthy_signals(100.0, 200.0),
        ];
        let mut registry = SmartRouteRegistry::new();
        let plan = registry.plan(RoutePlanInput {
            alias: "a",
            strategy: RouteStrategy::Adaptive,
            mode: SmartRouteMode::Live,
            active: 0,
            locked: true,
            recovery: false,
            spill_triggered: true,
            original_target: Some(2),
            candidates: &candidates,
            signals: &signals,
            hints: RequestHints::none(),
            observed_at: 3,
            now: Instant::now(),
        });
        assert_eq!(plan.live_target, None);
        assert_eq!(plan.smart_target, None);
        assert_eq!(plan.decision.selected_index, Some(0));
        assert_eq!(plan.decision.active_index, Some(0));
    }

    #[test]
    fn stale_failed_cooling_and_protocol_rejected_candidates_are_excluded() {
        let stale = RouteCandidate { stale_source: true, ..candidate(2, "m1") };
        let candidates = [
            candidate(1, "m0"),
            stale,
            candidate(3, "m2"),
            candidate(4, "m3"),
            candidate(5, "m4"),
            candidate(6, "m5"),
        ];
        let signals = [
            healthy_signals(500.0, 40.0),
            healthy_signals(1.0, 10_000.0),
            CandidateSignals {
                performance: perf(1.0, 10_000.0),
                history: CandidateHistory {
                    last_status: Some(false),
                    attempts: 4,
                    successes: 0,
                    success_rate: Some(0.0),
                },
                availability: CandidateAvailability::default(),
            },
            CandidateSignals {
                performance: perf(1.0, 10_000.0),
                history: CandidateHistory::default(),
                availability: CandidateAvailability { cooling_down: true, protocol_ok: true },
            },
            CandidateSignals {
                performance: perf(1.0, 10_000.0),
                history: CandidateHistory::default(),
                availability: CandidateAvailability { cooling_down: false, protocol_ok: false },
            },
            healthy_signals(250.0, 100.0),
        ];
        let mut registry = SmartRouteRegistry::new();
        let plan = registry.plan(RoutePlanInput {
            alias: "a",
            strategy: RouteStrategy::Adaptive,
            mode: SmartRouteMode::Live,
            active: 0,
            locked: false,
            recovery: false,
            spill_triggered: true,
            original_target: Some(1),
            candidates: &candidates,
            signals: &signals,
            hints: RequestHints::none(),
            observed_at: 4,
            now: Instant::now(),
        });
        assert_eq!(plan.smart_target, Some(5));
        // The stale original is ineligible; do not bypass normal failover
        // to chase a slower backup.
        assert_eq!(plan.decision.gate, Some(SwitchGate::LowGain));
        assert_eq!(plan.live_target, None);
        assert_eq!(plan.decision.selected_index, Some(0));
    }

    #[test]
    fn no_fresh_sample_reports_no_sample_and_keeps_original_plan() {
        let candidates = [candidate(1, "m0"), candidate(2, "m1"), candidate(3, "m2")];
        let signals = [
            healthy_signals(200.0, 100.0),
            CandidateSignals::default(),
            CandidateSignals {
                performance: PerfFreshView::default(),
                history: CandidateHistory {
                    last_status: Some(true),
                    attempts: 2,
                    successes: 2,
                    success_rate: Some(1.0),
                },
                availability: CandidateAvailability::default(),
            },
        ];
        let mut registry = SmartRouteRegistry::new();
        let plan = registry.plan(RoutePlanInput {
            alias: "a",
            strategy: RouteStrategy::Adaptive,
            mode: SmartRouteMode::Live,
            active: 0,
            locked: false,
            recovery: false,
            spill_triggered: true,
            original_target: Some(1),
            candidates: &candidates,
            signals: &signals,
            hints: RequestHints::none(),
            observed_at: 5,
            now: Instant::now(),
        });
        assert_eq!(plan.smart_target, None);
        assert_eq!(plan.live_target, None);
        assert_eq!(plan.decision.reason, RouteDecisionReason::NoSample);
        assert_eq!(plan.decision.selected_index, Some(1));
        assert!(plan.decision.missing_samples.contains(&"ttft_ms".to_string()));
        assert!(plan.decision.missing_samples.contains(&"tokens_per_sec".to_string()));
    }

    #[test]
    fn all_unavailable_route_has_unavailable_reason_and_no_selected() {
        let candidates = [candidate(1, "m0"), candidate(2, "m1")];
        let signals = [
            CandidateSignals {
                performance: perf(100.0, 100.0),
                history: CandidateHistory::default(),
                availability: CandidateAvailability { cooling_down: true, protocol_ok: true },
            },
            CandidateSignals {
                performance: perf(100.0, 100.0),
                history: CandidateHistory::default(),
                availability: CandidateAvailability { cooling_down: false, protocol_ok: false },
            },
        ];
        let mut registry = SmartRouteRegistry::new();
        let plan = registry.plan(RoutePlanInput {
            alias: "a",
            strategy: RouteStrategy::Fallback,
            mode: SmartRouteMode::Live,
            active: 0,
            locked: false,
            recovery: false,
            spill_triggered: false,
            original_target: None,
            candidates: &candidates,
            signals: &signals,
            hints: RequestHints::none(),
            observed_at: 6,
            now: Instant::now(),
        });
        assert_eq!(plan.decision.reason, RouteDecisionReason::Unavailable);
        assert_eq!(plan.decision.selected_index, None);
        assert_eq!(plan.decision.active_index, Some(0));
    }

    #[test]
    fn session_and_cache_affinity_favor_previous_candidate_within_staleness_bounds() {
        let candidates = [candidate(1, "m0"), candidate(2, "m1"), candidate(3, "m2")];
        // First establish affinity with a clear win, then test a near tie.
        let signals = [
            healthy_signals(500.0, 40.0),
            healthy_signals(245.0, 100.0),
            healthy_signals(240.0, 150.0),
        ];
        let hints = RequestHints::new(Some(77), Some(88), 9);
        let mut registry = SmartRouteRegistry::new();
        let first = registry.plan(RoutePlanInput {
            alias: "a",
            strategy: RouteStrategy::Adaptive,
            mode: SmartRouteMode::Live,
            active: 0,
            locked: false,
            recovery: false,
            spill_triggered: true,
            original_target: Some(1),
            candidates: &candidates,
            signals: &signals,
            hints,
            observed_at: 7,
            now: Instant::now(),
        });
        assert_eq!(first.smart_target, Some(2));
        assert_eq!(registry.session_affinity_count(), 1);
        assert_eq!(registry.cache_affinity_count(), 1);

        let now = Instant::now();
        let mut sticky_signals = signals;
        sticky_signals[2] = healthy_signals(265.0, 95.0);
        let second = registry.plan(RoutePlanInput {
            alias: "a",
            strategy: RouteStrategy::Adaptive,
            mode: SmartRouteMode::Live,
            active: 0,
            locked: false,
            recovery: false,
            spill_triggered: true,
            original_target: Some(1),
            candidates: &candidates,
            signals: &sticky_signals,
            hints,
            observed_at: 8,
            now: now + Duration::from_secs(1),
        });
        assert_eq!(second.smart_target, Some(2), "affinity sticks within a near tie");
        assert_eq!(second.decision.gate, Some(SwitchGate::LowGain));
        assert_eq!(second.decision.selected_index, Some(1), "affinity cannot override the gain gate");

        // Expired affinity no longer affects scoring.
        let expired = registry.plan(RoutePlanInput {
            alias: "a",
            strategy: RouteStrategy::Adaptive,
            mode: SmartRouteMode::Live,
            active: 0,
            locked: false,
            recovery: false,
            spill_triggered: true,
            original_target: Some(1),
            candidates: &candidates,
            signals: &sticky_signals,
            hints,
            observed_at: 9,
            now: now + AFFINITY_TTL + Duration::from_secs(2),
        });
        assert_eq!(expired.smart_target, Some(1), "without affinity candidate 1 is faster");
    }

    #[test]
    fn request_buckets_and_jitter_spread_near_ties_deterministically() {
        let candidates = [candidate(1, "m0"), candidate(2, "m1"), candidate(3, "m2")];
        let signals = [
            healthy_signals(200.0, 100.0),
            healthy_signals(200.5, 99.9),
            healthy_signals(200.8, 99.8),
        ];
        let make = |seed: u64| {
            let mut registry = SmartRouteRegistry::new();
            let plan = registry.plan(RoutePlanInput {
                alias: "a",
                strategy: RouteStrategy::Adaptive,
                mode: SmartRouteMode::Live,
                active: 0,
                locked: false,
                recovery: false,
                spill_triggered: true,
                original_target: Some(1),
                candidates: &candidates,
                signals: &signals,
                hints: RequestHints::new(None, None, seed),
                observed_at: 10,
                now: Instant::now(),
            });
            plan.smart_target.unwrap()
        };
        let first = make(123);
        let same = make(123);
        assert_eq!(first, same, "same request seed is deterministic");
        let mut picked = std::collections::BTreeSet::new();
        for seed in 0..64 {
            picked.insert(make(seed));
        }
        assert!(picked.len() > 1, "buckets should spread near-ties, got {picked:?}");
        assert_eq!(RequestHints::new(None, None, 5).bucket, RequestHints::new(None, None, 5).bucket);
    }

    #[test]
    fn concurrency_is_bounded_and_penalizes_in_flight_candidates() {
        let registry = Arc::new(Mutex::new(SmartRouteRegistry::new()));
        let mut guards = Vec::new();
        for _ in 0..4 {
            guards.push(InFlightGuard::acquire(registry.clone(), 2, "m1"));
        }
        assert_eq!(registry.lock().unwrap().in_flight_count(2, "m1"), 4);
        // In-flight pressure makes candidate 2 less attractive than its raw
        // metrics suggest.
        let candidates = [candidate(1, "m0"), candidate(2, "m1"), candidate(3, "m2")];
        let signals = [
            healthy_signals(500.0, 50.0),
            healthy_signals(300.0, 100.0),
            healthy_signals(360.0, 95.0),
        ];
        let plan = registry.lock().unwrap().plan(RoutePlanInput {
            alias: "a",
            strategy: RouteStrategy::Adaptive,
            mode: SmartRouteMode::Live,
            active: 0,
            locked: false,
            recovery: false,
            spill_triggered: true,
            original_target: Some(1),
            candidates: &candidates,
            signals: &signals,
            hints: RequestHints::none(),
            observed_at: 11,
            now: Instant::now(),
        });
        assert_eq!(plan.smart_target, Some(2));
        assert_eq!(registry.lock().unwrap().in_flight_count(2, "m1"), 4);
        guards.pop();
        assert_eq!(registry.lock().unwrap().in_flight_count(2, "m1"), 3);
        drop(guards);
        assert_eq!(registry.lock().unwrap().in_flight_count(2, "m1"), 0);
        assert_eq!(registry.lock().unwrap().in_flight_key_count(), 0);
    }

    #[test]
    fn all_state_bounds_hold_under_overflow() {
        let mut registry = SmartRouteRegistry::new();
        let candidates = [candidate(1, "m0"), candidate(2, "m1")];
        let signals = [healthy_signals(200.0, 100.0), healthy_signals(150.0, 120.0)];
        for i in 0..(MAX_DECISION_ROUTES + 32) {
            let alias = format!("alias-{i}");
            registry.plan(RoutePlanInput {
                alias: &alias,
                strategy: RouteStrategy::Fallback,
                mode: SmartRouteMode::Live,
                active: 0,
                locked: false,
                recovery: false,
                spill_triggered: true,
                original_target: Some(1),
                candidates: &candidates,
                signals: &signals,
                hints: RequestHints::new(Some(i as u64 + 1), Some(i as u64 + 1001), i as u64),
                observed_at: i as i64,
                now: Instant::now(),
            });
        }
        assert_eq!(registry.decision_count(), MAX_DECISION_ROUTES);
        assert!(registry.session_affinity_count() <= MAX_AFFINITY_ENTRIES);
        assert!(registry.cache_affinity_count() <= MAX_AFFINITY_ENTRIES);

        // Same alias with new session hashes cannot grow affinity beyond bound.
        for i in 0..(MAX_AFFINITY_ENTRIES + 50) {
            registry.plan(RoutePlanInput {
                alias: "single-alias",
                strategy: RouteStrategy::Fallback,
                mode: SmartRouteMode::Live,
                active: 0,
                locked: false,
                recovery: false,
                spill_triggered: true,
                original_target: Some(1),
                candidates: &candidates,
                signals: &signals,
                hints: RequestHints::new(Some(i as u64 + 1), Some(i as u64 + 5001), i as u64),
                observed_at: 1000 + i as i64,
                now: Instant::now(),
            });
        }
        assert!(registry.session_affinity_count() <= MAX_AFFINITY_ENTRIES);
        assert!(registry.cache_affinity_count() <= MAX_AFFINITY_ENTRIES);

        let guard_registry = Arc::new(Mutex::new(SmartRouteRegistry::new()));
        let mut guards = Vec::new();
        for i in 0..(MAX_INFLIGHT_KEYS + 25) {
            guards.push(InFlightGuard::acquire(
                guard_registry.clone(),
                1,
                &format!("model-{i}"),
            ));
        }
        let state = guard_registry.lock().unwrap();
        assert_eq!(state.in_flight_key_count(), MAX_INFLIGHT_KEYS);
    }

    #[test]
    fn decision_payload_is_capped_and_keeps_selected_candidate() {
        let mut registry = SmartRouteRegistry::new();
        let models: Vec<String> = (0..(MAX_DECISION_CANDIDATES + 12))
            .map(|i| format!("model-{i}"))
            .collect();
        let candidates: Vec<RouteCandidate<'_>> = models
            .iter()
            .enumerate()
            .map(|(i, m)| RouteCandidate {
                account_id: i as i64 + 1,
                account_alias: None,
                model: m,
                stale_source: false,
            })
            .collect();
        let mut signals = vec![healthy_signals(100.0, 100.0); candidates.len()];
        for signal in &mut signals[1..=MAX_EVALUATED_CANDIDATES] {
            signal.availability.protocol_ok = false;
        }
        let target = candidates.len() - 1;
        let plan = registry.plan(RoutePlanInput {
            alias: "a",
            strategy: RouteStrategy::Adaptive,
            mode: SmartRouteMode::Live,
            active: 0,
            locked: false,
            recovery: false,
            spill_triggered: true,
            original_target: Some(target),
            candidates: &candidates,
            signals: &signals,
            hints: RequestHints::none(),
            observed_at: 12,
            now: Instant::now(),
        });
        assert!(plan.live_target.is_none());
        assert!(plan.decision.candidates.len() <= MAX_DECISION_CANDIDATES);
        assert_eq!(plan.decision.selected_index, Some(target));
        assert_eq!(plan.decision.planned_index, Some(target));
        assert!(plan
            .decision
            .candidates
            .iter()
            .any(|c| c.index == target && c.selected));
    }

    #[test]
    fn invalidation_clears_old_decision_and_affinity() {
        let mut registry = SmartRouteRegistry::new();
        let candidates = [candidate(1, "m0"), candidate(2, "m1")];
        let signals = [healthy_signals(100.0, 100.0), healthy_signals(90.0, 100.0)];
        registry.plan(RoutePlanInput {
            alias: "a",
            strategy: RouteStrategy::Fallback,
            mode: SmartRouteMode::Live,
            active: 0,
            locked: false,
            recovery: false,
            spill_triggered: true,
            original_target: Some(1),
            candidates: &candidates,
            signals: &signals,
            hints: RequestHints::new(Some(4), Some(5), 6),
            observed_at: 13,
            now: Instant::now(),
        });
        registry.plan(RoutePlanInput {
            alias: "b",
            strategy: RouteStrategy::Fallback,
            mode: SmartRouteMode::Live,
            active: 0,
            locked: false,
            recovery: false,
            spill_triggered: false,
            original_target: None,
            candidates: &candidates,
            signals: &signals,
            hints: RequestHints::none(),
            observed_at: 14,
            now: Instant::now(),
        });
        assert!(registry.decision_for("a").is_some());
        assert!(registry.decision_for("b").is_some());
        registry.invalidate_alias("a");
        assert!(registry.decision_for("a").is_none());
        assert!(registry.decision_for("b").is_some());
        assert_eq!(registry.session_affinity_count(), 0);
        assert_eq!(registry.cache_affinity_count(), 0);
        registry.invalidate_all();
        assert_eq!(registry.decision_count(), 0);
        assert!(registry.decision_for("b").is_none());
    }

    #[test]
    fn reason_text_and_serialization_contain_no_raw_request_content() {
        let mut registry = SmartRouteRegistry::new();
        let candidates = [candidate(1, "m0"), candidate(2, "m1")];
        let signals = [healthy_signals(100.0, 100.0), healthy_signals(90.0, 100.0)];
        let secret_session = 0xDEAD_BEEF_u64;
        let secret_cache = 0xCAFE_BABE_u64;
        let plan = registry.plan(RoutePlanInput {
            alias: "a",
            strategy: RouteStrategy::Adaptive,
            mode: SmartRouteMode::Live,
            active: 0,
            locked: false,
            recovery: false,
            spill_triggered: true,
            original_target: Some(1),
            candidates: &candidates,
            signals: &signals,
            hints: RequestHints::new(Some(secret_session), Some(secret_cache), 42),
            observed_at: 15,
            now: Instant::now(),
        });
        let json = serde_json::to_string(&plan.decision).unwrap();
        assert!(!json.contains("raw prompt"));
        assert!(!json.contains(&secret_session.to_string()));
        assert!(!json.contains(&secret_cache.to_string()));
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["alias"], "a");
        assert_eq!(value["strategy"], "adaptive");
        assert_eq!(value["mode"], "live");
        assert_eq!(value["reason"], "spill");
        assert_eq!(value["selected_index"], 1);
        assert_eq!(value["planned_index"], 1);
        assert!(value["reason_text"].is_string());
        assert!(value["missing_samples"].is_array());
        assert_eq!(value["candidates"][0]["metrics"]["success_rate"], 1.0);
    }

    #[test]
    fn history_is_bounded_to_outcome_window() {
        use crate::aggregate::{AggregateRouter, OUTCOME_WINDOW};
        let mut router = AggregateRouter::default();
        for _ in 0..40 {
            router.note_candidate_failure("a", 1, 2);
        }
        router.note_candidate_success("a", 1, 2);
        let history = router.candidate_history("a", 2);
        assert_eq!(history[1].attempts as usize, OUTCOME_WINDOW);
        assert_eq!(history[1].successes, 1);
        assert!(history[1].success_rate.unwrap() < 0.1);
        assert_eq!(history[0].attempts, 0);
        assert_eq!(history[0].success_rate, None);
    }
}
