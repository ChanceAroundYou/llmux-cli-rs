//! Adaptive aggregate routing decisions with bounded, privacy-safe state.
//!
//! `adaptive_split=true` enables the full real-time planner (primary-node
//! soft circuit breaker, session cache stickiness, multi-backup scoring and
//! streaming first-frame escape). `LLMUX_SMART_ROUTING` only provides an
//! explicit `shadow`/`off` observation-only degradation; unset/live/1/true all
//! run live on adaptive routes.
//!
//! Privacy boundary: this module accepts only pre-hashed request hints and
//! numeric aggregates. It never stores prompt text, session IDs, cache keys,
//! response bodies, or any raw request/response content.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::adaptive::{
    self, AdaptiveCandidate, AdaptivePlan, AdaptiveReason, AdaptiveSignals, CircuitState,
    PrimaryCircuit, TrialToken,
};
use crate::aggregate::CandidateHistory;
use crate::perf::{NodeHealth, PerfFreshView};
use crate::session_affinity::SessionPinRecord;

pub use crate::session_affinity::hash_hint;

pub const SMART_ROUTING_ENV: &str = "LLMUX_SMART_ROUTING";

/// Hard caps for every per-process collection in the smart routing state.
pub const MAX_DECISION_ROUTES: usize = 256;
pub const MAX_DECISION_CANDIDATES: usize = 64;
pub const MAX_EVALUATED_CANDIDATES: usize = 16;
pub const MAX_AFFINITY_ENTRIES: usize = crate::session_affinity::MAX_AFFINITY_ENTRIES;
pub const MAX_INFLIGHT_KEYS: usize = 512;
pub const AFFINITY_TTL: Duration = Duration::from_secs(30 * 60);
pub const BUCKET_COUNT: u8 = 16;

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

/// Missing/unset defaults to Live; only explicit `off`/`shadow`/`0`/`false`
/// degrade observation-only.
pub fn mode_from_value(raw: Option<&str>) -> SmartRouteMode {
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("off") | Some("shadow") | Some("0") | Some("false") => SmartRouteMode::Shadow,
        _ => SmartRouteMode::Live,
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
    QuotaPreference,
    Primary,
    StickyBackup,
    CircuitOpen,
    ConcurrencyOverflow,
    HalfOpenTrial,
    FirstTokenEscape,
    Failover,
    Recovery,
    Unavailable,
}

impl RouteDecisionReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::QuotaPreference => "quota_preference",
            Self::Primary => "primary",
            Self::StickyBackup => "sticky_backup",
            Self::CircuitOpen => "circuit_open",
            Self::ConcurrencyOverflow => "concurrency_overflow",
            Self::HalfOpenTrial => "half_open_trial",
            Self::FirstTokenEscape => "first_token_escape",
            Self::Failover => "failover",
            Self::Recovery => "recovery",
            Self::Unavailable => "unavailable",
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

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateBlock { StaleSource, AccountOrProtocol, Cooldown, Unavailable }

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaSignal {
    #[default]
    Unknown,
    Remaining,
    AccountExhausted,
    ModelExhausted,
}

impl QuotaSignal {
    pub fn from_windows(balance: &serde_json::Value, model: &str, now_ms: i64) -> Self {
        let mut signal = Self::Unknown;
        for w in balance["windows"].as_array().into_iter().flatten() {
            // Display thresholds and rounded labels are not evidence of exhaustion.
            if let Some(reset) = w.get("resets_at") {
                if reset.as_i64().is_none_or(|t| t <= now_ms) { continue; }
            }
            let Some(pct) = w["remaining_percent"].as_f64().filter(|v| (0.0..=100.0).contains(v)) else { continue };
            let exhausted = match w["quota_scope"].as_str() {
                Some("account") => Self::AccountExhausted,
                Some("model") if w["quota_model"].as_str() == Some(model) => Self::ModelExhausted,
                Some("group") if w["quota_models"].as_array().is_some_and(|ids|
                    ids.iter().any(|id| id.as_str() == Some(model))) => Self::ModelExhausted,
                _ => continue,
            };
            if pct == 0.0 {
                if exhausted == Self::AccountExhausted { return exhausted; }
                signal = exhausted;
            } else if signal == Self::Unknown {
                signal = Self::Remaining;
            }
        }
        signal
    }

    fn exhausted(self) -> bool {
        matches!(self, Self::AccountExhausted | Self::ModelExhausted)
    }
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_by: Option<CandidateBlock>,
    #[serde(default)]
    pub quota: QuotaSignal,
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
pub enum SwitchGate {
    SameTarget,
    InsufficientSamples,
    LowGain,
    Qualified,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchStatus {
    #[default]
    Pending,
    Response,
    StreamStarted,
    StreamCompleted,
    StreamFailed,
    StreamTruncated,
    StreamCancelled,
    Failed,
    NotSent,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteDecision {
    #[serde(skip)]
    generation: u64,
    #[serde(default)]
    pub dispatch_status: DispatchStatus,
    #[serde(default)]
    pub actual_index: Option<usize>,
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
    /// Display selection: live planned dispatch target or shadow suggestion.
    pub selected_index: Option<usize>,
    /// Actual dispatch-plan target in the current mode (before upstream
    /// outcome). In shadow mode this is the unchanged original plan target.
    pub planned_index: Option<usize>,
    pub candidates: Vec<RouteDecisionCandidate>,
    pub samples: Option<u32>,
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
        Self {
            session: None,
            cache: None,
            bucket: 0,
            seed: 0,
        }
    }

    /// Build hints from already-hashed values. Hash `0` is treated as absent.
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
        Self {
            cooling_down: false,
            protocol_ok: true,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CandidateSignals {
    pub quota: QuotaSignal,
    /// Legacy fresh EWMA view retained for the stats/decision payload.
    pub performance: PerfFreshView,
    /// First-token/decode health view consumed by the adaptive planner.
    pub health: NodeHealth,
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
    /// True when the request downsteam is streaming (half-open trials and
    /// first-frame escape only apply to streaming).
    pub streaming: bool,
    /// True when `adaptive_split` is enabled for this aggregate route.
    pub adaptive_enabled: bool,
    pub est_prompt_tokens: u32,
    /// Session pin hit for this request's conversation key, if any.
    pub pin: Option<SessionPinRecord>,
    /// Whether the primary node has a warm prefix within 120s.
    pub primary_warm: bool,
    pub primary_inflight: u32,
    pub candidates: &'a [RouteCandidate<'a>],
    pub signals: &'a [CandidateSignals],
    pub hints: RequestHints,
    pub observed_at: i64,
    pub now: Instant,
    pub circuit: &'a mut PrimaryCircuit,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RoutePlan {
    pub decision: RouteDecision,
    /// Observation-only or live smart choice among downstream candidates.
    pub smart_target: Option<usize>,
    /// Shadow-mode suggestion (never applied to dispatch).
    pub shadow_target: Option<usize>,
    /// Live-mode override to apply when it differs from `active`.
    pub live_target: Option<usize>,
    /// Target before any smart override.
    pub original_plan_target: Option<usize>,
    /// Target the dispatch loop will actually start from in the current mode.
    pub planned_target: Option<usize>,
    /// Mode-aware display selection (`planned_target` live, `shadow_target` shadow).
    pub selected_index: Option<usize>,
    /// Actual candidate attempt order for dispatch.
    pub order: Vec<usize>,
    /// HalfOpen single-stream trial lease acquired by this plan, if any.
    pub trial: Option<TrialToken>,
    /// Primary node circuit state after planning.
    pub primary_state: CircuitState,
    /// Whether each candidate is potentially reachable (source exists,
    /// protocol supported, not cooling down) at plan time.
    pub candidate_usable: Vec<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct InFlightKey {
    account_id: i64,
    model_hash: u64,
}

const HISTORY_LIMIT: usize = 128;

#[derive(Clone, Debug, Serialize)]
pub struct DispatchRecord {
    #[serde(skip)]
    generation: u64,
    alias: String,
    observed_at: i64,
    mode: SmartRouteMode,
    reason: RouteDecisionReason,
    planned_index: Option<usize>,
    actual_index: Option<usize>,
    dispatch_status: DispatchStatus,
}

#[derive(Debug)]
pub struct SmartRouteRegistry {
    generation: u64,
    decisions: HashMap<String, RouteDecision>,
    history: std::collections::VecDeque<DispatchRecord>,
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
            generation: 0,
            decisions: HashMap::new(),
            history: Default::default(),
            in_flight: HashMap::new(),
        }
    }

    pub fn decision_for(&self, alias: &str) -> Option<&RouteDecision> {
        self.decisions.get(alias)
    }

    pub fn decision_count(&self) -> usize {
        self.decisions.len()
    }

    /// Legacy compatibility counters; affinity now lives in session_affinity.
    pub fn session_affinity_count(&self) -> usize {
        0
    }

    pub fn cache_affinity_count(&self) -> usize {
        0
    }

    pub fn in_flight_key_count(&self) -> usize {
        self.in_flight.len()
    }

    pub fn in_flight_count(&self, account_id: i64, model: &str) -> u32 {
        self.in_flight
            .get(&InFlightKey {
                account_id,
                model_hash: model_hash(model),
            })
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

    pub fn invalidate_alias(&mut self, alias: &str) {
        self.decisions.remove(alias);
        self.history.retain(|d| d.alias != alias);
        crate::session_affinity::global()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .invalidate_alias(alias);
    }

    pub fn invalidate_all(&mut self) {
        self.decisions.clear();
        self.history.clear();
        self.in_flight.clear();
        crate::session_affinity::global()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    // Two requests for one alias may start in the same millisecond and finish
    // out of order. Invalidation must not let a late result recreate a row.
    fn record_dispatch(&mut self, plan: &RouteDecision, status: DispatchStatus, index: Option<usize>, timeout: Option<(u64, u64)>) {
        if !matches!(status, DispatchStatus::Response | DispatchStatus::StreamStarted | DispatchStatus::Failed | DispatchStatus::NotSent) { return; }
        if let Some(row) = self.history.iter_mut().find(|r| r.generation == plan.generation) {
            if row.dispatch_status != DispatchStatus::Pending { return; }
            row.dispatch_status = status;
            row.actual_index = index;
            if timeout.is_some() { row.reason = RouteDecisionReason::FirstTokenEscape; }
        }
        let Some(d) = self.decisions.get_mut(&plan.alias) else { return };
        if d.generation != plan.generation || d.dispatch_status != DispatchStatus::Pending { return; }
        d.dispatch_status = status;
        d.actual_index = index;
        if let (Some(i), Some((elapsed, budget))) = (index, timeout) {
            d.reason = RouteDecisionReason::FirstTokenEscape;
            d.reason_text = format!("流式首帧超时：候选 #{} 等待 {:.1}s，预算 {:.1}s，已停止重放",
                i + 1, elapsed as f64 / 1000.0, budget as f64 / 1000.0);
        }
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
        if self.history.len() == HISTORY_LIMIT { self.history.pop_back(); }
        self.history.push_front(DispatchRecord {
            generation: decision.generation, alias: alias.to_string(), observed_at: decision.observed_at,
            mode: decision.mode, reason: decision.reason, planned_index: decision.planned_index,
            actual_index: None, dispatch_status: DispatchStatus::Pending,
        });
        self.decisions.insert(alias.to_string(), decision);
    }

    fn settle(&mut self, stream: &StreamDecision, status: DispatchStatus) {
        if !matches!(status, DispatchStatus::StreamCompleted | DispatchStatus::StreamFailed |
            DispatchStatus::StreamCancelled | DispatchStatus::StreamTruncated) { return; }
        if let Some(row) = self.history.iter_mut().find(|d| d.generation == stream.generation) {
            if row.dispatch_status == DispatchStatus::StreamStarted { row.dispatch_status = status; }
        }
        if let Some(d) = self.decisions.get_mut(&stream.alias) {
            if d.generation == stream.generation && d.dispatch_status == DispatchStatus::StreamStarted {
                d.dispatch_status = status;
            }
        }
    }

    fn blocked_by(candidate: &RouteCandidate<'_>, signals: CandidateSignals) -> Option<CandidateBlock> {
        if candidate.stale_source { return Some(CandidateBlock::StaleSource); }
        match (signals.availability.protocol_ok, signals.availability.cooling_down) {
            (true, false) => None,
            (true, true) => Some(CandidateBlock::Cooldown),
            (false, false) => Some(CandidateBlock::AccountOrProtocol),
            // Failed availability reads also set both flags. Don't infer a specific cause.
            (false, true) => Some(CandidateBlock::Unavailable),
        }
    }

    /// Compute and record the bounded route decision.
    pub fn plan(&mut self, input: RoutePlanInput<'_>) -> RoutePlan {
        let len = input.candidates.len();
        let active = input.active;
        let active_index = (len > 0 && active < len).then_some(active);

        let base_order: Vec<usize> = if len > 0 && active < len {
            if input.locked {
                vec![active]
            } else {
                (active..len).collect()
            }
        } else {
            Vec::new()
        };

        let use_adaptive = input.adaptive_enabled
            && input.strategy == RouteStrategy::Adaptive
            && !input.locked
            && len > 0
            && active < len
            && active + 1 < len;

        let mut adaptive_plan: Option<AdaptivePlan> = None;
        let mut quota_changed = false;
        if use_adaptive {
            let adaptive_candidates: Vec<AdaptiveCandidate<'_>> = input
                .candidates
                .iter()
                .map(|c| AdaptiveCandidate {
                    account_id: c.account_id,
                    model: c.model,
                    stale_source: c.stale_source,
                })
                .collect();
            let adaptive_signals: Vec<AdaptiveSignals> = input
                .signals
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    let c = input.candidates.get(i);
                    AdaptiveSignals {
                        health: s.health,
                        success_rate: s.history.success_rate.unwrap_or(1.0),
                        last_failed: s.history.last_status == Some(false),
                        protocol_ok: s.availability.protocol_ok,
                        cooling_down: s.availability.cooling_down,
                        inflight: c
                            .map(|c| self.in_flight_count(c.account_id, c.model))
                            .unwrap_or(0),
                    }
                })
                .collect();
            // Shadow observation must not consume the live HalfOpen trial lease
            // or otherwise mutate circuit state.
            let mut shadow_circuit;
            let circuit: &mut PrimaryCircuit = if input.mode == SmartRouteMode::Shadow {
                shadow_circuit = input.circuit.clone();
                &mut shadow_circuit
            } else {
                input.circuit
            };
            let mut plan = adaptive::plan_adaptive_order(adaptive::AdaptivePlanInput {
                alias: input.alias,
                active,
                candidates: &adaptive_candidates,
                signals: &adaptive_signals,
                streaming: input.streaming,
                est_prompt_tokens: input.est_prompt_tokens,
                pin: input.pin,
                primary_warm: input.primary_warm,
                primary_inflight: input.primary_inflight,
                request_seed: input.hints.seed(),
                now: input.now,
                circuit,
            });
            quota_changed = prefer_quota(&mut plan, &input);
            adaptive_plan = Some(plan);
        }

        let dispatch_order = match (adaptive_plan.as_mut(), input.mode) {
            (Some(plan), SmartRouteMode::Live) => std::mem::take(&mut plan.order),
            _ => base_order.clone(),
        };
        let original_plan_target = first_eligible(&base_order, &input);
        let planned_target = first_eligible(&dispatch_order, &input);
        let smart_target = adaptive_plan.as_ref().and_then(|p| p.planned_target);
        let shadow_target = if input.mode == SmartRouteMode::Shadow && use_adaptive {
            smart_target
        } else {
            None
        };
        let selected_index = match input.mode {
            SmartRouteMode::Shadow => shadow_target.or(planned_target),
            SmartRouteMode::Live => planned_target,
        };
        let live_target = if input.mode == SmartRouteMode::Live && use_adaptive {
            planned_target.filter(|&t| t != active)
        } else {
            None
        };

        let reason = if planned_target.is_none() && (adaptive_plan.is_none() || smart_target.is_none())
        {
            RouteDecisionReason::Unavailable
        } else if quota_changed {
            RouteDecisionReason::QuotaPreference
        } else if let Some(plan) = adaptive_plan.as_ref() {
            let mut reason = adaptive_reason(plan.reason);
            if input.mode == SmartRouteMode::Live {
                if reason == RouteDecisionReason::Primary && planned_target != Some(active) {
                    reason = RouteDecisionReason::Failover;
                } else if reason == RouteDecisionReason::Primary
                    && input.recovery
                    && planned_target == Some(active)
                {
                    reason = RouteDecisionReason::Recovery;
                } else if reason == RouteDecisionReason::HalfOpenTrial
                    && planned_target != Some(active)
                {
                    reason = RouteDecisionReason::Failover;
                }
            } else if reason == RouteDecisionReason::Primary && plan.planned_target.is_none() {
                reason = RouteDecisionReason::Unavailable;
            }
            reason
        } else if input.recovery && planned_target == active_index {
            RouteDecisionReason::Recovery
        } else if planned_target != active_index {
            RouteDecisionReason::Failover
        } else {
            RouteDecisionReason::Primary
        };
        let reason = if planned_target.is_none() && adaptive_plan.is_none() {
            RouteDecisionReason::Unavailable
        } else {
            reason
        };

        let reason_text = reason_text(reason, input.mode, input.locked, input.strategy);
        let trial = if input.mode == SmartRouteMode::Live {
            adaptive_plan.as_ref().and_then(|p| p.trial)
        } else {
            None
        };
        let primary_state = adaptive_plan
            .as_ref()
            .map(|p| p.primary_state)
            .unwrap_or_else(|| input.circuit.state_at(input.now));
        let candidate_usable: Vec<bool> = input
            .candidates
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let signals = input.signals.get(i).copied().unwrap_or_default();
                Self::blocked_by(c, signals).is_none()
            })
            .collect();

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
                shadow: (input.mode == SmartRouteMode::Shadow && shadow_target == Some(i))
                    .then_some(true),
                selected: selected_index == Some(i),
                blocked_by: Self::blocked_by(candidate, signals),
                quota: signals.quota,
                metrics: Some(RouteCandidateMetrics {
                    ttft_ms: signals.performance.ttft_ms.or(signals.health.fast_ttft),
                    tokens_per_sec: signals
                        .performance
                        .tokens_per_sec
                        .or(signals.health.fast_tps),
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

        self.generation = self.generation.wrapping_add(1);
        let decision = RouteDecision {
            generation: self.generation,
            dispatch_status: DispatchStatus::Pending,
            actual_index: None,
            shadow_stats: None,
            gate: None,
            original_index: original_plan_target,
            estimated_gain_ms: None,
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

        self.store_decision(input.alias, decision.clone());

        RoutePlan {
            decision,
            smart_target,
            shadow_target,
            live_target,
            original_plan_target,
            planned_target,
            selected_index,
            order: dispatch_order,
            trial,
            primary_state,
            candidate_usable,
        }
    }
}

fn adaptive_reason(reason: AdaptiveReason) -> RouteDecisionReason {
    match reason {
        AdaptiveReason::Primary => RouteDecisionReason::Primary,
        AdaptiveReason::StickyBackup => RouteDecisionReason::StickyBackup,
        AdaptiveReason::CircuitOpen => RouteDecisionReason::CircuitOpen,
        AdaptiveReason::ConcurrencyOverflow => RouteDecisionReason::ConcurrencyOverflow,
        AdaptiveReason::HalfOpenTrial => RouteDecisionReason::HalfOpenTrial,
        AdaptiveReason::Failover => RouteDecisionReason::Failover,
        AdaptiveReason::Recovery => RouteDecisionReason::Recovery,
        AdaptiveReason::Unavailable => RouteDecisionReason::Unavailable,
    }
}

// Keep circuit, overflow, sticky and trial precedence. Stable ordering retains
// performance ranking within each tier. Never remove a fallback candidate.
fn prefer_quota(plan: &mut AdaptivePlan, input: &RoutePlanInput<'_>) -> bool {
    let exhausted = |i: usize| input.signals.get(i).is_some_and(|s| s.quota.exhausted());
    if !plan.order.iter().copied().any(exhausted) { return false; }
    let n = plan.order.len();
    let range = match plan.reason {
        AdaptiveReason::Primary => 0..n,
        AdaptiveReason::HalfOpenTrial => 1..n,
        AdaptiveReason::StickyBackup => 1..n-1,
        AdaptiveReason::CircuitOpen | AdaptiveReason::ConcurrencyOverflow => 0..n-1,
        _ => return false,
    };
    let before = first_eligible(&plan.order, input);
    plan.order[range].sort_by_key(|&i| exhausted(i));
    let after = first_eligible(&plan.order, input);
    if before == after { return false; }
    plan.planned_target = after;
    true
}

fn first_eligible(order: &[usize], input: &RoutePlanInput<'_>) -> Option<usize> {
    order.iter().copied().find(|&i| {
        let Some(candidate) = input.candidates.get(i) else {
            return false;
        };
        let signals = input.signals.get(i).copied().unwrap_or_default();
        SmartRouteRegistry::blocked_by(candidate, signals).is_none()
    })
}

fn reason_text(
    reason: RouteDecisionReason,
    mode: SmartRouteMode,
    locked: bool,
    strategy: RouteStrategy,
) -> String {
    let base = match reason {
        RouteDecisionReason::QuotaPreference => "优先选择未确认耗尽的候选，额度耗尽的候选保留兜底",
        RouteDecisionReason::Primary if locked => "路由已锁定：仅按当前主候选计划",
        RouteDecisionReason::Primary => {
            if matches!(strategy, RouteStrategy::Adaptive) {
                "主候选健康，按主候选计划"
            } else {
                "按当前主候选计划"
            }
        }
        RouteDecisionReason::StickyBackup => {
            "命中会话缓存粘性：保持在已成交备份候选，避免跨节点冷重算"
        }
        RouteDecisionReason::CircuitOpen => {
            "主节点软断路冷却中：优先使用备用候选，主候选保留兜底"
        }
        RouteDecisionReason::ConcurrencyOverflow => {
            "主节点在途并发达到软上限：主动溢出到备用候选（未打开断路器）"
        }
        RouteDecisionReason::HalfOpenTrial => {
            "主节点冷却结束：本流式请求作为单并发试水，验证恢复"
        }
        RouteDecisionReason::FirstTokenEscape => {
            "流式首帧超时：已停止重放"
        }
        RouteDecisionReason::Failover => "靠前候选不可用，计划故障转移到后续合格候选",
        RouteDecisionReason::Recovery => "主候选已恢复，按主候选计划",
        RouteDecisionReason::Unavailable => {
            "没有可计划的候选（失效、冷却、协议不支持或锁定）"
        }
    };
    if mode == SmartRouteMode::Shadow {
        format!("{base}；影子模式：仅供观察，不改派发")
    } else {
        base.to_string()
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

pub fn snapshot_history() -> Vec<DispatchRecord> {
    GLOBAL.lock().unwrap_or_else(|e| e.into_inner()).history.iter().cloned().collect()
}

#[derive(Clone)]
pub struct StreamDecision { alias: String, generation: u64 }

impl StreamDecision {
    pub fn finish(&self, status: DispatchStatus) {
        GLOBAL.lock().unwrap_or_else(|e| e.into_inner()).settle(self, status);
    }
}

impl RouteDecision {
    pub fn start_stream(&self, index: usize) -> StreamDecision {
        self.record_dispatch(DispatchStatus::StreamStarted, Some(index));
        StreamDecision { alias: self.alias.clone(), generation: self.generation }
    }

    pub fn record_dispatch(&self, status: DispatchStatus, index: Option<usize>) {
        GLOBAL.lock().unwrap_or_else(|e| e.into_inner()).record_dispatch(self, status, index, None);
    }

    pub fn first_frame_timeout(&self, index: usize, elapsed_ms: u64, budget_ms: u64) {
        GLOBAL.lock().unwrap_or_else(|e| e.into_inner()).record_dispatch(
            self, DispatchStatus::Failed, Some(index), Some((elapsed_ms, budget_ms)));
    }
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
        let key = InFlightKey {
            account_id,
            model_hash: model_hash(model),
        };
        let armed = {
            let mut state = registry.lock().unwrap_or_else(|e| e.into_inner());
            state.acquire_inflight_key(key)
        };
        Self {
            registry,
            key,
            armed,
        }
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
    use crate::session_affinity::SessionPinRecord;

    fn candidates<'a>() -> Vec<RouteCandidate<'a>> {
        vec![
            RouteCandidate {
                account_id: 1,
                account_alias: Some("primary"),
                model: "m0",
                stale_source: false,
            },
            RouteCandidate {
                account_id: 2,
                account_alias: Some("b1"),
                model: "m1",
                stale_source: false,
            },
            RouteCandidate {
                account_id: 3,
                account_alias: Some("b2"),
                model: "m2",
                stale_source: false,
            },
        ]
    }

    fn signals(len: usize) -> Vec<CandidateSignals> {
        vec![CandidateSignals::default(); len]
    }

    fn plan(
        registry: &mut SmartRouteRegistry,
        circuit: &mut PrimaryCircuit,
        active: usize,
        mode: SmartRouteMode,
        adaptive_enabled: bool,
        now: Instant,
        pin: Option<SessionPinRecord>,
        streaming: bool,
    ) -> RoutePlan {
        let now = now;
        let c = candidates();
        let s = signals(c.len());
        let len = c.len();
        let _ = len;
        let now_seed = 7;
        registry.plan(RoutePlanInput {
            alias: "G",
            strategy: if adaptive_enabled {
                RouteStrategy::Adaptive
            } else {
                RouteStrategy::Fallback
            },
            mode,
            active,
            locked: false,
            recovery: false,
            streaming,
            adaptive_enabled,
            est_prompt_tokens: 60_000,
            pin,
            primary_warm: false,
            primary_inflight: 0,
            candidates: &c,
            signals: &s,
            hints: RequestHints::new(None, None, now_seed),
            observed_at: 1,
            now,
            circuit,
        })
    }

    #[test]
    fn quota_scope_reset_and_near_zero_are_independent_of_display_flags() {
        use QuotaSignal::*;
        let balance = crate::balance::chatgpt_result(&serde_json::json!({
            "rate_limit":{"primary_window":{"used_percent":100,"reset_at":10}},
            "additional_rate_limits":[{"limit_name":"m", "rate_limit":{
                "primary_window":{"used_percent":100,"reset_at":20},
                "secondary_window":{"used_percent":99.5,"reset_at":30}}}]
        }));
        let at = |model, ms| QuotaSignal::from_windows(&balance, model, ms);
        assert_eq!(at("other", 9999), AccountExhausted);
        assert_eq!(at("m", 9999), AccountExhausted);
        assert_eq!(at("m", 10000), ModelExhausted);
        assert_eq!(at("m-extra", 10000), Unknown);
        assert_eq!(at("m", 20000), Remaining);
        assert_eq!(at("m", 30000), Unknown);
    }

    #[test]
    fn quota_preferences_respect_shadow_lock_fallback_and_all_depleted() {
        use SmartRouteMode::*;
        let now = Instant::now();
        let c = candidates();
        let run = |mode, locked, adaptive_enabled, all| {
            let mut s = signals(c.len());
            s[0].quota = QuotaSignal::AccountExhausted;
            if all { for signal in &mut s { signal.quota = QuotaSignal::AccountExhausted; } }
            SmartRouteRegistry::new().plan(RoutePlanInput {
                alias: "quota", strategy: if adaptive_enabled { RouteStrategy::Adaptive } else { RouteStrategy::Fallback },
                mode, active: 0, locked, recovery: false, streaming: false, adaptive_enabled,
                est_prompt_tokens: 1, pin: None, primary_warm: false, primary_inflight: 0,
                candidates: &c, signals: &s, hints: RequestHints::none(), observed_at: 1,
                now, circuit: &mut PrimaryCircuit::new(now),
            })
        };
        let shadow = run(Shadow, false, true, false);
        assert_eq!(shadow.order, [0, 1, 2]);
        assert_eq!(shadow.planned_target, Some(0));
        assert_eq!(shadow.shadow_target, Some(1));
        assert_eq!(shadow.decision.reason, RouteDecisionReason::QuotaPreference);
        assert_eq!(run(Live, true, true, false).order, [0]);
        assert_eq!(run(Live, false, false, false).order, [0, 1, 2]);
        let all = run(Live, false, true, true);
        assert_eq!(all.order, [0, 1, 2]);
        assert_eq!(all.decision.reason, RouteDecisionReason::Primary);
    }

    #[test]
    fn unset_mode_defaults_live_and_explicit_shadow_degrades() {
        assert_eq!(mode_from_value(None), SmartRouteMode::Live);
        assert_eq!(mode_from_value(Some("live")), SmartRouteMode::Live);
        assert_eq!(mode_from_value(Some("1")), SmartRouteMode::Live);
        assert_eq!(mode_from_value(Some("true")), SmartRouteMode::Live);
        assert_eq!(mode_from_value(Some("shadow")), SmartRouteMode::Shadow);
        assert_eq!(mode_from_value(Some("off")), SmartRouteMode::Shadow);
    }

    #[test]
    fn adaptive_live_returns_primary_then_backups_and_shadow_keeps_base_order() {
        let now = Instant::now();
        let mut circuit = PrimaryCircuit::new(now);
        let mut registry = SmartRouteRegistry::new();
        let live = plan(
            &mut registry,
            &mut circuit,
            0,
            SmartRouteMode::Live,
            true,
            now,
            None,
            true,
        );
        assert_eq!(live.decision.reason, RouteDecisionReason::Primary);
        assert_eq!(live.order, vec![0, 1, 2]);
        assert_eq!(live.planned_target, Some(0));

        let shadow = plan(
            &mut registry,
            &mut circuit,
            0,
            SmartRouteMode::Shadow,
            true,
            now,
            None,
            true,
        );
        assert_eq!(shadow.order, vec![0, 1, 2]);
        assert_eq!(shadow.decision.selected_index, Some(0));
    }

    #[test]
    fn adaptive_live_orders_sticky_backup_first_with_active_tail() {
        let now = Instant::now();
        let mut circuit = PrimaryCircuit::new(now);
        let mut registry = SmartRouteRegistry::new();
        let pin = SessionPinRecord {
            account_id: 3,
            model_hash: hash_hint(b"m2"),
            last_hit_at: now - Duration::from_secs(60),
            est_tokens: 80_000,
        };
        let lp = plan(
            &mut registry,
            &mut circuit,
            0,
            SmartRouteMode::Live,
            true,
            now,
            Some(pin),
            true,
        );
        assert_eq!(lp.decision.reason, RouteDecisionReason::StickyBackup);
        assert_eq!(lp.order[0], 2);
        assert_eq!(*lp.order.last().unwrap(), 0);
        assert_eq!(lp.planned_target, Some(2));
    }

    #[test]
    fn shadow_mode_suggests_without_changing_order_or_selected_dispatch() {
        let now = Instant::now();
        let mut circuit = PrimaryCircuit::new(now);
        let mut registry = SmartRouteRegistry::new();
        circuit.open_from_closed(now);
        let sp = plan(
            &mut registry,
            &mut circuit,
            0,
            SmartRouteMode::Shadow,
            true,
            now,
            None,
            true,
        );
        // Observation-only suggestion puts a backup first, but actual order stays base.
        assert_eq!(sp.decision.reason, RouteDecisionReason::CircuitOpen);
        assert_eq!(sp.order, vec![0, 1, 2]);
        assert_eq!(sp.planned_target, Some(0));
        assert_ne!(sp.shadow_target, Some(0));
        assert_eq!(sp.selected_index, sp.shadow_target);
    }

    #[test]
    fn half_open_trial_token_only_returned_in_live_mode() {
        let now = Instant::now();
        let mut circuit = PrimaryCircuit::new(now);
        circuit.open_from_closed(now);
        let later = now + Duration::from_secs(91);
        let mut registry = SmartRouteRegistry::new();
        let live = plan(
            &mut registry,
            &mut circuit,
            0,
            SmartRouteMode::Live,
            true,
            later,
            None,
            true,
        );
        assert_eq!(live.decision.reason, RouteDecisionReason::HalfOpenTrial);
        assert!(live.trial.is_some());
        assert_eq!(live.order[0], 0);
        assert_eq!(live.primary_state, CircuitState::HalfOpen);

        let mut circuit2 = PrimaryCircuit::new(now);
        circuit2.open_from_closed(now);
        let shadow = plan(
            &mut registry,
            &mut circuit2,
            0,
            SmartRouteMode::Shadow,
            true,
            later,
            None,
            true,
        );
        assert!(shadow.trial.is_none());
        // Shadow must not acquire/consume the live trial lease.
        assert_eq!(circuit2.state_at(later), CircuitState::Open);
    }

    #[test]
    fn hard_failure_active_moves_plan_to_failover_without_adaptive() {
        let now = Instant::now();
        let mut circuit = PrimaryCircuit::new(now);
        let mut registry = SmartRouteRegistry::new();
        let c = candidates();
        let mut s = signals(3);
        s[0].availability.protocol_ok = false;
        s[1].availability.cooling_down = true;
        let lp = registry.plan(RoutePlanInput {
            alias: "G",
            strategy: RouteStrategy::Fallback,
            mode: SmartRouteMode::Live,
            active: 1,
            locked: false,
            recovery: false,
            streaming: false,
            adaptive_enabled: false,
            est_prompt_tokens: 1000,
            pin: None,
            primary_warm: false,
            primary_inflight: 0,
            candidates: &c,
            signals: &s,
            hints: RequestHints::none(),
            observed_at: 1,
            now,
            circuit: &mut circuit,
        });
        let rows = serde_json::to_value(&lp.decision.candidates).unwrap();
        assert_eq!(rows[0]["blocked_by"], "account_or_protocol");
        assert_eq!(rows[1]["blocked_by"], "cooldown");
        assert!(rows[2].get("blocked_by").is_none());
        assert_eq!(lp.decision.reason, RouteDecisionReason::Failover);
        assert_eq!(lp.planned_target, Some(2));
        assert_eq!(lp.order, vec![1, 2]);
    }

    #[test]
    fn locked_route_keeps_only_active_and_never_uses_circuit() {
        let now = Instant::now();
        let mut circuit = PrimaryCircuit::new(now);
        circuit.open_from_closed(now);
        let mut registry = SmartRouteRegistry::new();
        let c = candidates();
        let s = signals(3);
        let lp = registry.plan(RoutePlanInput {
            alias: "G",
            strategy: RouteStrategy::Adaptive,
            mode: SmartRouteMode::Live,
            active: 0,
            locked: true,
            recovery: false,
            streaming: true,
            adaptive_enabled: true,
            est_prompt_tokens: 100_000,
            pin: None,
            primary_warm: false,
            primary_inflight: 9,
            candidates: &c,
            signals: &s,
            hints: RequestHints::none(),
            observed_at: 1,
            now,
            circuit: &mut circuit,
        });
        assert_eq!(lp.order, vec![0]);
        assert_eq!(lp.decision.reason, RouteDecisionReason::Primary);
        assert!(lp.trial.is_none());
    }

    #[test]
    fn first_token_escape_updates_latest_decision_and_invalidation_clears() {
        let now = Instant::now();
        let mut circuit = PrimaryCircuit::new(now);
        let mut registry = SmartRouteRegistry::new();
        let old = plan(
            &mut registry,
            &mut circuit,
            0,
            SmartRouteMode::Live,
            true,
            now,
            None,
            true,
        );
        let latest = plan(&mut registry, &mut circuit, 0, SmartRouteMode::Live, true, now, None, true);
        registry.record_dispatch(&old.decision, DispatchStatus::StreamStarted, Some(1), None);
        let stream = StreamDecision { alias: old.decision.alias.clone(), generation: old.decision.generation };
        registry.settle(&stream, DispatchStatus::StreamCancelled);
        registry.settle(&stream, DispatchStatus::StreamCompleted);
        assert_eq!(registry.history[1].dispatch_status, DispatchStatus::StreamCancelled);
        registry.record_dispatch(&old.decision, DispatchStatus::Failed, Some(1), Some((15100, 15000)));
        assert_eq!(registry.decision_for("G").unwrap().dispatch_status, DispatchStatus::Pending);
        registry.record_dispatch(&latest.decision, DispatchStatus::Failed, Some(0), Some((15100, 15000)));
        let d = registry.decision_for("G").unwrap();
        assert_eq!(d.reason, RouteDecisionReason::FirstTokenEscape);
        assert!(d.reason_text.contains("候选 #1"));
        for _ in 0..=HISTORY_LIMIT {
            plan(&mut registry, &mut circuit, 0, SmartRouteMode::Live, true, now, None, true);
        }
        assert_eq!(registry.history.len(), HISTORY_LIMIT);
        assert!(registry.history.iter().all(|row| row.generation > latest.decision.generation));
        registry.invalidate_alias("G");
        assert!(registry.history.is_empty());
        assert!(registry.decision_for("G").is_none());
    }

    #[test]
    fn in_flight_guard_counts_and_releases_per_node() {
        let registry = Arc::new(Mutex::new(SmartRouteRegistry::new()));
        let g1 = InFlightGuard::acquire(registry.clone(), 5, "m");
        let g2 = InFlightGuard::acquire(registry.clone(), 5, "m");
        assert_eq!(registry.lock().unwrap().in_flight_count(5, "m"), 2);
        drop(g1);
        assert_eq!(registry.lock().unwrap().in_flight_count(5, "m"), 1);
        drop(g2);
        assert_eq!(registry.lock().unwrap().in_flight_count(5, "m"), 0);
    }
}
