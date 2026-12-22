//! Server-side data gathering for smart aggregate routing.
//!
//! All request identifiers are converted to one-way hashes before entering the
//! core planner; raw headers/body fields are never stored or returned. Protocol
//! eligibility reads only non-secret account endpoints (never API keys), and
//! cooldown uses the existing bounded suspension table.

use std::collections::{HashMap, HashSet};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use axum::http::HeaderMap;
use serde_json::Value;
use sqlx::{QueryBuilder, Row, SqlitePool};

use llmux_core::aggregate::AggregateCandidate;
use llmux_core::perf::global as perf_global;
use llmux_core::protocol::{self, AccountProtocolProfile, DownstreamMode, Protocol};
use llmux_core::smart_route::{
    self, hash_hint, CandidateAvailability, CandidateSignals, RequestHints, RouteCandidate,
    RoutePlan, RoutePlanInput, RouteStrategy,
};

use crate::app::AppState;

const SESSION_HEADERS: &[&str] = &[
    "x-session-id",
    "x-conversation-id",
    "x-thread-id",
    "x-client-session-id",
    "x-session-affinity",
    "session-id",
];

const CACHE_KEY_HEADERS: &[&str] = &["x-prompt-cache-key", "x-cache-key"];

fn tagged_hint(tag: &[u8], bytes: &[u8]) -> u64 {
    let mut buf = Vec::with_capacity(tag.len() + 1 + bytes.len());
    buf.extend_from_slice(tag);
    buf.push(0);
    buf.extend_from_slice(bytes);
    hash_hint(&buf)
}

fn tagged_value_hint(tag: &str, value: &Value) -> Option<u64> {
    match value {
        Value::String(s) if !s.is_empty() => Some(tagged_hint(tag.as_bytes(), s.as_bytes())),
        Value::Number(n) => Some(tagged_hint(tag.as_bytes(), n.to_string().as_bytes())),
        _ => None,
    }
}

fn header_hint(headers: &HeaderMap, names: &[&str], tag: &str) -> Option<u64> {
    for name in names {
        if let Some(value) = headers.get(*name) {
            let bytes = value.as_bytes();
            if !bytes.is_empty() {
                return Some(tagged_hint(tag.as_bytes(), bytes));
            }
        }
    }
    None
}

fn field_hint(body: &Value, names: &[&str], tag: &str) -> Option<u64> {
    for names_try in [body, body.get("metadata").unwrap_or(&Value::Null)] {
        for name in names {
            if let Some(v) = names_try.get(*name) {
                if let Some(hash) = tagged_value_hint(&format!("{tag}:{name}"), v) {
                    return Some(hash);
                }
            }
        }
    }
    None
}

/// Hash privacy-sensitive request identifiers into bounded hints. Raw body or
/// header content never leaves this function and is never logged.
pub fn request_hints(headers: &HeaderMap, body: &Value) -> RequestHints {
    let session = header_hint(headers, SESSION_HEADERS, "session")
        .or_else(|| {
            field_hint(
                body,
                &[
                    "session_id",
                    "conversation_id",
                    "thread_id",
                    "session",
                    "user_id",
                    "user",
                ],
                "session",
            )
        });

    let explicit_cache = header_hint(headers, CACHE_KEY_HEADERS, "cache").or_else(|| {
        field_hint(
            body,
            &[
                "prompt_cache_key",
                "cache_key",
                "cache_salt",
            ],
            "cache",
        )
    });

    let (system_hash, first_user_hash) = super::cache_attr::hashes(body);
    let (request_seed, prefix_cache) = if system_hash == 0 && first_user_hash == 0 {
        (1, None)
    } else {
        let mut raw = [0u8; 16];
        raw[..8].copy_from_slice(&system_hash.to_le_bytes());
        raw[8..].copy_from_slice(&first_user_hash.to_le_bytes());
        let seed = hash_hint(&raw);
        (seed, Some(tagged_hint(b"prefix", &raw)))
    };

    RequestHints::new(session, explicit_cache.or(prefix_cache), request_seed)
}

#[derive(Debug, sqlx::FromRow)]
struct AccountProtocolRow {
    id: i64,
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
) -> Result<HashMap<i64, AccountProtocolRow>, sqlx::Error> {
    let mut out = HashMap::new();
    for chunk in ids.chunks(400) {
        let mut qb: QueryBuilder<'_, sqlx::Sqlite> = QueryBuilder::new(
            "SELECT id, alias, category, base_url, anthropic_base_url, chat_endpoint, \
             responses_endpoint, messages_endpoint, default_protocol, is_active \
             FROM accounts WHERE id IN (",
        );
        {
            let mut separated = qb.separated(", ");
            for id in chunk {
                separated.push_bind(*id);
            }
        }
        qb.push(")");
        let rows: Vec<AccountProtocolRow> = qb.build_query_as().fetch_all(pool).await?;
        for row in rows {
            out.insert(row.id, row);
        }
    }
    Ok(out)
}

/// Load traffic cooldown state. Query failure marks every candidate cooling
/// (fail-closed), matching the existing cooldown guard.
async fn load_cooling(pool: &SqlitePool, now_ms: i64) -> Result<HashMap<i64, HashSet<String>>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT account_id, model FROM model_probe_suspensions \
         WHERE traffic_suspended_until > ?",
    )
    .bind(now_ms)
    .fetch_all(pool)
    .await?;
    let mut out: HashMap<i64, HashSet<String>> = HashMap::new();
    for row in rows {
        let account_id: i64 = row.try_get("account_id")?;
        let model: String = row.try_get("model")?;
        out.entry(account_id).or_default().insert(model);
    }
    Ok(out)
}

fn availability_for(
    candidate: &AggregateCandidate,
    ingress: Protocol,
    mode: DownstreamMode,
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
            if llmux_core::adapters::Retirement::classify(profile.category, [profile.base_url,
                profile.chat_endpoint, profile.responses_endpoint, profile.messages_endpoint, profile.anthropic_base_url])
                .rejects(&candidate.model) { return false; }
            let target = protocol::target_protocol_profile(ingress, mode, &profile);
            protocol::supports_profile(&profile, target)
        })
        .unwrap_or(false);
    let cooling_down = cooling
        .get(&candidate.account_id)
        .map(|models| models.contains(&candidate.model))
        .unwrap_or(false);
    CandidateAvailability { cooling_down, protocol_ok }
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Evaluate and record the latest bounded smart-routing decision for one
/// aggregate dispatch. The caller applies `plan.live_target` only in live mode
/// and only after the existing adaptive split produced a backup target.
#[allow(clippy::too_many_arguments)]
pub async fn evaluate_aggregate(
    state: &AppState,
    alias: &str,
    candidates: &[AggregateCandidate],
    strategy: RouteStrategy,
    active: usize,
    locked: bool,
    spill_triggered: bool,
    original_target: Option<usize>,
    recovery: bool,
    ingress: Protocol,
    mode: DownstreamMode,
    headers: &HeaderMap,
    body: &Value,
    observed_at: i64,
) -> RoutePlan {
    let len = candidates.len();
    let now = Instant::now();
    let smart_mode = smart_route::configured_mode();

    let histories = state
        .aggregate_router
        .lock()
        .unwrap()
        .candidate_history(alias, len);

    let perf_views: Vec<llmux_core::perf::PerfFreshView> = {
        let perf = perf_global();
        let guard = perf.lock().unwrap_or_else(|e| e.into_inner());
        candidates
            .iter()
            .map(|c| guard.fresh_view(c.account_id, &c.model, now))
            .collect()
    };

    let mut unique_ids: Vec<i64> = Vec::new();
    let mut seen = HashSet::new();
    for c in candidates {
        if seen.insert(c.account_id) {
            unique_ids.push(c.account_id);
        }
    }

    // Availability SQL is only needed when smart routing can actually pick a
    // backup: adaptive + unlocked + an existing spill trigger. Non-adaptive,
    // locked, and no-spill dispatches keep the hot path free of these queries.
    let needs_availability = strategy == RouteStrategy::Adaptive && !locked && spill_triggered;
    let (accounts, cooling, availability_ok) = if needs_availability {
        let accounts = load_accounts(&state.pool, &unique_ids).await;
        let accounts_ok = accounts.is_ok();
        let accounts = accounts.unwrap_or_default();
        let cooling = load_cooling(&state.pool, observed_at).await;
        let cooling_ok = cooling.is_ok();
        let cooling = cooling.unwrap_or_default();
        if !accounts_ok || !cooling_ok {
            tracing::warn!(
                "🧠 [agg:{}] smart route availability lookup failed (accounts_ok={} cooling_ok={}) — fail-closed",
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
                // No backup selection can happen; treat the configured target as
                // plan-eligible without adding availability queries to the hot path.
                CandidateAvailability { cooling_down: false, protocol_ok: true }
            } else if !availability_ok {
                CandidateAvailability { cooling_down: true, protocol_ok: false }
            } else {
                availability_for(c, ingress, mode, &accounts, &cooling)
            };
            CandidateSignals {
                performance: perf_views.get(i).copied().unwrap_or_default(),
                history: histories.get(i).copied().unwrap_or_default(),
                availability,
            }
        })
        .collect();

    let hints = request_hints(headers, body);
    let input = RoutePlanInput {
        alias,
        strategy,
        mode: smart_mode,
        active,
        locked,
        recovery,
        spill_triggered,
        original_target,
        candidates: &route_candidates,
        signals: &signals,
        hints,
        observed_at,
        now,
    };
    let plan = smart_route::global_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .plan(input);
    plan
}
