//! Unified conversation fingerprinting and bounded session/warm-prefix
//! affinity ledgers shared by all aggregate ingresses.
//!
//! Only one-way 64-bit hashes leave this module; raw prompts, headers, cache
//! keys and session identifiers are never stored or logged.

use std::collections::{BTreeMap, HashMap};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use http::HeaderMap;
use serde_json::{json, Value};

/// Maximum number of entries retained by each in-memory affinity table.
pub const MAX_AFFINITY_ENTRIES: usize = 4096;
/// Session pins older than the longest sticky window are useless; keep a
/// little headroom for planner idle checks.
pub const PIN_RETENTION: Duration = Duration::from_secs(30 * 60);
/// Warm prefix records are only consumed inside a short window; retain for two
/// hours so recent accounts still benefit across bursts.
pub const WARM_PREFIX_RETENTION: Duration = Duration::from_secs(2 * 60 * 60);

/// Session identifiers accepted from request headers (priority order).
pub const SESSION_HEADERS: &[&str] = &[
    "x-session-id",
    "x-conversation-id",
    "x-thread-id",
    "x-client-session-id",
    "x-session-affinity",
    "session-id",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ingress {
    Messages,
    ChatCompletions,
    Responses,
}

/// Result of analyzing one request for adaptive routing. All fields are
/// hashes/estimates; no content is retained.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RequestAnalysis {
    pub explicit_session: Option<u64>,
    /// Conversation key used for pin lookup/write: explicit session wins,
    /// otherwise the standardized first-turn prefix hash.
    pub conv_hash: Option<u64>,
    /// Standardized system/instructions + first-user prefix hash.
    pub prefix_hash: Option<u64>,
    /// First-user-message-only hash, used as a fallback when only system text
    /// drifts between turns.
    pub first_user_hash: Option<u64>,
    pub est_prompt_tokens: u32,
}

impl RequestAnalysis {
    /// Deterministic fallback seed for routing jitter when no conversation
    /// fingerprint exists.
    pub fn request_seed(&self) -> u64 {
        let mut raw = [0u8; 8];
        raw.copy_from_slice(&self.prefix_hash.unwrap_or(1).to_le_bytes());
        hash_hint(&raw)
    }
}

/// Stable one-way hash used across the routing modules.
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

fn hash_tagged(tag: &[u8], bytes: &[u8]) -> u64 {
    let mut buf = Vec::with_capacity(tag.len() + 1 + bytes.len());
    buf.extend_from_slice(tag);
    buf.push(0);
    buf.extend_from_slice(bytes);
    hash_hint(&buf)
}

fn tagged_value(tag: &str, value: &Value) -> Option<u64> {
    match value {
        Value::String(s) if !s.is_empty() => Some(hash_tagged(tag.as_bytes(), s.as_bytes())),
        Value::Number(n) => Some(hash_tagged(tag.as_bytes(), n.to_string().as_bytes())),
        _ => None,
    }
}

fn explicit_session_from_headers(headers: &HeaderMap) -> Option<u64> {
    for name in SESSION_HEADERS {
        if let Some(value) = headers.get(*name) {
            let bytes = value.as_bytes();
            let trimmed = value.to_str().ok().map(str::trim).unwrap_or_default();
            if !trimmed.is_empty() {
                return Some(hash_tagged(b"session", trimmed.as_bytes()));
            }
            if !bytes.is_empty() && value.to_str().is_err() {
                return Some(hash_tagged(b"session", bytes));
            }
        }
    }
    None
}

fn is_session_user_id(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("session_") || lower.contains("thread_") || lower.contains("conv_")
}

fn explicit_session_from_body(body: &Value) -> Option<u64> {
    let metadata = body.get("metadata");
    for container in [Some(body), metadata] {
        let Some(obj) = container.and_then(Value::as_object) else {
            continue;
        };
        for name in ["session_id", "conversation_id", "thread_id"] {
            if let Some(v) = obj.get(name) {
                if let Some(h) = tagged_value("session", v) {
                    return Some(h);
                }
            }
        }
        if let Some(user_id) = obj.get("user_id") {
            if let Some(s) = user_id.as_str() {
                if is_session_user_id(s) {
                    return Some(hash_tagged(b"session", s.as_bytes()));
                }
            }
        }
    }
    None
}

/// Recursively normalize JSON for cross-ingress hashing: mutable KV-cache
/// control markers are dropped and equivalent content-block type names from
/// Messages / Chat / Responses collapse to the same canonical names.
fn canonical_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = BTreeMap::new();
            for (key, val) in map {
                if key == "cache_control" {
                    continue;
                }
                if key == "type" {
                    if let Some(t) = val.as_str() {
                        let norm = match t {
                            "input_text" | "output_text" | "text" => "text",
                            "input_image" | "image_url" | "image" => "image",
                            other => other,
                        };
                        out.insert(key.clone(), Value::String(norm.to_string()));
                        continue;
                    }
                }
                out.insert(key.clone(), canonical_value(val));
            }
            Value::Object(out.into_iter().collect())
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical_value).collect()),
        other => other.clone(),
    }
}

fn canonical_block(value: &Value) -> Value {
    match value {
        Value::String(s) => json!({"type": "text", "text": s}),
        Value::Object(_) => canonical_value(value),
        other => canonical_value(other),
    }
}

fn canonical_content(value: Option<&Value>) -> Value {
    match value {
        None | Some(Value::Null) => Value::Array(Vec::new()),
        Some(Value::String(s)) => Value::Array(vec![json!({"type": "text", "text": s})]),
        Some(Value::Array(items)) => {
            Value::Array(items.iter().map(canonical_block).collect())
        }
        Some(Value::Object(_)) => Value::Array(vec![canonical_block(value.unwrap())]),
        Some(other) => canonical_value(other),
    }
}

fn canonical_message_content(message: &Value) -> Value {
    match message {
        Value::String(s) => canonical_content(Some(&Value::String(s.clone()))),
        Value::Object(obj) => canonical_content(obj.get("content")),
        _ => Value::Array(Vec::new()),
    }
}

fn messages_role(msg: &Value) -> Option<&str> {
    msg.get("role").and_then(Value::as_str)
}

fn find_first_role<'a>(messages: &'a Value, role: &str) -> Option<&'a Value> {
    messages
        .as_array()?
        .iter()
        .find(|m| messages_role(m) == Some(role))
}

fn extract_prefix(ingress: Ingress, body: &Value) -> (Value, Value) {
    match ingress {
        Ingress::Messages => {
            let system = body.get("system");
            let user = body
                .get("messages")
                .and_then(|m| find_first_role(m, "user"))
                .map(canonical_message_content)
                .unwrap_or_else(|| Value::Array(Vec::new()));
            (canonical_content(system), user)
        }
        Ingress::ChatCompletions => {
            let messages = body.get("messages");
            let system = messages.and_then(|m| {
                m.as_array()?
                    .iter()
                    .find(|msg| matches!(messages_role(msg), Some("system" | "developer")).then_some(()).is_some())
            });
            // A second pass avoids relying on closure/borrow subtleties above.
            let system = system.or_else(|| {
                messages.and_then(|m| {
                    m.as_array()?
                        .iter()
                        .find(|msg| messages_role(msg) == Some("system"))
                })
            });
            let system_c = system
                .map(canonical_message_content)
                .unwrap_or_else(|| Value::Array(Vec::new()));
            let user_c = messages
                .and_then(|m| find_first_role(m, "user"))
                .map(canonical_message_content)
                .unwrap_or_else(|| Value::Array(Vec::new()));
            (system_c, user_c)
        }
        Ingress::Responses => {
            let system = canonical_content(body.get("instructions"));
            let user_c = match body.get("input") {
                Some(Value::String(s)) => canonical_content(Some(&Value::String(s.clone()))),
                Some(Value::Array(items)) => items
                    .iter()
                    .find(|item| messages_role(item) == Some("user"))
                    .map(canonical_message_content)
                    .unwrap_or_else(|| Value::Array(Vec::new())),
                _ => Value::Array(Vec::new()),
            };
            (system, user_c)
        }
    }
}

fn hash_canonical(tag: &[u8], value: &Value) -> Option<u64> {
    let bytes = serde_json::to_vec(value).ok()?;
    Some(hash_tagged(tag, &bytes))
}

/// Analyze a request from any aggregate ingress: explicit session headers/body
/// fields take priority; otherwise a standardized first-turn prefix hash is
/// produced identically across Messages, Chat Completions and Responses.
pub fn analyze_request(ingress: Ingress, headers: &HeaderMap, body: &Value) -> RequestAnalysis {
    let explicit_session =
        explicit_session_from_headers(headers).or_else(|| explicit_session_from_body(body));
    let (system_value, user_value) = extract_prefix(ingress, body);
    let first_user_hash = if user_value.as_array().is_some_and(|a| !a.is_empty()) {
        hash_canonical(b"user", &user_value)
    } else {
        None
    };
    let has_system = system_value.as_array().is_some_and(|a| !a.is_empty());
    let prefix_hash = if first_user_hash.is_some() || has_system {
        let combined = json!({"system": system_value, "user": user_value});
        hash_canonical(b"prefix", &combined)
    } else {
        None
    };
    let conv_hash = explicit_session.or(prefix_hash);
    RequestAnalysis {
        explicit_session,
        conv_hash,
        prefix_hash,
        first_user_hash,
        est_prompt_tokens: estimate_request_tokens(body),
    }
}

fn is_base64_blob(s: &str) -> bool {
    if s.len() < 512 {
        return false;
    }
    let mut has_pad_or_symbol = false;
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' => {}
            b'+' | b'/' | b'=' => has_pad_or_symbol = true,
            _ => return false,
        }
    }
    has_pad_or_symbol
}

fn is_image_block(map: &serde_json::Map<String, Value>) -> bool {
    let type_is_image = map
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|t| t.to_ascii_lowercase().contains("image"));
    type_is_image || map.contains_key("image_url")
}

fn estimate_value(value: &Value, image_tokens: &mut u64, text_bytes: &mut u64, depth: u32) {
    if depth > 64 {
        return;
    }
    match value {
        Value::String(s) => {
            if s.starts_with("data:image/") {
                *image_tokens = image_tokens.saturating_add(1024);
            } else if !is_base64_blob(s) {
                *text_bytes = text_bytes.saturating_add(s.len() as u64);
            }
        }
        Value::Array(items) => {
            for item in items {
                estimate_value(item, image_tokens, text_bytes, depth + 1);
            }
        }
        Value::Object(map) => {
            if is_image_block(map) {
                *image_tokens = image_tokens.saturating_add(1024);
                return;
            }
            for (key, val) in map {
                if key == "cache_control" {
                    continue;
                }
                estimate_value(val, image_tokens, text_bytes, depth + 1);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// Lightweight prompt token estimate without re-serializing the request:
/// string bytes / 3.5, skipping base64 image payloads (1,024 tokens/image).
pub fn estimate_request_tokens(body: &Value) -> u32 {
    let mut image_tokens = 0u64;
    let mut text_bytes = 0u64;
    estimate_value(body, &mut image_tokens, &mut text_bytes, 0);
    let text_tokens = (text_bytes as f64 / 3.5).ceil() as u64;
    let total = text_tokens.saturating_add(image_tokens);
    total.min(u32::MAX as u64) as u32
}

/// Stored per-conversation sticky candidate (hash-only, never content).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionPinRecord {
    pub account_id: i64,
    pub model_hash: u64,
    pub last_hit_at: Instant,
    pub est_tokens: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WarmPrefixRecord {
    pub cached_tokens: u32,
    pub last_hit_at: Instant,
}

type PinKey = (String, u64);
type WarmKey = (i64, u64);

impl SessionPinRecord {
    pub fn model_hash(&self) -> u64 {
        self.model_hash
    }
}

/// Bounded in-process session-pin and warm-prefix ledgers. Entries are capped
/// at [`MAX_AFFINITY_ENTRIES`] and evicted by TTL then oldest last-hit time.
#[derive(Debug, Default)]
pub struct SessionAffinityRegistry {
    pins: HashMap<PinKey, SessionPinRecord>,
    warm: HashMap<WarmKey, WarmPrefixRecord>,
}

impl SessionAffinityRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn pin_count(&self) -> usize {
        self.pins.len()
    }

    pub fn warm_count(&self) -> usize {
        self.warm.len()
    }

    fn prune_pins(&mut self, now: Instant) {
        self.pins.retain(|_, p| {
            now.checked_duration_since(p.last_hit_at)
                .map(|d| d <= PIN_RETENTION)
                .unwrap_or(false)
        });
        while self.pins.len() >= MAX_AFFINITY_ENTRIES {
            let oldest = self
                .pins
                .iter()
                .min_by(|a, b| {
                    a.1.last_hit_at
                        .cmp(&b.1.last_hit_at)
                        .then_with(|| a.0.cmp(&b.0))
                })
                .map(|(k, _)| k.clone());
            match oldest {
                Some(key) => {
                    self.pins.remove(&key);
                }
                None => break,
            }
        }
    }

    fn prune_warm(&mut self, now: Instant) {
        self.warm.retain(|_, w| {
            now.checked_duration_since(w.last_hit_at)
                .map(|d| d <= WARM_PREFIX_RETENTION)
                .unwrap_or(false)
        });
        while self.warm.len() >= MAX_AFFINITY_ENTRIES {
            let oldest = self
                .warm
                .iter()
                .min_by(|a, b| {
                    a.1.last_hit_at
                        .cmp(&b.1.last_hit_at)
                        .then_with(|| a.0.cmp(&b.0))
                })
                .map(|(k, _)| *k);
            match oldest {
                Some(key) => {
                    self.warm.remove(&key);
                }
                None => break,
            }
        }
    }

    /// Write a successful session pin. When `explicit_session` is false the
    /// first-user hash is also recorded as a system-drift fallback key.
    pub fn pin_session(
        &mut self,
        route_alias: &str,
        analysis: &RequestAnalysis,
        account_id: i64,
        model: &str,
        now: Instant,
    ) {
        self.prune_pins(now);
        let record = SessionPinRecord {
            account_id,
            model_hash: hash_hint(model.as_bytes()),
            last_hit_at: now,
            est_tokens: analysis.est_prompt_tokens,
        };
        if let Some(conv) = analysis.conv_hash {
            self.pins.insert((route_alias.to_string(), conv), record);
        }
        if analysis.explicit_session.is_none() {
            if let Some(user) = analysis.first_user_hash {
                if analysis.conv_hash != Some(user) {
                    self.pins.insert((route_alias.to_string(), user), record);
                }
            }
        }
    }

    /// Lookup by conversation key then first-user fallback. Caller checks
    /// account/model match and idle TTL.
    pub fn lookup_pin(
        &self,
        route_alias: &str,
        analysis: &RequestAnalysis,
        now: Instant,
    ) -> Option<SessionPinRecord> {
        let fetch = |key: u64| {
            let rec = self.pins.get(&(route_alias.to_string(), key)).copied()?;
            now.checked_duration_since(rec.last_hit_at)
                .filter(|d| *d <= PIN_RETENTION)
                .map(|_| rec)
        };
        if let Some(conv) = analysis.conv_hash {
            if let Some(rec) = fetch(conv) {
                return Some(rec);
            }
        }
        if analysis.explicit_session.is_none() {
            if let Some(user) = analysis.first_user_hash {
                return fetch(user);
            }
        }
        None
    }

    /// Pre-update or exact overwrite of a warm prefix balance.
    pub fn mark_warm(
        &mut self,
        account_id: i64,
        prefix_hash: u64,
        cached_tokens: u32,
        now: Instant,
    ) {
        if prefix_hash == 0 {
            return;
        }
        self.prune_warm(now);
        self.warm.insert(
            (account_id, prefix_hash),
            WarmPrefixRecord {
                cached_tokens,
                last_hit_at: now,
            },
        );
    }

    /// Streaming first frame: pre-update using the request's estimated tokens.
    pub fn preupdate_warm(
        &mut self,
        account_id: i64,
        analysis: &RequestAnalysis,
        now: Instant,
    ) {
        if let Some(prefix) = analysis.prefix_hash {
            self.mark_warm(account_id, prefix, analysis.est_prompt_tokens, now);
        }
    }

    /// Accounting completion: overwrite with real prompt + cache-read tokens.
    pub fn overwrite_warm(
        &mut self,
        account_id: i64,
        analysis: &RequestAnalysis,
        cached_tokens: u32,
        now: Instant,
    ) {
        if let Some(prefix) = analysis.prefix_hash {
            self.mark_warm(account_id, prefix, cached_tokens, now);
        }
    }

    pub fn lookup_warm(
        &self,
        account_id: i64,
        prefix_hash: u64,
        now: Instant,
    ) -> Option<WarmPrefixRecord> {
        if prefix_hash == 0 {
            return None;
        }
        let rec = self.warm.get(&(account_id, prefix_hash)).copied()?;
        now.checked_duration_since(rec.last_hit_at)
            .filter(|d| *d <= WARM_PREFIX_RETENTION)
            .map(|_| rec)
    }

    /// Cached tokens recorded for this account's prefix within `max_age`.
    pub fn warm_cached_within(
        &self,
        account_id: i64,
        prefix_hash: u64,
        now: Instant,
        max_age: Duration,
    ) -> Option<u32> {
        let rec = self.lookup_warm(account_id, prefix_hash, now)?;
        let age = now.checked_duration_since(rec.last_hit_at)?;
        (age <= max_age).then_some(rec.cached_tokens)
    }

    pub fn invalidate_alias(&mut self, route_alias: &str) {
        self.pins.retain(|(alias, _), _| alias != route_alias);
    }

    pub fn invalidate_account(&mut self, account_id: i64) {
        self.warm.retain(|(id, _), _| *id != account_id);
    }

    pub fn clear(&mut self) {
        self.pins.clear();
        self.warm.clear();
    }
}

static GLOBAL_AFFINITY: LazyLock<Mutex<SessionAffinityRegistry>> =
    LazyLock::new(|| Mutex::new(SessionAffinityRegistry::new()));

pub fn global() -> &'static Mutex<SessionAffinityRegistry> {
    &GLOBAL_AFFINITY
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                http::HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    #[test]
    fn bare_user_is_not_a_session_key() {
        let body = json!({"user": "alice", "user_id": "alice", "messages": [{"role": "user", "content": "hi"}]});
        let a = analyze_request(Ingress::ChatCompletions, &headers(&[]), &body);
        assert!(a.explicit_session.is_none());
        assert!(a.conv_hash.is_some());
        let meta = json!({"metadata": {"user_id": "static-user"}, "messages": [{"role": "user", "content": "hi"}]});
        assert!(analyze_request(Ingress::ChatCompletions, &headers(&[]), &meta)
            .explicit_session
            .is_none());
        let with_session = json!({"metadata": {"user_id": "alice_session_42"}, "messages": [{"role": "user", "content": "hi"}]});
        assert!(analyze_request(Ingress::ChatCompletions, &headers(&[]), &with_session)
            .explicit_session
            .is_some());
    }

    #[test]
    fn three_ingresses_produce_the_same_prefix_hash() {
        let system = "You are a careful agent.";
        let user = "Explain Rust ownership.";
        let messages_body = json!({
            "system": [{"type": "text", "text": system, "cache_control": {"type": "ephemeral"}}],
            "messages": [{"role": "user", "content": [{"type": "text", "text": user, "cache_control": {"type": "ephemeral"}}]}]
        });
        let chat_body = json!({
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": user}
            ]
        });
        let responses_body = json!({
            "instructions": system,
            "input": [{"role": "user", "content": [{"type": "input_text", "text": user}]}]
        });
        let h = HeaderMap::new();
        let a = analyze_request(Ingress::Messages, &h, &messages_body);
        let b = analyze_request(Ingress::ChatCompletions, &h, &chat_body);
        let c = analyze_request(Ingress::Responses, &h, &responses_body);
        assert!(a.prefix_hash.is_some());
        assert_eq!(a.prefix_hash, b.prefix_hash);
        assert_eq!(a.prefix_hash, c.prefix_hash);
        assert_eq!(a.first_user_hash, b.first_user_hash);
        assert_eq!(a.first_user_hash, c.first_user_hash);
    }

    #[test]
    fn cache_control_reposition_does_not_change_fingerprint() {
        let h = HeaderMap::new();
        let body_a = json!({
            "system": "sys",
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hello"}, {"type": "text", "text": "world", "cache_control": {"type": "ephemeral"}}]}]
        });
        let body_b = json!({
            "system": "sys",
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hello", "cache_control": {"type": "ephemeral"}}, {"type": "text", "text": "world"}]}]
        });
        assert_eq!(
            analyze_request(Ingress::Messages, &h, &body_a),
            analyze_request(Ingress::Messages, &h, &body_b)
        );
    }

    #[test]
    fn explicit_session_header_has_priority_and_fallback_by_first_user() {
        let h = headers(&[("x-session-id", "abc")]);
        let body = json!({"system": "v1", "messages": [{"role": "user", "content": "fix bug"}]});
        let with_header = analyze_request(Ingress::Messages, &h, &body);
        assert_eq!(
            with_header.explicit_session,
            Some(hash_tagged(b"session", b"abc"))
        );
        assert_eq!(with_header.conv_hash, with_header.explicit_session);

        let h0 = HeaderMap::new();
        let body2 = json!({"system": "v2 drifted", "messages": [{"role": "user", "content": "fix bug"}]});
        let a = analyze_request(Ingress::Messages, &h0, &body);
        let b = analyze_request(Ingress::Messages, &h0, &body2);
        assert_ne!(a.prefix_hash, b.prefix_hash);
        assert_eq!(a.first_user_hash, b.first_user_hash);

        let mut reg = SessionAffinityRegistry::new();
        let now = Instant::now();
        reg.pin_session("G", &a, 7, "m", now);
        assert_eq!(reg.lookup_pin("G", &a, now).unwrap().account_id, 7);
        let fb = reg.lookup_pin("G", &b, now).expect("first_user fallback");
        assert_eq!(fb.account_id, 7);
        assert_eq!(fb.model_hash, hash_hint(b"m"));
    }

    #[test]
    fn estimate_tokens_skips_base64_image_payloads() {
        let small = json!({"messages": [{"role": "user", "content": "a".repeat(350)}]});
        assert_eq!(estimate_request_tokens(&small), 102);
        let huge = "A".repeat(200_000);
        let with_image = json!({"messages": [{"role": "user", "content": [
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": huge}}
        ]}]});
        let est = estimate_request_tokens(&with_image);
        assert!((1024..1100).contains(&est), "image payload must be skipped, got {est}");
    }

    #[test]
    fn registries_are_bounded() {
        let mut reg = SessionAffinityRegistry::new();
        let now = Instant::now();
        for i in 0..(MAX_AFFINITY_ENTRIES as u64 + 50) {
            reg.mark_warm(i as i64, i + 1, 10, now);
        }
        assert_eq!(reg.warm_count(), MAX_AFFINITY_ENTRIES);
        let mut reg = SessionAffinityRegistry::new();
        for i in 0..(MAX_AFFINITY_ENTRIES as u64 + 50) {
            let a = RequestAnalysis {
                explicit_session: Some(i + 1),
                conv_hash: Some(i + 1),
                ..Default::default()
            };
            reg.pin_session("G", &a, 1, "m", now);
        }
        assert_eq!(reg.pin_count(), MAX_AFFINITY_ENTRIES);
    }
}
