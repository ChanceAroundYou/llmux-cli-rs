//! Provider-specific protocol choices, separate from generic wire conversion.
use llmux_core::{adapters, protocol::{target_protocol, default_protocol_for, DownstreamMode, Protocol}};
use std::collections::HashSet;

// A base URL alone counts as Responses support for ordinary requests. Qwen4's
// compatibility endpoint accepts Codex payloads but returns function_call for
// raw custom tools. Use the typed Chat bridge only on implicit Chat accounts.
pub(super) fn tool_aware_target(ingress: Protocol, mode: DownstreamMode, account: &adapters::Account,
                     model: &str, custom: &HashSet<String>) -> Protocol {
    let target = target_protocol(ingress, mode, account);
    if ingress == Protocol::Responses && target == Protocol::Responses
        && mode == DownstreamMode::Default && !custom.is_empty()
        && model.rsplit('/').next().is_some_and(|m| m.eq_ignore_ascii_case("Qwen4-35B-A3B"))
        && account.category != "codex" && account.responses_endpoint.as_deref().unwrap_or("").is_empty()
        && default_protocol_for(account) == Protocol::Chat
        && llmux_core::protocol::supports(account, Protocol::Chat) {
        return Protocol::Chat;
    }
    target
}
