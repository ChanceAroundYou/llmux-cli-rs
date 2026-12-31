//! Server-side data gathering for adaptive aggregate routing.
//!
//! All request identifiers are converted to one-way hashes before entering the
//! core planner; raw headers/body fields are never stored or returned. Protocol
//! eligibility reads only non-secret account endpoints (never API keys), and
//! cooldown uses the existing bounded suspension table. Perf anchors are seeded
//! once per node from a read-only 7-day healthy `usage_logs` window.

use std::collections::{HashMap, HashSet};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use axum::http::HeaderMap;
use serde_json::Value;
use sqlx::{FromRow, QueryBuilder, Row, SqlitePool};

use llmux_core::adaptive::PRIMARY_WARM_CACHE_TTL;
use llmux_core::aggregate::AggregateCandidate;
use llmux_core::perf::{global as perf_global, PerfFreshView, SeedSample, SeedStats};
use llmux_core::protocol::{self, AccountProtocolProfile, Protocol};
use llmux_core::session_affinity::{
    self, analyze_request, Ingress, RequestAnalysis, SessionPinRecord,
};
use llmux_core::smart_route::{
    self, CandidateAvailability, CandidateSignals, RequestHints, RouteCandidate, RoutePlan,
    RoutePlanInput, RouteStrategy,
};

use crate::app::AppState;

fn affinity_ingress(ingress: Protocol) -> Ingress {
    match ingress {
        Protocol::Messages => Ingress::Messages,
        Protocol::Responses => Ingress::Responses,
        Protocol::Chat => Ingress::ChatCompletions,
    }
}

/// Analyze one request into privacy-safe hashes/token estimates. The same
/// analysis is used by the dispatch loop for first-frame stickiness/warm-prefix
/// registrations and by the planner for pin lookup.
pub fn analyze_for_ingress(
    ingress: Protocol,
    headers: &HeaderMap,
    body: &Value,
) -> RequestAnalysis {
    analyze_request(affinity_ingress(ingress), headers, body)
}

/// Build core planner hints from an already-analyzed request. Raw identifiers
/// never enter this struct.
pub fn hints_for_analysis(analysis: &RequestAnalysis) -> RequestHints {
    RequestHints::new(
        analysis.conv_hash,
        analysis.prefix_hash,
        analysis.conv_hash.unwrap_or_else(|| analysis.request_seed()),
    )
}

#[derive(Debug, sqlx::FromRow)]
struct AccountProtocolRow {
    id: i64,
    #[sqlx(skip)]
    balance: Option<Value>,
    alias: String,
    category: String,
    base_url: Option<String>,
    anthropic_base_url: Option<String>,
    chat_endpoint: Option<String>,
    responses_endpoint: Option<String>,
    messages_endpoint: Option<String>,
    default_protocol: Option<String>,
    is_active: i64,
}

async fn load_accounts(
    pool: &SqlitePool,
    ids: &[i64],
    refresh: Option<&AppState>,
) -> Result<HashMap<i64, AccountProtocolRow>, sqlx::Error> {
    let mut out = HashMap::new();
    for chunk in ids.chunks(400) {
        let mut qb: QueryBuilder<'_, sqlx::Sqlite> = QueryBuilder::new(
            "SELECT id, alias, provider_id, balance_provider, limits_cache, unixepoch(limits_cache_updated_at) AS cache_ts, COALESCE(category, '') AS category, base_url, \
             anthropic_base_url, chat_endpoint, responses_endpoint, \
             messages_endpoint, default_protocol, COALESCE(is_active, 1) AS is_active \
             FROM accounts WHERE id IN (",
        );
        {
            let mut separated = qb.separated(", ");
            for id in chunk {
                separated.push_bind(*id);
            }
        }
        qb.push(")");
        for raw in qb.build().fetch_all(pool).await? {
            let mut row = AccountProtocolRow::from_row(&raw)?;
            if row.is_active != 0 {
                row.balance = crate::routes::accounts::fresh_balance(&raw, refresh.map(|state| (state, row.id))).ok();
            }
            out.insert(row.id, row);
        }
    }
    Ok(out)
}

/// Load traffic cooldown state. Query failure marks every candidate cooling
/// (fail-closed), matching the existing cooldown guard.
async fn load_cooling(
    pool: &SqlitePool,
    now_ms: i64,
    candidates: &[AggregateCandidate],
) -> Result<HashMap<i64, HashSet<String>>, sqlx::Error> {
    let mut out: HashMap<i64, HashSet<String>> = HashMap::new();
    // Use the (account_id, model) primary key. Two binds per candidate plus the clock.
    for chunk in candidates.chunks(400) {
        let mut qb = QueryBuilder::<sqlx::Sqlite>::new(
            "SELECT account_id, model FROM model_probe_suspensions WHERE traffic_suspended_until > "
        );
        qb.push_bind(now_ms).push(" AND (account_id, model) IN (VALUES ");
        for (i, c) in chunk.iter().enumerate() {
            if i != 0 { qb.push(","); }
            qb.push("(").push_bind(c.account_id).push(",").push_bind(&c.model).push(")");
        }
        qb.push(")");
        for row in qb.build().fetch_all(pool).await? {
            out.entry(row.try_get("account_id")?).or_default().insert(row.try_get("model")?);
        }
    }
    Ok(out)
}

fn availability_for(
    candidate: &AggregateCandidate,
    ingress: Protocol,
    body: &serde_json::Value,
    custom: bool,
    accounts: &HashMap<i64, AccountProtocolRow>,
    cooling: &HashMap<i64, HashSet<String>>,
) -> CandidateAvailability {
    let protocol_ok = accounts
        .get(&candidate.account_id)
        .filter(|row| row.is_active != 0)
        .map(|row| {
            let profile = AccountProtocolProfile {
                category: &row.category,
                base_url: row.base_url.as_deref(),
                anthropic_base_url: row.anthropic_base_url.as_deref(),
                chat_endpoint: row.chat_endpoint.as_deref(),
                responses_endpoint: row.responses_endpoint.as_deref(),
                messages_endpoint: row.messages_endpoint.as_deref(),
                default_protocol: row.default_protocol.as_deref(),
            };
            if llmux_core::adapters::Retirement::classify(
                profile.category,
                [
                    profile.base_url,
                    profile.chat_endpoint,
                    profile.responses_endpoint,
                    profile.messages_endpoint,
                    profile.anthropic_base_url,
                ],
            )
            .rejects(&candidate.model)
            {
                return false;
            }
            let model = super::compat::effective_model(profile.category, &candidate.model, body);
            let mut plan = protocol::plan_profile(ingress, row.id, &profile, &model);
            super::compat::preflight(&mut plan, ingress, &profile, &model, custom, body).is_ok()
                && !plan.is_empty()
        })
        .unwrap_or(false);
    let cooling_down = cooling
        .get(&candidate.account_id)
        .map(|models| models.contains(&candidate.model))
        .unwrap_or(false);
    CandidateAvailability {
        cooling_down,
        protocol_ok,
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Read recent successful streaming rows for one `(account, model)` and turn
/// them into perf seed samples. Bounded so a busy production node cannot load
/// unbounded history into memory at first use.
async fn load_seed_samples(
    pool: &SqlitePool,
    account_id: i64,
    model: &str,
    now_ms: i64,
) -> Result<Vec<SeedSample>, sqlx::Error> {
    const SEED_WINDOW_MS: i64 = 7 * 24 * 60 * 60 * 1000;
    const MAX_SEED_ROWS: i64 = 5_000;
    let since = now_ms.saturating_sub(SEED_WINDOW_MS);
    let rows = sqlx::query(
        "SELECT timestamp, ttft_ms, latency_ms, output_tokens \
         FROM usage_logs \
         WHERE account_id = ? AND model = ? AND is_stream = 1 AND success = 1 \
           AND timestamp >= ? AND ttft_ms IS NOT NULL AND output_tokens >= 8 \
           AND latency_ms - ttft_ms >= 500 \
         ORDER BY timestamp DESC LIMIT ?",
    )
    .bind(account_id)
    .bind(model)
    .bind(since)
    .bind(MAX_SEED_ROWS)
    .fetch_all(pool)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let timestamp: i64 = row.try_get("timestamp")?;
        let ttft_ms: i64 = row.try_get("ttft_ms")?;
        let latency_ms: i64 = row.try_get("latency_ms")?;
        let output_tokens: i64 = row.try_get("output_tokens")?;
        let decode_ms = latency_ms.saturating_sub(ttft_ms);
        if ttft_ms <= 0 || decode_ms <= 0 || output_tokens <= 0 {
            continue;
        }
        out.push(SeedSample {
            at_secs: timestamp.div_euclid(1000),
            ttft_ms: ttft_ms as f64,
            tps: output_tokens as f64 * 1000.0 / decode_ms as f64,
        });
    }
    Ok(out)
}

/// Seed every not-yet-initialized node from its 7-day healthy history. The
/// PerfRegistry check is repeated after the async query so a concurrent live
/// sample or another seeder can never be overwritten.
async fn ensure_nodes_seeded(
    pool: &SqlitePool,
    alias: &str,
    candidates: &[AggregateCandidate],
    now: Instant,
    now_ms: i64,
) {
    let mut seen = HashSet::new();
    for candidate in candidates {
        if candidate.account_id == 0 && candidate.model.is_empty() && candidate.via_aggregate.is_some() {
            continue;
        }
        if !seen.insert((candidate.account_id, candidate.model.clone())) {
            continue;
        }
        let needs = {
            let guard = perf_global().lock().unwrap_or_else(|e| e.into_inner());
            guard.needs_seeding(candidate.account_id, &candidate.model)
        };
        if !needs {
            continue;
        }
        let samples = match load_seed_samples(
            pool,
            candidate.account_id,
            &candidate.model,
            now_ms,
        )
        .await
        {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(
                    "🧠 [agg:{}] perf seed query failed for account {} model {}: {e} — neutral prior",
                    alias,
                    candidate.account_id,
                    candidate.model
                );
                Vec::new()
            }
        };
        let stats: SeedStats = {
            let mut guard = perf_global().lock().unwrap_or_else(|e| e.into_inner());
            if guard.needs_seeding(candidate.account_id, &candidate.model) {
                guard.seed_node(candidate.account_id, &candidate.model, &samples, now)
            } else {
                SeedStats::default()
            }
        };
        if stats.windows_total > 0 || !samples.is_empty() {
            tracing::debug!(
                "🧠 [agg:{}] perf seeded node {}/{} windows={} healthy_windows={} healthy_samples={} anchor={}",
                alias,
                candidate.account_id,
                candidate.model,
                stats.windows_total,
                stats.healthy_windows,
                stats.healthy_samples,
                stats.anchor_seeded
            );
        }
    }
}

/// Evaluate and record the latest bounded adaptive routing decision for one
/// aggregate dispatch. The dispatch loop applies `plan.order` in live mode;
/// shadow mode returns the unchanged base order while still recording the
/// observation-only suggestion.
#[allow(clippy::too_many_arguments)]
pub async fn evaluate_aggregate(
    state: &AppState,
    alias: &str,
    candidates: &[AggregateCandidate],
    strategy: RouteStrategy,
    active: usize,
    locked: bool,
    recovery: bool,
    ingress: Protocol,
    body: &serde_json::Value,
    custom: bool,
    streaming: bool,
    adaptive_enabled: bool,
    analysis: RequestAnalysis,
    observed_at: i64,
) -> RoutePlan {
    let len = candidates.len();
    let now = Instant::now();
    let smart_mode = smart_route::configured_mode();

    ensure_nodes_seeded(&state.pool, alias, candidates, now, observed_at).await;

    let histories = state
        .aggregate_router
        .lock()
        .unwrap()
        .candidate_history(alias, len);

    let (perf_views, healths): (Vec<PerfFreshView>, Vec<llmux_core::perf::NodeHealth>) = {
        let perf = perf_global();
        let guard = perf.lock().unwrap_or_else(|e| e.into_inner());
        let views = candidates
            .iter()
            .map(|c| guard.fresh_view(c.account_id, &c.model, now))
            .collect();
        let healths = candidates
            .iter()
            .map(|c| guard.node_health(c.account_id, &c.model, now))
            .collect();
        (views, healths)
    };

    let mut unique_ids: Vec<i64> = Vec::new();
    let mut seen = HashSet::new();
    for c in candidates {
        if seen.insert(c.account_id) {
            unique_ids.push(c.account_id);
        }
    }

    // Availability SQL is needed whenever adaptive can actually choose a
    // backup: adaptive + unlocked + at least one downstream candidate.
    let needs_availability =
        adaptive_enabled && strategy == RouteStrategy::Adaptive && !locked && active + 1 < len;
    let (accounts, cooling, availability_ok) = if needs_availability {
        let accounts = load_accounts(&state.pool, &unique_ids, Some(state)).await;
        let accounts_ok = accounts.is_ok();
        let accounts = accounts.unwrap_or_default();
        let cooling = load_cooling(&state.pool, observed_at, candidates).await;
        let cooling_ok = cooling.is_ok();
        let cooling = cooling.unwrap_or_default();
        if !accounts_ok || !cooling_ok {
            tracing::warn!(
                "🧠 [agg:{}] adaptive availability lookup failed (accounts_ok={} cooling_ok={}) — fail-closed",
                alias,
                accounts_ok,
                cooling_ok
            );
        }
        (accounts, cooling, accounts_ok && cooling_ok)
    } else {
        (HashMap::new(), HashMap::new(), true)
    };

    let route_candidates: Vec<RouteCandidate<'_>> = candidates
        .iter()
        .map(|c| RouteCandidate {
            account_id: c.account_id,
            account_alias: accounts.get(&c.account_id).map(|r| r.alias.as_str()),
            model: &c.model,
            stale_source: c.stale_source,
        })
        .collect();

    let signals: Vec<CandidateSignals> = candidates
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let availability = if !needs_availability {
                CandidateAvailability {
                    cooling_down: false,
                    protocol_ok: true,
                }
            } else if !availability_ok {
                CandidateAvailability {
                    cooling_down: true,
                    protocol_ok: false,
                }
            } else {
                availability_for(c, ingress, body, custom, &accounts, &cooling)
            };
            let quota = accounts.get(&c.account_id).and_then(|row| {
                let balance = row.balance.as_ref()?;
                let model = super::compat::effective_model(&row.category, &c.model, body);
                Some(smart_route::QuotaSignal::from_windows(balance, &model, observed_at))
            }).unwrap_or_default();
            CandidateSignals {
                quota,
                performance: perf_views.get(i).copied().unwrap_or_default(),
                health: healths.get(i).copied().unwrap_or_default(),
                history: histories.get(i).copied().unwrap_or_default(),
                availability,
            }
        })
        .collect();

    let (pin, primary_warm): (Option<SessionPinRecord>, bool) = {
        let affinity = session_affinity::global()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let pin = affinity.lookup_pin(alias, &analysis, now);
        let primary_warm = active < len
            && analysis.prefix_hash.is_some_and(|prefix| {
                affinity
                    .warm_cached_within(
                        candidates[active].account_id,
                        prefix,
                        now,
                        PRIMARY_WARM_CACHE_TTL,
                    )
                    .is_some_and(|cached| cached > 0)
            });
        (pin, primary_warm)
    };

    let mut router_guard = state.aggregate_router.lock().unwrap_or_else(|e| e.into_inner());
    let mut smart_registry = smart_route::global_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let primary_inflight = if active < len {
        smart_registry.in_flight_count(candidates[active].account_id, &candidates[active].model)
    } else {
        0
    };
    let mut breakers = llmux_core::adaptive::PrimaryCircuit::new(now);
    let circuit = if active < len {
        router_guard
            .adaptive
            .circuit_mut(candidates[active].account_id, &candidates[active].model, now)
    } else {
        &mut breakers
    };
    let input = RoutePlanInput {
        alias,
        strategy,
        mode: smart_mode,
        active,
        locked,
        recovery,
        streaming,
        adaptive_enabled,
        est_prompt_tokens: analysis.est_prompt_tokens,
        pin,
        primary_warm,
        primary_inflight,
        candidates: &route_candidates,
        signals: &signals,
        hints: hints_for_analysis(&analysis),
        observed_at,
        now,
        circuit,
    };
    smart_registry.plan(input)
}

#[cfg(test)]
mod automatic_protocol_tests {
    use super::*;

    #[tokio::test]
    async fn cooling_only_loads_requested_accounts_and_live_models() {
        let state = crate::test_state().await;
        for id in 1..=500 {
            sqlx::query("INSERT INTO model_probe_suspensions(account_id,model,traffic_suspended_until) VALUES (?, 'hot', 101), (?, 'expired', 100)")
                .bind(id).bind(id).execute(&state.pool).await.unwrap();
        }
        let ids = [1, 500];
        let candidates = ids.map(|account_id| AggregateCandidate {
            account_id, model: "hot".into(), ..Default::default()
        });
        let cooling = load_cooling(&state.pool, 100, &candidates).await.unwrap();
        assert_eq!(cooling.len(), ids.len());
        for id in ids { assert_eq!(cooling[&id], HashSet::from(["hot".to_string()])); }
        let mut batch = vec![AggregateCandidate { account_id: 1, model: "expired".into(), ..Default::default() }; 400];
        batch.push(candidates[1].clone());
        let cooling = load_cooling(&state.pool, 100, &batch).await.unwrap();
        assert_eq!(cooling.len(), 1);
        assert!(cooling.contains_key(&500));
    }

    #[tokio::test]
    async fn quota_loading_ignores_expired_failed_and_wrong_provider_caches() {
        let state = crate::test_state().await;
        for (age, provider, failed, expected) in [
            (0, "codex", false, true), (-300, "codex", false, false),
            (0, "codex", true, false), (0, "none", false, false), (0, "newapi", false, false),
        ] {
            let cache = serde_json::json!({"ok":true,"provider":"chatgpt","refresh_failed":failed});
            let id = sqlx::query("INSERT INTO accounts(alias,provider_id,api_key,balance_provider,limits_cache,limits_cache_updated_at) VALUES(?,'custom','',?,?,datetime('now', ?))")
                .bind(format!("{age}-{provider}-{failed}")).bind(provider).bind(cache.to_string())
                .bind(format!("{age} seconds")).execute(&state.pool).await.unwrap().last_insert_rowid();
            let accounts = load_accounts(&state.pool, &[id], None).await.unwrap();
            assert_eq!(accounts[&id].balance.is_some(), expected, "{age}-{provider}-{failed}");
        }
    }

    #[test]
    fn availability_ignores_legacy_forced_protocol_but_respects_inactive_and_cooling() {
        let candidate = AggregateCandidate { account_id: 7, model: "m".into(), upstream_api: Some("chat".into()), ..Default::default() };
        let row = AccountProtocolRow {
            balance: None,
            id: 7, alias: "a".into(), category: "custom".into(), base_url: None,
            anthropic_base_url: None, chat_endpoint: None,
            responses_endpoint: Some("http://localhost/v1/responses".into()),
            messages_endpoint: None, default_protocol: Some("chat".into()), is_active: 1,
        };
        let mut accounts = HashMap::from([(7, row)]);
        let mut cooling = HashMap::new();
        assert!(availability_for(&candidate, Protocol::Chat, &serde_json::Value::Null, false, &accounts, &cooling).protocol_ok);
        cooling.insert(7, HashSet::from(["m".to_string()]));
        assert!(availability_for(&candidate, Protocol::Chat, &serde_json::Value::Null, false, &accounts, &cooling).cooling_down);
        accounts.get_mut(&7).unwrap().is_active = 0;
        assert!(!availability_for(&candidate, Protocol::Chat, &serde_json::Value::Null, false, &accounts, &cooling).protocol_ok);
    }
    #[test]
    fn smart_availability_tracks_model_rejections_and_native_endpoints() {
        let id = 988712;
        let mut candidate = AggregateCandidate { account_id: id, model: "one".into(), ..Default::default() };
        let row = AccountProtocolRow {
            balance: None,
            id, alias: "a".into(), category: "codex".into(), base_url: None,
            anthropic_base_url: None, chat_endpoint: None, responses_endpoint: None,
            messages_endpoint: None, default_protocol: None, is_active: 1,
        };
        let mut accounts = HashMap::from([(id, row)]);
        let available = |c: &AggregateCandidate, rows: &HashMap<i64, AccountProtocolRow>| {
            availability_for(c, Protocol::Chat, &serde_json::Value::Null, false, rows, &HashMap::new()).protocol_ok
        };
        let mut account = llmux_core::adapters::Account {
            id, alias: "a".into(), category: "codex".into(), provider_id: "codex".into(),
            api_key: String::new(), codex_auth_json: String::new(), base_url: None,
            anthropic_base_url: None, chat_endpoint: None, responses_endpoint: None,
            messages_endpoint: None, default_protocol: None, is_active: 1, weight: 1,
            openai_compatible: 1, balance_provider: String::new(), balance_auth: String::new(),
        };
        assert!(available(&candidate, &accounts));
        protocol::observe_protocol(&account, "one", Protocol::Responses, false, Instant::now());
        assert!(protocol::plan_protocols(None, &account, "one").is_empty());
        assert!(!available(&candidate, &accounts));
        candidate.model = "two".into();
        assert!(available(&candidate, &accounts));
        candidate.model = "one".into();
        protocol::invalidate_account(id);
        assert!(available(&candidate, &accounts));
        let row = accounts.get_mut(&id).unwrap();
        row.category = "custom".into();
        row.chat_endpoint = Some("http://localhost/chat".into());
        row.responses_endpoint = Some("http://localhost/responses".into());
        account.category = row.category.clone();
        account.chat_endpoint = row.chat_endpoint.clone();
        account.responses_endpoint = row.responses_endpoint.clone();
        protocol::observe_protocol(&account, "one", Protocol::Chat, false, Instant::now());
        assert!(available(&candidate, &accounts));
        protocol::observe_protocol(&account, "one", Protocol::Responses, false, Instant::now());
        assert!(!available(&candidate, &accounts));
        accounts.get_mut(&id).unwrap().chat_endpoint = Some("http://localhost/new".into());
        assert!(available(&candidate, &accounts));
        protocol::invalidate_account(id);
    }

}
