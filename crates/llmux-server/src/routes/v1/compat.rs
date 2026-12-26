//! Provider-specific protocol choices, separate from generic wire conversion.
use llmux_core::{adapters, protocol::Protocol};
use std::collections::HashSet;

/// Request-local budget: switching candidates does not replenish retries.
pub(super) struct Attempts {
    pub connect: bool,
    pub auth: bool,
    seen: HashSet<(i64, String, Protocol)>,
    pub usage: (i64, i64, i64, i64),
    pub capacity: bool,
    pub incompatible: Option<&'static str>,
}

impl Attempts {
    pub fn new() -> Self {
        Self { connect: true, auth: true, seen: HashSet::new(), usage: (0,0,0,0), capacity: false, incompatible: None }
    }

    pub fn targets(&mut self, ingress: Protocol, account: &adapters::Account, model: &str,
                   custom: &HashSet<String>, body: &serde_json::Value) -> Vec<Protocol> {
        let mut plan = llmux_core::protocol::plan_protocols(Some(ingress), account, model);
        if ingress == Protocol::Responses && !custom.is_empty()
            && model.rsplit('/').next().is_some_and(|m| m.eq_ignore_ascii_case("Qwen4-35B-A3B"))
            && account.category != "codex" && account.responses_endpoint.as_deref().unwrap_or("").is_empty() {
            plan.retain(|p| *p == Protocol::Chat);
        }
        // The Gemini adapter bridges Chat and Messages streams, not Responses.
        let gemini = adapters::is_gemini_pro(account);
        let structured = match ingress {
            Protocol::Chat => &body["response_format"],
            Protocol::Responses => &body["text"]["format"],
            Protocol::Messages => &body["output_config"]["format"],
        };
        if !body["previous_response_id"].is_null() {
            plan.retain(|p| ingress == Protocol::Responses && *p == Protocol::Responses);
            if plan.is_empty() { self.incompatible = Some("previous_response_id requires a native Responses endpoint"); }
        }
        if !structured.is_null() && structured["type"] != "text" {
            plan.retain(|p| !gemini && *p == ingress);
            if plan.is_empty() { self.incompatible = Some("Structured output requires a native endpoint"); }
        }
        if gemini && ingress == Protocol::Responses && body["stream"] == true {
            plan.clear();
            self.incompatible = Some("Gemini Pro cannot return a Responses stream");
        }
        plan.retain(|p| self.seen.insert((account.id, model.to_owned(), *p)));
        plan
    }

    pub fn allow_auth_retry(&mut self, body: Option<&str>) -> bool {
        let Some(data) = body.and_then(|raw| serde_json::from_str(raw).ok()) else { return false };
        llmux_core::protocol::rejection_only(&data) && std::mem::take(&mut self.auth)
    }

    pub fn classify(&mut self, status: u16, data: &serde_json::Value) -> Rejection {
        self.capacity = false;
        self.usage = super::openai::passthrough_usage(data);
        if !llmux_core::protocol::rejection_only(data) { return Rejection::Stop; }
        let code = data.pointer("/error/code").and_then(|c| c.as_str());
        if llmux_core::protocol::definite_protocol_rejection(status, data) {
            return Rejection::Protocol;
        }
        self.capacity = code == Some("server_is_overloaded") || data.pointer("/error/type").and_then(|t| t.as_str()) == Some("overloaded_error");
        if self.capacity || matches!(status,401|402|403|429) { Rejection::Candidate } else { Rejection::Stop }
    }
}

#[derive(PartialEq, Eq)]
pub(super) enum Rejection { Protocol, Candidate, Stop }

#[test]
fn execution_evidence_blocks_replay() {
    use serde_json::json;
    for status in [400, 401, 422, 429] {
        for field in ["usage", "output", "tool_calls"] {
            let data = json!({"error":{"code":"ModelProtocolUnsupported", (field): {"tokens":1}}});
            assert!(Attempts::new().classify(status, &data) == Rejection::Stop, "{status} {field}");
        }
    }
}

#[test]
fn auth_retry_requires_complete_unbilled_rejection_and_is_shared() {
    let mut attempts = Attempts::new();
    for body in ["{", r#"{"error":{"code":"auth"},"usage":{"input_tokens":3}}"#, r#"{"error":{"output":[]}}"#] {
        assert!(!attempts.allow_auth_retry(Some(body)));
    }
    let clean = Some(r#"{"error":{"message":"expired"}}"#);
    assert!(attempts.allow_auth_retry(clean));
    assert!(!attempts.allow_auth_retry(clean));
}
