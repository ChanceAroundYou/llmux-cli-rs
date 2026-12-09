//! P2 cache-hit attribution.
//!
//! The real KV cache lives in basalt, keyed by an exact token-prefix hash; llmux
//! cannot see it. But `usage_logs` already carries the split — `input_tokens` is
//! the re-prefill "read" length, `cache_read_input_tokens` is the reused prefix.
//! This module turns that per-request split into a coarse classification of *why*
//! a request re-prefilled.
//!
//! Lineage identity is `(account_id, api_key_id, client_ip, system_hash,
//! first_user_hash)`. The upstream **account id** is part of the key because KV
//! reuse only happens within one upstream — a client that hops accounts (aggregate
//! failover, manual model switch) must not be scored against another account's
//! cache, which is what produced false `partial` rows before.
//!
//! `system_hash` and `first_user_hash` are hashed separately so the two failure
//! modes stay distinct:
//! - **system drift** (mechanism ①): same conversation — same first user — but the
//!   `system` bytes changed between two requests → `variant`.
//! - **new conversation**: a different first user is simply a cold start →
//!   `no_match`, never `variant`.
//!
//! `fork_offset = last_total − reused`: how many tokens of this request's prompt
//! were *already seen* on this lineage but had to be recomputed. Zero means the
//! cached prefix was fully reused (a clean append); positive means the tail past
//! the cached prefix was dropped and re-prefilled.
//!
//! Classification (labels read off the `[cache] … kind=` log line):
//! - `no_match` — no prior lineage and no system drift: cold start / new conversation.
//! - `partial`  — same lineage, `fork_offset ≥ FORK_THRESHOLD`: prefix reused but
//!   the tail was recomputed (the dominant waste when a history forks).
//! - `variant`  — same conversation but `system` bytes drifted: lineage isolated
//!   by an unstable system prompt (mechanism ①).
//! - `extend`   — same lineage, `fork_offset < FORK_THRESHOLD`: clean append, no waste.
//!
//! `extend` is the "no waste" baseline — without it the three waste rates above
//! would be diluted by every healthy turn and become unreadable.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;

/// A lineage/conversation untouched for longer than this is treated as expired,
/// so a returning user is classified `no_match` rather than a stale `partial`. 30 min.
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

/// `(system_hash, first_user_hash)` — the two prefix components that must stay
/// byte-stable for KV reuse, hashed separately so system drift is distinguishable
/// from a mere new conversation.
pub type PrefixHashes = (u64, u64);

struct Lineage {
    last_total: i64,
    last_seen: Instant,
}

struct Conversation {
    system_hash: u64,
    last_seen: Instant,
}

#[derive(Default)]
struct Registry {
    /// (account, key, ip, system_hash, first_user_hash) -> high-water prompt total.
    lineages: HashMap<(i64, Option<i64>, Option<String>, u64, u64), Lineage>,
    /// (account, key, ip, first_user_hash) -> last system_hash, to spot drift.
    conversations: HashMap<(i64, Option<i64>, Option<String>, u64), Conversation>,
}

fn registry() -> &'static Mutex<Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Registry::default()))
}

fn hash_str(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

/// `(system_hash, first_user_hash)` for the bytes that must stay byte-stable for
/// KV reuse. Hashing the serialized `Value` is a faithful proxy — serde preserves
/// the client's own object key order, so any formatting change the client actually
/// sent will (correctly) change the hash.
pub fn hashes(v: &Value) -> PrefixHashes {
    let system_hash = v.get("system").map(|s| hash_str(&s.to_string())).unwrap_or(0);
    let first_user_hash = v
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|msgs| {
            msgs.iter()
                .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        })
        .map(|m| hash_str(&m.to_string()))
        .unwrap_or(0);
    (system_hash, first_user_hash)
}

/// Record one successful request and classify it against prior traffic for the
/// same upstream account. `reused` = `cache_read_input_tokens`; `total` = full
/// prompt length (`input + cache_read + cache_creation`).
/// Returns `(kind, fork_offset)`.
pub fn observe(
    account_id: i64,
    api_key_id: Option<i64>,
    client_ip: Option<&str>,
    hashes: PrefixHashes,
    total: i64,
    reused: i64,
) -> (CacheKind, i64) {
    let (system_hash, first_user_hash) = hashes;
    let now = Instant::now();
    let ip = client_ip.map(str::to_string);
    let lineage_key = (account_id, api_key_id, ip.clone(), system_hash, first_user_hash);
    let conv_key = (account_id, api_key_id, ip, first_user_hash);

    let mut reg = registry().lock().unwrap();
    if reg.lineages.len() >= MAX_ENTRIES {
        reg.lineages.clear();
    }
    if reg.conversations.len() >= MAX_ENTRIES {
        reg.conversations.clear();
    }

    // Prior total for this exact (account, key, ip, system, first-user) lineage.
    let last_total = reg
        .lineages
        .get(&lineage_key)
        .and_then(|l| (now.duration_since(l.last_seen) < LINEAGE_TTL).then_some(l.last_total));

    let fork_off = last_total.map_or(0, |prev| (prev - reused).max(0));

    let kind = match last_total {
        Some(_) if fork_off >= FORK_THRESHOLD => CacheKind::Partial,
        Some(_) => CacheKind::Extend,
        None => {
            // No lineage for these exact bytes. If the same conversation (same
            // first user) was recently seen with a *different* system hash, the
            // system prompt drifted (mechanism ①); otherwise it's a plain cold
            // start / new conversation.
            let drifted = reg.conversations.get(&conv_key).is_some_and(|c| {
                c.system_hash != system_hash && now.duration_since(c.last_seen) < LINEAGE_TTL
            });
            if drifted {
                CacheKind::Variant
            } else {
                CacheKind::NoMatch
            }
        }
    };

    let new_total = last_total.map_or(total, |p| p.max(total));
    reg.lineages.insert(
        lineage_key,
        Lineage { last_total: new_total, last_seen: now },
    );
    reg.conversations
        .insert(conv_key, Conversation { system_hash, last_seen: now });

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
    fn hashes_are_stable_and_split() {
        let (sys, u1) = hashes(&v("S", "u1"));
        assert_eq!(hashes(&v("S", "u1")), (sys, u1));
        // system change moves only system_hash
        assert_ne!(hashes(&v("S2", "u1")), (sys, u1));
        // first-user change moves only first_user_hash
        assert_ne!(hashes(&v("S", "u2")), (sys, u1));
        // later turns don't affect either component
        let mut a = v("S", "u1");
        a["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role": "user", "content": "later"}));
        assert_eq!(hashes(&a), (sys, u1));
    }

    #[test]
    fn classification_covers_all_four_kinds() {
        let a = 9001;
        let ip = Some("1.1.1.1");
        let h = (111, 222);
        // cold
        assert_eq!(observe(a, Some(1), ip, h, 1000, 0).0, CacheKind::NoMatch);
        // clean append: reused == prior total, small tail
        assert_eq!(observe(a, Some(1), ip, h, 1300, 1000), (CacheKind::Extend, 0));
        // partial fork: reused well below prior total
        assert_eq!(observe(a, Some(1), ip, h, 1400, 200), (CacheKind::Partial, 1100));
        // variant: same conversation (first_user), system hash drifted
        assert_eq!(observe(a, Some(1), ip, (999, 222), 900, 0).0, CacheKind::Variant);
    }

    #[test]
    fn new_conversation_is_no_match_not_variant() {
        let a = 9002;
        let ip = Some("2.2.2.2");
        observe(a, Some(1), ip, (10, 20), 1000, 0);
        // different first user, same system → new conversation → no_match
        assert_eq!(observe(a, Some(1), ip, (10, 21), 800, 0).0, CacheKind::NoMatch);
    }

    #[test]
    fn different_account_is_its_own_lineage() {
        let ip = Some("3.3.3.3");
        let h = (5, 6);
        observe(100, Some(1), ip, h, 1000, 0);
        // same client/hashes but a different upstream account: no lineage there
        assert_eq!(observe(200, Some(1), ip, h, 1000, 0).0, CacheKind::NoMatch);
    }

    #[test]
    fn partial_needs_gap_above_threshold() {
        let a = 9003;
        let ip = Some("4.4.4.4");
        let h = (7, 8);
        observe(a, Some(1), ip, h, 1000, 0);
        // reused=900 vs prior total 1000 → 100 < 256 → extend
        assert_eq!(observe(a, Some(1), ip, h, 1150, 900), (CacheKind::Extend, 100));
    }
}
