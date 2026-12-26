use super::{endpoint_for_profile, AccountProtocolProfile, Account, Protocol};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const MAX_RECORDS: usize = 8192;
const SUCCESS_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const REJECTION_TTL: Duration = Duration::from_secs(30 * 60);

type Key = (i64, String, Protocol);
struct Evidence { source: &'static str, supported: bool, started: Instant, fingerprint: [u8; 32], profile: [u8; 32] }
#[derive(Default)]
struct Cache { entries: HashMap<Key, Evidence>, invalidated: HashMap<i64, Instant>, floor: Option<Instant> }
static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
fn cache() -> &'static Mutex<Cache> { CACHE.get_or_init(|| Mutex::new(Cache::default())) }

// Smart ordering sees only endpoint configuration. Actual dispatch additionally
// checks the full account identity; credential writers invalidate both views.
fn profile_key(p: &AccountProtocolProfile<'_>) -> [u8; 32] {
    let mut hash = Sha256::new();
    for field in [Some(p.category), p.base_url, p.anthropic_base_url, p.chat_endpoint,
                  p.responses_endpoint, p.messages_endpoint] {
        let field = field.unwrap_or_default();
        hash.update((field.len() as u64).to_le_bytes());
        hash.update(field.as_bytes());
    }
    hash.finalize().into()
}

fn fingerprint(a: &Account) -> [u8; 32] {
    let mut hash = Sha256::new();
    for field in [a.category.as_str(), a.provider_id.as_str(), a.api_key.as_str(),
        a.codex_auth_json.as_str(), a.base_url.as_deref().unwrap_or(""),
        a.anthropic_base_url.as_deref().unwrap_or(""), a.chat_endpoint.as_deref().unwrap_or(""),
        a.responses_endpoint.as_deref().unwrap_or(""), a.messages_endpoint.as_deref().unwrap_or("")] {
        hash.update((field.len() as u64).to_le_bytes());
        hash.update(field.as_bytes());
    }
    hash.finalize().into()
}

/// Invalidation also fences any in-flight observation started before the edit.
/// Bound tombstones too; only overflow requires a conservative global floor.
pub fn invalidate_account(id: i64) {
    let mut c = cache().lock().unwrap_or_else(|e| e.into_inner());
    c.entries.retain(|(account_id, _, _), _| *account_id != id);
    c.invalidated.insert(id, Instant::now());
    if c.invalidated.len() > MAX_RECORDS {
        if let Some((&old, &time)) = c.invalidated.iter().min_by_key(|(_, t)| **t) {
            c.invalidated.remove(&old);
            c.floor = Some(time);
        }
    }
}

pub fn observe_protocol(account: &Account, model: &str, protocol: Protocol, supported: bool, started: Instant) {
    record(account, model, protocol, supported, started, "traffic");
}

pub(crate) fn observe_probe(account: &Account, model: &str, protocol: Protocol, supported: bool, started: Instant) {
    record(account, model, protocol, supported, started, "probe");
}

fn record(account: &Account, model: &str, protocol: Protocol, supported: bool, started: Instant, source: &'static str) {
    let evidence = Evidence { source, supported, started, fingerprint: fingerprint(account), profile: profile_key(&account.into()) };
    let mut c = cache().lock().unwrap_or_else(|e| e.into_inner());
    if c.invalidated.get(&account.id).copied().or(c.floor).is_some_and(|time| started <= time) { return; }
    let key = (account.id, model.to_owned(), protocol);
    if c.entries.get(&key).is_some_and(|old| old.started >= started) { return; }
    if !c.entries.contains_key(&key) && c.entries.len() >= MAX_RECORDS {
        if let Some(oldest) = c.entries.iter().min_by_key(|(_, v)| v.started).map(|(k, _)| k.clone()) {
            c.entries.remove(&oldest);
        }
    }
    c.entries.insert(key, evidence);
}

impl Evidence {
    fn fresh(&self, now: Instant) -> bool {
        let ttl = if self.supported { SUCCESS_TTL } else { REJECTION_TTL };
        now.checked_duration_since(self.started).is_some_and(|age| age < ttl)
    }
}

/// Display only. Dispatch additionally verifies the current account fingerprint.
pub fn observed_protocols(id: i64, model: &str) -> (Vec<&'static str>, Vec<&'static str>) {
    let view = protocol_evidence(id, model);
    (view.supported, view.rejected)
}

#[derive(Default)]
pub struct ProtocolEvidence {
    pub supported: Vec<&'static str>,
    pub rejected: Vec<&'static str>,
    pub sources: HashMap<&'static str, &'static str>,
}

pub fn protocol_evidence(id: i64, model: &str) -> ProtocolEvidence {
    let mut view = ProtocolEvidence::default();
    let mut key = (id, model.to_owned(), Protocol::Chat);
    let c = cache().lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    for protocol in [Protocol::Chat, Protocol::Responses, Protocol::Messages] {
        key.2 = protocol;
        if let Some(e) = c.entries.get(&key).filter(|e| e.fresh(now)) {
            view.sources.insert(protocol.as_str(), e.source);
            if e.supported { view.supported.push(protocol.as_str()); } else { view.rejected.push(protocol.as_str()); }
        }
    }
    view
}

pub fn plan_protocols(ingress: Option<Protocol>, account: &Account, model: &str) -> Vec<Protocol> {
    let key = fingerprint(account);
    plan(ingress, account.id, &account.into(), model, |e| e.fingerprint == key)
}

pub fn plan_profile(ingress: Protocol, id: i64, profile: &AccountProtocolProfile<'_>, model: &str) -> Vec<Protocol> {
    let key = profile_key(profile);
    plan(Some(ingress), id, profile, model, |e| e.profile == key)
}

fn plan(ingress: Option<Protocol>, id: i64, account: &AccountProtocolProfile<'_>, model: &str,
        matches: impl Fn(&Evidence) -> bool) -> Vec<Protocol> {
    let c = cache().lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    let mut choices = Vec::new();
    for (index, protocol) in [Protocol::Chat, Protocol::Responses, Protocol::Messages].into_iter().enumerate() {
        if account.category == "codex" && protocol != Protocol::Responses { continue; }
        if account.category == "gemini-pro" && protocol != Protocol::Chat { continue; }
        if endpoint_for_profile(account, protocol).is_none() { continue; }
        let evidence = c.entries.get(&(id, model.to_owned(), protocol)).filter(|e| {
            matches(e) && e.fresh(now)
        });
        if evidence.is_some_and(|e| !e.supported) { continue; }
        let known = evidence.is_some();
        let same = ingress == Some(protocol);
        let tier = match (known, same) { (true, true) => 0, (true, false) => 1, (false, true) => 2, _ => 3 };
        let explicit = match protocol {
            Protocol::Chat => account.chat_endpoint.is_some_and(|x| !x.is_empty()),
            Protocol::Responses => account.responses_endpoint.is_some_and(|x| !x.is_empty()),
            Protocol::Messages => account.messages_endpoint.is_some_and(|x| !x.is_empty()) || account.anthropic_base_url.is_some_and(|x| !x.is_empty()),
        };
        choices.push(((tier, !explicit, index), protocol));
    }
    choices.sort_by_key(|(rank, _)| *rank);
    choices.into_iter().map(|(_, p)| p).collect()
}

pub fn valid_success(protocol: Protocol, data: &serde_json::Value) -> bool {
    if crate::proxy::upstream_failure(data).is_some() { return false; }
    match protocol {
        Protocol::Chat => data.get("choices").and_then(|v| v.as_array()).is_some_and(|choices| choices.iter().any(|c| {
            let message = &c["message"];
            message["content"].is_string() || message["content"].is_array()
                || message["tool_calls"].is_array() || message["function_call"].is_object()
                || (message.is_object() && c["finish_reason"].is_string())
        })),
        Protocol::Messages => data.get("type").and_then(|v| v.as_str()) == Some("message") && data.get("role").and_then(|v| v.as_str()) == Some("assistant") && data.get("content").and_then(|v| v.as_array()).is_some(),
        Protocol::Responses => matches!(data.get("status").and_then(|v| v.as_str()), Some("completed" | "incomplete")) && data.get("output").and_then(|v| v.as_array()).is_some(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn account(id: i64) -> Account {
        Account { id, alias: String::new(), provider_id: "custom".into(), api_key: String::new(),
            base_url: Some("http://localhost".into()), anthropic_base_url: None, is_active: 1,
            weight: 1, openai_compatible: 1, chat_endpoint: None, responses_endpoint: None,
            messages_endpoint: Some("http://localhost".into()), default_protocol: None,
            balance_provider: String::new(), balance_auth: String::new(), codex_auth_json: String::new(), category: "custom".into() }
    }
    #[test]
    fn sources_follow_latest_valid_observation_per_protocol() {
        let a = account(887645);
        let old = Instant::now() - Duration::from_secs(1);
        observe_probe(&a, "x", Protocol::Chat, false, old);
        observe_protocol(&a, "x", Protocol::Chat, true, Instant::now());
        observe_probe(&a, "x", Protocol::Chat, false, old);
        observe_probe(&a, "x", Protocol::Messages, false, old);
        let view = protocol_evidence(a.id, "x");
        assert_eq!(view.sources["chat"], "traffic");
        assert_eq!(view.sources["messages"], "probe");
        assert_eq!(view.rejected, ["messages"]);
        invalidate_account(a.id);
        assert!(protocol_evidence(a.id, "x").sources.is_empty());
    }
    #[test]
    fn evidence_is_per_model_and_account_and_invalidation_is_scoped() {
        let a = account(887612); let b = account(887613);
        let start = Instant::now();
        observe_protocol(&a, "x", Protocol::Messages, true, start);
        observe_protocol(&b, "x", Protocol::Messages, true, start);
        assert_eq!(plan_protocols(Some(Protocol::Chat), &a, "x")[0], Protocol::Messages);
        assert_eq!(plan_protocols(Some(Protocol::Chat), &a, "y")[0], Protocol::Chat);
        invalidate_account(a.id);
        assert_eq!(plan_protocols(Some(Protocol::Chat), &a, "x")[0], Protocol::Chat);
        assert_eq!(plan_protocols(Some(Protocol::Chat), &b, "x")[0], Protocol::Messages);
        observe_protocol(&a, "x", Protocol::Messages, true, start);
        assert_eq!(plan_protocols(Some(Protocol::Chat), &a, "x")[0], Protocol::Chat);
    }
    #[test]
    fn late_observation_after_other_account_edit_is_kept() {
        let a = account(887619);
        let start = Instant::now();
        invalidate_account(887620);
        observe_protocol(&a, "x", Protocol::Chat, false, start);
        assert!(!plan_protocols(None, &a, "x").contains(&Protocol::Chat));
        assert_eq!(observed_protocols(a.id, "x"), (vec![], vec!["chat"]));
        observe_protocol(&a, "x", Protocol::Chat, true, Instant::now());
        observe_protocol(&a, "x", Protocol::Chat, false, start);
        assert_eq!(observed_protocols(a.id, "x"), (vec!["chat"], vec![]));
    }
    #[test]
    fn mirrored_chat_is_not_a_responses_endpoint() {
        let mut a = account(887615);
        assert_eq!(plan_protocols(Some(Protocol::Responses), &a, "m")[0], Protocol::Responses);
        a.chat_endpoint = a.base_url.clone();
        assert!(!plan_protocols(Some(Protocol::Responses), &a, "m").contains(&Protocol::Responses));
        a.responses_endpoint = a.base_url.clone();
        assert_eq!(plan_protocols(Some(Protocol::Responses), &a, "m")[0], Protocol::Responses);
    }
    #[test]
    fn evidence_expires_by_observation_start() {
        let a = account(887614);
        let now = Instant::now();
        { let mut c = cache().lock().unwrap_or_else(|e| e.into_inner());
          c.entries.insert((a.id, "expired-success".into(), Protocol::Messages), Evidence { source: "traffic", supported: true, started: now - SUCCESS_TTL, fingerprint: fingerprint(&a), profile: profile_key(&(&a).into()) });
          c.entries.insert((a.id, "expired-rejection".into(), Protocol::Chat), Evidence { source: "traffic", supported: false, started: now - REJECTION_TTL, fingerprint: fingerprint(&a), profile: profile_key(&(&a).into()) });
        }
        assert_eq!(plan_protocols(Some(Protocol::Chat), &a, "expired-success")[0], Protocol::Chat);
        observe_protocol(&a, "fresh-rejection", Protocol::Chat, false, now);
        assert!(!plan_protocols(Some(Protocol::Chat), &a, "fresh-rejection").contains(&Protocol::Chat));
        assert!(plan_protocols(Some(Protocol::Chat), &a, "expired-rejection").contains(&Protocol::Chat));
    }
    #[test]
    fn valid_results_are_not_empty_error_shells() {
        assert!(!valid_success(Protocol::Chat, &json!({"choices":[]})));
        assert!(valid_success(Protocol::Chat, &json!({"choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]})));
        assert!(!valid_success(Protocol::Responses, &json!({"status":"failed","error":{"code":"bad"}})));
        assert!(valid_success(Protocol::Responses, &json!({"status":"completed","output":[]})));
        assert!(valid_success(Protocol::Messages, &json!({"type":"message","role":"assistant","content":[]})));
    }
}
