//! Common request preparation for ordinary and aggregate conversion paths.
use crate::app::AppState;
use llmux_core::{adapters::{self, Account, ProviderRequest}, codex_auth, protocol::Protocol};
use serde_json::Value;

/// Keep the original account borrowed unless credentials need replacing.
pub(super) async fn refresh_for_dispatch(state: &AppState, account: &Account) -> Result<Option<Account>, String> {
    if codex_auth::needs_refresh(account) {
        let codex_auth_json = codex_auth::refresh_and_save(&state.pool, account.id, &account.codex_auth_json)
            .await.map_err(|e| format!("Codex token refresh failed for {}: {e}", account.alias))?;
        tracing::info!("Codex token refreshed pre-request for account {}", account.id);
        return Ok(Some(Account { codex_auth_json, ..account.clone() }));
    }
    if adapters::is_gemini_pro(account) {
        return Ok(Some(llmux_core::gemini_auth::ensure_fresh(&state.pool, account, &state.master_key).await));
    }
    Ok(None)
}

/// Build the upstream `ProviderRequest` for a given target protocol.
///
/// Delegates to `adapters::build_passthrough_with_beta` so the new
/// `chat/responses/messages_endpoint` columns (with legacy `base_url` fallback
/// via `protocol::endpoint_for`) are honored. Anthropic headers are set when
/// the target is `Messages`.
pub(super) fn build_target_request(
    account: &adapters::Account,
    target: Protocol,
    body: &Value,
    anthropic_beta: &Option<String>,
) -> ProviderRequest {
    adapters::build_passthrough_with_beta(account, target, body, anthropic_beta.as_deref())
}
