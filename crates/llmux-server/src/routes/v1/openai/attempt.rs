//! Shared upstream authentication and request preparation.
use super::*;

async fn refresh_codex(state: &AppState, account: &adapters::Account) -> anyhow::Result<adapters::Account> {
    let codex_auth_json = llmux_core::codex_auth::refresh_and_save(&state.pool, account.id, &account.codex_auth_json).await?;
    tracing::info!("🔑 codex 401 → refreshed token for account {}, retrying once", account.alias);
    Ok(adapters::Account { codex_auth_json, ..account.clone() })
}

async fn refresh_gemini(state: &AppState, account: &adapters::Account) -> anyhow::Result<adapters::Account> {
    llmux_core::gemini_auth::refresh_and_save(&state.pool, account, &state.master_key).await
}

/// Resolve once per candidate. Every protocol converts the same original body,
/// never a previous protocol's output. Native Gemini resolves its own variants.
pub(super) struct Candidate {
    pub model: String,
    pub targets: Vec<Protocol>,
    body: Value,
    ingress: Protocol,
    add_bp: bool,
}

impl Candidate {
    pub fn plan(state: &AppState, attempts: &mut Attempts, ingress: Protocol,
        account: &adapters::Account, model: &str, body: &Value, tools: &HashSet<String>,
    ) -> Self {
        let mut body = body.clone();
        body["model"] = model.into();
        let mut model = model.to_owned();
        if !adapters::is_gemini_pro(account) {
            if let Some(bottom) = llmux_core::gemini_catalog::zex_virtual_bottom_model(&model, &body) {
                body["model"] = Value::String(bottom.clone());
                model = bottom;
            }
        }
        let targets = attempts.targets(ingress, account, &model, tools, &body);
        Self { model, targets, body, ingress, add_bp: state.cache_breakpoint_ok(&account.provider_id) }
    }

    pub fn convert(&self, target: Protocol, attempts: &mut Attempts) -> Result<(Value, Back), String> {
        attempts.capacity = false;
        forward_and_back(self.ingress, target, &self.body, &self.model, self.add_bp)
            .map_err(|e| format!("Request conversion failed: {e}"))
    }
}

fn is_header_timeout_error(err: &anyhow::Error) -> bool {
    let msg = err.to_string();
    msg.contains("no response headers within")
}
async fn execute_for_candidate(
    request: &ProviderRequest,
    deadline: Option<tokio::time::Instant>,
    connect: &mut bool,
) -> Result<reqwest::Response, GatedExecError> {
    match deadline {
        Some(deadline) => match tokio::time::timeout_at(deadline, adapters::execute_with_retry_budget(request, connect)).await {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(err)) if is_header_timeout_error(&err) => Err(GatedExecError::Timeout),
            Ok(Err(err)) => Err(GatedExecError::Error(err)),
            Err(_) => Err(GatedExecError::Timeout),
        },
        None => adapters::execute_with_retry_budget(request, connect)
            .await
            .map_err(GatedExecError::Error),
    }
}

pub(super) struct Upstream<'a> {
    pub state: &'a AppState,
    pub target: Protocol,
    pub body: &'a Value,
    pub model: &'a str,
    pub streaming: bool,
    pub beta: &'a Option<String>,
    pub timeout: Option<u64>,
}

pub(super) enum Outcome {
    Success(reqwest::Response),
    UnsupportedProtocol,
    NoVision,
    Rejected(StatusCode, String, Value, Rejection),
}

impl Upstream<'_> {
    pub fn notify_dispatch(&self, account: &adapters::Account, request: &ProviderRequest, tag: Option<String>) {
        if let Some(tx) = &self.state.tui_tx {
            let _ = tx.send(TuiEvent::Dispatch {
                timestamp: time::OffsetDateTime::now_utc().format(&DISPATCH_TIME_FMT).unwrap_or_default(),
                account: account.alias.clone(), model: self.model.to_owned(), url: request.url.clone(), tag,
            });
        }
    }

    pub async fn build(&self, account: &adapters::Account) -> anyhow::Result<ProviderRequest> {
        let mut request = if adapters::is_gemini_pro(account) {
            let body = llmux_core::proxy::gemini_openai::chat_to_gemini(self.body, self.model);
            llmux_core::code_assist::build_request(&self.state.pool, account, self.model, &body, self.streaming).await?
        } else {
            build_target_request(account, self.target, self.body, self.beta)
        };
        request.first_byte_timeout_secs = self.timeout;
        Ok(request)
    }

    // A refresh may replace both the account and the outbound request. Keep the
    // original deadline and request-wide budgets, even across protocol switches.
    pub async fn send(&self, account: &mut adapters::Account, request: &mut ProviderRequest,
        deadline: Option<tokio::time::Instant>, attempts: &mut Attempts,
    ) -> Result<Outcome, GatedExecError> {
        loop {
            let response = execute_for_candidate(request, deadline, &mut attempts.connect).await?;
            let status = response.status();
            if status.is_success() { return Ok(Outcome::Success(response)); }
            let body = response.text().await.unwrap_or_default();
            let data = serde_json::from_str::<Value>(&body).unwrap_or_default();
            let native = adapters::is_codex_native(account);
            if status == StatusCode::UNAUTHORIZED && (native || adapters::is_gemini_pro(account))
                && attempts.allow_auth_retry(&data) {
                let fresh = if native { refresh_codex(self.state, account).await }
                    else { refresh_gemini(self.state, account).await };
                *account = fresh.map_err(|_| GatedExecError::Refresh)?;
                *request = self.build(account).await.map_err(|_| GatedExecError::Refresh)?;
                continue;
            }
            let rejection = attempts.classify(status.as_u16(), &data);
            if rejection == Rejection::Protocol { return Ok(Outcome::UnsupportedProtocol); }
            if status.is_client_error() && llmux_core::protocol::rejection_only(&data)
                && crate::routes::v1::media::vision_rejection(status.as_u16(), &body, self.body) {
                return Ok(Outcome::NoVision);
            }
            request.effort.record_rejection(&body);
            request.max_tokens.record_rejection(&body);
            return Ok(Outcome::Rejected(status, body, data, rejection));
        }
    }
}
