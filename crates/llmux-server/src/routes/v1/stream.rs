use std::time::Instant;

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
    settled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// In-flight concurrency guard for the winning upstream call. Kept in the
    /// tracker so a streaming response holds it until the async stream task
    /// drops its last tracker clone.
    smart_in_flight: Option<std::sync::Arc<llmux_core::smart_route::InFlightGuard>>,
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
            settled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            smart_in_flight: None,
        }
    }

    pub(crate) fn set_in_flight(&mut self, guard: llmux_core::smart_route::InFlightGuard) {
        self.smart_in_flight = Some(std::sync::Arc::new(guard));
    }

    pub(crate) async fn finish(&self, outcome: StreamOutcome) {
        if self
            .settled
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        match outcome {
            StreamOutcome::Completed => {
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
                self.router
                    .lock()
                    .unwrap()
                    .note_candidate_failure(&self.alias, self.hit, self.len);
            }
            StreamOutcome::Cancelled => {
                tracing::info!(
                    "🔀 [agg:{}] stream candidate {} cancelled downstream — neutral outcome",
                    self.alias,
                    self.hit
                );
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
