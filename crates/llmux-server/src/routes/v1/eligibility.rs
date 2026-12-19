use crate::middleware::{self, AuthContext};
use axum::{http::StatusCode, response::Response};
use llmux_core::dispatcher;

/// Grants name the public entry, not the provider or a redirect destination.
pub(super) async fn deny(pool: &sqlx::SqlitePool, auth: &AuthContext, raw: &str, anthropic: bool) -> Option<Response> {
    let name = dispatcher::sanitize_model_name(raw);
    if middleware::is_model_allowed(&auth.allowed_models, &name) { return None; }
    // A real prefixed route must never inherit the shorter route's grant.
    if let Some(short) = dispatcher::strip_client_prefix(&name) {
        if middleware::is_model_allowed(&auth.allowed_models, short) {
            let collision = sqlx::query_scalar::<_, i64>(
                "SELECT EXISTS(SELECT 1 FROM model_aliases WHERE alias = ? UNION ALL SELECT 1 FROM aggregate_aliases WHERE alias = ?)"
            ).bind(&name).bind(&name).fetch_one(pool).await;
            if matches!(collision, Ok(0)) { return None; }
        }
    }
    Some(middleware::send_error("Model is not allowed for this API key", "permission_error",
        StatusCode::UNAUTHORIZED, anthropic))
}
