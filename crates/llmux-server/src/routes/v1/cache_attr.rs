//! P2 cache-hit attribution.
//!
//! The real KV cache lives in basalt, keyed by an exact token-prefix hash; llmux
//! cannot see it. But `usage_logs` already carries the split — `input_tokens` is
//! the re-prefill "read" length, `cache_read_input_tokens` is the reused prefix.
//! This module turns that per-request split into a coarse classification of *why*
//! a request re-prefilled, keyed by `(api_key_id, client_ip, prefix_hash)` where
//! `prefix_hash` covers `system` + the first `user` message — the bytes that must
//! stay byte-stable for basalt to reuse KV across turns/sessions.
//!
//! `fork_offset = last_total − reused`: how many tokens of this request's prompt
//! were *already seen* on this lineage but had to be recomputed. Zero means the
//! cached prefix was fully reused (a clean append); positive means the tail past
//! the cached prefix was dropped and re-prefilled.
//!
//! Classification (labels read off the `[cache] … kind=` log line):
//! - `no_match` — no prior lineage for this prefix: cold start.
//! - `partial`  — same lineage, `fork_offset ≥ FORK_THRESHOLD`: prefix reused but
//!   the tail was recomputed (the dominant waste when a history forks).
//! - `variant`  — same `(key, ip)` was recently talking with a *different* prefix:
//!   the system prompt / first user bytes drifted, isolating a new lineage.
//! - `extend`   — same lineage, `fork_offset < FORK_THRESHOLD`: clean append, no waste.
//!
//! The `extend` bucket is the "no waste" baseline — without it the three waste
//! rates above would be diluted by every healthy turn and become unreadable.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;

/// A lineage untouched for longer than this is treated as expired, so a returning
/// user is classified `no_match` rather than a stale `partial`. 30 min.
const LINEAGE_TTL: Duration = Duration::from_secs(30 * 60);
/// `fork_offset` below this many tokens is a clean append (mostly new tail).
const FORK_THRESHOLD: i64 = 256;
/// Bound on tracked entries; exceeding it drops the whole map (cheap, and the
/// registry is a diagnostic, not a system of record).
const MAX_ENTRIES: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheKind {
    NoMatch,
    Partial,
    Variant,
    Extend,
}

impl CacheKind {
    pub fn as_str(self) -> &'static str {
        match self {
            CacheKind::NoMatch => "no_match",
            CacheKind::Partial => "partial",
            CacheKind::Variant => "variant",
            CacheKind::Extend => "extend",
        }
    }
}

struct Lineage {
    last_total: i64,
    last_seen: Instant,
}

struct Client {
    prefix_hash: u64,
    last_seen: Instant,
}

#[derive(Default)]
struct Registry {
    lineages: HashMap<(Option<i64>, Option<String>, u64), Lineage>,
    clients: HashMap<(Option<i64>, Option<String>), Client>,
}

fn registry() -> &'static Mutex<Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Registry::default()))
}

/// Hash of the token prefix that must stay byte-stable for KV reuse:
/// `system` + the first `user` message. Hashing the serialized `Value` is a
/// faithful proxy — serde preserves the client's own object key order, so any
/// formatting change the client actually sent will (correctly) change the hash.
pub fn prefix_hash(v: &Value) -> u64 {
    let mut h = DefaultHasher::new();
    if let Some(sys) = v.get("system") {
        sys.to_string().hash(&mut h);
    }
    if let Some(msgs) = v.get("messages").and_then(Value::as_array) {
        if let Some(first_user) = msgs
            .iter()
            .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        {
            first_user.to_string().hash(&mut h);
        }
    }
    h.finish()
}

/// Record one successful request and classify it against prior traffic.
/// `reused` = `cache_read_input_tokens`; `total` = full prompt length
/// (`input + cache_read + cache_creation`). Returns `(kind, fork_offset)`.
pub fn observe(
    api_key_id: Option<i64>,
    client_ip: Option<&str>,
    prefix: u64,
    total: i64,
    reused: i64,
) -> (CacheKind, i64) {
    let now = Instant::now();
    let ip = client_ip.map(str::to_string);
    let lineage_key = (api_key_id, ip.clone(), prefix);
    let client_key = (api_key_id, ip);

    let mut reg = registry().lock().unwrap();
    if reg.lineages.len() >= MAX_ENTRIES {
        reg.lineages.clear();
    }
    if reg.clients.len() >= MAX_ENTRIES {
        reg.clients.clear();
    }

    // Did this (key, ip) recently talk with a *different* prefix? → variant.
    let variant = reg.clients.get(&client_key).is_some_and(|c| {
        c.prefix_hash != prefix && now.duration_since(c.last_seen) < LINEAGE_TTL
    });

    // Prior total for this exact lineage (only if fresh).
    let last_total = reg
        .lineages
        .get(&lineage_key)
        .and_then(|l| (now.duration_since(l.last_seen) < LINEAGE_TTL).then_some(l.last_total));

    let fork_off = last_total.map_or(0, |prev| (prev - reused).max(0));

    let kind = match last_total {
        Some(_) if fork_off >= FORK_THRESHOLD => CacheKind::Partial,
        Some(_) => CacheKind::Extend,
        None if variant => CacheKind::Variant,
        None => CacheKind::NoMatch,
    };

    let new_total = last_total.map_or(total, |p| p.max(total));
    reg.lineages.insert(
        lineage_key,
        Lineage { last_total: new_total, last_seen: now },
    );
    reg.clients.insert(client_key, Client { prefix_hash: prefix, last_seen: now });

    (kind, fork_off)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn v(system: &str, first_user: &str) -> Value {
        json!({
            "system": system,
            "messages": [{"role": "user", "content": first_user}]
        })
    }

    #[test]
    fn prefix_hash_is_stable_for_same_bytes_and_differs_for_content() {
        assert_eq!(prefix_hash(&v("S", "u1")), prefix_hash(&v("S", "u1")));
        assert_ne!(prefix_hash(&v("S", "u1")), prefix_hash(&v("S", "u2")));
        assert_ne!(prefix_hash(&v("S1", "u1")), prefix_hash(&v("S2", "u1")));
        // First user only — later turns don't affect the prefix.
        let mut a = v("S", "u1");
        a["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role": "user", "content": "later"}));
        assert_eq!(prefix_hash(&v("S", "u1")), prefix_hash(&a));
    }

    #[test]
    fn classification_covers_all_four_kinds() {
        // Unique key space per assertion so the global registry never collides.
        let k = 7001;
        // cold
        assert_eq!(observe(Some(k), Some("1.1.1.1"), 10, 1000, 0).0, CacheKind::NoMatch);
        // clean append: reused == prior total, small tail
        assert_eq!(observe(Some(k), Some("1.1.1.1"), 10, 1300, 1000), (CacheKind::Extend, 0));
        // partial fork: reused well below prior total
        assert_eq!(observe(Some(k), Some("1.1.1.1"), 10, 1400, 200), (CacheKind::Partial, 1100));
        // variant: same key/ip, different prefix, no lineage for it
        assert_eq!(observe(Some(k), Some("1.1.1.1"), 11, 900, 0).0, CacheKind::Variant);
    }

    #[test]
    fn partial_needs_gap_above_threshold() {
        let k = 7002;
        observe(Some(k), Some("2.2.2.2"), 20, 1000, 0);
        // reused=900 vs prior total 1000 → 100 < 256 → extend
        assert_eq!(observe(Some(k), Some("2.2.2.2"), 20, 1150, 900), (CacheKind::Extend, 100));
    }

    #[test]
    fn different_client_ip_is_its_own_lineage() {
        let k = 7003;
        observe(Some(k), Some("3.3.3.3"), 30, 1000, 0);
        // different IP, same prefix: no lineage for that (key, ip) → cold, not partial
        assert_eq!(observe(Some(k), Some("4.4.4.4"), 30, 1000, 0).0, CacheKind::NoMatch);
    }
}
