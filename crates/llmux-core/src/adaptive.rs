//! Primary-node soft circuit breaker, streaming first-frame escape budget
//! helpers, and the adaptive candidate ordering planner.
//!
//! The circuit is keyed by node `(account_id, model)`, never by candidate
//! index, so hard 3-confirm active-pointer moves and probe recovery cannot
//! reset an `Open` state. Hard failures continue to flow through the existing
//! `note_candidate_failure` / 3-confirm path; this module only handles "slow".

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::perf::{
    NodeHealth, ESCAPE_BASE_MAX_MS, ESCAPE_BASE_MIN_MS, NEUTRAL_TPS, NEUTRAL_TTFT_MS,
    PREFILL_TOKENS_PER_SEC,
};
use crate::session_affinity::{hash_hint, SessionPinRecord};

pub const OPEN_COOLDOWN_SECS: [u64; 4] = [90, 180, 300, 600];
pub const HALF_OPEN_TRIAL_TIMEOUT: Duration = Duration::from_secs(120);
pub const BACKUP_STICKY_IDLE_TTL: Duration = Duration::from_secs(600);
pub const BACKUP_STICKY_DEGRADED_TTL: Duration = Duration::from_secs(1800);
pub const PRIMARY_WARM_CACHE_TTL: Duration = Duration::from_secs(120);
pub const MIN_BACKUP_STICKY_TOKENS: u32 = 32_000;
pub const PRIMARY_SOFT_INFLIGHT_CAP: u32 = 4;
pub const PRIMARY_WARM_INFLIGHT_CAP: u32 = 6;
/// Broad first-frame escape cap floor; prefill allowance extends above it.
pub const ESCAPE_FLOOR_MS: f64 = 50_000.0;
pub const BACKUP_OUTPUT_TOKENS_ESTIMATE: f64 = 512.0;
pub const BACKUP_JITTER_FRACTION: f64 = 0.05;

const MAX_CIRCUITS: usize = 4096;
const MAX_BACKUP_CANDIDATES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CircuitState {
    Closed,
    Open,
    HalfOpen,
}

impl CircuitState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::Open => "open",
            Self::HalfOpen => "half_open",
        }
    }
}

/// Single-use lease for a HalfOpen streaming trial stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrialToken {
    pub account_id: i64,
    pub model_hash: u64,
    pub generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CircuitStatus {
    pub state: CircuitState,
    pub open_remaining_secs: u64,
    pub consecutive_opens: u32,
}

/// Per-node breaker. Starts `Closed`; Open cooldown increments
/// 90→180→300→600s. Only one streaming trial lease is ever active.
#[derive(Debug, Clone)]
pub struct PrimaryCircuit {
    state: CircuitState,
    open_until: Option<Instant>,
    consecutive_opens: u32,
    trial_started: Option<Instant>,
    generation: u64,
    last_touch: Instant,
}

impl Default for PrimaryCircuit {
    fn default() -> Self {
        Self::new(Instant::now())
    }
}

impl PrimaryCircuit {
    pub fn new(now: Instant) -> Self {
        Self {
            state: CircuitState::Closed,
            open_until: None,
            consecutive_opens: 0,
            trial_started: None,
            generation: 0,
            last_touch: now,
        }
    }

    fn cooldown(&self) -> Duration {
        let idx = (self.consecutive_opens.saturating_sub(1) as usize)
            .min(OPEN_COOLDOWN_SECS.len() - 1);
        Duration::from_secs(OPEN_COOLDOWN_SECS[idx])
    }

    /// Effective state at `now`. An expired trial lease reverts to Open so a
    /// fresh trial can be acquired.
    pub fn state_at(&self, now: Instant) -> CircuitState {
        match self.state {
            CircuitState::Closed => CircuitState::Closed,
            CircuitState::Open => CircuitState::Open,
            CircuitState::HalfOpen => {
                let active = self
                    .trial_started
                    .map(|t| now.saturating_duration_since(t) < HALF_OPEN_TRIAL_TIMEOUT)
                    .unwrap_or(false);
                if active {
                    CircuitState::HalfOpen
                } else {
                    CircuitState::Open
                }
            }
        }
    }

    pub fn status(&self, now: Instant) -> CircuitStatus {
        let state = self.state_at(now);
        let open_remaining_secs = if state != CircuitState::Closed {
            self.open_until
                .map(|until| until.saturating_duration_since(now).as_secs())
                .unwrap_or(0)
        } else {
            0
        };
        CircuitStatus {
            state,
            open_remaining_secs,
            consecutive_opens: self.consecutive_opens,
        }
    }

    pub fn open_until(&self) -> Option<Instant> {
        self.open_until
    }

    pub fn trial_token(&self, account_id: i64, model: &str) -> Option<TrialToken> {
        (self.state == CircuitState::HalfOpen).then(|| TrialToken {
            account_id,
            model_hash: hash_hint(model.as_bytes()),
            generation: self.generation,
        })
    }

    /// Open a Closed circuit (first slow signal). Does nothing if already not
    /// Closed; use `open_or_extend` for repeated active-node timeouts.
    pub fn open_from_closed(&mut self, now: Instant) -> bool {
        if self.state_at(now) != CircuitState::Closed {
            return false;
        }
        self.consecutive_opens = self.consecutive_opens.saturating_add(1);
        self.state = CircuitState::Open;
        self.open_until = Some(now + self.cooldown());
        self.trial_started = None;
        self.generation = self.generation.wrapping_add(1);
        self.last_touch = now;
        true
    }

    /// Active-node escape timeout or other direct open signal: if Closed starts
    /// a new Open period; if already Open extends the current backoff level
    /// without escalating; an active HalfOpen trial is settled as a failure.
    pub fn open_or_extend(&mut self, now: Instant) {
        self.last_touch = now;
        match self.state_at(now) {
            CircuitState::Closed => {
                self.open_from_closed(now);
            }
            CircuitState::Open => {
                if self.state == CircuitState::HalfOpen {
                    // Expired lease: charge it as a failed half-open trial.
                    self.consecutive_opens = self.consecutive_opens.saturating_add(1);
                    self.state = CircuitState::Open;
                    self.trial_started = None;
                    self.generation = self.generation.wrapping_add(1);
                    self.open_until = Some(now + self.cooldown());
                } else {
                    self.open_until = Some(now + self.cooldown());
                }
            }
            CircuitState::HalfOpen => {
                self.consecutive_opens = self.consecutive_opens.saturating_add(1);
                self.state = CircuitState::Open;
                self.trial_started = None;
                self.generation = self.generation.wrapping_add(1);
                self.open_until = Some(now + self.cooldown());
            }
        }
    }

    /// Try to acquire the single streaming trial lease when Open cooldown has
    /// elapsed (or the previous trial lease expired after 120s).
    pub fn try_acquire_trial(&mut self, streaming: bool, now: Instant) -> Option<TrialToken> {
        if !streaming {
            return None;
        }
        let state = self.state_at(now);
        match state {
            CircuitState::Closed => None,
            CircuitState::Open => {
                let cooldown_elapsed = self
                    .open_until
                    .map(|until| now >= until)
                    .unwrap_or(true);
                // Expired HalfOpen lease is handled below; a live HalfOpen
                // state is rejected by state_at returning HalfOpen.
                let expired_trial = self.state == CircuitState::HalfOpen;
                if cooldown_elapsed || expired_trial {
                    self.state = CircuitState::HalfOpen;
                    self.trial_started = Some(now);
                    self.generation = self.generation.wrapping_add(1);
                    self.last_touch = now;
                    Some(TrialToken {
                        account_id: 0,
                        model_hash: 0,
                        generation: self.generation,
                    })
                } else {
                    None
                }
            }
            CircuitState::HalfOpen => None,
        }
    }

    /// Settle a HalfOpen trial. Returns true only if `token` was current.
    pub fn settle_trial(&mut self, token: TrialToken, success: bool, now: Instant) -> bool {
        if self.state != CircuitState::HalfOpen
            || self.generation != token.generation
            || self.state_at(now) != CircuitState::HalfOpen
        {
            return false;
        }
        self.last_touch = now;
        self.generation = self.generation.wrapping_add(1);
        self.trial_started = None;
        if success {
            self.state = CircuitState::Closed;
            self.consecutive_opens = 0;
            self.open_until = None;
        } else {
            self.consecutive_opens = self.consecutive_opens.saturating_add(1);
            self.state = CircuitState::Open;
            self.open_until = Some(now + self.cooldown());
        }
        true
    }

    /// Release an unused or cancelled HalfOpen trial without counting a
    /// failure or escalating backoff. The next streaming request may probe
    /// immediately.
    pub fn release_trial(&mut self, token: TrialToken, now: Instant) -> bool {
        if self.state != CircuitState::HalfOpen
            || self.generation != token.generation
            || self.state_at(now) != CircuitState::HalfOpen
        {
            return false;
        }
        self.last_touch = now;
        self.generation = self.generation.wrapping_add(1);
        self.trial_started = None;
        self.state = CircuitState::Open;
        self.open_until = Some(now);
        true
    }

    /// Probe traffic must never clear or shorten an Open cooldown. This is a
    /// deliberately documented no-op for the probe path.
    pub fn probe_noop(&mut self) {}
}

/// Bounded collection of per-node circuits, stored alongside an aggregate
/// router without changing its database schema.
#[derive(Debug, Default)]
pub struct AdaptiveState {
    circuits: HashMap<(i64, String), PrimaryCircuit>,
}

impl AdaptiveState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn circuit_mut(&mut self, account_id: i64, model: &str, now: Instant) -> &mut PrimaryCircuit {
        let key = (account_id, model.to_string());
        if !self.circuits.contains_key(&key) && self.circuits.len() >= MAX_CIRCUITS {
            let oldest = self
                .circuits
                .iter()
                .min_by(|a, b| {
                    a.1.last_touch
                        .cmp(&b.1.last_touch)
                        .then_with(|| a.0.cmp(&b.0))
                })
                .map(|(k, _)| k.clone());
            if let Some(k) = oldest {
                self.circuits.remove(&k);
            }
        }
        let entry = self.circuits.entry(key).or_insert_with(|| PrimaryCircuit::new(now));
        entry.last_touch = now;
        entry
    }

    pub fn circuit_status(&self, account_id: i64, model: &str, now: Instant) -> CircuitStatus {
        self.circuits
            .get(&(account_id, model.to_string()))
            .map(|c| c.status(now))
            .unwrap_or(CircuitStatus {
                state: CircuitState::Closed,
                open_remaining_secs: 0,
                consecutive_opens: 0,
            })
    }

    pub fn circuit_state(&self, account_id: i64, model: &str, now: Instant) -> CircuitState {
        self.circuit_status(account_id, model, now).state
    }

    /// Observe a first token arrival: single slow queue ≥25s or EWMA (n≥2)
    /// excess queue ≥15s trip a Closed circuit.
    pub fn observe_first_token(
        &mut self,
        account_id: i64,
        model: &str,
        ttft_ms: f64,
        uncached_est_tokens: u32,
        health: NodeHealth,
        now: Instant,
    ) -> bool {
        let prefill_ms = f64::from(uncached_est_tokens) / (PREFILL_TOKENS_PER_SEC / 1000.0);
        let excess = (ttft_ms - prefill_ms).max(0.0);
        let slow = excess >= 25_000.0
            || (health.fast_excess_samples >= 2
                && health.fast_excess_queue.unwrap_or(0.0) >= 15_000.0);
        if slow {
            self.circuit_mut(account_id, model, now).open_from_closed(now)
        } else {
            false
        }
    }

    /// Observe decode TPS: TPS < 10 or fresh fast_tps below the anchor trip
    /// line opens a Closed circuit. Disabled when the node lacked healthy seed
    /// history (<50 samples).
    pub fn observe_decode_tps(
        &mut self,
        account_id: i64,
        model: &str,
        tps: f64,
        health: NodeHealth,
        now: Instant,
    ) -> bool {
        if !health.tps_breaker_enabled {
            return false;
        }
        let too_slow = tps < 10.0
            || (health.fast_tps_samples >= 2
                && health
                    .fast_tps
                    .is_some_and(|v| v < health.effective_tps_trip));
        if too_slow {
            self.circuit_mut(account_id, model, now).open_from_closed(now)
        } else {
            false
        }
    }

    pub fn clear(&mut self) {
        self.circuits.clear();
    }
}

/// First-frame escape budget inputs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EscapeBudget {
    pub effective_base_ms: f64,
    pub prefill_allowance_ms: f64,
    pub budget_ms: f64,
}

/// Compute `T_escape = min(alias_timeout, max(50s, base), base + prefill_allowance)`.
/// `alias_timeout_ms` is `None` when no per-alias timeout is configured.
pub fn escape_budget(
    health: &NodeHealth,
    uncached_est_tokens: u32,
    alias_timeout_ms: Option<f64>,
) -> EscapeBudget {
    let base = health
        .effective_escape_base_ms
        .clamp(ESCAPE_BASE_MIN_MS, ESCAPE_BASE_MAX_MS);
    let prefill_allowance_ms =
        f64::from(uncached_est_tokens) * 1000.0 / PREFILL_TOKENS_PER_SEC;
    let mut budget = (ESCAPE_FLOOR_MS.max(base)).min(base + prefill_allowance_ms);
    if let Some(alias) = alias_timeout_ms.filter(|t| t.is_finite() && *t > 0.0) {
        budget = budget.min(alias);
    }
    EscapeBudget {
        effective_base_ms: base,
        prefill_allowance_ms,
        budget_ms: budget.max(1.0),
    }
}

/// Whether a HalfOpen trial stream proved recovery at completion.
pub fn half_open_trial_success(
    first_frame_excess_ms: f64,
    output_tokens: u32,
    tps: Option<f64>,
    health: &NodeHealth,
) -> bool {
    if !(first_frame_excess_ms.is_finite() && first_frame_excess_ms <= 8_000.0) {
        return false;
    }
    if output_tokens < 8 {
        return first_frame_excess_ms <= 5_000.0;
    }
    tps.is_some_and(|t| t.is_finite() && t >= health.effective_tps_recover)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdaptiveReason {
    Primary,
    StickyBackup,
    CircuitOpen,
    ConcurrencyOverflow,
    HalfOpenTrial,
    Failover,
    Recovery,
    Unavailable,
}

impl AdaptiveReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::StickyBackup => "sticky_backup",
            Self::CircuitOpen => "circuit_open",
            Self::ConcurrencyOverflow => "concurrency_overflow",
            Self::HalfOpenTrial => "half_open_trial",
            Self::Failover => "failover",
            Self::Recovery => "recovery",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdaptiveCandidate<'a> {
    pub account_id: i64,
    pub model: &'a str,
    pub stale_source: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AdaptiveSignals {
    pub health: NodeHealth,
    pub success_rate: f64,
    pub last_failed: bool,
    pub protocol_ok: bool,
    pub cooling_down: bool,
    pub inflight: u32,
}

impl Default for AdaptiveSignals {
    fn default() -> Self {
        Self {
            health: NodeHealth::default(),
            success_rate: 1.0,
            last_failed: false,
            protocol_ok: true,
            cooling_down: false,
            inflight: 0,
        }
    }
}

impl AdaptiveSignals {
    fn usable_with(&self, candidate: &AdaptiveCandidate<'_>) -> bool {
        !candidate.stale_source
            && self.protocol_ok
            && !self.cooling_down
            && !self.last_failed
    }
}

pub struct AdaptivePlanInput<'a> {
    pub alias: &'a str,
    pub active: usize,
    pub candidates: &'a [AdaptiveCandidate<'a>],
    pub signals: &'a [AdaptiveSignals],
    pub streaming: bool,
    pub est_prompt_tokens: u32,
    /// Present only when the request has a valid conversation key and the pin
    /// lookup found an entry.
    pub pin: Option<SessionPinRecord>,
    pub primary_warm: bool,
    pub primary_inflight: u32,
    pub request_seed: u64,
    pub now: Instant,
    pub circuit: &'a mut PrimaryCircuit,
}

#[derive(Debug, Clone)]
pub struct AdaptivePlan {
    pub order: Vec<usize>,
    pub reason: AdaptiveReason,
    pub planned_target: Option<usize>,
    pub trial: Option<TrialToken>,
    pub primary_state: CircuitState,
    pub cache_hit_tokens: u32,
}

fn mix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

fn backup_score(
    signals: &AdaptiveSignals,
    index: usize,
    active: usize,
    seed: u64,
    account_id: i64,
) -> f64 {
    let ttft = signals
        .health
        .fast_ttft
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(NEUTRAL_TTFT_MS);
    let tps = signals
        .health
        .fast_tps
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(NEUTRAL_TPS);
    let decode = BACKUP_OUTPUT_TOKENS_ESTIMATE / tps * 1000.0;
    let success_rate = if signals.success_rate.is_finite() {
        signals.success_rate.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let rank = index.saturating_sub(active + 1) as f64;
    let jitter_input = seed
        ^ ((index as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15))
        ^ ((account_id as u64).wrapping_mul(0xD1B5_4A32_D192_ED03));
    let jitter = (mix64(jitter_input) as f64 / u64::MAX as f64) * BACKUP_JITTER_FRACTION;
    (ttft + decode)
        * (1.0 + 1.5 * (1.0 - success_rate))
        * (1.0 + 0.15 * f64::from(signals.inflight.min(8)))
        * (1.0 + 0.05 * rank)
        * (1.0 + jitter)
}

fn usable_at(candidates: &[AdaptiveCandidate<'_>], signals: &[AdaptiveSignals], i: usize) -> bool {
    candidates
        .get(i)
        .zip(signals.get(i))
        .map(|(c, s)| s.usable_with(c))
        .unwrap_or(false)
}

fn first_usable_in(
    order: &[usize],
    candidates: &[AdaptiveCandidate<'_>],
    signals: &[AdaptiveSignals],
) -> Option<usize> {
    order
        .iter()
        .copied()
        .find(|&i| usable_at(candidates, signals, i))
}

/// Plan candidate order under the adaptive breaker/stickiness rules. The
/// active candidate is always retained (tail for backups-leading orders).
pub fn plan_adaptive_order(input: AdaptivePlanInput<'_>) -> AdaptivePlan {
    let len = input.candidates.len();
    let active = input.active;
    if len == 0 || active >= len {
        return AdaptivePlan {
            order: Vec::new(),
            reason: AdaptiveReason::Unavailable,
            planned_target: None,
            trial: None,
            primary_state: input.circuit.state_at(input.now),
            cache_hit_tokens: 0,
        };
    }
    let active_candidate = input.candidates[active];
    let primary_state = input.circuit.state_at(input.now);
    let mut primary_state = primary_state;

    let overflow = (!input.primary_warm
        && input.primary_inflight >= PRIMARY_SOFT_INFLIGHT_CAP)
        || (input.primary_warm && input.primary_inflight >= PRIMARY_WARM_INFLIGHT_CAP);

    let mut backup_indices: Vec<usize> = (active + 1..len)
        .take(MAX_BACKUP_CANDIDATES)
        .filter(|&i| usable_at(input.candidates, input.signals, i))
        .collect();
    let seed = input.request_seed;
    backup_indices.sort_by(|&a, &b| {
        let sa = backup_score(
            input.signals.get(a).unwrap_or(&AdaptiveSignals::default()),
            a,
            active,
            seed,
            input.candidates[a].account_id,
        );
        let sb = backup_score(
            input.signals.get(b).unwrap_or(&AdaptiveSignals::default()),
            b,
            active,
            seed,
            input.candidates[b].account_id,
        );
        sa.total_cmp(&sb).then_with(|| a.cmp(&b))
    });

    // 1) Backup session stickiness has the highest priority.
    if let Some(pin) = input.pin {
        if input.est_prompt_tokens >= MIN_BACKUP_STICKY_TOKENS {
            let idle = input.now.saturating_duration_since(pin.last_hit_at);
            let ttl = if primary_state == CircuitState::Closed && !overflow {
                BACKUP_STICKY_IDLE_TTL
            } else {
                BACKUP_STICKY_DEGRADED_TTL
            };
            let sticky = (active + 1..len).find(|&i| {
                let c = &input.candidates[i];
                usable_at(input.candidates, input.signals, i)
                    && c.account_id == pin.account_id
                    && hash_hint(c.model.as_bytes()) == pin.model_hash
            });
            if let Some(b) = sticky.filter(|_| idle <= ttl) {
                let mut order = Vec::with_capacity(len - active);
                order.push(b);
                for &i in &backup_indices {
                    if i != b {
                        order.push(i);
                    }
                }
                order.push(active);
                return AdaptivePlan {
                    planned_target: first_usable_in(&order, input.candidates, input.signals),
                    order,
                    reason: AdaptiveReason::StickyBackup,
                    trial: None,
                    primary_state,
                    cache_hit_tokens: 0,
                };
            }
        }
    }

    // 2) Circuit and concurrency gate.
    let mut reason;
    let mut trial = None;
    let mut order: Vec<usize> = Vec::with_capacity(len - active);
    match primary_state {
        CircuitState::Closed => {
            if overflow {
                order.extend(backup_indices.iter().copied());
                order.push(active);
                reason = AdaptiveReason::ConcurrencyOverflow;
            } else {
                order.push(active);
                order.extend(backup_indices.iter().copied());
                reason = AdaptiveReason::Primary;
            }
        }
        CircuitState::Open | CircuitState::HalfOpen => {
            let streaming = input.streaming;
            let now = input.now;
            // Never spend the single HalfOpen trial lease on a candidate that
            // cannot be dispatched at all right now (stale source, protocol
            // split, or cooling down); otherwise the lease is consumed and then
            // skipped, delaying recovery until the lease expires. A transient
            // `last_failed` history flag is fine — the trial is how the node
            // proves it recovered.
            let active_dispatchable = input
                .signals
                .get(active)
                .map(|s| {
                    !active_candidate.stale_source && s.protocol_ok && !s.cooling_down
                })
                .unwrap_or(false);
            let acquired = if active_dispatchable {
                input.circuit.try_acquire_trial(streaming, now)
            } else {
                None
            };
            if let Some(token) = acquired {
                primary_state = CircuitState::HalfOpen;
                trial = Some(TrialToken {
                    account_id: active_candidate.account_id,
                    model_hash: hash_hint(active_candidate.model.as_bytes()),
                    generation: token.generation,
                });
                order.push(active);
                order.extend(backup_indices.iter().copied());
                reason = AdaptiveReason::HalfOpenTrial;
            } else {
                order.extend(backup_indices.iter().copied());
                order.push(active);
                reason = AdaptiveReason::CircuitOpen;
                if input.circuit.state_at(input.now) == CircuitState::HalfOpen {
                    primary_state = CircuitState::HalfOpen;
                }
            }
        }
    }
    let planned_target = first_usable_in(&order, input.candidates, input.signals);
    if planned_target.is_none() {
        reason = AdaptiveReason::Unavailable;
    }
    AdaptivePlan {
        order,
        reason,
        planned_target,
        trial,
        primary_state,
        cache_hit_tokens: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cands(n: usize) -> Vec<(&'static str, i64)> {
        (0..n).map(|i| (if i == 0 { "m0" } else { "m1" }, i as i64)).collect()
    }

    fn make_candidates<'a>(spec: &'a [(&'a str, i64)]) -> Vec<AdaptiveCandidate<'a>> {
        spec.iter()
            .map(|(model, account_id)| AdaptiveCandidate {
                account_id: *account_id,
                model,
                stale_source: false,
            })
            .collect()
    }

    #[test]
    fn circuit_backoff_ladder_and_single_trial_lease() {
        let now = Instant::now();
        let mut c = PrimaryCircuit::new(now);
        assert_eq!(c.state_at(now), CircuitState::Closed);
        assert!(c.open_from_closed(now));
        let first = c.status(now);
        assert_eq!(first.state, CircuitState::Open);
        assert_eq!(first.open_remaining_secs, 90);

        // Open blocks even streaming until cooldown expires.
        assert!(c.try_acquire_trial(true, now).is_none());
        let after_90 = now + Duration::from_secs(90);
        let token = c.try_acquire_trial(true, after_90).expect("trial at cooldown");
        assert_eq!(c.state_at(after_90), CircuitState::HalfOpen);
        assert!(c.try_acquire_trial(true, after_90).is_none(), "single lease");
        assert!(c.settle_trial(token, false, after_90 + Duration::from_secs(1)));
        let second = c.status(after_90 + Duration::from_secs(1));
        assert_eq!(second.state, CircuitState::Open);
        assert_eq!(second.open_remaining_secs, 180);

        let after_180 = after_90 + Duration::from_secs(181);
        let token2 = c.try_acquire_trial(true, after_180).unwrap();
        assert!(c.settle_trial(token2, true, after_180 + Duration::from_secs(2)));
        let status = c.status(after_180 + Duration::from_secs(2));
        assert_eq!(status.state, CircuitState::Closed);
        assert_eq!(status.consecutive_opens, 0);
    }

    #[test]
    fn open_cooldown_caps_at_600s_and_expired_trial_reverts_to_open() {
        let now = Instant::now();
        let mut c = PrimaryCircuit::new(now);
        let mut t = now;
        for expected in [90u64, 180, 300, 600, 600] {
            if c.state_at(t) == CircuitState::Closed {
                c.open_from_closed(t);
            } else {
                let tok = c.try_acquire_trial(true, t).expect("expired open allows trial");
                assert!(c.settle_trial(tok, false, t));
            }
            let st = c.status(t);
            assert_eq!(st.state, CircuitState::Open);
            assert_eq!(st.open_remaining_secs, expected);
            t += Duration::from_secs(expected + 1);
        }
        let token = c.try_acquire_trial(true, t).unwrap();
        let _ = token;
        let after_trial_timeout = t + Duration::from_secs(121);
        assert_eq!(c.state_at(after_trial_timeout), CircuitState::Open);
        assert!(c.try_acquire_trial(true, after_trial_timeout).is_some());
    }

    #[test]
    fn hard_mode_non_streaming_never_acquires_trial() {
        let now = Instant::now();
        let mut c = PrimaryCircuit::new(now);
        c.open_from_closed(now);
        assert!(c.try_acquire_trial(false, now + Duration::from_secs(100)).is_none());
    }

    #[test]
    fn sticky_backup_keeps_cache_when_idle_within_ttl_and_degrades_ttl_when_open() {
        let now = Instant::now();
        let spec = cands(3);
        let candidates = make_candidates(&spec);
        let signals = vec![AdaptiveSignals::default(); 3];
        let mut circuit = PrimaryCircuit::new(now);
        let pin = SessionPinRecord {
            account_id: 2,
            model_hash: hash_hint(b"m1"),
            last_hit_at: now - Duration::from_secs(500),
            est_tokens: 60_000,
        };
        let plan = plan_adaptive_order(AdaptivePlanInput {
            alias: "G",
            active: 0,
            candidates: &candidates,
            signals: &signals,
            streaming: true,
            est_prompt_tokens: 60_000,
            pin: Some(pin),
            primary_warm: false,
            primary_inflight: 0,
            request_seed: 7,
            now,
            circuit: &mut circuit,
        });
        assert_eq!(plan.reason, AdaptiveReason::StickyBackup);
        assert_eq!(plan.order[0], 2);
        assert_eq!(*plan.order.last().unwrap(), 0);

        // Under Open, a 20-minute-old pin is still sticky (30m degraded TTL).
        circuit.open_from_closed(now);
        let pin2 = SessionPinRecord {
            last_hit_at: now - Duration::from_secs(1200),
            ..pin
        };
        let plan = plan_adaptive_order(AdaptivePlanInput {
            alias: "G",
            active: 0,
            candidates: &candidates,
            signals: &signals,
            streaming: true,
            est_prompt_tokens: 60_000,
            pin: Some(pin2),
            primary_warm: false,
            primary_inflight: 0,
            request_seed: 7,
            now,
            circuit: &mut circuit,
        });
        assert_eq!(plan.reason, AdaptiveReason::StickyBackup);
        assert!(plan.trial.is_none());
    }

    #[test]
    fn open_without_streaming_puts_backups_first_and_active_tail() {
        let now = Instant::now();
        let spec = cands(3);
        let candidates = make_candidates(&spec);
        let signals = vec![AdaptiveSignals::default(); 3];
        let mut circuit = PrimaryCircuit::new(now);
        circuit.open_from_closed(now);
        let plan = plan_adaptive_order(AdaptivePlanInput {
            alias: "G",
            active: 0,
            candidates: &candidates,
            signals: &signals,
            streaming: false,
            est_prompt_tokens: 1000,
            pin: None,
            primary_warm: false,
            primary_inflight: 0,
            request_seed: 1,
            now,
            circuit: &mut circuit,
        });
        assert_eq!(plan.reason, AdaptiveReason::CircuitOpen);
        assert_eq!(*plan.order.last().unwrap(), 0);
        assert!(plan.order[0] != 0);
        assert!(plan.trial.is_none());
    }

    #[test]
    fn half_open_only_one_streaming_trial_other_requests_use_backups() {
        let now = Instant::now();
        let spec = cands(3);
        let candidates = make_candidates(&spec);
        let signals = vec![AdaptiveSignals::default(); 3];
        let mut circuit = PrimaryCircuit::new(now);
        circuit.open_from_closed(now);
        let later = now + Duration::from_secs(91);
        let first = plan_adaptive_order(AdaptivePlanInput {
            alias: "G",
            active: 0,
            candidates: &candidates,
            signals: &signals,
            streaming: true,
            est_prompt_tokens: 1000,
            pin: None,
            primary_warm: false,
            primary_inflight: 0,
            request_seed: 1,
            now: later,
            circuit: &mut circuit,
        });
        assert_eq!(first.reason, AdaptiveReason::HalfOpenTrial);
        assert_eq!(first.order[0], 0);
        assert!(first.trial.is_some());
        let second = plan_adaptive_order(AdaptivePlanInput {
            alias: "G",
            active: 0,
            candidates: &candidates,
            signals: &signals,
            streaming: true,
            est_prompt_tokens: 1000,
            pin: None,
            primary_warm: false,
            primary_inflight: 0,
            request_seed: 2,
            now: later,
            circuit: &mut circuit,
        });
        assert_eq!(second.reason, AdaptiveReason::CircuitOpen);
        assert!(second.trial.is_none());
        assert_ne!(second.order[0], 0);
    }

    #[test]
    fn closed_concurrency_overflow_caps_and_warm_cap_relaxation() {
        let now = Instant::now();
        let spec = cands(2);
        let candidates = make_candidates(&spec);
        let signals = vec![AdaptiveSignals::default(); 2];
        let mut circuit = PrimaryCircuit::new(now);
        let overflow = |warm: bool, inflight: u32, circuit: &mut PrimaryCircuit| {
            plan_adaptive_order(AdaptivePlanInput {
                alias: "G",
                active: 0,
                candidates: &candidates,
                signals: &signals,
                streaming: true,
                est_prompt_tokens: 5000,
                pin: None,
                primary_warm: warm,
                primary_inflight: inflight,
                request_seed: 3,
                now,
                circuit,
            })
        };
        let p = overflow(false, 3, &mut circuit);
        assert_eq!(p.reason, AdaptiveReason::Primary);
        assert_eq!(p.order, vec![0, 1]);
        let p = overflow(false, 4, &mut circuit);
        assert_eq!(p.reason, AdaptiveReason::ConcurrencyOverflow);
        assert_eq!(p.order, vec![1, 0]);
        let p = overflow(true, 5, &mut circuit);
        assert_eq!(p.reason, AdaptiveReason::Primary);
        let p = overflow(true, 6, &mut circuit);
        assert_eq!(p.reason, AdaptiveReason::ConcurrencyOverflow);
    }

    #[test]
    fn backup_scoring_prefers_idle_first_backup_and_avoids_loaded_node() {
        let now = Instant::now();
        let spec = vec![("m0", 1), ("m1", 2), ("m1", 3)];
        let candidates = make_candidates(&spec);
        let mut signals = vec![AdaptiveSignals::default(); 3];
        signals[2].inflight = 3;
        let mut circuit = PrimaryCircuit::new(now);
        let plan = plan_adaptive_order(AdaptivePlanInput {
            alias: "G",
            active: 0,
            candidates: &candidates,
            signals: &signals,
            streaming: true,
            est_prompt_tokens: 1000,
            pin: None,
            primary_warm: false,
            primary_inflight: 0,
            request_seed: 1,
            now,
            circuit: &mut circuit,
        });
        assert_eq!(plan.reason, AdaptiveReason::Primary);
        assert_eq!(plan.order[0], 0);
        assert_eq!(plan.order[1], 1, "first backup wins when idle");
        assert_eq!(plan.order[2], 2);
    }

    #[test]
    fn escape_budget_respects_cold_prefix_and_alias_timeout() {
        let health = NodeHealth::default();
        let b = escape_budget(&health, 150_000, None);
        // base 15s + prefill 68.18s > 50s floor, capped by max(50s, base).
        assert!((b.prefill_allowance_ms - 68_181.8).abs() < 1.0);
        assert_eq!(b.budget_ms, 50_000.0);
        let capped = escape_budget(&health, 150_000, Some(30_000.0));
        assert_eq!(capped.budget_ms, 30_000.0);
        let warm = escape_budget(&health, 0, None);
        assert_eq!(warm.budget_ms, 15_000.0);
    }

    #[test]
    fn half_open_trial_verdict_checks_excess_tps_and_short_stream() {
        let health = NodeHealth::default(); // recover = 30
        assert!(half_open_trial_success(5_000.0, 100, Some(35.0), &health));
        assert!(!half_open_trial_success(5_000.0, 100, Some(20.0), &health));
        assert!(!half_open_trial_success(9_000.0, 100, Some(80.0), &health));
        assert!(half_open_trial_success(4_000.0, 4, None, &health));
        assert!(!half_open_trial_success(6_000.0, 4, None, &health));
    }

    #[test]
    fn half_open_does_not_spend_trial_on_non_dispatchable_active() {
        let now = Instant::now();
        let spec = cands(3);
        let candidates = make_candidates(&spec);
        let mut signals = vec![AdaptiveSignals::default(); 3];
        let mut circuit = PrimaryCircuit::new(now);
        circuit.open_from_closed(now);
        let later = now + Duration::from_secs(91);
        signals[0].cooling_down = true;
        let blocked = plan_adaptive_order(AdaptivePlanInput {
            alias: "G",
            active: 0,
            candidates: &candidates,
            signals: &signals,
            streaming: true,
            est_prompt_tokens: 1000,
            pin: None,
            primary_warm: false,
            primary_inflight: 0,
            request_seed: 1,
            now: later,
            circuit: &mut circuit,
        });
        assert_eq!(blocked.reason, AdaptiveReason::CircuitOpen);
        assert!(blocked.trial.is_none());
        assert_ne!(blocked.order[0], 0);
        // The lease must remain available once active becomes dispatchable.
        assert_eq!(circuit.state_at(later), CircuitState::Open);
        signals[0].cooling_down = false;
        let trial = plan_adaptive_order(AdaptivePlanInput {
            alias: "G",
            active: 0,
            candidates: &candidates,
            signals: &signals,
            streaming: true,
            est_prompt_tokens: 1000,
            pin: None,
            primary_warm: false,
            primary_inflight: 0,
            request_seed: 2,
            now: later,
            circuit: &mut circuit,
        });
        assert_eq!(trial.reason, AdaptiveReason::HalfOpenTrial);
        assert!(trial.trial.is_some());
        assert_eq!(trial.order[0], 0);
    }

    #[test]
    fn half_open_timeout_escalates_and_cancelled_trial_releases_cleanly() {
        let now = Instant::now();
        let mut circuit = PrimaryCircuit::new(now);
        circuit.open_from_closed(now);
        let after_90 = now + Duration::from_secs(90);
        let token = circuit.try_acquire_trial(true, after_90).unwrap();
        assert_eq!(circuit.state_at(after_90), CircuitState::HalfOpen);
        // Timeout during an active trial counts as a failed trial and escalates.
        circuit.open_or_extend(after_90 + Duration::from_secs(10));
        let escalated = circuit.status(after_90 + Duration::from_secs(10));
        assert_eq!(escalated.state, CircuitState::Open);
        assert_eq!(escalated.consecutive_opens, 2);
        assert_eq!(escalated.open_remaining_secs, 180);
        // A stale token cannot settle after escalation.
        assert!(!circuit.settle_trial(token, true, after_90 + Duration::from_secs(11)));

        let after_180 = after_90 + Duration::from_secs(10 + 181);
        let token2 = circuit.try_acquire_trial(true, after_180).unwrap();
        assert!(circuit.release_trial(token2, after_180 + Duration::from_secs(1)));
        let released = circuit.status(after_180 + Duration::from_secs(1));
        assert_eq!(released.state, CircuitState::Open);
        assert_eq!(released.consecutive_opens, 2);
        assert_eq!(released.open_remaining_secs, 0);
        let immediate = circuit.try_acquire_trial(true, after_180 + Duration::from_secs(1));
        assert!(immediate.is_some(), "cancelled trial must allow immediate retry");

        // Probe path is a documented no-op and must not shorten cooldown.
        let after_open = circuit.status(after_180 + Duration::from_secs(2));
        assert_eq!(after_open.state, CircuitState::HalfOpen);
        circuit.probe_noop();
        assert_eq!(
            circuit.state_at(after_180 + Duration::from_secs(2)),
            CircuitState::HalfOpen
        );
    }

    #[test]
    fn slow_first_token_and_tps_observe_open_only_closed() {
        let now = Instant::now();
        let mut state = AdaptiveState::new();
        let mut health = NodeHealth::default();
        health.fast_excess_samples = 1;
        health.fast_excess_queue = Some(26_000.0);
        assert!(state.observe_first_token(5, "m", 26_000.0, 0, health, now));
        assert_eq!(state.circuit_state(5, "m", now), CircuitState::Open);
        // Second observation does not change Open backoff.
        let before = state.circuit_status(5, "m", now);
        assert!(!state.observe_decode_tps(5, "m", 3.0, health, now + Duration::from_secs(1)));
        let after = state.circuit_status(5, "m", now + Duration::from_secs(1));
        assert!(after.open_remaining_secs <= before.open_remaining_secs);
    }
}
