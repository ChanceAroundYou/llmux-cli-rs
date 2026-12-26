use std::time::Instant;

use llmux_core::adaptive::{half_open_trial_success, TrialToken};
use llmux_core::session_affinity::RequestAnalysis;

/// How a streaming aggregate response actually ended.
///
/// The aggregate dispatcher knows the upstream only once HTTP headers arrive.
/// A 200 only means the candidate accepted the request, not that the stream
/// reached a successful terminal event. Promotion/migration is therefore
/// deferred to actual terminal completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamOutcome {
    Completed,
    Failed,
    Truncated,
    Cancelled,
}

#[derive(Clone, Copy, Default)]
struct StreamMetrics {
    output_tokens: i64,
    ttft_ms: Option<i64>,
    latency_ms: i64,
    success: bool,
}

#[derive(Clone)]
struct AdaptiveStreamState {
    adaptive_enabled: bool,
    live_adaptive: bool,
    active: usize,
    account_id: i64,
    model: String,
    analysis: RequestAnalysis,
    uncached_est_tokens: u32,
    first_frame_excess_ms: Option<f64>,
    metrics: Option<StreamMetrics>,
}

/// Deferred aggregate-candidate outcome for one streaming response.
///
/// `Completed` records success and runs the normal three-confirm migration;
/// `Failed`/`Truncated` mark the candidate failed without advancing `active`;
/// `Cancelled` means the downstream went away and is neutral to the upstream
/// candidate. `settled` makes the outcome idempotent across early-return paths
/// in the streaming task.
#[derive(Clone)]
pub(crate) struct AggregateStreamTracker {
    alias: String,
    hit: usize,
    len: usize,
    anchor_attempted: bool,
    router: std::sync::Arc<std::sync::Mutex<llmux_core::aggregate::AggregateRouter>>,
    pool: sqlx::SqlitePool,
    pub(crate) decision: Option<llmux_core::smart_route::StreamDecision>,
    settled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// In-flight concurrency guard for the winning upstream call. Kept in the
    /// tracker so a streaming response holds it until the async stream task
    /// drops its last tracker clone.
    smart_in_flight: Option<std::sync::Arc<llmux_core::smart_route::InFlightGuard>>,
    adaptive: std::sync::Arc<std::sync::Mutex<Option<AdaptiveStreamState>>>,
    trial: std::sync::Arc<std::sync::Mutex<Option<TrialToken>>>,
}

impl AggregateStreamTracker {
    pub(crate) fn new(
        alias: String,
        hit: usize,
        len: usize,
        anchor_attempted: bool,
        router: std::sync::Arc<std::sync::Mutex<llmux_core::aggregate::AggregateRouter>>,
        pool: sqlx::SqlitePool,
    ) -> Self {
        Self {
            alias,
            hit,
            len,
            anchor_attempted,
            router,
            pool,
            decision: None,
            settled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            smart_in_flight: None,
            adaptive: std::sync::Arc::new(std::sync::Mutex::new(None)),
            trial: std::sync::Arc::new(std::sync::Mutex::new(None)),
        }
    }

    pub(crate) fn set_in_flight(&mut self, guard: llmux_core::smart_route::InFlightGuard) {
        self.smart_in_flight = Some(std::sync::Arc::new(guard));
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn set_adaptive(
        &mut self,
        adaptive_enabled: bool,
        live_adaptive: bool,
        analysis: RequestAnalysis,
        uncached_est_tokens: u32,
        first_frame_excess_ms: Option<f64>,
        active: usize,
        account_id: i64,
        model: String,
    ) {
        let mut guard = self
            .adaptive
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some(AdaptiveStreamState {
            adaptive_enabled,
            live_adaptive,
            active,
            account_id,
            model,
            analysis,
            uncached_est_tokens,
            first_frame_excess_ms,
            metrics: None,
        });
    }

    pub(crate) fn set_trial(&mut self, token: Option<TrialToken>) {
        let mut guard = self.trial.lock().unwrap_or_else(|e| e.into_inner());
        *guard = token;
    }

    /// Capture the converter's terminal usage snapshot before outcome reporting
    /// so half-open trial completion and circuit observations use real metrics.
    pub(crate) fn note_metrics(
        &self,
        output_tokens: i64,
        ttft_ms: Option<i64>,
        latency_ms: i64,
        success: bool,
    ) {
        let mut guard = self
            .adaptive
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(state) = guard.as_mut() {
            state.metrics = Some(StreamMetrics {
                output_tokens,
                ttft_ms,
                latency_ms,
                success,
            });
        }
    }

    fn adaptive_snapshot(
        &self,
    ) -> Option<(
        bool,
        bool,
        usize,
        i64,
        String,
        RequestAnalysis,
        u32,
        Option<f64>,
        Option<StreamMetrics>,
    )> {
        let mut guard = self
            .adaptive
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.as_mut().map(|state| {
            (
                state.adaptive_enabled,
                state.live_adaptive,
                state.active,
                state.account_id,
                state.model.clone(),
                state.analysis,
                state.uncached_est_tokens,
                state.first_frame_excess_ms,
                state.metrics.take(),
            )
        })
    }

    pub(crate) async fn finish(&self, outcome: StreamOutcome) {
        if self
            .settled
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        if let Some(decision) = &self.decision {
            use llmux_core::smart_route::DispatchStatus as Status;
            decision.finish(match outcome {
                StreamOutcome::Completed => Status::StreamCompleted,
                StreamOutcome::Failed => Status::StreamFailed,
                StreamOutcome::Truncated => Status::StreamTruncated,
                StreamOutcome::Cancelled => Status::StreamCancelled,
            });
        }
        let snapshot = self.adaptive_snapshot();
        let trial_token = self
            .trial
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        match outcome {
            StreamOutcome::Completed => {
                if let Some((
                    adaptive_enabled,
                    live_adaptive,
                    active,
                    account_id,
                    model,
                    analysis,
                    uncached_est_tokens,
                    gated_excess_ms,
                    metrics,
                )) = snapshot.clone()
                {
                    if adaptive_enabled {
                        let now = Instant::now();
                        let metrics_present = metrics.is_some();
                        let metrics = metrics.unwrap_or_default();
                        let output_tokens = metrics.output_tokens.max(0) as u32;
                        let ttft_ms = metrics.ttft_ms;
                        let decode_ms = metrics
                            .latency_ms
                            .saturating_sub(ttft_ms.unwrap_or(metrics.latency_ms));
                        let tps = (metrics.success
                            && decode_ms >= 500
                            && metrics.output_tokens >= 8)
                            .then(|| output_tokens as f64 / (decode_ms as f64 / 1000.0));
                        let gated = gated_excess_ms.is_some();
                        let first_frame_excess_ms = gated_excess_ms.unwrap_or_else(|| {
                            ttft_ms
                                .map(|ttft| {
                                    (ttft as f64
                                        - f64::from(uncached_est_tokens) * 1000.0 / 2200.0)
                                        .max(0.0)
                                })
                                .unwrap_or(f64::INFINITY)
                        });
                        let health_after =
                            if let Ok(mut reg) = llmux_core::perf::global().lock() {
                                if !gated {
                                    if let Some(ttft) = ttft_ms {
                                        reg.record_first_token(
                                            account_id,
                                            &model,
                                            ttft as f64,
                                            uncached_est_tokens,
                                            now,
                                        );
                                    }
                                }
                                if let Some(tps) = tps {
                                    reg.record_decode_tps(account_id, &model, tps, now);
                                }
                                reg.node_health(account_id, &model, now)
                            } else {
                                Default::default()
                            };
                        let mut opened_by_ttft = false;
                        let mut opened_by_tps = false;
                        let mut trial_settled: Option<(bool, bool)> = None;
                        let switched = {
                            let mut router = self.router.lock().unwrap();
                            router.note_candidate_success(&self.alias, self.hit, self.len);
                            let switched = router.record_request_outcome(
                                &self.alias,
                                self.hit,
                                self.len,
                                now,
                                self.anchor_attempted,
                            );
                            if live_adaptive && self.hit == active {
                                if !gated {
                                    if let Some(ttft) = ttft_ms {
                                        opened_by_ttft = router.adaptive.observe_first_token(
                                            account_id,
                                            &model,
                                            ttft as f64,
                                            uncached_est_tokens,
                                            health_after,
                                            now,
                                        );
                                    }
                                }
                                if let Some(tps) = tps {
                                    opened_by_tps = router.adaptive.observe_decode_tps(
                                        account_id,
                                        &model,
                                        tps,
                                        health_after,
                                        now,
                                    );
                                }
                            }
                            if let Some(token) = trial_token {
                                let trial_success = metrics_present
                                    && half_open_trial_success(
                                        first_frame_excess_ms,
                                        output_tokens,
                                        tps,
                                        &health_after,
                                    );
                                let settled = router
                                    .adaptive
                                    .circuit_mut(account_id, &model, now)
                                    .settle_trial(token, trial_success, now);
                                if settled {
                                    trial_settled = Some((trial_success, true));
                                }
                            }
                            switched
                        };
                        if let Ok(mut aff) = llmux_core::session_affinity::global().lock() {
                            aff.pin_session(
                                &self.alias,
                                &analysis,
                                account_id,
                                &model,
                                now,
                            );
                            if !gated {
                                aff.preupdate_warm(account_id, &analysis, now);
                            }
                        }
                        if opened_by_ttft || opened_by_tps {
                            tracing::info!(
                                "⛔ [agg:{}] 主候选 #{} ({}/{}) 流式性能越界 → 软断路 Open",
                                self.alias,
                                active,
                                account_id,
                                model
                            );
                        }
                        if let Some((success, _)) = trial_settled {
                            if success {
                                tracing::info!(
                                    "✅ [agg:{}] HalfOpen 试水成功 → Closed",
                                    self.alias
                                );
                            } else {
                                tracing::warn!(
                                    "❌ [agg:{}] HalfOpen 试水未达标 → 重新 Open",
                                    self.alias
                                );
                            }
                        }
                        if switched {
                            tracing::info!(
                                "🔀 [agg:{}] stream candidate {} completed — V migrated",
                                self.alias,
                                self.hit
                            );
                            llmux_core::aggregate::persist_active(
                                &self.pool,
                                &self.alias,
                                self.hit,
                            )
                            .await;
                        }
                        return;
                    }
                }
                let switched = {
                    let mut router = self.router.lock().unwrap();
                    router.note_candidate_success(&self.alias, self.hit, self.len);
                    router.record_request_outcome(
                        &self.alias,
                        self.hit,
                        self.len,
                        Instant::now(),
                        self.anchor_attempted,
                    )
                };
                if switched {
                    tracing::info!(
                        "🔀 [agg:{}] stream candidate {} completed — V migrated",
                        self.alias,
                        self.hit
                    );
                    llmux_core::aggregate::persist_active(&self.pool, &self.alias, self.hit).await;
                }
            }
            StreamOutcome::Failed | StreamOutcome::Truncated => {
                let label = match outcome {
                    StreamOutcome::Failed => "failed",
                    StreamOutcome::Truncated => "truncated",
                    _ => unreachable!(),
                };
                tracing::warn!(
                    "🔀 [agg:{}] stream candidate {} {label} before terminal success — no migration",
                    self.alias,
                    self.hit
                );
                let mut router = self.router.lock().unwrap();
                router.note_candidate_failure(&self.alias, self.hit, self.len);
                if let Some(token) = trial_token {
                    if let Some((_, _, _, account_id, model, _, _, _, _)) = snapshot {
                        let now = Instant::now();
                        router
                            .adaptive
                            .circuit_mut(account_id, &model, now)
                            .settle_trial(token, false, now);
                    }
                }
            }
            StreamOutcome::Cancelled => {
                tracing::info!(
                    "🔀 [agg:{}] stream candidate {} cancelled downstream — neutral outcome",
                    self.alias,
                    self.hit
                );
                if let Some(token) = trial_token {
                    if let Some((_, _, _, account_id, model, _, _, _, _)) = snapshot {
                        let now = Instant::now();
                        self.router
                            .lock()
                            .unwrap()
                            .adaptive
                            .circuit_mut(account_id, &model, now)
                            .release_trial(token, now);
                    }
                }
            }
        }
    }
}

pub(crate) async fn report_stream_outcome(
    tracker: Option<&AggregateStreamTracker>,
    outcome: StreamOutcome,
) {
    if let Some(tracker) = tracker {
        tracker.finish(outcome).await;
    }
}
/// Only a successfully queued content frame counts, not role, start or finish events.
pub(super) async fn send_event(
    tx: &tokio::sync::mpsc::Sender<Result<bytes::Bytes, axum::Error>>,
    event: bytes::Bytes,
    ttft: &mut Option<i64>,
    start: Instant,
) -> bool {
    let generated = ttft.is_none() && llmux_core::streaming::sse_has_generated_content(&event);
    if tx.send(Ok(event)).await.is_err() { return false; }
    if generated { *ttft = Some(start.elapsed().as_millis() as i64); }
    true
}
