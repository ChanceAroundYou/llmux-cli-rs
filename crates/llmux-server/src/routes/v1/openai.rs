use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;
use std::time::Instant;

static DISPATCH_TIME_FMT: LazyLock<Vec<time::format_description::BorrowedFormatItem<'static>>> = LazyLock::new(|| time::format_description::parse_borrowed::<1>("[hour]:[minute]:[second]").unwrap());

use axum::{
    body::Body,
    extract::OriginalUri,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Extension, Json,
};
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use llmux_core::adapters::{self, execute_provider_request, ProviderRequest};
use llmux_core::aggregate::get_account_by_id;
use llmux_core::dispatcher::{self, get_accounts_by_ids, get_active_accounts, is_retryable_status};
use llmux_core::protocol::{target_protocol, default_protocol_for, DownstreamMode, Protocol};
use llmux_core::proxy::openai_anthropic::{
    anthropic_to_openai_response, is_unsupported_api_for_model, openai_to_anthropic_request,
    AnthropicSseConverter,
};
use llmux_core::proxy::anthropic_openai::{cache_usage_from_openai, openai_to_anthropic_response, anthropic_to_openai_request_with};
use llmux_core::proxy::responses::{
    anthropic_to_responses, anthropic_resp_to_responses_resp, chat_resp_to_responses_resp,
    chat_to_responses, responses_to_anthropic, responses_to_chat, responses_req_to_anthropic_req,
    responses_req_to_chat_req,
};
use llmux_core::proxy::{build_anthropic_target_url, anthropic_openai::{parse_sse_chunks, sse_data_payload}};

use crate::app::{AppState, TuiEvent};
use crate::middleware::{self, AuthContext};

use super::helpers::{UsageAttribution, spawn_log_usage, spawn_log_usage_ip, normalize_base_url, send_tui_request};

/// How the upstream response must be translated back to the client protocol.
/// Shared by the ordinary and aggregate dispatchers so both use the same
/// six-way matrix.
#[derive(Debug, Clone, Copy)]
enum Back {
    Passthrough,
    ChatFromResponses,
    ChatFromMessages,
    MessagesFromResponses,
    MessagesFromChat,
    ResponsesFromChat,
    ResponsesFromMessages,
}

/// Upstream-failure detection, limited to upstreams that speak the Responses API.
///
/// The codex backend reports capacity/rate errors as HTTP 200 with
/// `{"status":"failed","error":{...}}`. Converters then turn that into an empty
/// assistant message, the turn is booked as a healthy 0/0, and the aggregate
/// router boosts a candidate that just failed (2026-11-27 `gpt-6.2-astra`).
fn upstream_responses_failure(back: Back, target: Protocol, data: &Value) -> Option<String> {
    let responses_upstream = matches!(back, Back::ChatFromResponses | Back::MessagesFromResponses)
        || (matches!(back, Back::Passthrough) && target == Protocol::Responses);
    if !responses_upstream {
        return None;
    }
    llmux_core::proxy::responses::responses_failure(data)
}

/// How a streaming aggregate response actually ended.
///
/// The aggregate dispatcher knows the upstream only once HTTP headers arrive.
/// A 200 only means the candidate accepted the request, not that the stream
/// reached a successful terminal event. Promotion/migration is therefore
/// deferred to actual terminal completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamOutcome {
    Completed,
    Failed,
    Truncated,
    Cancelled,
}

/// Deferred aggregate-candidate outcome for one streaming response.
///
/// `Completed` records success and runs the normal three-confirm migration;
/// `Failed`/`Truncated` mark the candidate failed without advancing `active`;
/// `Cancelled` means the downstream went away and is neutral to the upstream
/// candidate. `settled` makes the outcome idempotent across early-return paths
/// in the streaming task.
#[derive(Clone)]
pub(crate) struct AggregateStreamTracker {
    alias: String,
    hit: usize,
    len: usize,
    anchor_attempted: bool,
    router: std::sync::Arc<std::sync::Mutex<llmux_core::aggregate::AggregateRouter>>,
    pool: sqlx::SqlitePool,
    settled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// In-flight concurrency guard for the winning upstream call. Kept in the
    /// tracker so a streaming response holds it until the async stream task
    /// drops its last tracker clone.
    smart_in_flight: Option<std::sync::Arc<llmux_core::smart_route::InFlightGuard>>,
}

impl AggregateStreamTracker {
    pub(crate) fn new(
        alias: String,
        hit: usize,
        len: usize,
        anchor_attempted: bool,
        router: std::sync::Arc<std::sync::Mutex<llmux_core::aggregate::AggregateRouter>>,
        pool: sqlx::SqlitePool,
    ) -> Self {
        Self {
            alias,
            hit,
            len,
            anchor_attempted,
            router,
            pool,
            settled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            smart_in_flight: None,
        }
    }

    pub(crate) fn set_in_flight(&mut self, guard: llmux_core::smart_route::InFlightGuard) {
        self.smart_in_flight = Some(std::sync::Arc::new(guard));
    }

    pub(crate) async fn finish(&self, outcome: StreamOutcome) {
        if self
            .settled
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        match outcome {
            StreamOutcome::Completed => {
                let switched = {
                    let mut router = self.router.lock().unwrap();
                    router.note_candidate_success(&self.alias, self.hit, self.len);
                    router.record_request_outcome(
                        &self.alias,
                        self.hit,
                        self.len,
                        Instant::now(),
                        self.anchor_attempted,
                    )
                };
                if switched {
                    tracing::info!(
                        "🔀 [agg:{}] stream candidate {} completed — V migrated",
                        self.alias,
                        self.hit
                    );
                    llmux_core::aggregate::persist_active(&self.pool, &self.alias, self.hit).await;
                }
            }
            StreamOutcome::Failed | StreamOutcome::Truncated => {
                let label = match outcome {
                    StreamOutcome::Failed => "failed",
                    StreamOutcome::Truncated => "truncated",
                    _ => unreachable!(),
                };
                tracing::warn!(
                    "🔀 [agg:{}] stream candidate {} {label} before terminal success — no migration",
                    self.alias,
                    self.hit
                );
                self.router
                    .lock()
                    .unwrap()
                    .note_candidate_failure(&self.alias, self.hit, self.len);
            }
            StreamOutcome::Cancelled => {
                tracing::info!(
                    "🔀 [agg:{}] stream candidate {} cancelled downstream — neutral outcome",
                    self.alias,
                    self.hit
                );
            }
        }
    }
}

pub(crate) async fn report_stream_outcome(
    tracker: Option<&AggregateStreamTracker>,
    outcome: StreamOutcome,
) {
    if let Some(tracker) = tracker {
        tracker.finish(outcome).await;
    }
}

/// Build the forward body and the matching back-conversion for one
/// (ingress, target) pair. Both dispatchers use this so the matrix cannot drift.
fn forward_and_back(
    ingress: Protocol,
    target: Protocol,
    body: &Value,
    model: &str,
    add_bp: bool,
) -> Result<(Value, Back), String> {
    match (ingress, target) {
        (Protocol::Chat, Protocol::Responses) => Ok((chat_to_responses(body, model), Back::ChatFromResponses)),
        (Protocol::Chat, Protocol::Messages) => {
            openai_to_anthropic_request(body, model).map(|b| (b, Back::ChatFromMessages)).map_err(|e| e.to_string())
        }
        (Protocol::Messages, Protocol::Responses) => Ok((anthropic_to_responses(body, model), Back::MessagesFromResponses)),
        (Protocol::Messages, Protocol::Chat) => anthropic_to_openai_request_with(body, model, add_bp)
            .map(|b| (b, Back::MessagesFromChat))
            .map_err(|e| e.to_string()),
        (Protocol::Responses, Protocol::Chat) => Ok((responses_req_to_chat_req(body), Back::ResponsesFromChat)),
        (Protocol::Responses, Protocol::Messages) => Ok((responses_req_to_anthropic_req(body, model), Back::ResponsesFromMessages)),
        (a, b) if a == b => Ok((body.clone(), Back::Passthrough)),
        _ => Err(format!("Unsupported protocol pair: {:?} -> {:?}", ingress, target)),
    }
}

// ---------------------------------------------------------------------------
// /v1/chat/completions  — pure OpenAI-compatible passthrough
// ---------------------------------------------------------------------------

pub async fn chat_completions(
    Extension(state): Extension<AppState>,
    Extension(auth): Extension<AuthContext>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let requested_model = body.get("model").and_then(Value::as_str).map(str::to_string);
    super::helpers::with_usage_attribution(
        requested_model.as_deref(),
        None,
        chat_completions_inner(Extension(state), Extension(auth), OriginalUri(uri), headers, Json(body)),
    )
    .await
}

async fn chat_completions_inner(
    Extension(state): Extension<AppState>,
    Extension(auth): Extension<AuthContext>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Response {
    // 客户端历史消息可能带 `tool_calls: []` 或双重编码成字符串的
    // `reasoning_details`（hermes 曾踩中，DeepSeek/Console Go 上游分别以
    // minLength 1、expected array 拒绝 → 400 → 502）。透传前统一清洗。
    llmux_core::proxy::sanitize_chat_messages(&mut body);
    // Resolve early to check upstream_api — chat ingress may be routed to responses upstream
    let raw_model = body.get("model").and_then(Value::as_str).unwrap_or("");
    // Aggregate alias takes precedence over ordinary alias/prefix. All modes —
    // including `default` — go through the unified dispatcher, which computes
    // the target protocol per candidate via `target_protocol`.
    if let Ok(Some(agg)) = state.resolve_aggregate_cached(raw_model).await {
        return dispatch_aggregate_with_conversion(Protocol::Chat, state, auth, uri, headers, body, None, agg).await;
    }
    // Ordinary alias resolved → unified per-account decision table
    // (target_protocol(Chat ingress, mode, account)). A redirect alias whose target
    // is an aggregate alias is dispatched as that aggregate instead.
    if let Ok(res) = state.resolve_model_cached(raw_model).await {
        if res.account_ids.is_empty() {
            if let Some(agg) = aggregate_for_alias_target(&state, raw_model).await {
                return dispatch_aggregate_with_conversion(Protocol::Chat, state, auth, uri, headers, body, None, agg).await;
            }
        }
        return dispatch_with_conversion(Protocol::Chat, state, auth, uri, headers, body, res).await;
    }
    openai_dispatch(state, auth, uri, headers, body, "chat/completions").await
}

/// POST /v1/responses — passthrough governed by the per-account protocol
/// decision table (`target_protocol(Responses ingress, mode, account)`):
/// supported → passthrough, else convert to the account's default protocol.
pub async fn responses(
    Extension(state): Extension<AppState>,
    Extension(auth): Extension<AuthContext>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let requested_model = body.get("model").and_then(Value::as_str).map(str::to_string);
    super::helpers::with_usage_attribution(
        requested_model.as_deref(),
        None,
        responses_inner(Extension(state), Extension(auth), OriginalUri(uri), headers, Json(body)),
    )
    .await
}

async fn responses_inner(
    Extension(state): Extension<AppState>,
    Extension(auth): Extension<AuthContext>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Ok(Some(agg)) = state.resolve_aggregate_cached(body.get("model").and_then(Value::as_str).unwrap_or_default()).await {
        // All modes (`chat`/`responses`/`messages`/`default`) share one dispatcher;
        // the target protocol is computed per candidate.
        return dispatch_aggregate_with_conversion(Protocol::Responses, state, auth, uri, headers, body, None, agg).await;
    }
    let model_for_check = dispatcher::sanitize_model_name(
        body.get("model").and_then(Value::as_str).unwrap_or(""),
    );
    if !model_for_check.is_empty() {
        if let Ok(res) = state.resolve_model_cached(&model_for_check).await {
            if res.account_ids.is_empty() {
                if let Some(agg) = aggregate_for_alias_target(&state, &model_for_check).await {
                    return dispatch_aggregate_with_conversion(Protocol::Responses, state, auth, uri, headers, body, None, agg).await;
                }
            }
            return dispatch_with_conversion(Protocol::Responses, state, auth, uri, headers, body, res).await;
        }
    }
    openai_dispatch(state, auth, uri, headers, body, "responses").await
}

#[allow(dead_code)]
async fn openai_dispatch_via_body(
    state: AppState,
    auth: AuthContext,
    uri: axum::http::Uri,
    body: Value,
    endpoint: &str,
    res: &llmux_core::dispatcher::ModelResolution,
) -> Response {
    let mut patched = body;
    patched["model"] = Value::String(res.target_model.clone());
    openai_dispatch(state, auth, uri, HeaderMap::new(), patched, endpoint).await
}

/// 普通别名把 target 指到一条聚合别名上（重定向写法：不绑账户、不指 provider）
/// → 这次请求按**聚合**路径走。
///
/// 判据只能自己再走一遍别名链（[`llmux_core::dispatcher::redirect_target`]）：
/// 重定向走到底时 `resolve_model` 会回退到按前缀兜底并**无条件填一个 provider_id**，
/// 从 `ModelResolution` 上看「别名重定向到聚合 G」和「裸模型名 G」完全一样。
/// 真的绑了账户/provider 的别名不会被判成重定向，所以「用户绑的账户优先」这条不变。
/// 聚合别名本身的优先级仍由调用方先查的那次 `resolve_aggregate_cached` 决定。
pub(crate) async fn aggregate_for_alias_target(
    state: &AppState,
    model_name: &str,
) -> Option<llmux_core::aggregate::AggregateResolution> {
    let target = match llmux_core::dispatcher::redirect_target(&state.pool, model_name).await {
        Ok(Some(t)) => t,
        Ok(None) => return None,
        Err(e) => {
            tracing::warn!("解析别名 {model_name} 的重定向链失败（按普通别名继续）：{e}");
            return None;
        }
    };
    match state.resolve_aggregate_cached(&target).await {
        Ok(Some(agg)) => Some(agg),
        Ok(None) => None,
        Err(e) => {
            tracing::warn!(
                "别名 {model_name} 指向聚合别名 {target}，但解析失败（按普通别名继续）：{e}"
            );
            None
        }
    }
}

/// Unified ingress→target dispatcher (Task 6).
///
/// For the given `ingress` protocol (Chat or Messages), computes the outbound
/// `target` protocol per account via `target_protocol(ingress, mode, &account)`
/// where `mode` comes from the alias `upstream_api`. When `ingress == target`
/// the request is forwarded as-is (the proven passthrough transport). When they
/// differ, the request is converted to the target protocol, dispatched, and the
/// response is back-converted to the ingress protocol. This subsumes the old
/// `chat_via_responses` / `messages_via_responses` helpers.
pub(crate) async fn dispatch_with_conversion(
    ingress: Protocol,
    state: AppState,
    auth: AuthContext,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Value,
    res: llmux_core::dispatcher::ModelResolution,
) -> Response {
    let is_anthropic = ingress == Protocol::Messages;
    let normalized_uri = crate::app::normalize_gateway_uri(&uri);
    let streaming = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let model_name = res.target_model.clone();
    let anthropic_beta = headers
        .get("anthropic-beta")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let mode = DownstreamMode::from_str(res.upstream_api.as_str());

    // Load accounts (identical selection to openai_dispatch / messages handler).
    let accounts = if !res.account_ids.is_empty() {
        match get_accounts_by_ids(&state.pool, &res.account_ids, &state.master_key).await {
            Ok(a) => a,
            Err(e) => return middleware::send_error(&format!("Failed to load accounts: {e}"), "server_error", StatusCode::INTERNAL_SERVER_ERROR, is_anthropic),
        }
    } else {
        match get_active_accounts(&state.pool, Some(&res.provider_id), &state.master_key).await {
            Ok(a) => a,
            Err(e) => return middleware::send_error(&format!("Failed to load accounts: {e}"), "server_error", StatusCode::INTERNAL_SERVER_ERROR, is_anthropic),
        }
    };
    if accounts.is_empty() {
        return middleware::send_error(&format!("No active accounts for model '{}'", model_name), "server_error", StatusCode::SERVICE_UNAVAILABLE, is_anthropic);
    }
    let accounts: Vec<_> = accounts.into_iter().filter(|a| a.provider_id != "gemini" || a.openai_compatible == 1).collect();
    if accounts.is_empty() {
        return middleware::send_error("No Gemini-compatible accounts", "server_error", StatusCode::SERVICE_UNAVAILABLE, is_anthropic);
    }
    let dispatch_key = res.alias_name.as_deref().map(|n| format!("alias:{}", n)).unwrap_or_else(|| format!("provider:{}", res.provider_id));
    let preferred_id = res.preferred_account_id.unwrap_or_else(|| accounts.first().map(|a| a.id).unwrap_or(0));
    let (ordered_accounts, dispatch_meta) = { let mut r = state.dispatch_router.lock().unwrap(); r.select(&dispatch_key, &accounts, preferred_id) };
    let dispatch_tag = if dispatch_meta.is_probe { Some("probe".to_string()) } else if ordered_accounts.first().map(|a| a.id) != Some(preferred_id) { Some("fallback".to_string()) } else { None };

    // Patch the model field in the body to the resolved target model.
    let mut patched = body;
    patched["model"] = Value::String(model_name.clone());
    // Codex declares raw-text tools (`exec`, …) inside `additional_tools` as
    // `type:"custom"`. The response direction must give those calls back as
    // `custom_tool_call`; a `function_call` payload makes Codex's handler reject
    // the call. Computed from the ingress body, which survives conversion.
    let custom_tools = if ingress == Protocol::Responses {
        llmux_core::proxy::responses::responses_custom_tool_names(&patched)
    } else {
        HashSet::new()
    };

    let start = Instant::now();
    // 这条请求的 prompt 体积估算，只在 Messages ingress 且账户被标记
    // `usage_estimate_accounts` 时下发（见 llmux_core::usage_estimate）。
    let prompt_estimate = if is_anthropic {
        Some(llmux_core::usage_estimate::estimate_anthropic_tokens(&patched) as i64)
    } else {
        None
    };
    let mut last_error: Option<String> = None;
    // 上游最后回的状态码。耗尽时用它决定回 429（该退避）还是 502（网关问题）——
    // 瞬时 429 不冷却，`last_error` 里没有 "cooling down"，只能靠这个判断。
    let mut last_status: Option<u16> = None;
    // 耗尽成因分类：全因配额冷却 vs 掺了别的原因（见 helpers::exhausted_status）
    let mut cooled_skips = 0usize;
    let mut failed_candidates = 0usize;

    for account in &ordered_accounts {
        let usage_override = prompt_estimate.filter(|_| state.usage_estimate_enabled(account.id));
        // 配额/限流冷却中的账户跳过。裸模型名走的就是这条路径 —— Ling
        // 每日 100 次配额耗尽后，不跳的话每次请求都原样吃一个 429。
        if super::helpers::rate_limit_suspended(&state.pool, account.id, &model_name).await {
            tracing::debug!("⏸️  跳过 {} | 账户 {}：冷却中", model_name, account.alias);
            super::helpers::note_skip_reason(&mut last_error, format!("Account {} rate limited, cooling down", account.alias));
            cooled_skips += 1;
            continue;
        }
        // Per-account target computation (Task 6): routing decision table.
        let target = tool_aware_target(ingress, mode, account, &model_name, &custom_tools);
        // Guard: a forced mode (or unsupported-ingress fallback) may target a
        // protocol this account doesn't serve — skip it instead of falling
        // through to build_passthrough's api.openai.com fallback URL.
        if !llmux_core::protocol::supports(account, target) {
            super::helpers::note_skip_reason(&mut last_error, format!("Account {} does not support {:?} target", account.alias, target));
            failed_candidates += 1;
            continue;
        }

        // Forward body + back-conversion spec for this (ingress, target) pair.
        let add_bp = state.cache_breakpoint_ok(&account.provider_id);
        // zex 虚拟模型 `gemini-4`：llmux 内部虚拟名，只聚合 zex 容器三档
        // （见 gemini_catalog::zex_virtual_bottom_model）。仅在非 Antigravity
        // 账户（zex/custom）上按 effort 改写底部模型；Antigravity 的家族名
        // （gemini-4-neon 等真实模型）走 code_assist 原生路径，不经此处。
        let effective_model = if !llmux_core::adapters::is_gemini_pro(account) {
            match llmux_core::gemini_catalog::zex_virtual_bottom_model(&model_name, &patched) {
                Some(bottom) => {
                    tracing::info!("🧩 [{}] 虚拟模型 {} → zex 底部模型 {}", account.alias, model_name, bottom);
                    bottom
                }
                None => model_name.clone(),
            }
        } else {
            model_name.clone()
        };
        let mut patched = patched.clone();
        patched["model"] = Value::String(effective_model.clone());
        let (forward_body, back) = match forward_and_back(ingress, target, &patched, &effective_model, add_bp) {
            Ok(pair) => pair,
            Err(e) => {
                last_error = Some(format!("Request conversion failed: {e}"));
                failed_candidates += 1;
                continue;
            }
        };

        // Build the provider request for the target protocol, preserving the
        // existing base_url / anthropic_base_url transport (read-only).
        // codex 原生账户：JWT 过期就先 refresh（`auth.go:borrow` 的 proactive 路径）。
        // `account` 是 `&` 借用不能改 —— refresh 后重建 owned 副本再 build。
        let mut refreshed_owned;
        let mut account = if llmux_core::adapters::is_codex_native(account) {
            match llmux_core::codex_auth::load_creds(account) {
                Some(creds) if creds.is_expired() => {
                    match llmux_core::codex_auth::refresh_and_save(&state.pool, account.id, &account.codex_auth_json).await {
                        Ok(new_json) => {
                            tracing::info!("🔑 codex token refreshed pre-request for account {}", account.alias);
                            refreshed_owned = llmux_core::adapters::Account { codex_auth_json: new_json, ..account.clone() };
                            &refreshed_owned
                        }
                        Err(e) => {
                            last_error = Some(format!("Codex token refresh failed for {}: {e}", account.alias));
                            failed_candidates += 1;
                            continue;
                        }
                    }
                }
                _ => account,
            }
        } else if llmux_core::adapters::is_gemini_pro(account) {
            // Google AI Pro：请求前按 expiry_date 刷新（空闲账户到期后不会自我锁死）。
            refreshed_owned = llmux_core::gemini_auth::ensure_fresh(&state.pool, account, &state.master_key).await;
            &refreshed_owned
        } else if llmux_core::adapters::is_dots_native(account) {
            // Dot：JWT exp 已过就先 refresh（与聚合 loop、拨测同逻辑，三路预刷新）。
            refreshed_owned = llmux_core::subsystems::dots_auth::ensure_fresh(&state.pool, account, &state.master_key).await;
            &refreshed_owned
        } else {
            account
        };
        let gemini_upstream = llmux_core::adapters::is_gemini_pro(account);
        let gemini_body = if gemini_upstream {
            Some(llmux_core::proxy::gemini_openai::chat_to_gemini(&forward_body, &model_name))
        } else {
            None
        };
        let mut provider_request = if let Some(gb) = &gemini_body {
            match llmux_core::code_assist::build_request(
                &state.pool,
                account,
                &model_name,
                gb,
                streaming,
            )
            .await
            {
                Ok(req) => req,
                Err(e) => {
                    last_error = Some(format!("Gemini Pro request build failed: {e}"));
                    failed_candidates += 1;
                    continue;
                }
            }
        } else {
            build_target_request(account, target, &forward_body, &anthropic_beta)
        };
        provider_request.first_byte_timeout_secs = res.first_byte_timeout_secs;
        let log_url = provider_request.url.clone();
        tracing::info!("⚡ {} → {} → {} [ingress={:?} target={:?}]", account.alias, model_name, log_url, ingress, target);
        if let Some(tx) = &state.tui_tx {
            let _ = tx.send(TuiEvent::Dispatch {
                timestamp: time::OffsetDateTime::now_utc().format(&DISPATCH_TIME_FMT).unwrap_or_default(),
                account: account.alias.clone(),
                model: model_name.clone(),
                url: log_url.clone(),
                tag: dispatch_tag.clone(),
            });
        }

        let mut response = match execute_provider_request(&provider_request).await {
            Ok(r) => r,
            Err(e) => {
                // Dot 401：execute 把 HTTP 401 折进 anyhow 文案（非 status 路径），
                // 这里按文案判据刷新一次并重建重试。与 codex 的 status-401 门同职责，
                // 路径不同是因为 dots 的错误面在 Err 而非 Response。
                let is_dots_401 = llmux_core::adapters::is_dots_native(account) && e.to_string().contains("HTTP 401");
                if is_dots_401 {
                    match llmux_core::subsystems::dots_auth::refresh_and_save(&state.pool, account.id, &account.dots_auth_json, &state.master_key).await {
                        Ok(new_json) => {
                            tracing::info!("🔑 dots 401 → refreshed token for account {}, retrying once", account.alias);
                            let mut refreshed = account.clone();
                            refreshed.dots_auth_json = new_json;
                            let mut retry_req = build_target_request(&refreshed, target, &forward_body, &anthropic_beta);
                            retry_req.first_byte_timeout_secs = res.first_byte_timeout_secs;
                            match execute_provider_request(&retry_req).await {
                                Ok(r) => r,
                                Err(e2) => {
                                    tracing::error!("🔀 Account {} (id={}) dots retry failed: {e2}", account.alias, account.id);
                                    last_error = Some(format!("Provider request failed: {e2}"));
                                    if account.id == preferred_id { let mut r = state.dispatch_router.lock().unwrap(); r.record_result(&dispatch_key, &dispatch_meta, None, false); }
                                    failed_candidates += 1;
                                    continue;
                                }
                            }
                        }
                        Err(re) => {
                            tracing::error!("🔀 Account {} (id={}) dots token refresh failed: {re}", account.alias, account.id);
                            last_error = Some(format!("Provider request failed: {e}"));
                            if account.id == preferred_id { let mut r = state.dispatch_router.lock().unwrap(); r.record_result(&dispatch_key, &dispatch_meta, None, false); }
                            failed_candidates += 1;
                            continue;
                        }
                    }
                } else {
                    tracing::error!("🔀 Account {} (id={}) request failed: {e}", account.alias, account.id);
                    last_error = Some(format!("Provider request failed: {e}"));
                    if account.id == preferred_id { let mut r = state.dispatch_router.lock().unwrap(); r.record_result(&dispatch_key, &dispatch_meta, None, false); }
                    failed_candidates += 1;
                    continue;
                }
            }
        };
        let mut status = response.status();
        let mut response = response;
        // codex 原生账户 401 → refresh 后重建请求重试一次
        //（`backend.go:doAuthenticated` 的 reactive 路径：reload + retry）。
        if !status.is_success()
            && status.as_u16() == 401
            && llmux_core::adapters::is_codex_native(account)
        {
            match llmux_core::codex_auth::refresh_and_save(&state.pool, account.id, &account.codex_auth_json).await {
                Ok(new_json) => {
                    tracing::info!("🔑 codex 401 → refreshed token for account {}, retrying once", account.alias);
                    refreshed_owned = llmux_core::adapters::Account { codex_auth_json: new_json, ..(*account).clone() };
                    account = &refreshed_owned;
                    provider_request = build_target_request(account, target, &forward_body, &anthropic_beta);
                    provider_request.first_byte_timeout_secs = res.first_byte_timeout_secs;
                    match execute_provider_request(&provider_request).await {
                        Ok(r) => {
                            status = r.status();
                            response = r;
                        }
                        Err(e) => {
                            last_error = Some(format!("Codex retry request failed: {e}"));
                            failed_candidates += 1;
                            continue;
                        }
                    }
                }
                Err(e) => {
                    // refresh 失败 = 凭据彻底失效。别的账户还能试 —— continue 让 failover 继续。
                    last_error = Some(format!("Codex token refresh failed for {}: {e}（凭据失效，请重新登录）", account.alias));
                    failed_candidates += 1;
                    continue;
                }
            }
        }
        // Gemini Pro 401：强制刷新一次并重建 Antigravity 请求，只重试一次。
        if gemini_upstream && status == axum::http::StatusCode::UNAUTHORIZED {
            match llmux_core::gemini_auth::refresh_and_save(&state.pool, account, &state.master_key).await {
                Ok(fresh) => {
                    refreshed_owned = fresh;
                    account = &refreshed_owned;
                    match llmux_core::code_assist::build_request(
                        &state.pool,
                        account,
                        &model_name,
                        gemini_body.as_ref().unwrap_or(&forward_body),
                        streaming,
                    )
                    .await
                    {
                        Ok(req) => {
                            provider_request = req;
                            match execute_provider_request(&provider_request).await {
                                Ok(r) => { status = r.status(); response = r; }
                                Err(e) => {
                                    last_error = Some(format!("Gemini Pro retry failed after 401: {e}"));
                                    failed_candidates += 1;
                                    continue;
                                }
                            }
                        }
                        Err(e) => {
                            last_error = Some(format!("Gemini Pro request rebuild failed after 401: {e}"));
                            failed_candidates += 1;
                            continue;
                        }
                    }
                }
                Err(e) => {
                    last_error = Some(format!("Gemini Pro token refresh failed: {e}（请重新登录）"));
                    failed_candidates += 1;
                    continue;
                }
            }
        }
        if !status.is_success() {
            let error_body = response.text().await.unwrap_or_default();
            provider_request.effort.record_rejection(&error_body);
            // 同一处回错顺便学 max_tokens 上限：客户端发 65536、上游只收
            // 32768 时整轮 400，不学会就会一直白打（见 max_tokens 模块注释）。
            provider_request.max_tokens.record_rejection(&error_body);
            // 另一种 400：参数名本身不被接受（`Unsupported parameter: 'max_tokens'
            // ... Use 'max_completion_tokens' instead.`，gpt-6/o 系列）。这不是
            // 数值问题，clamp 救不了 —— 得改名重发。
            if llmux_core::max_tokens::is_param_name_rejection(&error_body) {
                llmux_core::max_tokens::note_completion_rename(&account.provider_id, &model_name);
                tracing::info!("🚫 {} / {} requires max_completion_tokens — will rename on next request", account.alias, model_name);
            }
            // 上游拒了 prompt_cache_breakpoint → 记下来，后续不再发。
            if error_body.contains("prompt_cache_breakpoint") || error_body.contains("cache_breakpoint") {
                state.note_cache_breakpoint_unsupported(&account.provider_id);
                tracing::info!("🚫 {} rejected prompt_cache_breakpoint — will not send again", account.alias);
            }
            // 上游拒了这个档位 → 记下来，后续请求不再重复失败。
            // 没有这一步，请求前解析只生效一次，整个机制等于空操作。

            // Runtime fallback: responses unsupported → account default protocol
            // (NOT hard-coded chat). Only relevant for Default/Auto mode.
            if target == Protocol::Responses
                && llmux_core::proxy::responses::is_responses_unsupported(&error_body)
                && mode == DownstreamMode::Default
            {
                let fallback = default_protocol_for(&account);
                tracing::warn!("[dispatch_with_conversion] {} responses unsupported, fallback to {:?}", model_name, fallback);
                if fallback != Protocol::Responses {
                    // Reverse-convert the original ingress body to the fallback protocol and
                    // re-enter the main v1 dispatcher (ingress-aware, headers preserved via
                    // dispatch_with_conversion's own auth handling — pass original headers).
                    let fallback_body = {
                        let add_bp = state.cache_breakpoint_ok(&account.provider_id);
                        match (ingress, fallback) {
                            (Protocol::Chat, Protocol::Chat) => patched.clone(),
                            (Protocol::Chat, Protocol::Messages) => match openai_to_anthropic_request(&patched, &model_name) {
                                Ok(b) => b, Err(_) => patched.clone(),
                            },
                            (Protocol::Messages, Protocol::Messages) => patched.clone(),
                            (Protocol::Messages, Protocol::Chat) => match llmux_core::proxy::anthropic_openai::anthropic_to_openai_request_with(&patched, &model_name, add_bp) {
                                Ok(b) => b, Err(_) => patched.clone(),
                            },
                            (Protocol::Messages, Protocol::Responses) => match llmux_core::proxy::responses::anthropic_to_responses(&patched, &model_name) { b => b },
                            (Protocol::Chat, Protocol::Responses) => match llmux_core::proxy::responses::chat_to_responses(&patched, &model_name) { b => b },
                            (Protocol::Responses, Protocol::Chat) => llmux_core::proxy::responses::responses_req_to_chat_req(&patched),
                            (Protocol::Responses, Protocol::Messages) => llmux_core::proxy::responses::responses_req_to_anthropic_req(&patched, &model_name),
                            _ => patched.clone(),
                        }
                    };
                    let endpoint = match fallback {
                        Protocol::Chat => "chat/completions",
                        Protocol::Responses => "responses",
                        Protocol::Messages => "v1/messages",
                    };
                    return openai_dispatch(state, auth, uri, headers, fallback_body, endpoint).await;
                }
            }
            last_error = Some(format!("Provider returned {status}: {error_body}"));
            last_status = Some(status.as_u16());
            if is_retryable_status(status.as_u16()) {
                // 429 → 记冷却，见 anthropic.rs 同处注释。
                super::helpers::note_upstream_throttle(&state.pool, account.id, &model_name, &error_body).await;
                if account.id == preferred_id { let mut r = state.dispatch_router.lock().unwrap(); r.record_result(&dispatch_key, &dispatch_meta, None, false); }
                failed_candidates += 1;
                continue;
            }
            let latency_ms = start.elapsed().as_millis() as i64;
            spawn_log_usage(state.pool.clone(), (*account).clone(), provider_request.logged_model(&effective_model).to_string(), res.provider_id.clone(), 0, 0, 0, 0, latency_ms, false, last_error.clone(), Some(forward_body.to_string()), None, Some(latency_ms), false, UsageAttribution::current());
            send_tui_request(&state.tui_tx, normalized_uri.path(), status.as_u16(), start, &model_name);
            if let Ok(v) = serde_json::from_str::<Value>(&error_body) { return (status, Json(v)).into_response(); }
            return (status, error_body).into_response();
        }

        // Success — back-convert the response according to (ingress, target).
        // 发出去的那档被接受了 → 记下来。缺这一步未知 provider 永远学不会
        // 「自己其实能用哪几档」，fail-closed 就变成永久失能而不是一轮降级。
        provider_request.effort.record_success();
        // Google AI Pro：上游是 Gemini `generateContent`，回程先转成 Chat，
        // 再交给与 Chat target 相同的 (ingress, target) 输出转换。
        if gemini_upstream {
            if streaming {
                // 上游是 Gemini SSE；回程统一先转成 Chat，再按 ingress 输出。
                // Passthrough 走 Chat chunk 直出，/v1/messages 走 Anthropic 转换器。
                if !matches!(back, Back::Passthrough | Back::MessagesFromChat) {
                    let message = format!(
                        "Gemini Pro 账户不支持这种流式出口：{back:?}"
                    );
                    tracing::warn!("🔀 {message} (ingress={ingress:?}, model={model_name})");
                    return crate::error::simple_error(message, StatusCode::BAD_GATEWAY);
                }
                {
                    let mut r = state.dispatch_router.lock().unwrap();
                    r.record_result(&dispatch_key, &dispatch_meta, Some(account.id), true);
                }
                send_tui_request(&state.tui_tx, normalized_uri.path(), 200, start, &model_name);
                return match back {
                    Back::Passthrough => gemini_pro_chat_streaming(
                        response,
                        &model_name,
                        provider_request.logged_model(&effective_model),
                        account,
                        state.pool.clone(),
                        start,
                        Some(provider_request.body.to_string()),
                        usage_override,
                        None,
                    )
                    .await,
                    Back::MessagesFromChat => super::anthropic::gemini_to_anthropic_streaming(
                        response,
                        &model_name,
                        provider_request.logged_model(&effective_model),
                        account,
                        state.pool.clone(),
                        &account.provider_id,
                        start,
                        Some(provider_request.body.to_string()),
                        usage_override,
                        None,
                    )
                    .await,
                    _ => unreachable!("back was checked above"),
                };
            }
            let body_bytes = match response.bytes().await {
                Ok(b) => b,
                Err(e) => {
                    last_error = Some(format!("Failed to read response: {e}"));
                    failed_candidates += 1;
                    continue;
                }
            };
            let raw: Value = match serde_json::from_slice(&body_bytes) {
                Ok(v) => v,
                Err(e) => {
                    last_error = Some(format!("Failed to parse Gemini response: {e}"));
                    failed_candidates += 1;
                    continue;
                }
            };
            if let Some(reason) = llmux_core::code_assist::failure_reason(&raw) {
                tracing::warn!(
                    "🔀 {} (id={}) 回了 HTTP 200 但 Antigravity 响应体是失败：[{}] — 试下一个账户",
                    account.alias,
                    account.id,
                    reason
                );
                last_error = Some(format!("Antigravity upstream failed: {reason}"));
                failed_candidates += 1;
                continue;
            }
            let gemini = llmux_core::code_assist::unwrap_response(&raw);
            if gemini.get("candidates").is_none() {
                last_error = Some("Antigravity returned no candidates".to_string());
                failed_candidates += 1;
                continue;
            }
            let chat = llmux_core::proxy::gemini_openai::gemini_to_chat(&gemini, &model_name);
            let (payload, usage_tuple) = match back {
                Back::Passthrough => (chat.clone(), passthrough_usage(&chat)),
                Back::MessagesFromChat => {
                    let anth = openai_to_anthropic_response(&chat, &model_name);
                    let u = anthropic_usage(&anth);
                    (anth, u)
                }
                Back::ResponsesFromChat => (
                    chat_resp_to_responses_resp(&chat, &model_name, &custom_tools),
                    passthrough_usage(&chat),
                ),
                _ => {
                    last_error = Some("Gemini Pro 不支持这种回程转换".to_string());
                    failed_candidates += 1;
                    continue;
                }
            };
            if matches!(back, Back::ResponsesFromChat) {
                if let Some(reason) = llmux_core::proxy::responses::responses_failure(&payload) {
                    last_error = Some(reason);
                    failed_candidates += 1;
                    continue;
                }
            }
            let (prompt_tokens, completion_tokens, cache_read, cache_create) = usage_tuple;
            let latency_ms = start.elapsed().as_millis() as i64;
            let mut payload = payload;
            if let (Some(tokens), true) = (usage_override, is_anthropic) {
                super::anthropic::apply_estimated_usage(&mut payload, tokens);
            }
            spawn_log_usage(
                state.pool.clone(),
                account.clone(),
                provider_request.logged_model(&effective_model).to_string(),
                account.provider_id.clone(),
                prompt_tokens,
                completion_tokens,
                cache_read,
                cache_create,
                latency_ms,
                true,
                None,
                Some(provider_request.body.to_string()),
                Some(payload.to_string()),
                Some(latency_ms),
                false,
                UsageAttribution::current(),
            );
            {
                let mut r = state.dispatch_router.lock().unwrap();
                r.record_result(&dispatch_key, &dispatch_meta, Some(account.id), true);
            }
            send_tui_request(&state.tui_tx, normalized_uri.path(), 200, start, &model_name);
            return Json(payload).into_response();
        }
        match (back, streaming) {
            (Back::Passthrough, true) => {
                if is_anthropic {
                    return super::anthropic::anthropic_streaming_passthrough(response, &model_name, account, state.pool.clone(), &account.provider_id, start, Some(forward_body.to_string()), usage_override, None).await;
                }
                return openai_streaming_passthrough(response, &model_name, account, state.pool.clone(), start, Some(forward_body.to_string()), None).await;
            }
            (Back::Passthrough, false) => {
                let body_bytes = match response.bytes().await { Ok(b) => b, Err(e) => { last_error = Some(format!("Failed to read response: {e}")); failed_candidates += 1; continue; } };
                let data: Value = match serde_json::from_slice(&body_bytes) {
                    Ok(v) => v,
                    Err(e) => {
                        match coerce_nonstreaming_sse(account, target, &body_bytes, &provider_request.body, &e).await {
                            Ok(assembled) => assembled,
                            Err(msg) => { last_error = Some(msg); failed_candidates += 1; continue; }
                        }
                    }
                };
                // 上游是 Responses 时，HTTP 200 也可能是失败回合
                // （codex: `{"status":"failed","error":{"code":"server_is_overloaded"}}`）。
                // 直接透传会让下游拿到一个「正常」的空响应，账本还会记成功。
                if let Some(failure) = upstream_responses_failure(back, target, &data) {
                    tracing::warn!("🔀 {} (id={}) 回了 HTTP 200 但响应体是失败：[{}] — 试下一个账户", account.alias, account.id, failure);
                    last_error = Some(format!("Upstream reported a failed response: {failure}"));
                    last_status = Some(200);
                    if account.id == preferred_id { let mut r = state.dispatch_router.lock().unwrap(); r.record_result(&dispatch_key, &dispatch_meta, None, false); }
                    failed_candidates += 1;
                    continue;
                }
                let latency_ms = start.elapsed().as_millis() as i64;
                let (prompt_tokens, completion_tokens, cache_read, cache_create) = passthrough_usage(&data);
                // 日志/账本记上游原值，客户端拿到的是估算值 —— 两件事。
                spawn_log_usage(state.pool.clone(), (*account).clone(), effective_model.clone(), res.provider_id.clone(), prompt_tokens, completion_tokens, cache_read, cache_create, latency_ms, true, None, Some(forward_body.to_string()), Some(data.to_string()), Some(latency_ms), false, UsageAttribution::current());
                { let mut r = state.dispatch_router.lock().unwrap(); r.record_result(&dispatch_key, &dispatch_meta, Some(account.id), true); }
                send_tui_request(&state.tui_tx, normalized_uri.path(), 200, start, &model_name);
                if let (Some(tokens), true) = (usage_override, is_anthropic) {
                    let mut data = data;
                    super::anthropic::apply_estimated_usage(&mut data, tokens);
                    return Json(data).into_response();
                }
                return Json(data).into_response();
            }
            (Back::ChatFromResponses, true) => {
                { let mut r = state.dispatch_router.lock().unwrap(); r.record_result(&dispatch_key, &dispatch_meta, Some(account.id), true); }
                send_tui_request(&state.tui_tx, normalized_uri.path(), 200, start, &model_name);
                return responses_to_chat_streaming(response, &model_name, account, state.pool.clone(), start, Some(forward_body.to_string()), None).await;
            }
            (Back::ChatFromResponses, false) => {
                let body_bytes = match response.bytes().await { Ok(b) => b, Err(e) => { last_error = Some(format!("Failed to read response: {e}")); failed_candidates += 1; continue; } };
                let data: Value = match serde_json::from_slice(&body_bytes) {
                    Ok(v) => v,
                    Err(e) => {
                        match coerce_nonstreaming_sse(account, target, &body_bytes, &provider_request.body, &e).await {
                            Ok(assembled) => assembled,
                            Err(msg) => { last_error = Some(msg); failed_candidates += 1; continue; }
                        }
                    }
                };
                if let Some(failure) = upstream_responses_failure(back, target, &data) {
                    tracing::warn!("🔀 {} (id={}) 回了 HTTP 200 但响应体是失败：[{}] — 试下一个账户", account.alias, account.id, failure);
                    last_error = Some(format!("Upstream reported a failed response: {failure}"));
                    last_status = Some(200);
                    if account.id == preferred_id { let mut r = state.dispatch_router.lock().unwrap(); r.record_result(&dispatch_key, &dispatch_meta, None, false); }
                    failed_candidates += 1;
                    continue;
                }
                let chat_resp = responses_to_chat(&data, &model_name);
                let (raw_prompt, completion_tokens) = adapters::usage_from_openai_response_body(&chat_resp);
                let (cache_read, _) = cache_usage_from_openai(&data["usage"]);
                let prompt_tokens = (raw_prompt - cache_read).max(0);
                let cache_create = 0;
                let latency_ms = start.elapsed().as_millis() as i64;
                spawn_log_usage(state.pool.clone(), (*account).clone(), effective_model.clone(), res.provider_id.clone(), prompt_tokens, completion_tokens, cache_read, cache_create, latency_ms, true, None, Some(forward_body.to_string()), Some(chat_resp.to_string()), Some(latency_ms), false, UsageAttribution::current());
                { let mut r = state.dispatch_router.lock().unwrap(); r.record_result(&dispatch_key, &dispatch_meta, Some(account.id), true); }
                send_tui_request(&state.tui_tx, normalized_uri.path(), 200, start, &model_name);
                return Json(chat_resp).into_response();
            }
            (Back::ResponsesFromChat, true) => {
                { let mut r = state.dispatch_router.lock().unwrap(); r.record_result(&dispatch_key, &dispatch_meta, Some(account.id), true); }
                send_tui_request(&state.tui_tx, normalized_uri.path(), 200, start, &model_name);
                return chat_to_responses_streaming(response, &model_name, account, state.pool.clone(), start, Some(forward_body.to_string()), custom_tools.clone(), None).await;
            }
            (Back::ResponsesFromChat, false) => {
                let body_bytes = match response.bytes().await { Ok(b) => b, Err(e) => { last_error = Some(format!("Failed to read response: {e}")); failed_candidates += 1; continue; } };
                let data: Value = match serde_json::from_slice(&body_bytes) {
                    Ok(v) => v,
                    Err(e) => {
                        match coerce_nonstreaming_sse(account, target, &body_bytes, &provider_request.body, &e).await {
                            Ok(assembled) => assembled,
                            Err(msg) => { last_error = Some(msg); failed_candidates += 1; continue; }
                        }
                    }
                };
                let resp_body = chat_resp_to_responses_resp(&data, &model_name, &custom_tools);
                if matches!(back, Back::ResponsesFromChat) {
                    if let Some(reason) = llmux_core::proxy::responses::responses_failure(&resp_body) {
                        last_error = Some(reason);
                        failed_candidates += 1;
                        continue;
                    }
                }
                let (raw_prompt, completion_tokens) = adapters::usage_from_openai_response_body(&data);
                let (cache_read, _) = cache_usage_from_openai(&data["usage"]);
                let prompt_tokens = (raw_prompt - cache_read).max(0);
                let cache_create = 0;
                let latency_ms = start.elapsed().as_millis() as i64;
                spawn_log_usage(state.pool.clone(), (*account).clone(), effective_model.clone(), res.provider_id.clone(), prompt_tokens, completion_tokens, cache_read, cache_create, latency_ms, true, None, Some(forward_body.to_string()), Some(resp_body.to_string()), Some(latency_ms), false, UsageAttribution::current());
                { let mut r = state.dispatch_router.lock().unwrap(); r.record_result(&dispatch_key, &dispatch_meta, Some(account.id), true); }
                send_tui_request(&state.tui_tx, normalized_uri.path(), 200, start, &model_name);
                return Json(resp_body).into_response();
            }
            (Back::ResponsesFromMessages, true) => {
                { let mut r = state.dispatch_router.lock().unwrap(); r.record_result(&dispatch_key, &dispatch_meta, Some(account.id), true); }
                send_tui_request(&state.tui_tx, normalized_uri.path(), 200, start, &model_name);
                return anthropic_to_responses_streaming(response, &model_name, account, state.pool.clone(), start, Some(forward_body.to_string()), None).await;
            }
            (Back::ResponsesFromMessages, false) => {
                let body_bytes = match response.bytes().await { Ok(b) => b, Err(e) => { last_error = Some(format!("Failed to read response: {e}")); failed_candidates += 1; continue; } };
                let data: Value = match serde_json::from_slice(&body_bytes) {
                    Ok(v) => v,
                    Err(e) => {
                        match coerce_nonstreaming_sse(account, target, &body_bytes, &provider_request.body, &e).await {
                            Ok(assembled) => assembled,
                            Err(msg) => { last_error = Some(msg); failed_candidates += 1; continue; }
                        }
                    }
                };
                let resp_body = anthropic_resp_to_responses_resp(&data, &model_name);
                let (prompt_tokens, completion_tokens) = (data["usage"]["input_tokens"].as_i64().unwrap_or(0), data["usage"]["output_tokens"].as_i64().unwrap_or(0));
                let cache_read = data["usage"]["cache_read_input_tokens"].as_i64().unwrap_or(0);
                let cache_create = data["usage"]["cache_creation_input_tokens"].as_i64().unwrap_or(0);
                let latency_ms = start.elapsed().as_millis() as i64;
                spawn_log_usage(state.pool.clone(), (*account).clone(), effective_model.clone(), res.provider_id.clone(), prompt_tokens, completion_tokens, cache_read, cache_create, latency_ms, true, None, Some(forward_body.to_string()), Some(resp_body.to_string()), Some(latency_ms), false, UsageAttribution::current());
                { let mut r = state.dispatch_router.lock().unwrap(); r.record_result(&dispatch_key, &dispatch_meta, Some(account.id), true); }
                send_tui_request(&state.tui_tx, normalized_uri.path(), 200, start, &model_name);
                return Json(resp_body).into_response();
            }
            (Back::ChatFromMessages, true) => {
                { let mut r = state.dispatch_router.lock().unwrap(); r.record_result(&dispatch_key, &dispatch_meta, Some(account.id), true); }
                send_tui_request(&state.tui_tx, normalized_uri.path(), 200, start, &model_name);
                return anthropic_fallback_streaming(response, &model_name, account, state.pool.clone(), start, Some(forward_body.to_string()), None).await;
            }
            (Back::ChatFromMessages, false) => {
                let body_bytes = match response.bytes().await { Ok(b) => b, Err(e) => { last_error = Some(format!("Failed to read response: {e}")); failed_candidates += 1; continue; } };
                let data: Value = match serde_json::from_slice(&body_bytes) {
                    Ok(v) => v,
                    Err(e) => {
                        // codex 原生非流式：后端回的是 SSE 不是 JSON，走流组装。
                        // zen 侧 target=Messages 是普通 Anthropic passthrough，不会被
                        // 强制改写成 SSE，所以 coerce 对它返回 None（保持原错误）。
                        match coerce_nonstreaming_sse(account, target, &body_bytes, &provider_request.body, &e).await {
                            Ok(assembled) => assembled,
                            Err(msg) => { last_error = Some(msg); failed_candidates += 1; continue; }
                        }
                    }
                };
                let chat_resp = anthropic_to_openai_response(&data, &model_name);
                let (raw_prompt, completion_tokens) = adapters::usage_from_openai_response_body(&chat_resp);
                let (cache_read, _) = cache_usage_from_openai(&chat_resp["usage"]);
                let prompt_tokens = (raw_prompt - cache_read).max(0);
                let cache_create = 0;
                let latency_ms = start.elapsed().as_millis() as i64;
                spawn_log_usage(state.pool.clone(), (*account).clone(), effective_model.clone(), res.provider_id.clone(), prompt_tokens, completion_tokens, cache_read, cache_create, latency_ms, true, None, Some(forward_body.to_string()), Some(chat_resp.to_string()), Some(latency_ms), false, UsageAttribution::current());
                { let mut r = state.dispatch_router.lock().unwrap(); r.record_result(&dispatch_key, &dispatch_meta, Some(account.id), true); }
                send_tui_request(&state.tui_tx, normalized_uri.path(), 200, start, &model_name);
                return Json(chat_resp).into_response();
            }
            (Back::MessagesFromResponses, true) => {
                { let mut r = state.dispatch_router.lock().unwrap(); r.record_result(&dispatch_key, &dispatch_meta, Some(account.id), true); }
                send_tui_request(&state.tui_tx, normalized_uri.path(), 200, start, &model_name);
                return super::anthropic::responses_to_anthropic_streaming(response, &model_name, account, state.pool.clone(), &account.provider_id, start, Some(forward_body.to_string()), usage_override, None).await;
            }
            (Back::MessagesFromResponses, false) => {
                let body_bytes = match response.bytes().await { Ok(b) => b, Err(e) => { last_error = Some(format!("Failed to read response: {e}")); failed_candidates += 1; continue; } };
                let data: Value = match serde_json::from_slice(&body_bytes) {
                    Ok(v) => v,
                    Err(e) => {
                        match coerce_nonstreaming_sse(account, target, &body_bytes, &provider_request.body, &e).await {
                            Ok(assembled) => assembled,
                            Err(msg) => { last_error = Some(msg); failed_candidates += 1; continue; }
                        }
                    }
                };
                if let Some(failure) = upstream_responses_failure(back, target, &data) {
                    tracing::warn!("🔀 {} (id={}) 回了 HTTP 200 但响应体是失败：[{}] — 试下一个账户", account.alias, account.id, failure);
                    last_error = Some(format!("Upstream reported a failed response: {failure}"));
                    last_status = Some(200);
                    if account.id == preferred_id { let mut r = state.dispatch_router.lock().unwrap(); r.record_result(&dispatch_key, &dispatch_meta, None, false); }
                    failed_candidates += 1;
                    continue;
                }
                let mut anth_resp = responses_to_anthropic(&data, &model_name);
                let (input_tokens, output_tokens, cache_read, cache_create) = anthropic_usage(&data);
                let latency_ms = start.elapsed().as_millis() as i64;
                spawn_log_usage(state.pool.clone(), (*account).clone(), effective_model.clone(), res.provider_id.clone(), input_tokens, output_tokens, cache_read, cache_create, latency_ms, true, None, Some(forward_body.to_string()), Some(anth_resp.to_string()), Some(latency_ms), false, UsageAttribution::current());
                { let mut r = state.dispatch_router.lock().unwrap(); r.record_result(&dispatch_key, &dispatch_meta, Some(account.id), true); }
                send_tui_request(&state.tui_tx, normalized_uri.path(), 200, start, &model_name);
                // 日志已按上游原值落库，客户端拿到的是估算值。
                if let Some(tokens) = usage_override {
                    super::anthropic::apply_estimated_usage(&mut anth_resp, tokens);
                }
                return Json(anth_resp).into_response();
            }
            (Back::MessagesFromChat, true) => {
                { let mut r = state.dispatch_router.lock().unwrap(); r.record_result(&dispatch_key, &dispatch_meta, Some(account.id), true); }
                send_tui_request(&state.tui_tx, normalized_uri.path(), 200, start, &model_name);
                return super::anthropic::anthropic_to_openai_streaming(response, &model_name, account, state.pool.clone(), &account.provider_id, start, Some(forward_body.to_string()), usage_override, None).await;
            }
            (Back::MessagesFromChat, false) => {
                let body_bytes = match response.bytes().await { Ok(b) => b, Err(e) => { last_error = Some(format!("Failed to read response: {e}")); failed_candidates += 1; continue; } };
                let data: Value = match serde_json::from_slice(&body_bytes) {
                    Ok(v) => v,
                    Err(e) => {
                        match coerce_nonstreaming_sse(account, target, &body_bytes, &provider_request.body, &e).await {
                            Ok(assembled) => assembled,
                            Err(msg) => { last_error = Some(msg); failed_candidates += 1; continue; }
                        }
                    }
                };
                let mut anth_resp = openai_to_anthropic_response(&data, &model_name);
                let (raw_prompt, completion_tokens) = adapters::usage_from_openai_response_body(&data);
                let (cache_read, _) = cache_usage_from_openai(&data["usage"]);
                let prompt_tokens = (raw_prompt - cache_read).max(0);
                let cache_create = 0;
                let latency_ms = start.elapsed().as_millis() as i64;
                spawn_log_usage(state.pool.clone(), (*account).clone(), effective_model.clone(), res.provider_id.clone(), prompt_tokens, completion_tokens, cache_read, cache_create, latency_ms, true, None, Some(forward_body.to_string()), Some(anth_resp.to_string()), Some(latency_ms), false, UsageAttribution::current());
                { let mut r = state.dispatch_router.lock().unwrap(); r.record_result(&dispatch_key, &dispatch_meta, Some(account.id), true); }
                send_tui_request(&state.tui_tx, normalized_uri.path(), 200, start, &model_name);
                // 日志已按上游原值落库，客户端拿到的是估算值。
                if let Some(tokens) = usage_override {
                    super::anthropic::apply_estimated_usage(&mut anth_resp, tokens);
                }
                return Json(anth_resp).into_response();
            }
        }
    }
    { let mut r = state.dispatch_router.lock().unwrap(); r.record_result(&dispatch_key, &dispatch_meta, None, false); }
    let error_msg = last_error.clone().unwrap_or_else(|| "All accounts exhausted".to_string());
    // 耗尽也要落库 —— 之前这条路径不记，前端失败率面板完全看不到这些 502。
    if let Some(account) = ordered_accounts.first() {
        let latency_ms = start.elapsed().as_millis() as i64;
        spawn_log_usage(state.pool.clone(), (*account).clone(), model_name.clone(), res.provider_id.clone(), 0, 0, 0, 0, latency_ms, false, Some(error_msg.clone()), Some(patched.to_string()), None, Some(latency_ms), false, UsageAttribution::current());
    }
    let exhausted_status = super::helpers::exhausted_status(
        cooled_skips,
        cooled_skips + failed_candidates,
        last_status,
    );
    send_tui_request(&state.tui_tx, normalized_uri.path(), if exhausted_status == Some(429) { 429 } else { 502 }, start, &model_name);
    // 全部账户都因 429 耗尽（冷却跳过 or 上游回 429）→ 回 429 + Retry-After，
    // 让调用方退避。502 对它是「网关坏了」，会立刻重试再吃一次 429。
    if exhausted_status == Some(429) {
        return super::helpers::rate_limited_response(&error_msg, is_anthropic);
    }
    middleware::send_error(&error_msg, "upstream_error", StatusCode::BAD_GATEWAY, is_anthropic)
}

/// Build the upstream `ProviderRequest` for a given target protocol.
///
/// Delegates to `adapters::build_passthrough_with_beta` so the new
/// `chat/responses/messages_endpoint` columns (with legacy `base_url` fallback
/// via `protocol::endpoint_for`) are honored. Anthropic headers are set when
/// the target is `Messages`.

fn build_target_request(
    account: &adapters::Account,
    target: Protocol,
    body: &Value,
    anthropic_beta: &Option<String>,
) -> ProviderRequest {
    adapters::build_passthrough_with_beta(account, target, body, anthropic_beta.as_deref())
}

/// Convert one non-streaming upstream body back to the client protocol and
/// return `(converted, prompt, completion, cache_read, cache_create)`.
/// Mirrors the `Back` variants used by the streaming path.
fn back_convert_non_streaming(back: Back, data: &Value, model: &str, custom_tools: &HashSet<String>) -> (Value, i64, i64, i64, i64) {
    match back {
        Back::Passthrough => {
            let (p, c, r, k) = passthrough_usage(data);
            (data.clone(), p, c, r, k)
        }
        Back::ChatFromResponses => {
            let chat = responses_to_chat(data, model);
            let (raw_p, c) = adapters::usage_from_openai_response_body(&chat);
            let (r, _) = cache_usage_from_openai(&data["usage"]);
            (chat, (raw_p - r).max(0), c, r, 0)
        }
        Back::ChatFromMessages => {
            let chat = anthropic_to_openai_response(data, model);
            let (raw_p, c) = adapters::usage_from_openai_response_body(&chat);
            let (r, _) = cache_usage_from_openai(&chat["usage"]);
            (chat, (raw_p - r).max(0), c, r, 0)
        }
        Back::MessagesFromResponses => {
            let anth = responses_to_anthropic(data, model);
            let (p, c, r, k) = anthropic_usage(data);
            (anth, p, c, r, k)
        }
        Back::MessagesFromChat => {
            let anth = openai_to_anthropic_response(data, model);
            let (raw_p, c) = adapters::usage_from_openai_response_body(data);
            let (r, _) = cache_usage_from_openai(&data["usage"]);
            (anth, (raw_p - r).max(0), c, r, 0)
        }
        Back::ResponsesFromChat => {
            let resp = chat_resp_to_responses_resp(data, model, custom_tools);
            let (raw_p, c) = adapters::usage_from_openai_response_body(data);
            let (r, _) = cache_usage_from_openai(&data["usage"]);
            (resp, (raw_p - r).max(0), c, r, 0)
        }
        Back::ResponsesFromMessages => {
            let resp = anthropic_resp_to_responses_resp(data, model);
            let (p, c, r, k) = anthropic_usage(data);
            (resp, p, c, r, k)
        }
    }
}

/// Extract (input, output, cache_read, cache_create) tokens from an Anthropic
/// (Messages) usage object.
fn anthropic_usage(data: &Value) -> (i64, i64, i64, i64) {
    let usage = &data["usage"];
    (
        usage["input_tokens"].as_i64().unwrap_or(0),
        usage["output_tokens"].as_i64().unwrap_or(0),
        usage["cache_read_input_tokens"].as_i64().unwrap_or(0),
        usage["cache_creation_input_tokens"].as_i64().unwrap_or(0),
    )
}

/// Usage for same-protocol passthrough (no back-conversion): upstream `data`
/// is returned verbatim, so its shape matches the ingress protocol. Detect the
/// shape and extract cache tokens accordingly.
fn passthrough_usage(data: &Value) -> (i64, i64, i64, i64) {
    let usage = &data["usage"];
    if !usage.is_object() {
        return (0, 0, 0, 0);
    }
    // 4-store-3-display: Anthropic native already orthogonal (has cache_*
    // fields) — trust directly. OpenAI/Responses: fresh = prompt - read,
    // creation always 0 for non-Anthropic.
    if usage.get("cache_read_input_tokens").is_some()
        || usage.get("cache_creation_input_tokens").is_some()
    {
        return (
            usage["input_tokens"].as_i64().unwrap_or(0),
            usage["output_tokens"].as_i64().unwrap_or(0),
            usage["cache_read_input_tokens"].as_i64().unwrap_or(0),
            usage["cache_creation_input_tokens"].as_i64().unwrap_or(0),
        );
    }
    if usage.get("input_tokens").is_some() {
        let raw = usage["input_tokens"].as_i64().unwrap_or(0);
        let out = usage["output_tokens"].as_i64().unwrap_or(0);
        let (read, _) = cache_usage_from_openai(usage);
        let fresh = (raw - read).max(0);
        return (fresh, out, read, 0);
    }
    let (raw_prompt, completion_tokens) = adapters::usage_from_openai_response_body(data);
    let (read, _) = cache_usage_from_openai(usage);
    let fresh = (raw_prompt - read).max(0);
    (fresh, completion_tokens, read, 0)
}

/// Summarize the translated Responses body without logging request contents.
fn responses_body_shape(body: &Value) -> String {
    let Some(obj) = body.as_object() else {
        return "fields=<non-object>".to_string();
    };
    let mut fields: Vec<&str> = obj.keys().map(String::as_str).collect();
    fields.sort_unstable();
    let flag = |name: &str| if obj.contains_key(name) { "y" } else { "n" };
    let text_bytes = |value: Option<&Value>| -> usize {
        match value {
            Some(Value::String(text)) => text.len(),
            Some(Value::Array(parts)) => parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .map(str::len)
                .sum(),
            _ => 0,
        }
    };

    let mut input_types: BTreeMap<&str, usize> = BTreeMap::new();
    let mut input_text_bytes = 0usize;
    let mut input_items = 0usize;
    let mut input_content_types: BTreeMap<&str, usize> = BTreeMap::new();
    let mut function_call_ids = std::collections::BTreeSet::new();
    let mut seen_function_call_ids = std::collections::BTreeSet::new();
    let mut pending_function_call_ids = std::collections::BTreeSet::new();
    let mut output_call_ids = Vec::new();
    let mut function_call_names = std::collections::BTreeSet::new();
    let mut duplicate_function_call_ids = 0usize;
    let mut duplicate_function_call_outputs = 0usize;
    let mut outputs_before_function_call = 0usize;
    let mut max_pending_function_calls = 0usize;
    let mut max_function_arguments_bytes = 0usize;
    let mut total_function_arguments_bytes = 0usize;
    let mut max_function_output_bytes = 0usize;
    let mut total_function_output_bytes = 0usize;
    let mut max_tool_name_bytes = 0usize;
    let mut tool_names = std::collections::BTreeSet::new();
    let mut tool_schema_bytes = 0usize;
    let mut tool_description_bytes = 0usize;
    let mut tool_schema_keywords: BTreeMap<String, usize> = BTreeMap::new();
    fn count_schema_keywords(value: &Value, counts: &mut BTreeMap<String, usize>) {
        const KEYWORDS: &[&str] = &["$schema", "$ref", "$defs", "$id", "$anchor", "$dynamicRef", "$dynamicAnchor", "type", "properties", "required", "additionalProperties", "patternProperties", "propertyNames", "items", "prefixItems", "contains", "minContains", "maxContains", "unevaluatedItems", "unevaluatedProperties", "anyOf", "oneOf", "allOf", "not", "if", "then", "else", "dependentSchemas", "dependentRequired", "const", "enum", "format", "contentEncoding", "contentMediaType", "contentSchema", "title", "description", "default", "examples", "deprecated", "readOnly", "writeOnly", "nullable", "discriminator", "minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum", "multipleOf", "minLength", "maxLength", "pattern", "minItems", "maxItems", "uniqueItems", "minProperties", "maxProperties"];
        match value {
            Value::Object(map) => {
                for (key, child) in map {
                    if KEYWORDS.contains(&key.as_str()) {
                        *counts.entry(key.clone()).or_insert(0) += 1;
                    }
                    count_schema_keywords(child, counts);
                }
            }
            Value::Array(items) => for item in items { count_schema_keywords(item, counts); },
            _ => {}
        }
    }
    if let Some(items) = body.get("input").and_then(Value::as_array) {
        input_items = items.len();
        for item in items {
            let kind = item
                .get("type")
                .and_then(Value::as_str)
                .or_else(|| item.get("role").and_then(Value::as_str))
                .unwrap_or("-");
            *input_types.entry(kind).or_insert(0) += 1;
            match kind {
                "function_call" => {
                    if let Some(id) = item.get("call_id").and_then(Value::as_str) {
                        if !function_call_ids.insert(id) { duplicate_function_call_ids += 1; }
                        seen_function_call_ids.insert(id);
                        pending_function_call_ids.insert(id);
                    }
                    if let Some(name) = item.get("name").and_then(Value::as_str) { function_call_names.insert(name); }
                    let argument_bytes = item.get("arguments").and_then(Value::as_str).map(str::len).unwrap_or(0);
                    max_function_arguments_bytes = max_function_arguments_bytes.max(argument_bytes);
                    total_function_arguments_bytes += argument_bytes;
                    max_pending_function_calls = max_pending_function_calls.max(pending_function_call_ids.len());
                }
                "function_call_output" => if let Some(id) = item.get("call_id").and_then(Value::as_str) {
                    output_call_ids.push(id);
                    if !seen_function_call_ids.contains(id) {
                        outputs_before_function_call += 1;
                    } else if !pending_function_call_ids.remove(id) {
                        duplicate_function_call_outputs += 1;
                    }
                    let output_bytes = item.get("output").and_then(Value::as_str).map(str::len).unwrap_or(0);
                    max_function_output_bytes = max_function_output_bytes.max(output_bytes);
                    total_function_output_bytes += output_bytes;
                },
                _ => {}
            }
            if let Some(parts) = item.get("content").and_then(Value::as_array) {
                for part in parts {
                    let part_kind = part.get("type").and_then(Value::as_str).unwrap_or("-");
                    *input_content_types.entry(part_kind).or_insert(0) += 1;
                }
            }
            for key in ["text", "content"] {
                input_text_bytes += text_bytes(item.get(key));
            }
        }
    }
    let unmatched_tool_outputs = output_call_ids.iter().filter(|id| !function_call_ids.contains(**id)).count();
    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        tool_schema_bytes = serde_json::to_vec(tools).map_or(0, |bytes| bytes.len());
        for tool in tools {
            if let Some(name) = tool.get("name").and_then(Value::as_str) {
                max_tool_name_bytes = max_tool_name_bytes.max(name.len());
                tool_names.insert(name);
            }
            tool_description_bytes += tool.get("description").and_then(Value::as_str).map(str::len).unwrap_or(0);
            if let Some(schema) = tool.get("parameters") {
                count_schema_keywords(schema, &mut tool_schema_keywords);
            }
        }
    }
    let undeclared_function_calls = function_call_names.difference(&tool_names).count();

    format!(
        "fields=[{}] request_bytes={} max_output_tokens={} stream={} stop={} instructions={} instructions_bytes={} reasoning_effort={} stream_options={} tools={} tool_schema_bytes={} tool_description_bytes={} max_tool_name_bytes={} tool_schema_keywords={:?} input_items={} input_text_bytes={} input_types={} input_content_types={:?} unmatched_tool_outputs={} outputs_before_function_call={} duplicate_function_call_ids={} duplicate_function_call_outputs={} max_pending_function_calls={} undeclared_function_calls={} max_function_arguments_bytes={} total_function_arguments_bytes={} max_function_output_bytes={} total_function_output_bytes={}",
        fields.join(","),
        serde_json::to_vec(body).map_or(0, |bytes| bytes.len()),
        body.get("max_output_tokens").and_then(Value::as_i64).map(|v| v.to_string()).unwrap_or_else(|| "-".to_string()),
        body.get("stream").and_then(Value::as_bool).map(|v| v.to_string()).unwrap_or_else(|| "-".to_string()),
        flag("stop"),
        flag("instructions"),
        text_bytes(body.get("instructions")),
        body.get("reasoning").and_then(|v| v.get("effort")).and_then(Value::as_str).unwrap_or("-"),
        flag("stream_options"),
        body.get("tools").and_then(Value::as_array).map_or(0, Vec::len),
        tool_schema_bytes,
        tool_description_bytes,
        max_tool_name_bytes,
        tool_schema_keywords,
        input_items,
        input_text_bytes,
        input_types.iter().map(|(kind, count)| format!("{kind}={count}")).collect::<Vec<_>>().join(","),
        input_content_types,
        unmatched_tool_outputs,
        outputs_before_function_call,
        duplicate_function_call_ids,
        duplicate_function_call_outputs,
        max_pending_function_calls,
        undeclared_function_calls,
        max_function_arguments_bytes,
        total_function_arguments_bytes,
        max_function_output_bytes,
        total_function_output_bytes,
    )
}

// A base URL alone counts as Responses support for ordinary requests. Qwen4's
// compatibility endpoint accepts Codex payloads but returns function_call for
// raw custom tools. Use the typed Chat bridge only on implicit Chat accounts.
fn tool_aware_target(ingress: Protocol, mode: DownstreamMode, account: &adapters::Account,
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

/// Unified aggregate dispatch with per-candidate target computation (Task 6).
/// Handles ingress Chat or Messages routed to the Responses upstream (computing
/// the target protocol per candidate), back-translating responses→chat or
/// responses→anthropic on the way out.
pub(crate) async fn dispatch_aggregate_with_conversion(
    ingress: Protocol,
    state: AppState,
    auth: AuthContext,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Value,
    raw_ingress_body: Option<Bytes>,
    agg: llmux_core::aggregate::AggregateResolution,
) -> Response {
    let normalized_uri = crate::app::normalize_gateway_uri(&uri);
    let is_anthropic = ingress == Protocol::Messages;
    let streaming = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let len = agg.candidates.len();
    let alias = agg.alias.clone();
    if !middleware::is_model_allowed(&auth.allowed_models, &alias) {
        return middleware::send_error(
            &format!("Model '{}' is not allowed for this API key", alias),
            "permission_error",
            StatusCode::UNAUTHORIZED,
            is_anthropic,
        );
    }
    if len == 0 {
        return middleware::send_error("Aggregate alias has no candidates", "server_error", StatusCode::INTERNAL_SERVER_ERROR, is_anthropic);
    }
    let anthropic_beta = headers
        .get("anthropic-beta")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let active = agg.active.min(len.saturating_sub(1));
    let mode = DownstreamMode::from_str(agg.upstream_api.as_str());
    let start = Instant::now();
    // 同 dispatch_with_conversion：prompt 估算只在 Messages ingress 且账户被
    // `usage_estimate_accounts` 标记时下发（见 llmux_core::usage_estimate）。
    let prompt_estimate = if ingress == Protocol::Messages {
        Some(llmux_core::usage_estimate::estimate_anthropic_tokens(&body) as i64)
    } else {
        None
    };
    // See dispatch_with_conversion: custom tools live in the Responses ingress
    // body and must shape the back-converted calls.
    let custom_tools = if ingress == Protocol::Responses {
        llmux_core::proxy::responses::responses_custom_tool_names(&body)
    } else {
        HashSet::new()
    };
    let mut last_error: Option<String> = None;
    let mut last_status: Option<u16> = None;
    // 耗尽成因分类：全因配额冷却 vs 掺了别的原因（见 helpers::exhausted_status）
    let mut cooled_skips = 0usize;
    let mut failed_candidates = 0usize;
    let mut stale_skips = 0usize;
    // 推进 3-confirm 的唯一证据形态：这一轮**真的尝试了锚点**（active）且它真的失败了。
    // 被跳过不算证据 —— 冷却 / 装不下 / max_tokens 不合规都是「没试过」，不是「坏了」。
    // 此前只要最终落到下游就推进计数，所以一次 30 分钟的限流休息就能把主候选挤下线。
    let mut anchor_attempted = false;
    let mut hit_index: Option<usize> = None;
    let mut hit_stream_resp: Option<reqwest::Response> = None;
    let mut hit_data: Option<Value> = None;
    let mut hit_account: Option<adapters::Account> = None;
    // 命中候选的 usage 改写值（只有 Messages ingress + 被标记账户才有）。
    let mut hit_usage_override: Option<i64> = None;
    let mut hit_gemini = false;
    // 命中候选实际发出去的上游模型（gemini-pro 家族名会改写成 effort 变体），
    // 流式记账要用它，不能再用候选配置里的家族名。
    let mut hit_upstream_model: Option<String> = None;
    let mut hit_back: Option<Back> = None;
    // 锁定 = 硬钉：只发锁定的那个候选，失败就如实报错。以前锁只冻结「迁移」，
    // 单次请求失败仍会顺着列表往下故障转移 —— 下游看到的模型照样换来换去，
    // 锁形同虚设（2026-10-31 用户明确要求「失败也不切换」）。
    let last = if agg.locked { (active + 1).min(len) } else { len };
    // 性能自适应分流：仅在开关打开且未锁定时，把本请求的**起点**换成下游候选。
    // 其余候选顺序不变，失败转移 / 冷却 / stale / anchor 语义全部沿用；绝不改 active。
    // 见 `AggregateRouter::split_roll` 与 `llmux_core::perf`。
    let mut order: Vec<usize> = (active..last).collect();
    let was_degraded = state
        .aggregate_router
        .lock()
        .unwrap()
        .is_degraded(&alias);
    let mut split_target: Option<usize> = None;
    if agg.adaptive_split && !agg.locked && active + 1 < last {
        let severity = {
            let cand = &agg.candidates[active];
            match llmux_core::perf::global().lock() {
                Ok(reg) => reg.severity(cand.account_id, &cand.model, Instant::now()),
                Err(_) => 1.0,
            }
        };
        let target = state.aggregate_router.lock().unwrap().split_roll(
            &alias,
            active,
            len,
            severity,
            agg.adaptive_max_spill_pct as f64 / 100.0,
            &agg.candidates,
        );
        if let Some(t) = target {
            split_target = Some(t);
            order.retain(|&x| x != t);
            order.insert(0, t);
            tracing::debug!(
                "🔀 [agg:{}] 性能分流 → 候选 {} ({}) | sev={:.2}",
                alias,
                t,
                agg.candidates[t].model,
                severity
            );
        }
    }
    let recovered = was_degraded
        && !state
            .aggregate_router
            .lock()
            .unwrap()
            .is_degraded(&alias);
    let strategy = if agg.adaptive_split {
        llmux_core::smart_route::RouteStrategy::Adaptive
    } else {
        llmux_core::smart_route::RouteStrategy::Fallback
    };
    let smart_plan = super::smart_route::evaluate_aggregate(
        &state,
        &alias,
        &agg.candidates,
        strategy,
        active,
        agg.locked,
        split_target.is_some(),
        split_target,
        recovered,
        ingress,
        mode,
        &headers,
        &body,
        super::smart_route::now_ms(),
    )
    .await;
    // Live smart routing may only replace the backup target when the existing
    // adaptive split actually triggered. Shadow mode never changes dispatch.
    if let Some(t) = smart_plan.live_target {
        order.retain(|&x| x != t);
        order.insert(0, t);
        tracing::debug!(
            "🧠 [agg:{}] live smart target={} planned={:?} reason={}",
            alias,
            t,
            smart_plan.planned_target,
            smart_plan.decision.reason.as_str()
        );
    } else if let Some(t) = smart_plan.shadow_target {
        tracing::debug!(
            "🧠 [agg:{}] shadow suggestion={} planned={:?} reason={}",
            alias,
            t,
            smart_plan.planned_target,
            smart_plan.decision.reason.as_str()
        );
    }
    let mut in_flight_guard: Option<llmux_core::smart_route::InFlightGuard> = None;
    for i in order {
        // A guard from a failed previous candidate ends before any skip checks or
        // waits for the next candidate; the stream handoff moves it into tracker.
        drop(in_flight_guard.take());
        // 归属跟着“本次真正尝试的候选”走：usage 行的 aggregate_alias/candidate_idx
        // 由此填写；失败的候选不落 usage 行，下一次尝试会覆盖这里。
        UsageAttribution::note_aggregate_candidate(&alias, i);
        let cand = &agg.candidates[i];
        // 来源普通别名已被删除 → 配置失效，跳过且不计失败（见 helpers::stale_candidate_reason）。
        if let Some(reason) = crate::routes::v1::helpers::stale_candidate_reason(cand) {
            tracing::debug!("🚫  [agg:{}] 跳过 {} | 账户 {}：{reason}", alias, cand.model, cand.account_id);
            crate::routes::v1::helpers::note_skip_reason(&mut last_error, reason);
            stale_skips += 1;
            continue;
        }
        // 配额/限流冷却中的候选跳过，见 670 行同处注释。
        if crate::routes::v1::helpers::rate_limit_suspended(&state.pool, cand.account_id, &cand.model).await {
            tracing::debug!("⏸️  [agg:{}] 跳过 {} | 账户 {}：冷却中", alias, cand.model, cand.account_id);
            crate::routes::v1::helpers::note_skip_reason(&mut last_error, format!("Candidate {} ({}) rate limited, cooling down", i, cand.model));
            cooled_skips += 1;
            continue;
        }
        let mut account = match get_account_by_id(&state.pool, cand.account_id, &state.master_key).await {
            Ok(Some(a)) => a,
            Ok(None) => { state.aggregate_router.lock().unwrap().note_candidate_failure(&alias, i, len); crate::routes::v1::helpers::note_skip_reason(&mut last_error, format!("Candidate {} account {} not found or inactive", i, cand.account_id)); failed_candidates += 1; continue; }
            Err(e) => { state.aggregate_router.lock().unwrap().note_candidate_failure(&alias, i, len); crate::routes::v1::helpers::note_skip_reason(&mut last_error, format!("Failed to load account {}: {e}", cand.account_id)); failed_candidates += 1; continue; }
        };
        // codex 原生账户：JWT 过期就先 refresh（与 dispatch_with_conversion 主循环同逻辑）。
        if llmux_core::adapters::is_gemini_pro(&account) {
            account = llmux_core::gemini_auth::ensure_fresh(&state.pool, &account, &state.master_key).await;
        }
        if llmux_core::adapters::is_dots_native(&account) {
            account = llmux_core::subsystems::dots_auth::ensure_fresh(&state.pool, &account, &state.master_key).await;
        }
        if llmux_core::adapters::is_codex_native(&account) {
            match llmux_core::codex_auth::load_creds(&account) {
                Some(creds) if creds.is_expired() => {
                    match llmux_core::codex_auth::refresh_and_save(&state.pool, account.id, &account.codex_auth_json).await {
                        Ok(new_json) => {
                            tracing::info!("🔑 codex token refreshed pre-request for account {}", account.alias);
                            account = llmux_core::adapters::Account { codex_auth_json: new_json, ..account.clone() };
                        }
                        Err(e) => {
                            last_error = Some(format!("Codex token refresh failed for {}: {e}", account.alias));
                            failed_candidates += 1;
                            continue;
                        }
                    }
                }
                _ => {}
            }
        }
        // Per-candidate target computation (Task 6).
        let mut target = tool_aware_target(ingress, mode, &account, &cand.model, &custom_tools);
        if !llmux_core::protocol::supports(&account, target) {
            crate::routes::v1::helpers::note_skip_reason(&mut last_error, format!("Candidate {} account {} does not support {:?} target", i, cand.account_id, target));
            failed_candidates += 1;
            continue;
        }
        let mut patched = body.clone();
        patched["model"] = Value::String(cand.model.clone());
        // zex 虚拟模型（聚合路径同款）：仅非 Antigravity 账户按 effort 改写底部模型。
        let cand_effective_model = if !llmux_core::adapters::is_gemini_pro(&account) {
            match llmux_core::gemini_catalog::zex_virtual_bottom_model(&cand.model, &patched) {
                Some(bottom) => {
                    tracing::info!("🧩 [agg:{}] 虚拟模型 {} → zex 底部模型 {}", alias, cand.model, bottom);
                    bottom
                }
                None => cand.model.clone(),
            }
        } else {
            cand.model.clone()
        };
        patched["model"] = Value::String(cand_effective_model.clone());
        let add_bp = state.cache_breakpoint_ok(&account.provider_id);
        let (forward_body, mut back) = match forward_and_back(ingress, target, &patched, &cand_effective_model, add_bp) {
            Ok(pair) => pair,
            Err(e) => {
                last_error = Some(format!("Request conversion failed: {e}"));
                failed_candidates += 1;
                continue;
            }
        };
        let gemini_upstream_agg = llmux_core::adapters::is_gemini_pro(&account);
        let gemini_body_agg = if gemini_upstream_agg {
            Some(llmux_core::proxy::gemini_openai::chat_to_gemini(&forward_body, &cand.model))
        } else {
            None
        };
        let mut provider_request = if let Some(gb) = &gemini_body_agg {
            match llmux_core::code_assist::build_request(
                &state.pool,
                &account,
                &cand.model,
                gb,
                streaming,
            )
            .await
            {
                Ok(req) => req,
                Err(e) => {
                    last_error = Some(format!("Gemini Pro request build failed: {e}"));
                    state.aggregate_router.lock().unwrap().note_candidate_failure(&alias, i, len);
                    failed_candidates += 1;
                    continue;
                }
            }
        } else {
            build_target_request(&account, target, &forward_body, &anthropic_beta)
        };
        // 完整转发：别名自己配的首字节超时优先于聚合的。`of` 这类别名把超时抬到
        // 90s 是有具体原因的（大 prompt 冷前缀 prefill 要 100s+），候选不在聚合里
        // 继承它，就会被聚合自己的默认值掐断 —— 那是把调好的配置改回坏的样子。
        provider_request.first_byte_timeout_secs = cand
            .first_byte_timeout_secs
            .or(agg.first_byte_timeout_secs);
        tracing::info!("🔀 [agg:{} V={}] {} → {} → {} [{:?}→{:?}] outbound_shape={}", alias, active, account.alias, cand.model, provider_request.url, ingress, target, responses_body_shape(&forward_body));
        if let Some(tx) = &state.tui_tx {
            let _ = tx.send(TuiEvent::Dispatch {
                timestamp: time::OffsetDateTime::now_utc().format(&DISPATCH_TIME_FMT).unwrap_or_default(),
                account: account.alias.clone(),
                model: cand.model.clone(),
                url: provider_request.url.clone(),
                tag: Some(format!("agg:{alias}")),
            });
        }
        let mut request_capture = if ingress == Protocol::Messages {
            if let Some(raw_body) = raw_ingress_body.as_ref() {
                let log_dir = std::env::var("LOG_DIR")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|_| state.data_dir.clone());
                super::request_capture::RequestCapture::claim(
                    &log_dir,
                    &state.master_key,
                    &alias,
                    body.get("model").and_then(Value::as_str).unwrap_or_default(),
                    &cand.model,
                    raw_body,
                    &provider_request.method,
                    &provider_request.url,
                    &provider_request.headers,
                    &provider_request.body,
                )
                .await
            } else {
                None
            }
        } else {
            None
        };
        // 走到这里说明前面那些「没试过」的分支都没触发 —— 锚点被真的尝试了。
        if i == active { anchor_attempted = true; }
        // Track bounded in-flight concurrency through this upstream call and,
        // for streaming hits, until the streaming task finishes (outer guard).
        in_flight_guard = Some(llmux_core::smart_route::begin_in_flight(
            cand.account_id,
            &cand.model,
        ));
        // `Option` because a failed response must be read (`.text()` moves it)
        // before the Messages-fallback retry can install a replacement.
        let mut response = Some(match execute_provider_request(&provider_request).await {
            Ok(r) => r,
            Err(e) => {
                if let Some(capture) = request_capture.take() {
                    capture.finish(None, None, Some(e.to_string())).await;
                }
                // Dot 401 与普通 loop 同判据：execute 把 HTTP 401 折进 Err 文案。
                let is_dots_401 = llmux_core::adapters::is_dots_native(&account) && e.to_string().contains("HTTP 401");
                if is_dots_401 {
                    match llmux_core::subsystems::dots_auth::refresh_and_save(&state.pool, account.id, &account.dots_auth_json, &state.master_key).await {
                        Ok(new_json) => {
                            tracing::info!("🔑 dots 401 → refreshed token for account {}, retrying once", account.alias);
                            account = llmux_core::adapters::Account { dots_auth_json: new_json, ..account.clone() };
                            let mut retry = build_target_request(&account, target, &forward_body, &anthropic_beta);
                            retry.first_byte_timeout_secs = cand.first_byte_timeout_secs.or(agg.first_byte_timeout_secs);
                            match execute_provider_request(&retry).await {
                                Ok(r) => { provider_request = retry; r }
                                Err(e2) => {
                                    state.aggregate_router.lock().unwrap().note_candidate_failure(&alias, i, len);
                                    last_error = Some(format!("Dots retry request failed: {e2}"));
                                    failed_candidates += 1;
                                    continue;
                                }
                            }
                        }
                        Err(re) => {
                            state.aggregate_router.lock().unwrap().note_candidate_failure(&alias, i, len);
                            last_error = Some(format!("Dots token refresh failed for {}: {re}（凭据失效，请重新登录）", account.alias));
                            failed_candidates += 1;
                            continue;
                        }
                    }
                } else {
                    state.aggregate_router.lock().unwrap().note_candidate_failure(&alias, i, len);
                    last_error = Some(format!("Provider request failed: {e}"));
                    if let Some(tx) = &state.tui_tx {
                        let _ = tx.send(TuiEvent::Retry { account: account.alias.clone(), status: 0, message: format!("Network error: {e}") });
                    }
                    failed_candidates += 1;
                    continue;
                }
            }
        });
        let mut status = response.as_ref().expect("response just built").status();
        // codex 原生账户 401 → refresh 后重建请求重试一次
        //（`backend.go:doAuthenticated` 的 reactive 路径），与普通 dispatcher 同逻辑。
        if !status.is_success()
            && status.as_u16() == 401
            && llmux_core::adapters::is_codex_native(&account)
        {
            match llmux_core::codex_auth::refresh_and_save(&state.pool, account.id, &account.codex_auth_json).await {
                Ok(new_json) => {
                    tracing::info!("🔑 codex 401 → refreshed token for account {}, retrying once", account.alias);
                    account = llmux_core::adapters::Account { codex_auth_json: new_json, ..account.clone() };
                    let mut retry = build_target_request(&account, target, &forward_body, &anthropic_beta);
                    retry.first_byte_timeout_secs = cand.first_byte_timeout_secs.or(agg.first_byte_timeout_secs);
                    match execute_provider_request(&retry).await {
                        Ok(r) => { status = r.status(); response = Some(r); provider_request = retry; }
                        Err(e) => {
                            if let Some(capture) = request_capture.take() {
                                capture.finish(None, None, Some(e.to_string())).await;
                            }
                            state.aggregate_router.lock().unwrap().note_candidate_failure(&alias, i, len);
                            last_error = Some(format!("Codex retry request failed: {e}"));
                            failed_candidates += 1;
                            continue;
                        }
                    }
                }
                Err(e) => {
                    // refresh 失败 = 凭据彻底失效。别的候选还能试 —— continue 让 failover 继续。
                    state.aggregate_router.lock().unwrap().note_candidate_failure(&alias, i, len);
                    last_error = Some(format!("Codex token refresh failed for {}: {e}（凭据失效，请重新登录）", account.alias));
                    failed_candidates += 1;
                    continue;
                }
            }
        }
        // Gemini Pro 401：刷新后重建 Antigravity 请求，只重试一次。
        if !status.is_success()
            && status.as_u16() == 401
            && gemini_upstream_agg
        {
            match llmux_core::gemini_auth::refresh_and_save(&state.pool, &account, &state.master_key).await {
                Ok(fresh) => {
                    tracing::info!("🔑 gemini-pro 401 → refreshed token for account {}, retrying once", account.alias);
                    account = fresh;
                    match llmux_core::code_assist::build_request(
                        &state.pool,
                        &account,
                        &cand.model,
                        gemini_body_agg.as_ref().unwrap_or(&forward_body),
                        streaming,
                    )
                    .await
                    {
                        Ok(mut retry) => {
                            retry.first_byte_timeout_secs = cand.first_byte_timeout_secs.or(agg.first_byte_timeout_secs);
                            match execute_provider_request(&retry).await {
                                Ok(r) => { status = r.status(); response = Some(r); provider_request = retry; }
                                Err(e) => {
                                    if let Some(capture) = request_capture.take() {
                                        capture.finish(None, None, Some(e.to_string())).await;
                                    }
                                    state.aggregate_router.lock().unwrap().note_candidate_failure(&alias, i, len);
                                    last_error = Some(format!("Gemini Pro retry request failed: {e}"));
                                    failed_candidates += 1;
                                    continue;
                                }
                            }
                        }
                        Err(e) => {
                            state.aggregate_router.lock().unwrap().note_candidate_failure(&alias, i, len);
                            last_error = Some(format!("Gemini Pro request rebuild failed after 401: {e}"));
                            failed_candidates += 1;
                            continue;
                        }
                    }
                }
                Err(e) => {
                    state.aggregate_router.lock().unwrap().note_candidate_failure(&alias, i, len);
                    last_error = Some(format!("Gemini Pro token refresh failed for {}: {e}（请重新登录）", account.alias));
                    failed_candidates += 1;
                    continue;
                }
            }
        }
        if !status.is_success() {
            let error_body = response.take().expect("failed response").text().await.unwrap_or_default();
            if let Some(capture) = request_capture.take() {
                capture.finish(Some(status.as_u16()), Some(error_body.clone()), None).await;
            }
            provider_request.effort.record_rejection(&error_body);
            // 同一处回错顺便学 max_tokens 上限：客户端发 65536、上游只收
            // 32768 时整轮 400，不学会就会一直白打（见 max_tokens 模块注释）。
            provider_request.max_tokens.record_rejection(&error_body);
            // 上游拒了这个档位 → 记下来，后续请求不再重复失败。
            // 没有这一步，请求前解析只生效一次，整个机制等于空操作。

            // Runtime fallback: responses unsupported → candidate default protocol.
            if llmux_core::proxy::responses::is_responses_unsupported(&error_body) && mode == DownstreamMode::Default {
                let fb = default_protocol_for(&account);
                tracing::warn!("[agg:{}] candidate {} responses unsupported, default={:?}", alias, i, fb);
            }
            last_error = Some(format!("Provider returned {status}: {error_body}"));
            last_status = Some(status.as_u16());
            // 「装不下」不等于「坏了」：跳过这个候选去试更大的，但**不记失败**。
            // 记失败会触发 3-confirm 迁移，把本来能服务其余请求的候选挤下线，
            // 而且会自锁（迁移后别名报更大的窗口，客户端不再压缩）。见
            // helpers::is_request_side_rejection 的实测说明。
            if super::helpers::is_request_side_rejection(&error_body) {
                tracing::warn!(
                    "🔀 [agg:{}] {} 的拒绝属于请求侧（上下文/ max_tokens 不合规）— 试下一个，不记失败",
                    alias,
                    account.alias
                );
                // 请求侧的拒绝不是「这个候选坏了」→ 撤掉刚才那一笔尝试记录。
                if i == active { anchor_attempted = false; }
                failed_candidates += 1;
                continue;
            }
            if is_retryable_status(status.as_u16()) {
                // 429 → 记冷却，见 anthropic.rs 同处注释。
                super::helpers::note_upstream_throttle(&state.pool, account.id, &cand.model, &error_body).await;
                state.aggregate_router.lock().unwrap().note_candidate_failure(&alias, i, len);
                if let Some(tx) = &state.tui_tx {
                    let _ = tx.send(TuiEvent::Retry { account: account.alias.clone(), status: status.as_u16(), message: error_body.clone() });
                }
                failed_candidates += 1;
                continue;
            }
            // 有些网关（GitHub Copilot）只把模型挂在 /v1/messages 上，
            // /chat/completions 回 `unsupported_api_for_model`。同一个候选换
            // Messages 目标重试一次 —— 三种入口各自回译（Chat→ChatFromMessages，
            // Messages→Passthrough，Responses→ResponsesFromMessages）。
            if target == Protocol::Chat
                && is_unsupported_api_for_model(&error_body)
                && llmux_core::protocol::endpoint_for(&account, Protocol::Messages).is_some()
            {
                tracing::info!("↩️ [agg:{}] {} rejected /chat/completions — retrying via /v1/messages", alias, account.alias);
                match forward_and_back(ingress, Protocol::Messages, &patched, &cand.model, add_bp) {
                    Ok((fb_body, fb_back)) => {
                        let mut fb_request = build_target_request(&account, Protocol::Messages, &fb_body, &anthropic_beta);
                        fb_request.first_byte_timeout_secs = cand.first_byte_timeout_secs.or(agg.first_byte_timeout_secs);
                        match execute_provider_request(&fb_request).await {
                            Ok(fb_response) if fb_response.status().is_success() => {
                                status = fb_response.status();
                                response = Some(fb_response);
                                target = Protocol::Messages;
                                back = fb_back;
                                provider_request = fb_request;
                            }
                            Ok(fb_response) => tracing::warn!(
                                "↩️ [agg:{}] /v1/messages fallback returned {} — keeping original error",
                                alias,
                                fb_response.status()
                            ),
                            Err(e) => tracing::warn!("↩️ [agg:{}] /v1/messages fallback failed: {e}", alias),
                        }
                    }
                    Err(e) => tracing::warn!("↩️ [agg:{}] Messages conversion failed: {e}", alias),
                }
            }
            if !status.is_success() {
                tracing::warn!("🔀 [agg:{}] Account {} (id={}) failed ({}) — trying next (non-retryable): {}", alias, account.alias, account.id, status.as_u16(), error_body.chars().take(200).collect::<String>());
                state.aggregate_router.lock().unwrap().note_candidate_failure(&alias, i, len);
                failed_candidates += 1;
                continue;
            }
        }
        let response = response.take().expect("successful response");
        if let Some(capture) = request_capture.take() {
            capture.finish(Some(status.as_u16()), None, None).await;
        }
        if streaming {
            // Gemini Pro 只实现了 /v1/chat/completions 的流式回译；Messages/Responses
            // 流式入口在这里明确失败，而不是把 Gemini SSE 原样吐给客户端。
            if gemini_upstream_agg && !matches!(back, Back::Passthrough) {
                state.aggregate_router.lock().unwrap().note_candidate_failure(&alias, i, len);
                last_error = Some("Gemini Pro 账户目前只支持 /v1/chat/completions 的流式入口".to_string());
                failed_candidates += 1;
                continue;
            }
            // 发出去的那档被接受了 → 记下来（与普通 dispatcher 同）。
            // 聚合候选成功由流任务在实际终态确认后上报（见 AggregateStreamTracker）。
            provider_request.effort.record_success();
            hit_index = Some(i); hit_account = Some(account.clone()); hit_stream_resp = Some(response); hit_back = Some(back); hit_gemini = gemini_upstream_agg; hit_upstream_model = provider_request.upstream_model.clone(); hit_usage_override = prompt_estimate.filter(|_| state.usage_estimate_enabled(account.id)); break;
        }
        let body_bytes = match response.bytes().await {
            Ok(b) => b,
            Err(e) => { last_error = Some(format!("Failed to read response: {e}")); state.aggregate_router.lock().unwrap().note_candidate_failure(&alias, i, len); failed_candidates += 1; continue; }
        };
        // codex/zen 原生非流式：后端回的不是标准 JSON 而是 SSE（`collect` 语义）。
        // 按 target 选组装器（见 coerce_nonstreaming_sse），不是按 ingress。
        let mut data: Value = match serde_json::from_slice(&body_bytes) {
            Ok(v) => v,
            Err(e) => {
                match coerce_nonstreaming_sse(&account, target, &body_bytes, &provider_request.body, &e).await {
                    Ok(assembled) => assembled,
                    Err(msg) => {
                        last_error = Some(msg);
                        state.aggregate_router.lock().unwrap().note_candidate_failure(&alias, i, len);
                        failed_candidates += 1;
                        continue;
                    }
                }
            }
        };
        // Gemini Pro：先拆 Antigravity 的 `{response}` 外壳并转成 Chat，
        // 后面的 (ingress, target) 回译矩阵照旧。
        if gemini_upstream_agg {
            if let Some(reason) = llmux_core::code_assist::failure_reason(&data) {
                state.aggregate_router.lock().unwrap().note_candidate_failure(&alias, i, len);
                last_error = Some(format!("Antigravity upstream failed: {reason}"));
                last_status = Some(status.as_u16());
                failed_candidates += 1;
                continue;
            }
            data = llmux_core::code_assist::unwrap_response(&data);
            if data.get("candidates").is_none() {
                state.aggregate_router.lock().unwrap().note_candidate_failure(&alias, i, len);
                last_error = Some("Antigravity returned no candidates".to_string());
                failed_candidates += 1;
                continue;
            }
            data = llmux_core::proxy::gemini_openai::gemini_to_chat(&data, &cand.model);
        }
        // 上游把失败报成 HTTP 200（codex 的 `server_is_overloaded` 就是这样）。
        // 不拦住的话：转换器会吐出**空回复**、usage 记成 0/0 成功，聚合路由还会
        // 给刚失败的候选记一次成功（2026-11-27 `gpt-6.2-astra` 实测 ~40%）。
        if let Some(failure) = upstream_responses_failure(back, target, &data) {
            tracing::warn!(
                "🔀 [agg:{}] {} (id={}) 回了 HTTP {} 但响应体是失败：[{}] — 试下一个候选",
                alias, account.alias, account.id, status.as_u16(), failure
            );
            state.aggregate_router.lock().unwrap().note_candidate_failure(&alias, i, len);
            last_error = Some(format!("Upstream reported a failed response: {failure}"));
            last_status = Some(status.as_u16());
            failed_candidates += 1;
            continue;
        }
        let (converted, pt, ct, cr, cc) = back_convert_non_streaming(back, &data, &cand.model, &custom_tools);
        if matches!(back, Back::ResponsesFromChat) {
            if let Some(reason) = llmux_core::proxy::responses::responses_failure(&converted) {
                last_error = Some(reason);
                failed_candidates += 1;
                state.aggregate_router.lock().unwrap().note_candidate_failure(&alias, i, len);
                continue;
            }
        }
        let latency_ms = start.elapsed().as_millis() as i64;
        spawn_log_usage(state.pool.clone(), account.clone(), provider_request.logged_model(&cand_effective_model).to_string(), account.provider_id.clone(), pt, ct, cr, cc, latency_ms, true, None, Some(body.to_string()), Some(converted.to_string()), Some(latency_ms), false, UsageAttribution::current());
        provider_request.effort.record_success();
        state.aggregate_router.lock().unwrap().note_candidate_success(&alias, i, len);
        let override_tokens = prompt_estimate.filter(|_| state.usage_estimate_enabled(account.id));
        hit_index = Some(i); hit_account = Some(account); hit_data = Some(converted); hit_usage_override = override_tokens; break;
    }
    if let Some(resp) = hit_stream_resp {
        let hit = hit_index.expect("streaming aggregate hit must carry its candidate index");
        let cand_model = agg.candidates[hit].model.clone();
        let account = hit_account.unwrap();
        let back = hit_back.unwrap_or(Back::Passthrough);
        send_tui_request(&state.tui_tx, normalized_uri.path(), 200, start, &cand_model);
        // Success/migration is decided by the streaming task after the upstream
        // reaches an actual successful terminal state, never by HTTP 200 alone.
        let mut tracker_entry = AggregateStreamTracker::new(
            alias.clone(),
            hit,
            len,
            anchor_attempted,
            state.aggregate_router.clone(),
            state.pool.clone(),
        );
        if let Some(guard) = in_flight_guard.take() {
            tracker_entry.set_in_flight(guard);
        }
        let tracker = Some(tracker_entry);
        return match back {
            Back::Passthrough if hit_gemini => {
                let usage_model = hit_upstream_model.as_deref().unwrap_or(&cand_model);
                gemini_pro_chat_streaming(resp, &cand_model, usage_model, &account, state.pool.clone(), start, Some(body.to_string()), hit_usage_override, tracker).await
            }
            Back::Passthrough => {
                if ingress == Protocol::Messages {
                    super::anthropic::anthropic_streaming_passthrough(resp, &cand_model, &account, state.pool.clone(), &account.provider_id, start, Some(body.to_string()), hit_usage_override, tracker).await
                } else {
                    openai_streaming_passthrough(resp, &cand_model, &account, state.pool.clone(), start, Some(body.to_string()), tracker).await
                }
            }
            Back::ChatFromResponses => responses_to_chat_streaming(resp, &cand_model, &account, state.pool.clone(), start, Some(body.to_string()), tracker).await,
            Back::ChatFromMessages => anthropic_fallback_streaming(resp, &cand_model, &account, state.pool.clone(), start, Some(body.to_string()), tracker).await,
            Back::MessagesFromResponses => super::anthropic::responses_to_anthropic_streaming(resp, &cand_model, &account, state.pool.clone(), &account.provider_id, start, Some(body.to_string()), hit_usage_override, tracker).await,
            Back::MessagesFromChat => {
                if hit_gemini {
                    let usage_model = hit_upstream_model.as_deref().unwrap_or(&cand_model);
                    super::anthropic::gemini_to_anthropic_streaming(resp, &cand_model, usage_model, &account, state.pool.clone(), &account.provider_id, start, Some(body.to_string()), hit_usage_override, tracker).await
                } else {
                    super::anthropic::anthropic_to_openai_streaming(resp, &cand_model, &account, state.pool.clone(), &account.provider_id, start, Some(body.to_string()), hit_usage_override, tracker).await
                }
            }
            Back::ResponsesFromChat => chat_to_responses_streaming(resp, &cand_model, &account, state.pool.clone(), start, Some(body.to_string()), custom_tools.clone(), tracker).await,
            Back::ResponsesFromMessages => anthropic_to_responses_streaming(resp, &cand_model, &account, state.pool.clone(), start, Some(body.to_string()), tracker).await,
        };
    }
    if let Some(hit) = hit_index {
        let switched = state.aggregate_router
            .lock()
            .unwrap()
            .record_request_outcome(&alias, hit, len, Instant::now(), anchor_attempted);
        if switched {
            tracing::info!("🔀 [agg:{}] V migrated -> {} (after 3-confirm，降级)", alias, hit);
            llmux_core::aggregate::persist_active(&state.pool, &alias, hit).await;
        }
        if let Some(data) = hit_data {
            send_tui_request(&state.tui_tx, normalized_uri.path(), 200, start, &agg.candidates[hit].model);
            if let Some(tokens) = hit_usage_override {
                let mut data = data;
                super::anthropic::apply_estimated_usage(&mut data, tokens);
                return Json(data).into_response();
            }
            return Json(data).into_response();
        }
    }
    let switched = state.aggregate_router
        .lock()
        .unwrap()
        .record_request_all_failed(&alias, len, Instant::now(), anchor_attempted);
    if switched {
        tracing::info!("🔀 [agg:{}] all failed — V reset to 0", alias);
        llmux_core::aggregate::persist_active(&state.pool, &alias, 0).await;
    }
    let error_msg = last_error.clone().unwrap_or_else(|| "All aggregate candidates exhausted".to_string());
    // 同上：耗尽也落库，否则聚合链路的失败在前端不可见。
    let latency_ms = start.elapsed().as_millis() as i64;
    if let Some(cand) = agg.candidates.first() {
        if let Ok(Some(acc)) = get_account_by_id(&state.pool, cand.account_id, &state.master_key).await {
            // 全候选耗尽时记的是第一个候选（它没有“命中”），下标明确写 0。
            UsageAttribution::note_aggregate_candidate(&alias, 0);
            spawn_log_usage(state.pool.clone(), acc, cand.model.clone(), String::new(), 0, 0, 0, 0, latency_ms, false, Some(error_msg.clone()), Some(body.to_string()), None, Some(latency_ms), false, UsageAttribution::current());
        }
    }
    let exhausted_status = crate::routes::v1::helpers::exhausted_status(
        cooled_skips,
        // 配置失效的候选进分母不进分子：全冷却才回 429（明确该等），掺着「来源别名
        // 已删」时回 502 + 那条诊断串，而不是让客户端按 Retry-After 干等一个不会
        // 自愈的配置问题。
        cooled_skips + failed_candidates + stale_skips,
        last_status,
    );
    if stale_skips > 0 {
        tracing::warn!("🚫  [agg:{}] 本轮 {} 个候选因来源别名已不存在被跳过（共 {}）—— 到别名页重新保存", alias, stale_skips, len);
    }
    send_tui_request(&state.tui_tx, normalized_uri.path(), if exhausted_status == Some(429) { 429 } else { 502 }, start, &agg.alias);
    // 全部候选都因 429 耗尽（冷却跳过 or 上游回 429）→ 回 429 + Retry-After，让调用方退避而不是立刻重试
    if exhausted_status == Some(429) {
        return super::helpers::rate_limited_response(&error_msg, is_anthropic);
    }
    middleware::send_error(&error_msg, "upstream_error", StatusCode::BAD_GATEWAY, is_anthropic)
}

/// A non-streaming Responses collector only accepts a real terminal event.
/// Partial deltas followed by an error event or EOF (no `response.completed` /
/// `response.incomplete`) must not be turned into a synthesized success by
/// `codex_compat::collect_stream`'s fallback path.
fn responses_sse_events_completed(events: &[Value]) -> bool {
    let mut terminal = false;
    for event in events {
        let ty = event.get("type").and_then(Value::as_str).unwrap_or("");
        let response = event.get("response");
        let top_error = event.get("error").is_some_and(|v| !v.is_null());
        let response_error = response
            .and_then(|r| r.get("error"))
            .is_some_and(|v| !v.is_null());
        let response_failed = response
            .and_then(|r| r.get("status"))
            .and_then(Value::as_str)
            == Some("failed");
        if matches!(ty, "error" | "response.failed" | "response.error")
            || top_error
            || response_error
            || response_failed
        {
            return false;
        }
        if matches!(ty, "response.completed" | "response.incomplete") {
            terminal = true;
        }
    }
    terminal
}

/// Codex SSE body → 完整 Responses JSON（`backend.go:collect` 的调用点封装）。
///
/// codex 后端对非流式请求回的也是 SSE（首字节是 `event:` 行），不能直接
/// `serde_json::from_slice`。按行切 `data:`、逐个 `normalize_backend_event`、
/// 最后 `collect_stream` 组装。空流返回 None（调用方记失败换候选）。
async fn collect_codex_response(body: &[u8], request: &Value) -> Option<Value> {
    let text = String::from_utf8_lossy(body);
    let mut events: Vec<Value> = Vec::new();
    let mut current = String::new();
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() {
            if !current.is_empty() {
                if let Some(payload) = sse_data_payload(&current) {
                    if payload != "[DONE]" {
                        if let Ok(mut v) = serde_json::from_str::<Value>(payload) {
                            llmux_core::codex_compat::normalize_backend_event(&mut v);
                            events.push(v);
                        }
                    }
                }
                current.clear();
            }
            continue;
        }
        current.push_str(t);
        current.push('\n');
    }
    if !current.is_empty() {
        if let Some(payload) = sse_data_payload(&current) {
            if payload != "[DONE]" {
                if let Ok(mut v) = serde_json::from_str::<Value>(payload) {
                    llmux_core::codex_compat::normalize_backend_event(&mut v);
                    events.push(v);
                }
            }
        }
    }
    if events.is_empty() || !responses_sse_events_completed(&events) {
        return None;
    }
    Some(llmux_core::codex_compat::collect_stream(&events, request))
}

/// Non-streaming request whose upstream still answered with SSE. Some providers
/// force streaming upstream even when the downstream asked for one JSON object
/// (codex backend, zen free tier). Select the assembler by the TARGET protocol
/// — the shape the upstream was actually asked to speak — not by ingress/`Back`.
/// `parse_err` only feeds the same diagnostics the callers used to build inline.
async fn coerce_nonstreaming_sse(
    account: &adapters::Account,
    target: Protocol,
    body_bytes: &[u8],
    request_body: &Value,
    parse_err: &serde_json::Error,
) -> Result<Value, String> {
    if !String::from_utf8_lossy(body_bytes).contains("data:") {
        return Err(format!("Failed to parse response: {parse_err}"));
    }
    if llmux_core::adapters::is_codex_native(account) {
        return collect_codex_response(body_bytes, request_body)
            .await
            .ok_or_else(|| format!("Failed to assemble codex stream: {parse_err}"));
    }
    if llmux_core::adapters::is_zen_native(account) {
        let assembled = match target {
            Protocol::Responses => collect_zen_responses_response(body_bytes, request_body).await,
            Protocol::Chat => collect_zen_chat_response(body_bytes).await,
            // zen free tier only forces upstream streaming for Chat/Responses
            // targets; a Messages target is a plain Anthropic passthrough. Do
            // NOT fall back to the chat assembler — it would emit the wrong
            // protocol shape downstream.
            Protocol::Messages => None,
        };
        return assembled.ok_or_else(|| format!("Failed to assemble zen stream: {parse_err}"));
    }
    Err(format!("Failed to parse response: {parse_err}"))
}

/// zen 免费档 chat SSE body → 完整 chat.completion JSON。zen 强制上游 `stream:true`
///（缺了 403），非流式下游在这里收成 JSON —— 与 collect_codex_response 同形，
/// 只是组装器是 chat 形的（`collect_chat_stream`），不用 normalize（标准 OpenAI
/// 形状）。空流返回 None（调用方记失败换候选）。
async fn collect_zen_chat_response(body: &[u8]) -> Option<Value> {
    let text = String::from_utf8_lossy(body);
    let mut events: Vec<Value> = Vec::new();
    let mut current = String::new();
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() {
            if !current.is_empty() {
                if let Some(payload) = sse_data_payload(&current) {
                    if payload != "[DONE]" {
                        if let Ok(v) = serde_json::from_str::<Value>(payload) {
                            events.push(v);
                        }
                    }
                }
                current.clear();
            }
            continue;
        }
        current.push_str(t);
        current.push('\n');
    }
    if !current.is_empty() {
        if let Some(payload) = sse_data_payload(&current) {
            if payload != "[DONE]" {
                if let Ok(v) = serde_json::from_str::<Value>(payload) {
                    events.push(v);
                }
            }
        }
    }
    if events.is_empty() {
        return None;
    }
    llmux_core::proxy::responses::collect_chat_stream(&events)
}

/// zen 免费档 responses SSE body → 完整 Responses JSON。Messages 入口经
/// Responses 上游（muse 系）时，非流式下游在这里收成 JSON —— 与
/// collect_codex_response 同形（`normalize_backend_event` + `collect_stream`，
/// 空流 None）。chat 形走上面的 `collect_zen_chat_response`，两者各管一形。
async fn collect_zen_responses_response(body: &[u8], request: &Value) -> Option<Value> {
    let text = String::from_utf8_lossy(body);
    let mut events: Vec<Value> = Vec::new();
    let mut current = String::new();
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() {
            if !current.is_empty() {
                if let Some(payload) = sse_data_payload(&current) {
                    if payload != "[DONE]" {
                        if let Ok(mut v) = serde_json::from_str::<Value>(payload) {
                            llmux_core::codex_compat::normalize_backend_event(&mut v);
                            events.push(v);
                        }
                    }
                }
                current.clear();
            }
            continue;
        }
        current.push_str(t);
        current.push('\n');
    }
    if !current.is_empty() {
        if let Some(payload) = sse_data_payload(&current) {
            if payload != "[DONE]" {
                if let Ok(mut v) = serde_json::from_str::<Value>(payload) {
                    llmux_core::codex_compat::normalize_backend_event(&mut v);
                    events.push(v);
                }
            }
        }
    }
    if events.is_empty() || !responses_sse_events_completed(&events) {
        return None;
    }
    Some(llmux_core::codex_compat::collect_stream(&events, request))
}

async fn responses_to_chat_streaming(
    response: reqwest::Response,
    model: &str,
    account: &adapters::Account,
    pool: sqlx::SqlitePool,
    start: Instant,
    request_body: Option<String>,
    tracker: Option<AggregateStreamTracker>,
) -> Response {
    let model = model.to_string();
    let account = account.clone();
    let (tx, rx) = mpsc::channel::<Result<Bytes, axum::Error>>(64);
    let client_ip = super::helpers::current_client_ip();
    // 同 client_ip：流式跑在 tokio::spawn 里，task-local 传不进来，必须在此捕获。
    let api_key_id = super::helpers::current_api_key_id();
    let attribution = UsageAttribution::current();
    tokio::spawn(async move {
        let mut buffer: Vec<u8> = Vec::with_capacity(4096);
        // 有界头尾缓冲：见 helpers::StreamCapture（p99 上游流 615KB，全量缓冲
        // 是 RSS 386MiB 的主因）。头部给详情页，尾部保住结束符与最终 usage。
        let mut received = super::helpers::StreamCapture::new(131072);
        let mut converter = llmux_core::proxy::responses::ResponsesToChatConverter::new(&model);
        let mut sse = response.bytes_stream();
        let mut chunks: u64 = 0;
        let mut ttft_ms: Option<i64> = None;
        loop {
            let chunk = tokio::select! {
                chunk = sse.next() => chunk,
                _ = tx.closed() => {
                    report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                    return;
                }
            };
            let Some(chunk) = chunk else { break; };
            match chunk {
                Ok(c) => {
                    chunks += 1;
                    buffer.extend_from_slice(&c);
                    received.push(&c);
                    for event_text in parse_sse_chunks(&mut buffer, 0) {
                        for out in converter.feed(&event_text) {
                            let sent = tx.send(Ok(Bytes::from(out))).await.is_ok();
                            if sent && ttft_ms.is_none() {
                                ttft_ms = Some(start.elapsed().as_millis() as i64);
                            }
                            if !sent {
                                report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                                return;
                            }
                        }
                        if converter.is_done() { break; }
                    }
                    if converter.is_done() { break; }
                }
                Err(e) => { tracing::warn!("[responses→chat:{}] read error: {e}", model); break; }
            }
        }
        if !converter.is_done() {
            loop {
                let events = parse_sse_chunks(&mut buffer, 0);
                if events.is_empty() { break; }
                for event_text in events {
                    for out in converter.feed(&event_text) {
                        let sent = tx.send(Ok(Bytes::from(out))).await.is_ok();
                        if sent && ttft_ms.is_none() {
                            ttft_ms = Some(start.elapsed().as_millis() as i64);
                        }
                        if !sent {
                            report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                            return;
                        }
                    }
                    if converter.is_done() { break; }
                }
                if converter.is_done() { break; }
            }
        }
        for out in converter.finish() {
            let sent = tx.send(Ok(Bytes::from(out))).await.is_ok();
            if sent && ttft_ms.is_none() {
                ttft_ms = Some(start.elapsed().as_millis() as i64);
            }
            if !sent {
                report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                return;
            }
        }
        let (prompt_tokens, completion_tokens) = converter.usage_tokens();
        let (cache_read, cache_create) = converter.usage_cache();
        let complete = converter.is_done() && !converter.is_failed();
        if complete {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Completed).await;
        } else if converter.is_failed() {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Failed).await;
        } else if tx.is_closed() {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
        } else {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Truncated).await;
        }
        let latency_ms = start.elapsed().as_millis() as i64;
        spawn_log_usage_ip(pool.clone(), account.clone(), model.clone(), account.provider_id.clone(), prompt_tokens, completion_tokens, cache_read, cache_create, latency_ms, complete, if complete { None } else if converter.is_failed() { Some("Upstream SSE reported a failure event".to_string()) } else { Some(format!("Responses upstream ended without terminal event after {chunks} chunks")) }, request_body, received.to_body_string(), ttft_ms, true, client_ip, api_key_id, attribution.clone())
    });
    let body = Body::from_stream(ReceiverStream::new(rx));
    Response::builder().status(StatusCode::OK).header("content-type", "text/event-stream").header("cache-control", "no-cache").header("connection", "keep-alive").body(body).unwrap().into_response()
}

/// Stream a Chat Completions SSE upstream to a Responses client. Each Chat
/// chunk is translated by `ChatToResponsesConverter` and forwarded immediately,
/// so `stream=true` stays streaming across the protocol boundary.
async fn chat_to_responses_streaming(
    response: reqwest::Response,
    model: &str,
    account: &adapters::Account,
    pool: sqlx::SqlitePool,
    start: Instant,
    request_body: Option<String>,
    custom_tools: HashSet<String>,
    tracker: Option<AggregateStreamTracker>,
) -> Response {
    let model = model.to_string();
    let account = account.clone();
    let (tx, rx) = mpsc::channel::<Result<Bytes, axum::Error>>(64);
    let client_ip = super::helpers::current_client_ip();
    // 同 client_ip：流式跑在 tokio::spawn 里，task-local 传不进来，必须在此捕获。
    let api_key_id = super::helpers::current_api_key_id();
    let attribution = UsageAttribution::current();
    tokio::spawn(async move {
        let mut buffer: Vec<u8> = Vec::with_capacity(4096);
        // 有界头尾缓冲：见 helpers::StreamCapture。
        let mut received = super::helpers::StreamCapture::new(131072);
        let mut converter = llmux_core::proxy::responses::ChatToResponsesConverter::new(&model);
        converter.set_custom_tools(custom_tools);
        let mut sse = response.bytes_stream();
        let mut chunks: u64 = 0;
        let mut ttft_ms: Option<i64> = None;
        loop {
            let chunk = tokio::select! {
                chunk = sse.next() => chunk,
                _ = tx.closed() => {
                    report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                    return;
                }
            };
            let Some(chunk) = chunk else { break; };
            match chunk {
                Ok(c) => {
                    chunks += 1;
                    buffer.extend_from_slice(&c);
                    received.push(&c);
                    for event_text in parse_sse_chunks(&mut buffer, 0) {
                        let Some(payload) = sse_data_payload(&event_text) else {
                            continue;
                        };
                        if payload.trim() == "[DONE]" {
                            converter.mark_done();
                            break;
                        }
                        let Ok(parsed) = serde_json::from_str::<Value>(payload) else {
                            continue;
                        };
                        for out in converter.feed(&parsed) {
                            let sent = tx.send(Ok(Bytes::from(out))).await.is_ok();
                            if sent && ttft_ms.is_none() {
                                ttft_ms = Some(start.elapsed().as_millis() as i64);
                            }
                            if !sent {
                                report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                                return;
                            }
                        }
                        if converter.is_done() { break; }
                    }
                    if converter.is_done() { break; }
                }
                Err(e) => {
                    tracing::warn!("[chat→responses:{}] read error: {e}", model);
                    break;
                }
            }
        }
        if !converter.is_done() {
            loop {
                let events = parse_sse_chunks(&mut buffer, 0);
                if events.is_empty() { break; }
                for event_text in events {
                    let Some(payload) = sse_data_payload(&event_text) else {
                        continue;
                    };
                    if payload.trim() == "[DONE]" {
                        converter.mark_done();
                        continue;
                    }
                    let Ok(parsed) = serde_json::from_str::<Value>(payload) else {
                        continue;
                    };
                    for out in converter.feed(&parsed) {
                        let sent = tx.send(Ok(Bytes::from(out))).await.is_ok();
                        if sent && ttft_ms.is_none() {
                            ttft_ms = Some(start.elapsed().as_millis() as i64);
                        }
                        if !sent {
                            report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                            return;
                        }
                    }
                }
            }
        }
        for out in converter.finish() {
            let sent = tx.send(Ok(Bytes::from(out))).await.is_ok();
            if sent && ttft_ms.is_none() {
                ttft_ms = Some(start.elapsed().as_millis() as i64);
            }
            if !sent {
                report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                return;
            }
        }
        let (prompt_tokens, completion_tokens) = converter.usage_tokens();
        let (cache_read, cache_create) = converter.usage_cache();
        let complete = converter.is_done() && !converter.is_failed();
        if complete {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Completed).await;
        } else if converter.is_failed() {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Failed).await;
        } else if tx.is_closed() {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
        } else {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Truncated).await;
        }
        let latency_ms = start.elapsed().as_millis() as i64;
        spawn_log_usage_ip(
            pool.clone(),
            account.clone(),
            model.clone(),
            account.provider_id.clone(),
            prompt_tokens,
            completion_tokens,
            cache_read,
            cache_create,
            latency_ms,
            complete,
            if complete {
                None
            } else if converter.is_failed() {
                Some("Upstream SSE reported a failure event".to_string())
            } else {
                Some(format!("Chat upstream ended without terminal event after {chunks} chunks"))
            },
            request_body,
            received.to_body_string(),
            ttft_ms,
            true,
            client_ip,
            api_key_id, attribution.clone()
        )
    });
    let body = Body::from_stream(ReceiverStream::new(rx));
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .header("connection", "keep-alive")
        .body(body)
        .unwrap()
        .into_response()
}

/// Stream an Anthropic Messages SSE upstream to a Responses client.
async fn anthropic_to_responses_streaming(
    response: reqwest::Response,
    model: &str,
    account: &adapters::Account,
    pool: sqlx::SqlitePool,
    start: Instant,
    request_body: Option<String>,
    tracker: Option<AggregateStreamTracker>,
) -> Response {
    let model = model.to_string();
    let account = account.clone();
    let (tx, rx) = mpsc::channel::<Result<Bytes, axum::Error>>(64);
    let client_ip = super::helpers::current_client_ip();
    // 同 client_ip：流式跑在 tokio::spawn 里，task-local 传不进来，必须在此捕获。
    let api_key_id = super::helpers::current_api_key_id();
    let attribution = UsageAttribution::current();
    tokio::spawn(async move {
        let mut buffer: Vec<u8> = Vec::with_capacity(4096);
        // 有界头尾缓冲：见 helpers::StreamCapture。
        let mut received = super::helpers::StreamCapture::new(131072);
        let mut converter = llmux_core::proxy::responses::AnthropicToResponsesConverter::new(&model);
        let mut sse = response.bytes_stream();
        let mut chunks: u64 = 0;
        let mut ttft_ms: Option<i64> = None;
        loop {
            let chunk = tokio::select! {
                chunk = sse.next() => chunk,
                _ = tx.closed() => {
                    report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                    return;
                }
            };
            let Some(chunk) = chunk else { break; };
            match chunk {
                Ok(c) => {
                    chunks += 1;
                    buffer.extend_from_slice(&c);
                    received.push(&c);
                    for event_text in parse_sse_chunks(&mut buffer, 0) {
                        let Some(payload) = sse_data_payload(&event_text) else {
                            continue;
                        };
                        let Ok(parsed) = serde_json::from_str::<Value>(payload) else {
                            continue;
                        };
                        for out in converter.feed(&parsed) {
                            let sent = tx.send(Ok(Bytes::from(out))).await.is_ok();
                            if sent && ttft_ms.is_none() {
                                ttft_ms = Some(start.elapsed().as_millis() as i64);
                            }
                            if !sent {
                                report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                                return;
                            }
                        }
                        if converter.is_done() { break; }
                    }
                    if converter.is_done() { break; }
                }
                Err(e) => {
                    tracing::warn!("[anthropic→responses:{}] read error: {e}", model);
                    break;
                }
            }
        }
        if !converter.is_done() {
            loop {
                let events = parse_sse_chunks(&mut buffer, 0);
                if events.is_empty() { break; }
                for event_text in events {
                    let Some(payload) = sse_data_payload(&event_text) else {
                        continue;
                    };
                    let Ok(parsed) = serde_json::from_str::<Value>(payload) else {
                        continue;
                    };
                    for out in converter.feed(&parsed) {
                        let sent = tx.send(Ok(Bytes::from(out))).await.is_ok();
                        if sent && ttft_ms.is_none() {
                            ttft_ms = Some(start.elapsed().as_millis() as i64);
                        }
                        if !sent {
                            report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                            return;
                        }
                    }
                    if converter.is_done() { break; }
                }
                if converter.is_done() { break; }
            }
        }
        for out in converter.finish() {
            let sent = tx.send(Ok(Bytes::from(out))).await.is_ok();
            if sent && ttft_ms.is_none() {
                ttft_ms = Some(start.elapsed().as_millis() as i64);
            }
            if !sent {
                report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                return;
            }
        }
        let (prompt_tokens, completion_tokens) = converter.usage_tokens();
        let (cache_read, cache_create) = converter.usage_cache();
        let complete = converter.is_done() && !converter.is_failed();
        if complete {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Completed).await;
        } else if converter.is_failed() {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Failed).await;
        } else if tx.is_closed() {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
        } else {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Truncated).await;
        }
        let latency_ms = start.elapsed().as_millis() as i64;
        spawn_log_usage_ip(
            pool.clone(),
            account.clone(),
            model.clone(),
            account.provider_id.clone(),
            prompt_tokens,
            completion_tokens,
            cache_read,
            cache_create,
            latency_ms,
            complete,
            if complete {
                None
            } else if converter.is_failed() {
                Some("Upstream SSE reported a failure event".to_string())
            } else {
                Some(format!("Anthropic upstream ended without terminal event after {chunks} chunks"))
            },
            request_body,
            received.to_body_string(),
            ttft_ms,
            true,
            client_ip,
            api_key_id, attribution.clone()
        )
    });
    let body = Body::from_stream(ReceiverStream::new(rx));
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .header("connection", "keep-alive")
        .body(body)
        .unwrap()
        .into_response()
}

/// Shared OpenAI-protocol passthrough dispatcher.
/// `endpoint` is the URL path segment appended to the provider's base URL
/// (e.g. "chat/completions" or "responses").
async fn openai_dispatch(
    state: AppState,
    auth: AuthContext,
    uri: axum::http::Uri,
    _headers: HeaderMap,
    body: Value,
    endpoint: &str,
) -> Response {
    let normalized_uri = crate::app::normalize_gateway_uri(&uri);
    let is_anthropic = false;
    // Capture the request body text up-front (body is consumed while building
    // the provider request); fed to the log-detail feature.
    let log_req_body = body.to_string();

    // Extract model and stream from the JSON body without requiring a
    // specific schema — the Responses API has different fields ("input"
    // instead of "messages") so we can't deserialize as ChatRequest.
    let model_name = match body.get("model").and_then(Value::as_str) {
        Some(name) => {
            let sanitized = dispatcher::sanitize_model_name(name);
            if sanitized.is_empty() {
                return middleware::send_error(
                    "Missing required field: model",
                    "invalid_request_error",
                    StatusCode::BAD_REQUEST,
                    is_anthropic,
                );
            }
            sanitized
        }
        None => {
            return middleware::send_error(
                "Missing required field: model",
                "invalid_request_error",
                StatusCode::BAD_REQUEST,
                is_anthropic,
            );
        }
    };

    if !middleware::is_model_allowed(&auth.allowed_models, &model_name) {
        return middleware::send_error(
            &format!("Model '{}' is not allowed for this API key", model_name),
            "permission_error",
            StatusCode::UNAUTHORIZED,
            is_anthropic,
        );
    }

    let streaming = body.get("stream").and_then(Value::as_bool).unwrap_or(false);

    let model_resolution =
        match state.resolve_model_cached(&model_name).await {
            Ok(r) => r,
            Err(e) => {
                return middleware::send_error(
                    &format!("Model resolution failed: {e}"),
                    "server_error",
                    StatusCode::INTERNAL_SERVER_ERROR,
                    is_anthropic,
                );
            }
        };

    let accounts = if !model_resolution.account_ids.is_empty() {
        match get_accounts_by_ids(&state.pool, &model_resolution.account_ids, &state.master_key).await {
            Ok(a) => a,
            Err(e) => return middleware::send_error(&format!("Failed to load accounts: {e}"), "server_error", StatusCode::INTERNAL_SERVER_ERROR, is_anthropic),
        }
    } else {
        match get_active_accounts(&state.pool, Some(&model_resolution.provider_id), &state.master_key).await {
            Ok(a) => a,
            Err(e) => return middleware::send_error(&format!("Failed to load accounts: {e}"), "server_error", StatusCode::INTERNAL_SERVER_ERROR, is_anthropic),
        }
    };

    if accounts.is_empty() {
        return middleware::send_error(
            &format!("No active accounts available for model '{}'", model_resolution.target_model),
            "server_error",
            StatusCode::SERVICE_UNAVAILABLE,
            is_anthropic,
        );
    }

    // Filter: for gemini provider, only use accounts with openai_compatible enabled.
    // These will route through Gemini's OpenAI-compatible endpoint
    // (https://generativelanguage.googleapis.com/v1beta/openai).
    let accounts: Vec<_> = accounts.into_iter().filter(|a| {
        a.provider_id != "gemini" || a.openai_compatible == 1
    }).collect();

    if accounts.is_empty() {
        return middleware::send_error(
            &format!("No active accounts available for model '{}' — Gemini accounts must enable OpenAI compatible mode", model_resolution.target_model),
            "server_error",
            StatusCode::SERVICE_UNAVAILABLE,
            is_anthropic,
        );
    }

    let dispatch_key = model_resolution
        .alias_name
        .as_deref()
        .map(|n| format!("alias:{}", n))
        .unwrap_or_else(|| format!("provider:{}", model_resolution.provider_id));

    let preferred_id = model_resolution
        .preferred_account_id
        .unwrap_or_else(|| accounts.first().map(|a| a.id).unwrap_or(0));

    let (ordered_accounts, dispatch_meta) = {
        let mut router = state.dispatch_router.lock().unwrap();
        router.select(&dispatch_key, &accounts, preferred_id)
    };

    let dispatch_tag = if dispatch_meta.is_probe {
        Some("probe".to_string())
    } else if ordered_accounts.first().map(|a| a.id) != Some(preferred_id) {
        Some("fallback".to_string())
    } else {
        None
    };

    // Patch the model field in the body to the resolved target model.
    let mut patched_body = body;
    patched_body["model"] = serde_json::Value::String(model_resolution.target_model.clone());

    let start = Instant::now();
    let mut last_error: Option<String> = None;
    let mut last_status: Option<u16> = None;
    // 耗尽成因分类：全因配额冷却 vs 掺了别的原因（见 helpers::exhausted_status）
    let mut cooled_skips = 0usize;
    let mut failed_candidates = 0usize;

    for account in &ordered_accounts {
        // 配额/限流冷却中的账户跳过，见 183 行同处注释。
        if super::helpers::rate_limit_suspended(&state.pool, account.id, &model_resolution.target_model).await {
            tracing::debug!("⏸️  跳过 {} | 账户 {}：冷却中", model_resolution.target_model, account.alias);
            last_error = Some(format!("Account {} rate limited, cooling down", account.alias));
            cooled_skips += 1;
            continue;
        }
        // Resolve the upstream URL via the new *_endpoint columns (with legacy
        // base_url fallback via protocol::endpoint_for). Gemini keeps the
        // special /v1beta/openai base for chat; otherwise use the endpoint_for
        // fallback directly.
        let uses_chat_endpoint = ["chat/completions", "responses"].contains(&endpoint);
        let proto = if endpoint == "v1/messages" {
            llmux_core::protocol::Protocol::Messages
        } else if endpoint == "responses" {
            llmux_core::protocol::Protocol::Responses
        } else {
            llmux_core::protocol::Protocol::Chat
        };
        let base_from_new = llmux_core::protocol::endpoint_for(account, proto);
        let base_for_dispatch = if uses_chat_endpoint && account.provider_id == "gemini" {
            // Gemini OpenAI-compatible base
            base_from_new.unwrap_or("https://generativelanguage.googleapis.com/v1beta/openai")
        } else {
            base_from_new.unwrap_or(if proto == llmux_core::protocol::Protocol::Messages {
                "https://api.anthropic.com/v1"
            } else {
                "https://api.openai.com/v1"
            })
        };
        // Build headers: Messages uses x-api-key, others use Bearer
        let mut req_headers = BTreeMap::from([(
            "content-type".to_string(),
            "application/json".to_string(),
        )]);
        if proto == llmux_core::protocol::Protocol::Messages {
            // Messages endpoint needs Anthropic headers; reuse fallback build helper to get them right.
            let pr = llmux_core::adapters::build_passthrough_with_beta(account, proto, &patched_body, None);
            req_headers = pr.headers.clone();
        } else {
            req_headers.insert(
                "authorization".to_string(),
                format!("Bearer {}", account.api_key),
            );
        }
        let base_url = normalize_base_url(base_for_dispatch);
        let mut forward_body = patched_body.clone();
        let effort = llmux_core::reasoning_effort::apply_reasoning_effort(
            &mut forward_body,
            &account.provider_id,
            &model_resolution.target_model,
            proto,
        );
        let max_tokens = llmux_core::max_tokens::clamp_max_tokens(
            &mut forward_body,
            &account.provider_id,
            &model_resolution.target_model,
        );
        let provider_request = ProviderRequest {
            method: "POST".to_string(),
            url: format!("{base_url}/{endpoint}"),
            headers: req_headers,
            body: forward_body,
            effort,
            max_tokens,
            first_byte_timeout_secs: model_resolution.first_byte_timeout_secs,
            upstream_model: None,
        };

        tracing::info!(
            "⚡ {} → {} → {}/{}",
            account.alias,
            model_resolution.target_model,
            base_url,
            endpoint,
        );
        if let Some(tx) = &state.tui_tx {
            let _ = tx.send(TuiEvent::Dispatch {
                timestamp: time::OffsetDateTime::now_utc().format(&DISPATCH_TIME_FMT).unwrap_or_default(),
                account: account.alias.clone(),
                model: model_resolution.target_model.clone(),
                url: format!("{}/{}", base_url, endpoint),
                tag: dispatch_tag.clone(),
            });
        }

        let response = match execute_provider_request(&provider_request).await {
            Ok(r) => r,
            Err(e) => {
                tracing::error!(
                    "🔀 Account {} (id={}) request failed: {e}",
                    account.alias,
                    account.id
                );
                last_error = Some(format!("Provider request failed: {e}"));
                if let Some(tx) = &state.tui_tx {
                    let _ = tx.send(TuiEvent::Retry {
                        account: account.alias.clone(),
                        status: 0,
                        message: format!("Network error: {e}"),
                    });
                }
                if account.id == preferred_id {
                    let mut router = state.dispatch_router.lock().unwrap();
                    router.record_result(&dispatch_key, &dispatch_meta, None, false);
                }
                failed_candidates += 1;
                continue;
            }
        };

        let status = response.status();

        if !status.is_success() {
            let error_body = response.text().await.unwrap_or_default();
            provider_request.effort.record_rejection(&error_body);
            // 同一处回错顺便学 max_tokens 上限：客户端发 65536、上游只收
            // 32768 时整轮 400，不学会就会一直白打（见 max_tokens 模块注释）。
            provider_request.max_tokens.record_rejection(&error_body);
            // 上游拒了这个档位 → 记下来，后续请求不再重复失败。
            // 没有这一步，请求前解析只生效一次，整个机制等于空操作。

            last_error = Some(format!("Provider returned {status}: {error_body}"));
            last_status = Some(status.as_u16());

            if is_retryable_status(status.as_u16()) {
                tracing::warn!(
                    "🔀 Account {} (id={}) failed ({}) — trying next...",
                    account.alias,
                    account.id,
                    status.as_u16()
                );
                // 429 → 记冷却，见 anthropic.rs 同处注释。
                super::helpers::note_upstream_throttle(&state.pool, account.id, &model_resolution.target_model, &last_error.clone().unwrap_or_default(),).await;
                if let Some(tx) = &state.tui_tx {
                    let _ = tx.send(TuiEvent::Retry {
                        account: account.alias.clone(),
                        status: status.as_u16(),
                        message: error_body.clone(),
                    });
                }
                if account.id == preferred_id {
                    let mut router = state.dispatch_router.lock().unwrap();
                    router.record_result(&dispatch_key, &dispatch_meta, None, false);
                }
                failed_candidates += 1;
                continue;
            }
            // Some provider gateways (GitHub Copilot) serve GPT-5.x models only
            // via the Anthropic Messages endpoint and reject /chat/completions
            // with `unsupported_api_for_model`. When that happens and the
            // account has a valid anthropic_base_url, retry the request
            // through its /v1/messages endpoint (OpenAI → Anthropic conversion).
            if endpoint == "chat/completions"
                && is_unsupported_api_for_model(&error_body)
                // Copilot-style unsupported_api retry keys off the resolved Messages
                // endpoint (messages_endpoint → anthropic_base_url; base_url is
                // intentionally not a messages fallback).
                && llmux_core::protocol::endpoint_for(&account, llmux_core::protocol::Protocol::Messages).is_some()
            {
                tracing::info!(
                    "↩️ {} rejected /chat/completions — retrying via /v1/messages",
                    account.alias
                );
                if let Some(resp) = anthropic_fallback_response(
                    &patched_body,
                    account,
                    &model_resolution.target_model,
                    streaming,
                    &state,
                    start,
                )
                .await
                {
                    {
                        let mut router = state.dispatch_router.lock().unwrap();
                        router.record_result(&dispatch_key, &dispatch_meta, Some(account.id), true);
                    }
                    send_tui_request(
                        &state.tui_tx,
                        normalized_uri.path(),
                        200,
                        start,
                        &model_resolution.target_model,
                    );
                    return resp;
                }
            }

            let latency_ms = start.elapsed().as_millis() as i64;
            spawn_log_usage(
                state.pool.clone(),
                (*account).clone(),
                model_resolution.target_model.clone(),
                model_resolution.provider_id.clone(),
                0,
                0,
                0,
                0,
                latency_ms,
                false,
                last_error.clone(),
                Some(log_req_body.clone()),
                None, Some(latency_ms), false, UsageAttribution::current());
            send_tui_request(&state.tui_tx, normalized_uri.path(), status.as_u16(), start, &model_resolution.target_model);
            if let Ok(json_val) = serde_json::from_str::<Value>(&error_body) {
                return (status, Json(json_val)).into_response();
            }
            return (status, error_body).into_response();
        }

        if streaming {
            {
                let mut router = state.dispatch_router.lock().unwrap();
                router.record_result(&dispatch_key, &dispatch_meta, Some(account.id), true);
            }
            provider_request.effort.record_success();
            send_tui_request(&state.tui_tx, normalized_uri.path(), status.as_u16(), start, &model_resolution.target_model);
            return openai_streaming_passthrough(
                response,
                &model_resolution.target_model,
                account,
                state.pool.clone(),
                start,
                Some(log_req_body.clone()),
                None,
            )
            .await;
        }

        let body_bytes = match response.bytes().await {
            Ok(b) => b,
            Err(e) => {
                last_error = Some(format!("Failed to read response: {e}"));
                failed_candidates += 1;
                continue;
            }
        };

        let data: Value = match serde_json::from_slice(&body_bytes) {
            Ok(v) => v,
            Err(e) => {
                last_error = Some(format!("Failed to parse response: {e}"));
                failed_candidates += 1;
                continue;
            }
        };

        let (raw_prompt, completion_tokens) =
            adapters::usage_from_openai_response_body(&data);
        let (cache_read, _) = cache_usage_from_openai(&data["usage"]);
        let prompt_tokens = (raw_prompt - cache_read).max(0);
        let cache_create = 0;
        let latency_ms = start.elapsed().as_millis() as i64;
        provider_request.effort.record_success();
        spawn_log_usage(
            state.pool.clone(),
            (*account).clone(),
            model_resolution.target_model.clone(),
            model_resolution.provider_id.clone(),
            prompt_tokens,
            completion_tokens,
            cache_read,
            cache_create,
            latency_ms,
            true,
            None,
            Some(log_req_body.clone()),
            Some(data.to_string()), Some(latency_ms), false, UsageAttribution::current());
        {
            let mut router = state.dispatch_router.lock().unwrap();
            router.record_result(&dispatch_key, &dispatch_meta, Some(account.id), true);
        }
        send_tui_request(&state.tui_tx, normalized_uri.path(), 200, start, &model_resolution.target_model);
        return Json(data).into_response();
    }

    {
        let mut router = state.dispatch_router.lock().unwrap();
        router.record_result(&dispatch_key, &dispatch_meta, None, false);
    }

    let latency_ms = start.elapsed().as_millis() as i64;
    let error_msg = last_error.unwrap_or_else(|| "All accounts exhausted".to_string());
    if let Some(account) = ordered_accounts.first() {
        spawn_log_usage(
            state.pool.clone(),
            (*account).clone(),
            model_resolution.target_model.clone(),
            model_resolution.provider_id.clone(),
            0,
            0,
            0,
            0,
            latency_ms,
            false,
            Some(error_msg.clone()),
            Some(log_req_body.clone()),
            None, Some(latency_ms), false, UsageAttribution::current());
    }
    let exhausted_status = super::helpers::exhausted_status(
        cooled_skips,
        cooled_skips + failed_candidates,
        last_status,
    );
    send_tui_request(&state.tui_tx, normalized_uri.path(), if exhausted_status == Some(429) { 429 } else { 502 }, start, &model_resolution.target_model);
    if exhausted_status == Some(429) {
        return super::helpers::rate_limited_response(&error_msg, is_anthropic);
    }
    middleware::send_error(
        &error_msg,
        "upstream_error",
        StatusCode::BAD_GATEWAY,
        is_anthropic,
    )
}

// ---------------------------------------------------------------------------
// Streaming helpers
// ---------------------------------------------------------------------------

/// Decide whether one SSE event should be forwarded to the client.
///
/// Some upstreams close a stream with **two** consecutive
/// `finish_reason: "tool_calls"` events on empty deltas (measured: 279/279
/// `stealth/space-bunny-alpha` streams on 2026-09-26). The duplicate is not part
/// of the OpenAI streaming contract, and a strict client that clears its
/// tool-call buffer on the first terminator reads the second one as an empty
/// buffer and reports "tool_calls without a complete id and function name" —
/// blaming a defect it never received.
///
/// So: the first `tool_calls` terminator passes; a later one that repeats it and
/// carries no tool calls of its own is withheld. A terminator that *does* carry
/// tool_calls is always forwarded — that is a real new call, not a duplicate.
fn should_forward_event(event_text: &str, saw_tool_call_finish: &mut bool) -> bool {
    let Some(payload) = sse_data_payload(event_text) else {
        return true;
    };
    let Ok(parsed) = serde_json::from_str::<Value>(payload) else {
        return true;
    };
    let Some(choice) = parsed
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
    else {
        return true;
    };
    if choice.get("finish_reason").and_then(Value::as_str) != Some("tool_calls") {
        return true;
    }
    let carries_tool_calls = choice
        .get("delta")
        .and_then(|d| d.get("tool_calls"))
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    if carries_tool_calls || !*saw_tool_call_finish {
        *saw_tool_call_finish = true;
        return true;
    }
    false
}

/// Per-stream accounting, fed by **every** event the upstream sends.
///
/// The invariant this type exists to enforce: **forwarding policy must never
/// decide what gets measured.** An earlier version decided forwarding first and
/// `continue`d past the bookkeeping below, so a withheld duplicate terminator
/// also silently discarded the `usage` it carried. On
/// `stealth/space-bunny-alpha` (account `command`) the duplicate terminator is
/// the norm, so every such stream was booked as 0/0 tokens and then flagged
/// `truncated` — 149 of 387 passthrough streams in a day, matching the count of
/// dropped terminators one-for-one.
#[derive(Default)]
struct StreamAccounting {
    /// Network chunks received. Retained for the log line only — it is
    /// deliberately **not** part of any verdict (see `produced_nothing`).
    chunks: u64,
    saw_done: bool,
    last_finish: Option<String>,
    last_usage: Option<Value>,
    ttft_ms: Option<i64>,
    generated_content: bool,
    /// Set once a `finish_reason: "tool_calls"` event has gone upstream, so a
    /// second one on an empty delta is recognised as a redundant terminator.
    saw_tool_call_finish: bool,
    dropped_dup_finishes: u64,
    /// Did any event carry non-empty assistant text?
    saw_text: bool,
    /// Did any event carry a tool_calls fragment?
    saw_tool_call: bool,
    /// Did the upstream explicitly report a failed turn? HTTP 200 streams can
    /// still fail: the Codex private backend sends `response.failed` (or a bare
    /// `error` event) with `server_is_overloaded` while the status line is 200.
    /// Without this the turn was booked as a generic `truncated … empty=true`
    /// and the real cause never reached the log.
    failed: bool,
    failure_message: Option<String>,
}

impl StreamAccounting {
    /// The stream finished but produced **no output at all** — no text and no
    /// tool calls. This is a direct observation, not an inference.
    ///
    /// It replaces the `completion_tokens == 0 && chunks <= 4` proxy that
    /// `c7b57e2` introduced. The proxy was wrong in both directions, measured
    /// over 6231 stored bodies (2026-10-05):
    ///
    /// - 25 streams that **did** emit tool_calls were flagged `empty=true`
    ///   (false failures — the withheld-duplicate-terminator rows)
    /// - 1481 streams that emitted **nothing at all** were logged `success=1`
    ///   (false successes — exactly what `c7b57e2` set out to catch, because
    ///   an empty upstream response spans more than four chunks once
    ///   keep-alives and error events are counted)
    ///
    /// Token counts are not a substitute for looking at the payload: a
    /// tool-call-only turn legitimately reports `completion_tokens == 0`.
    fn produced_nothing(&self) -> bool {
        !self.saw_text && !self.saw_tool_call
    }
}

/// Reasoning/thinking fields seen in the wild. Kept as one list so a new
/// upstream convention is a one-line addition rather than another missed case.
///
/// Getting this list wrong is not cosmetic: `produced_nothing()` decides
/// success vs failure from it, so a missing name turns every reasoning-only
/// turn from that upstream into a logged failure.
const REASONING_FIELDS: [&str; 3] = ["reasoning", "reasoning_content", "reasoning_details"];

/// Token counts from an upstream usage object.
///
/// Chat Completions spells them `prompt_tokens`/`completion_tokens`; the
/// Responses API spells the same quantities `input_tokens`/`output_tokens`.
fn stream_usage_tokens(usage: &Value) -> (i64, i64) {
    (
        usage
            .get("prompt_tokens")
            .or_else(|| usage.get("input_tokens"))
            .and_then(Value::as_i64)
            .unwrap_or(0),
        usage
            .get("completion_tokens")
            .or_else(|| usage.get("output_tokens"))
            .and_then(Value::as_i64)
            .unwrap_or(0),
    )
}

/// Non-empty string, non-empty array, or any other present value (objects,
/// numbers) — i.e. the field actually carries something.
fn is_non_empty_value(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::String(s) => !s.trim().is_empty(),
        Value::Array(a) => !a.is_empty(),
        _ => true,
    }
}

/// Fold one SSE event into the accounting state.
///
/// Pure observation: it never decides forwarding and never declines an event,
/// so no caller can lose a measurement by taking an early `continue`.
fn observe_event(event_text: &str, acc: &mut StreamAccounting) {
    let Some(payload) = sse_data_payload(event_text) else {
        return;
    };
    if payload.trim() == "[DONE]" {
        acc.saw_done = true;
        return;
    }
    let Ok(parsed) = serde_json::from_str::<Value>(payload) else {
        return;
    };
    // Chat Completions carries `usage` at the top level; Responses nests it in
    // `response.usage` on the terminal event.
    if let Some(u) = parsed
        .get("usage")
        .or_else(|| parsed.get("response").and_then(|r| r.get("usage")))
    {
        if u.is_object() {
            acc.last_usage = Some(u.clone());
        }
    }
    if llmux_core::streaming::event_has_generated_content(&parsed) {
        acc.generated_content = true;
    }
    // Responses SSE shares this passthrough (ingress == target == Responses)
    // but has a completely different shape: see `observe_responses_event`.
    if parsed
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|t| t.starts_with("response."))
    {
        observe_responses_event(&parsed, acc);
        return;
    }
    // A failed turn can arrive as a bare `error` event (no `choices`); it is
    // terminal, and the message is the only diagnostic the upstream gives.
    if parsed.get("type").and_then(Value::as_str) == Some("error")
        || parsed.get("error").is_some_and(|e| !e.is_null())
    {
        acc.saw_done = true;
        acc.failed = true;
        acc.failure_message.get_or_insert_with(|| {
            llmux_core::proxy::responses::responses_failure(&parsed)
                .unwrap_or_else(|| llmux_core::proxy::responses::response_event_error(&parsed))
        });
        return;
    }
    let Some(choice) = parsed
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
    else {
        return;
    };
    if let Some(fr) = choice.get("finish_reason") {
        if fr.is_null() {
            acc.last_finish = None;
        } else if let Some(s) = fr.as_str() {
            if !s.is_empty() {
                acc.last_finish = Some(s.to_string());
            }
        }
    }
    // Content presence, per choice — a turn can legitimately emit several.
    if let Some(choices) = parsed.get("choices").and_then(Value::as_array) {
        for ch in choices {
            // Streaming turns carry `delta`; some upstreams send a whole
            // `message` even on the stream. Both count as output.
            let sources = [ch.get("delta"), ch.get("message")];
            for src in sources.into_iter().flatten() {
                match src.get("content") {
                    Some(Value::String(s)) if !s.trim().is_empty() => acc.saw_text = true,
                    Some(Value::Array(a)) if !a.is_empty() => acc.saw_text = true,
                    _ => {}
                }
                if src
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty())
                {
                    acc.saw_tool_call = true;
                }
                // Reasoning-only turns still returned something — but the field
                // name is **not** standardized, and checking only one of them is
                // what made the first version of this check wrong in production:
                // `agnes-3.0-flash` streams its whole turn as `reasoning_content`
                // (338 frames in one measured stream) while this code looked for
                // `reasoning` only, so a 4096-token reasoning turn was booked as
                // an empty response. All three names are in live use:
                //   `reasoning`         — DeepSeek/Console Go
                //   `reasoning_content` — agnes / Qwen-style
                //   `reasoning_details` — array form (hermes), see the note at
                //                         `sanitize_chat_messages`
                if REASONING_FIELDS
                    .iter()
                    .any(|f| src.get(f).is_some_and(is_non_empty_value))
                {
                    acc.saw_text = true;
                }
            }
        }
    }
}

/// Fold one Responses-API SSE event into the accounting state.
///
/// `openai_streaming_passthrough` also carries `ingress == target == Responses`
/// streams, and those have **no** `choices`, no `finish_reason` and no
/// `[DONE]` — they terminate with `response.completed` (or `response.incomplete`,
/// and `response.done` from the Codex private backend). Judging them with the
/// Chat-Completions shape therefore marked **every** Responses passthrough as
/// truncated: 2026-11-20 production had 452/452 `gpt-6-luna` rows carrying
/// `truncated: finish_reason=null` while clients received complete answers.
///
/// The content side has its own blind spots. A turn whose only output is a
/// `custom_tool_call` (Codex's freeform tools) emits
/// `response.output_item.added/done` with `item.type=custom_tool_call` and
/// `response.custom_tool_call_input.delta/done` — no `output_text`, no
/// `function_call`. Before those were recognised, such turns were booked as
/// `empty=true` although the client had received and executed the call:
/// 2026-11-21 production had 361 `gpt-6-luna` rows with this signature while
/// the next request's history carried the new `custom_tool_call`/
/// `custom_tool_call_output` pair.
fn observe_responses_event(parsed: &Value, acc: &mut StreamAccounting) {
    match parsed.get("type").and_then(Value::as_str) {
        Some("response.completed" | "response.incomplete" | "response.done") => {
            acc.saw_done = true;
        }
        // HTTP 200 + `response.failed` is how the Codex private backend reports
        // capacity errors (`server_is_overloaded`). It *is* terminal, so mark
        // `saw_done` too — but the turn failed, and only this branch can carry
        // the real reason.
        Some("response.failed" | "response.error") => {
            acc.saw_done = true;
            acc.failed = true;
            acc.failure_message.get_or_insert_with(|| {
                let leaf = parsed.get("response").unwrap_or(parsed);
                llmux_core::proxy::responses::responses_failure(leaf)
                    .unwrap_or_else(|| llmux_core::proxy::responses::response_event_error(leaf))
            });
        }
        Some("response.output_text.delta") => {
            if parsed.get("delta").is_some_and(is_non_empty_value) {
                acc.saw_text = true;
            }
        }
        // A batching upstream may skip deltas and only send the `.done` forms.
        Some("response.output_text.done") => {
            if parsed.get("text").is_some_and(is_non_empty_value) {
                acc.saw_text = true;
            }
        }
        Some("response.function_call_arguments.done") => {
            if parsed.get("arguments").is_some_and(is_non_empty_value) {
                acc.saw_tool_call = true;
            }
        }
        // Codex declares freeform tools as `custom` (inside `additional_tools`)
        // and the upstream answers with a `custom_tool_call` item plus these
        // two events. Recognising only `function_call` booked every such turn
        // as an empty reply even though the client received and executed the
        // call: 2026-11-21 production had 361 `gpt-6-luna` rows like this
        // (`saw_done=true empty=true`, output_tokens > 0).
        Some("response.custom_tool_call_input.delta") => {
            if parsed.get("delta").is_some_and(is_non_empty_value) {
                acc.saw_tool_call = true;
            }
        }
        Some("response.custom_tool_call_input.done") => {
            if ["input", "delta"]
                .iter()
                .any(|k| parsed.get(*k).is_some_and(is_non_empty_value))
            {
                acc.saw_tool_call = true;
            }
        }
        // Reasoning is output too, and the field carrying it is not stable.
        Some("response.reasoning_summary_text.delta" | "response.reasoning_text.delta") => {
            if ["delta", "text", "summary"]
                .iter()
                .any(|k| parsed.get(*k).is_some_and(is_non_empty_value))
            {
                acc.saw_text = true;
            }
        }
        Some("response.reasoning_summary_text.done" | "response.reasoning_text.done") => {
            if ["text", "summary"]
                .iter()
                .any(|k| parsed.get(*k).is_some_and(is_non_empty_value))
            {
                acc.saw_text = true;
            }
        }
        // A refusal is still visible output; counting it keeps a refused turn
        // from being booked as an empty stream.
        Some("response.refusal.delta" | "response.refusal.done") => {
            if ["delta", "refusal"]
                .iter()
                .any(|k| parsed.get(*k).is_some_and(is_non_empty_value))
            {
                acc.saw_text = true;
            }
        }
        Some("response.function_call_arguments.delta") => {
            if parsed.get("delta").is_some_and(is_non_empty_value) {
                acc.saw_tool_call = true;
            }
        }
        Some("response.output_item.added" | "response.output_item.done") => {
            let item = parsed.get("item");
            match item.and_then(|i| i.get("type")).and_then(Value::as_str) {
                // A no-argument tool call has no non-empty argument delta, so
                // the item itself is the only evidence it produced output.
                // Every Responses call kind ends in `_call`: `function_call`,
                // `custom_tool_call`, `local_shell_call`, `web_search_call`,
                // `computer_call`, `mcp_call`, ...
                Some(kind) if kind.ends_with("_call") => acc.saw_tool_call = true,
                Some("message") => {
                    if item
                        .and_then(|i| i.get("content"))
                        .and_then(Value::as_array)
                        .is_some_and(|parts| {
                            parts
                                .iter()
                                .any(|p| p.get("text").is_some_and(is_non_empty_value))
                        })
                    {
                        acc.saw_text = true;
                    }
                }
                // Encrypted reasoning (`include: reasoning.encrypted_content`)
                // is real output whose summary may be empty on the wire.
                Some("reasoning") => {
                    let non_empty = |key: &str| {
                        item.and_then(|i| i.get(key))
                            .is_some_and(is_non_empty_value)
                    };
                    if non_empty("summary") || non_empty("content") || non_empty("encrypted_content") {
                        acc.saw_text = true;
                    }
                }
                _ => {}
            }
        }
        _ => {}
    }
}

/// Account for one event, then decide whether it reaches the client.
///
/// Observation and the forwarding decision share a single call site on
/// purpose: it makes "the `continue` swallowed the bookkeeping" unrepresentable
/// rather than merely avoided. See `StreamAccounting`.
fn observe_and_should_forward(event_text: &str, acc: &mut StreamAccounting) -> bool {
    observe_event(event_text, acc);
    let forward = should_forward_event(event_text, &mut acc.saw_tool_call_finish);
    if !forward {
        acc.dropped_dup_finishes += 1;
    }
    forward
}

/// Passthrough streaming for OpenAI-compatible responses.
/// Bytes are forwarded as-is (SSE) but the stream is also parsed for
/// observability: `finish_reason`, `usage`, and truncation (`[DONE]` / null
/// finish_reason without tail usage) are extracted so `ag` (agnes-2.5-flash)
/// truncations are no longer invisible (`output_tokens` 0 + `success=1`).
async fn openai_streaming_passthrough(
    response: reqwest::Response,
    model: &str,
    account: &adapters::Account,
    pool: sqlx::SqlitePool,
    start: Instant,
    request_body: Option<String>,
    tracker: Option<AggregateStreamTracker>,
) -> Response {
    let model = model.to_string();
    let account = account.clone();

    let (tx, rx) = mpsc::channel::<Result<Bytes, axum::Error>>(64);
    let client_ip = super::helpers::current_client_ip();
    // 同 client_ip：流式跑在 tokio::spawn 里，task-local 传不进来，必须在此捕获。
    let api_key_id = super::helpers::current_api_key_id();
    let attribution = UsageAttribution::current();
    tokio::spawn(async move {
        let mut buffer: Vec<u8> = Vec::with_capacity(4096);
        // 有界头尾缓冲：见 helpers::StreamCapture（p99 上游流 615KB，全量缓冲
        // 是 RSS 386MiB 的主因）。头部给详情页，尾部保住结束符与最终 usage。
        let mut received = super::helpers::StreamCapture::new(131072);
        let mut sse = response.bytes_stream();
        let mut acc = StreamAccounting::default();

        tracing::debug!("[openai:{model}] upstream stream started (account={})", account.alias);

        loop {
            let chunk = tokio::select! {
                chunk = sse.next() => chunk,
                _ = tx.closed() => {
                    report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                    return;
                }
            };
            let Some(chunk) = chunk else { break; };
            match chunk {
                Ok(c) => {
                    acc.chunks += 1;
                    buffer.extend_from_slice(&c);
                    received.push(&c);
                    // Forward only whole events, so a redundant terminator can be
                    // withheld before the client ever sees it. Partial data stays
                    // buffered until its `\n\n` arrives — verified: upstreams
                    // delimit with a blank line, so this costs no latency.
                    let mut client_gone = false;
                    for event_text in parse_sse_chunks(&mut buffer, 0) {
                        // observe_and_should_forward already folded this event
                        // into `acc` (including `saw_done` and `usage`) before
                        // returning the forwarding decision.
                        if observe_and_should_forward(&event_text, &mut acc) {
                            if tx.send(Ok(Bytes::from(event_text.into_bytes()))).await.is_ok() {
                                if acc.ttft_ms.is_none() && acc.generated_content {
                                    acc.ttft_ms = Some(start.elapsed().as_millis() as i64);
                                }
                            } else {
                                client_gone = true;
                                break;
                            }
                        }
                    }
                    if client_gone {
                        report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                        return;
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        "[openai:{model}] upstream stream read error: {e} (account={}, chunks={})",
                        account.alias,
                        acc.chunks
                    );
                    break;
                }
            }
        }

        // Drain any complete events still buffered. The read loop above already
        // forwarded everything it parsed; anything left here arrived in a chunk
        // that ended mid-event and only completed at EOF, so it is bookkeeping
        // only (the trailing partial below is what actually goes to the client).
        loop {
            let events = parse_sse_chunks(&mut buffer, 0);
            if events.is_empty() {
                break;
            }
            for event_text in events {
                observe_event(&event_text, &mut acc);
            }
        }

        // trailing partial without blank-line terminator — forward it too, or the
        // final event (commonly `data: [DONE]`) would never reach the client.
        if !buffer.is_empty() {
            let text = String::from_utf8_lossy(&buffer).to_string();
            let keep = observe_and_should_forward(&text, &mut acc);
            if keep {
                if tx.send(Ok(Bytes::from(buffer.clone()))).await.is_err() {
                    report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                    return;
                }
            }
        }

        if acc.dropped_dup_finishes > 0 {
            tracing::debug!(
                "[openai:{model}] dropped {} redundant tool_calls terminator(s) (account={})",
                acc.dropped_dup_finishes,
                account.alias
            );
        }

        // Chat Completions names tokens `prompt/completion`; Responses names the
        // same values `input/output`.
        let (raw_prompt, completion_tokens) = match &acc.last_usage {
            Some(u) => stream_usage_tokens(u),
            None => (0, 0),
        };
        let (cache_read, _) = acc
            .last_usage
            .as_ref()
            .map(cache_usage_from_openai)
            .unwrap_or((0, 0));
        let prompt_tokens = (raw_prompt - cache_read).max(0);
        let cache_create = 0;
        // truncation = no [DONE]/finish_reason; a finished stream that produced
        // no text and no tool calls is an empty response. Both are read off the
        // payload directly — see `StreamAccounting::produced_nothing`.
        //
        // `empty` is computed unconditionally: `!truncated && …` forced it to
        // `false` on exactly the streams where "did anything arrive?" matters
        // most, which read as "content was produced" in incident triage.
        let done = acc.saw_done || acc.last_finish.as_deref().is_some_and(|s| !s.is_empty());
        let truncated = !done;
        let empty_content = acc.produced_nothing();
        // An explicit upstream failure is neither a truncation nor an empty
        // success. It must be booked (and logged) as itself, otherwise
        // `server_is_overloaded` looks exactly like a dead connection.
        let final_truncated = truncated || empty_content || acc.failed;
        if acc.failed {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Failed).await;
        } else if final_truncated {
            if tx.is_closed() {
                report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
            } else {
                report_stream_outcome(tracker.as_ref(), StreamOutcome::Truncated).await;
            }
        } else {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Completed).await;
        }
        let overflow = llmux_core::context::lookup_context_length(&model)
            .is_some_and(|limit| (prompt_tokens as u64) > limit);
        let latency_ms = start.elapsed().as_millis() as i64;

        // One INFO line per stream, deliberately body-free. `usage=(…)` is the
        // early-warning signal for accounting loss (a stream that completed but
        // booked 0/0 is the shape the duplicate-terminator bug produced), and
        // `text`/`tool` record the direct output evidence behind the verdict.
        // Body-free so this can stay at INFO: the full dumps cost ~130MB/day.
        tracing::info!(
            "[openai:{model}] stream complete: done={done} saw_done={} finish={:?} chunks={} text={} tool={} failed={} truncated={final_truncated} overflow={overflow} usage=({prompt_tokens},{completion_tokens})",
            acc.saw_done,
            acc.last_finish,
            acc.chunks,
            acc.saw_text,
            acc.saw_tool_call,
            acc.failed
        );
        // This path forwards upstream bytes to the client **verbatim** — it
        // parses only for usage accounting, and never repairs a tool_call. So
        // it is the one route where a malformed tool_use block reaches the
        // client exactly as the upstream sent it, and therefore the one place
        // worth reading when a client reports "tool_calls without a complete id
        // and function name". Without this, the whole route is invisible: the
        // other three streaming paths log their full body, this one did not.
        // TRACE, not DEBUG: a full body is tens-to-hundreds of KB and at DEBUG
        // it dominated the log (129.5 of 132.6 MB on 2026-10-05). Investigation
        // needs it; the steady state does not.
        if tracing::enabled!(tracing::Level::TRACE) || std::env::var("LLMUX_BODY_DUMP").as_deref() == Ok("1") {
            if let Some(rb) = &request_body {
                tracing::info!(
                    "[openai:{model}] full request body ({} bytes, account={}): {}",
                    rb.len(),
                    account.alias,
                    rb
                );
            }
            tracing::info!(
                "[openai:{model}] full upstream body ({} bytes, account={}): {}",
                received.len(),
                account.alias,
                &received.to_body_string().unwrap_or_default()
            );
        }
        let account_error = if acc.failed {
            Some(format!(
                "upstream failed: {}",
                acc.failure_message.as_deref().unwrap_or("unknown failure")
            ))
        } else if final_truncated {
            Some(format!(
                "truncated: finish_reason=null chunks={} saw_done={} empty={empty_content} overflow={overflow}",
                acc.chunks, acc.saw_done
            ))
        } else {
            None
        };
        if acc.failed {
            tracing::warn!(
                "[openai:{model}] stream failed upstream: account={} chunks={} empty={} [{}]",
                account.alias,
                acc.chunks,
                empty_content,
                acc.failure_message.as_deref().unwrap_or("unknown failure")
            );
        } else if final_truncated {
            tracing::warn!(
                "[openai:{model}] stream truncated: account={} finish_reason=null chunks={} saw_done={} empty={empty_content} overflow={overflow}",
                account.alias,
                acc.chunks,
                acc.saw_done
            );
        }

        spawn_log_usage_ip(
            pool.clone(),
            account.clone(),
            model.clone(),
            account.provider_id.clone(),
            prompt_tokens,
            completion_tokens,
            cache_read,
            cache_create,
            latency_ms,
            !final_truncated,
            account_error,
            request_body,
            received.to_body_string(),
            acc.ttft_ms, true, client_ip, api_key_id, attribution.clone()
        )
    });

    let body = Body::from_stream(ReceiverStream::new(rx));
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .header("connection", "keep-alive")
        .body(body)
        .unwrap()
        .into_response()
}

/// Decode only complete newline-terminated SSE lines from a byte buffer.
/// A multi-byte UTF-8 sequence split across network chunks stays buffered
/// until its line terminator arrives, so it is never run through lossy UTF-8
/// decoding per packet.
fn drain_complete_utf8_lines(buffer: &mut Vec<u8>) -> Vec<String> {
    let mut lines = Vec::new();
    while let Some(idx) = buffer.iter().position(|&b| b == b'\n') {
        let line_bytes: Vec<u8> = buffer.drain(..=idx).collect();
        lines.push(String::from_utf8_lossy(&line_bytes).into_owned());
    }
    lines
}

/// Antigravity SSE → OpenAI Chat SSE。
///
/// 只用于 `gemini-pro` 账户的 Chat 流式入口：上游每条 `data:` 都裹着
/// `{"response": ...}`，先拆包再转成 OpenAI chunk；结束补 `[DONE]`。
/// 记账口径与 `openai_streaming_passthrough` 一致：失败/截断不得记成功。
///
/// `model` 是客户端请求的名字（响应 chunk 的 `model` 字段用它），
/// `usage_model` 是实际上游模型（effort 选中的变体），只用于 usage_logs。
#[allow(clippy::too_many_arguments)]
async fn gemini_pro_chat_streaming(
    response: reqwest::Response,
    model: &str,
    usage_model: &str,
    account: &adapters::Account,
    pool: sqlx::SqlitePool,
    start: Instant,
    request_body: Option<String>,
    _usage_override: Option<i64>,
    tracker: Option<AggregateStreamTracker>,
) -> Response {
    let model = model.to_string();
    let usage_model = usage_model.to_string();
    let account = account.clone();
    let (tx, rx) = mpsc::channel::<Result<Bytes, axum::Error>>(64);
    let client_ip = super::helpers::current_client_ip();
    let api_key_id = super::helpers::current_api_key_id();
    let attribution = UsageAttribution::current();
    tokio::spawn(async move {
        let mut received = super::helpers::StreamCapture::new(131072);
        let mut sse = response.bytes_stream();
        let mut acc = StreamAccounting::default();
        // Buffer bytes, not decoded strings: Gemini may split a multi-byte UTF-8
        // character across network chunks (a per-chunk `from_utf8_lossy`
        // permanently turns that character into U+FFFD). Decode only complete
        // SSE lines, after their newline has arrived.
        let mut buffer: Vec<u8> = Vec::new();
        let mut upstream_done = false;
        // Gemini 的 functionCall 与 finishReason 可能分两帧到：先看到过工具调用后，
        // 后续的 STOP 必须改写成 tool_calls，客户端才会继续跑工具。
        let mut saw_tool = false;
        loop {
            let chunk = tokio::select! {
                chunk = sse.next() => chunk,
                _ = tx.closed() => {
                    report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                    return;
                }
            };
            let Some(chunk) = chunk else { break; };
            let chunk = match chunk {
                Ok(c) => c,
                Err(e) => {
                    acc.failed = true;
                    acc.failure_message = Some(format!("Upstream stream read error: {e}"));
                    break;
                }
            };
            buffer.extend_from_slice(&chunk);
            for line in drain_complete_utf8_lines(&mut buffer) {
                let Some(payload) = line.trim().strip_prefix("data:") else {
                    continue;
                };
                let payload = payload.trim();
                if payload.is_empty() || payload == "[DONE]" {
                    upstream_done = true;
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(payload) else {
                    continue;
                };
                let v = llmux_core::code_assist::unwrap_stream_chunk(&v);
                if let Some(reason) = llmux_core::code_assist::failure_reason(&v) {
                    acc.failed = true;
                    acc.failure_message = Some(reason.clone());
                    let line = format!(
                        "data: {}\n\n",
                        serde_json::json!({ "error": { "message": reason } })
                    );
                    received.push(line.as_bytes());
                    if tx.send(Ok(Bytes::from(line))).await.is_err() {
                        report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                        return;
                    }
                    break;
                }
                let mut chunks =
                    llmux_core::proxy::gemini_openai::gemini_chunk_to_openai(&v, &model);
                saw_tool |= chunks.iter().any(|c| {
                    c.pointer("/choices/0/delta/tool_calls").is_some()
                });
                if saw_tool {
                    for c in &mut chunks {
                        if c.pointer("/choices/0/finish_reason").and_then(Value::as_str)
                            == Some("stop")
                        {
                            c["choices"][0]["finish_reason"] = serde_json::json!("tool_calls");
                        }
                    }
                }
                for value in chunks
                {
                    if value
                        .pointer("/choices/0/finish_reason")
                        .and_then(Value::as_str)
                        .is_some()
                    {
                        upstream_done = true;
                    }
                    let line = format!("data: {}\n\n", value);
                    observe_event(&line, &mut acc);
                    received.push(line.as_bytes());
                    if tx.send(Ok(Bytes::from(line))).await.is_err() {
                        report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                        return;
                    }
                }
            }
            if acc.failed {
                break;
            }
        }
        let final_truncated = !acc.failed && !upstream_done;
        if !acc.failed && upstream_done {
            let done = "data: [DONE]\n\n";
            received.push(done.as_bytes());
            if tx.send(Ok(Bytes::from(done))).await.is_err() {
                report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                return;
            }
        }
        if acc.failed {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Failed).await;
        } else if final_truncated {
            if tx.is_closed() {
                report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
            } else {
                report_stream_outcome(tracker.as_ref(), StreamOutcome::Truncated).await;
            }
        } else {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Completed).await;
        }
        let empty_content = acc.produced_nothing();
        let (prompt_tokens, completion_tokens) = match &acc.last_usage {
            Some(u) => stream_usage_tokens(u),
            None => (0, 0),
        };
        let (cache_read, cache_create) = acc
            .last_usage
            .as_ref()
            .map(|u| cache_usage_from_openai(u))
            .unwrap_or((0, 0));
        let latency_ms = start.elapsed().as_millis() as i64;
        let account_error = if acc.failed {
            Some(format!(
                "upstream failed: {}",
                acc.failure_message.as_deref().unwrap_or("unknown failure")
            ))
        } else if final_truncated {
            Some(format!(
                "truncated: finish_reason=null chunks={} empty={empty_content}",
                acc.chunks
            ))
        } else {
            None
        };
        if acc.failed || final_truncated {
            tracing::warn!(
                "[openai:{model}] gemini-pro stream not successful: account={} chunks={} empty={} [{}]",
                account.alias,
                acc.chunks,
                empty_content,
                acc.failure_message.as_deref().unwrap_or("truncated")
            );
        }
        spawn_log_usage_ip(
            pool.clone(),
            account.clone(),
            usage_model.clone(),
            account.provider_id.clone(),
            prompt_tokens,
            completion_tokens,
            cache_read,
            cache_create,
            latency_ms,
            !final_truncated && !acc.failed,
            account_error,
            request_body,
            received.to_body_string(),
            acc.ttft_ms,
            true,
            client_ip,
            api_key_id,
            attribution.clone(),
        )
    });

    let body = Body::from_stream(ReceiverStream::new(rx));
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .header("connection", "keep-alive")
        .body(body)
        .unwrap()
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::{observe_and_should_forward, responses_body_shape, should_forward_event, stream_usage_tokens, StreamAccounting};
    use serde_json::{json, Value};

    #[test]
    fn responses_shape_reports_tool_results_that_precede_calls_without_logging_content() {
        let body = json!({
            "instructions": "secret prompt",
            "input": [
                {"type": "function_call_output", "call_id": "toolu_1", "output": "private result"},
                {"type": "function_call", "call_id": "toolu_1", "name": "tool", "arguments": "{}"}
            ]
        });

        let shape = responses_body_shape(&body);
        assert!(shape.contains("instructions_bytes=13"));
        assert!(shape.contains("unmatched_tool_outputs=0"));
        assert!(shape.contains("outputs_before_function_call=1"));
        assert!(shape.contains("total_function_arguments_bytes=2"));
        assert!(shape.contains("total_function_output_bytes=14"));
        assert!(!shape.contains("secret prompt"));
        assert!(!shape.contains("private result"));
    }

    fn ev(delta: &str, finish: &str) -> String {
        format!("data: {{\"choices\":[{{\"index\":0,\"delta\":{delta},\"finish_reason\":{finish}}}]}}\n\n")
    }

    /// The exact shape measured from stealth/space-bunny-alpha: a well-formed
    /// tool call, then TWO `tool_calls` terminators on empty deltas. The second
    /// is what made a strict client report "tool_calls without a complete id
    /// and function name" — the call it had already delivered was fine.
    #[test]
    fn a_repeated_empty_tool_calls_terminator_is_withheld() {
        let opener = ev(
            r#"{"tool_calls":[{"index":0,"id":"c5abfdc7","type":"function","function":{"name":"Bash","arguments":""}}]}"#,
            "null",
        );
        let finish = ev("{}", r#""tool_calls""#);
        let mut seen = false;
        assert!(should_forward_event(&opener, &mut seen));
        assert!(should_forward_event(&finish, &mut seen), "first terminator passes");
        assert!(
            !should_forward_event(&finish, &mut seen),
            "duplicate terminator on an empty delta is withheld"
        );
    }

    /// A terminator that carries its own tool_calls is a real new call and must
    /// never be swallowed, however many terminators came before it.
    #[test]
    fn a_terminator_carrying_tool_calls_is_always_forwarded() {
        let finish = ev("{}", r#""tool_calls""#);
        let second_call = ev(
            r#"{"tool_calls":[{"index":1,"id":"c5abfdc8","type":"function","function":{"name":"Read","arguments":""}}]}"#,
            r#""tool_calls""#,
        );
        let mut seen = false;
        assert!(should_forward_event(&finish, &mut seen));
        assert!(should_forward_event(&second_call, &mut seen));
        assert!(should_forward_event(&second_call, &mut seen));
    }

    /// Non-tool_calls finish reasons, `[DONE]`, content and malformed payloads
    /// are untouched — the filter only ever drops the one redundant event.
    #[test]
    fn everything_except_the_duplicate_terminator_passes_through() {
        let mut seen = false;
        for e in [
            ev(r#"{"content":"hi"}"#, "null"),
            ev("{}", r#""stop""#),
            ev("{}", r#""length""#),
            "data: [DONE]\n\n".to_string(),
            "data: not-json\n\n".to_string(),
            ": keep-alive comment\n\n".to_string(),
        ] {
            assert!(should_forward_event(&e, &mut seen), "should pass: {e:?}");
        }
    }

    /// The filter must not change what a single-terminator stream looks like:
    /// the common case has exactly one and is forwarded untouched.
    #[test]
    fn a_single_terminator_stream_is_unchanged() {
        let mut seen = false;
        assert!(should_forward_event(&ev("{}", r#""tool_calls""#), &mut seen));
        assert!(seen);
    }

    /// The exact stream measured in production (2026-10-05, account `command`):
    /// a tool call, then TWO `tool_calls` terminators, with `usage` riding the
    /// **second** one — the event the filter withholds from the client.
    ///
    /// Regression test for the accounting loss: the old loop called
    /// `should_forward_event` first and `continue`d, so the withheld event's
    /// `usage` was never read. The stream was then booked as 0/0 and flagged
    /// `truncated`, 149 of 387 passthrough streams in a day. Withholding an
    /// event from the client must never withhold it from accounting.
    #[test]
    fn usage_on_a_withheld_duplicate_terminator_is_still_accounted() {
        let opener = ev(
            r#"{"tool_calls":[{"index":0,"id":"c5abfdc7","type":"function","function":{"name":"Bash","arguments":""}}]}"#,
            "null",
        );
        let first_finish = ev("{}", r#""tool_calls""#);
        let dup_finish_with_usage = "data: {\"choices\":[{\"index\":0,\"delta\":{},\
            \"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":189602,\
            \"completion_tokens\":75,\"prompt_tokens_details\":{\"cached_tokens\":188867}}}\n\n"
            .to_string();

        let mut acc = StreamAccounting::default();
        assert!(observe_and_should_forward(&opener, &mut acc));
        assert!(
            observe_and_should_forward(&first_finish, &mut acc),
            "first terminator reaches the client"
        );
        assert!(
            !observe_and_should_forward(&dup_finish_with_usage, &mut acc),
            "the duplicate terminator is withheld from the client"
        );

        // ...but its usage is not withheld from accounting.
        let usage = acc.last_usage.expect("usage must be recorded");
        assert_eq!(usage.get("prompt_tokens").and_then(|v| v.as_i64()), Some(189602));
        assert_eq!(usage.get("completion_tokens").and_then(|v| v.as_i64()), Some(75));
        assert_eq!(acc.dropped_dup_finishes, 1);
        assert!(
            !acc.saw_done,
            "the duplicate terminator carries no [DONE] marker"
        );
    }

    /// `usage` must survive regardless of which terminator carries it — the
    /// first one, the withheld second one, or a late tail event.
    #[test]
    fn usage_is_accounted_on_any_event_position() {
        let usage_event = |pt: i64| {
            format!("data: {{\"choices\":[{{\"index\":0,\"delta\":{{}}}}],\
                \"usage\":{{\"prompt_tokens\":{pt},\"completion_tokens\":5}}}}\n\n")
        };
        for (label, events) in [
            (
                "on the first terminator",
                vec![ev("{}", r#""tool_calls""#), usage_event(10)],
            ),
            (
                "on the withheld duplicate",
                vec![
                    ev("{}", r#""tool_calls""#),
                    ev("{}", r#""tool_calls""#),
                    usage_event(20),
                ],
            ),
            (
                "after [DONE]",
                vec![ev("{}", r#""tool_calls""#), usage_event(30), "data: [DONE]\n\n".to_string()],
            ),
        ] {
            let mut acc = StreamAccounting::default();
            for e in events {
                observe_and_should_forward(&e, &mut acc);
            }
            assert!(
                acc.last_usage.is_some(),
                "usage must be accounted {label}"
            );
        }
    }

    /// `[DONE]` is bookkeeping, not a forwarding artefact: it must be seen even
    /// when the event carrying it is withheld, so `done` (and therefore the
    /// truncation verdict) cannot be flipped by a forwarding decision.
    #[test]
    fn done_marker_is_accounted_even_when_withheld() {
        let mut acc = StreamAccounting::default();
        for e in [ev("{}", r#""tool_calls""#), ev("{}", r#""tool_calls""#)] {
            observe_and_should_forward(&e, &mut acc);
        }
        assert!(!acc.saw_done, "no [DONE] seen yet");
        observe_and_should_forward("data: [DONE]\n\n", &mut acc);
        assert!(acc.saw_done, "[DONE] is always observed");
    }

    /// A tool-call-only turn is a **successful** turn. It reports
    /// `completion_tokens` near zero by design, so the old
    /// `completion_tokens == 0 && chunks <= 4` proxy called it truncated.
    ///
    /// This is the exact production shape of the 25 false failures measured on
    /// 2026-10-05: `[DONE]` present, `finish_reason: "tool_calls"`, a real tool
    /// call delivered, and the gateway's token bookkeeping lost.
    #[test]
    fn a_tool_call_turn_with_zero_completion_tokens_is_not_empty() {
        let mut acc = StreamAccounting::default();
        observe_and_should_forward(
            &ev(
                r#"{"tool_calls":[{"index":0,"id":"c5abfdc7","type":"function","function":{"name":"Bash","arguments":"ls"}}]}"#,
                "null",
            ),
            &mut acc,
        );
        observe_and_should_forward(&ev("{}", r#""tool_calls""#), &mut acc);
        observe_and_should_forward("data: [DONE]\n\n", &mut acc);

        assert!(acc.saw_tool_call, "a tool call was delivered");
        assert!(
            !acc.produced_nothing(),
            "a tool call IS output — must not be classified as an empty response"
        );
    }

    /// The `c7b57e2` target: a stream that finishes cleanly and emits nothing at
    /// all is an empty response, **regardless of how many chunks it took**.
    ///
    /// The old proxy required `chunks <= 4`, so a keep-alive/heartbeat-laden
    /// empty response slipped through as `success=1` — 1481 such rows in two
    /// days of stored bodies. Chunk count is not a signal; payload is.
    #[test]
    fn a_finished_stream_that_emitted_nothing_is_empty_at_any_chunk_count() {
        let mut acc = StreamAccounting::default();
        // 12 keep-alive frames, then a clean finish and [DONE] — no content.
        for _ in 0..12 {
            observe_and_should_forward(": keep-alive\n\n", &mut acc);
            acc.chunks += 1;
        }
        observe_and_should_forward(&ev("{}", r#""stop""#), &mut acc);
        observe_and_should_forward("data: [DONE]\n\n", &mut acc);

        assert!(acc.saw_done, "the stream did finish cleanly");
        assert!(acc.chunks > 4, "more chunks than the old proxy allowed");
        assert!(
            acc.produced_nothing(),
            "no text and no tool calls is an empty response at any chunk count"
        );
    }

    /// Assistant text counts as output even when it is empty on some frames:
    /// only non-blank content counts, so a stream of `""` deltas plus a finish
    /// is still an empty response.
    #[test]
    fn blank_text_deltas_do_not_count_as_output() {
        let mut acc = StreamAccounting::default();
        observe_and_should_forward(&ev(r#"{"content":""}"#, "null"), &mut acc);
        observe_and_should_forward(&ev(r#"{"content":""}"#, "null"), &mut acc);
        observe_and_should_forward(&ev("{}", r#""stop""#), &mut acc);
        observe_and_should_forward("data: [DONE]\n\n", &mut acc);
        assert!(!acc.saw_text, "blank content is not output");
        assert!(acc.produced_nothing());
    }

    /// Real text counts as output.
    #[test]
    fn non_blank_text_counts_as_output() {
        let mut acc = StreamAccounting::default();
        observe_and_should_forward(&ev(r#"{"content":"hi"}"#, "null"), &mut acc);
        observe_and_should_forward(&ev("{}", r#""stop""#), &mut acc);
        observe_and_should_forward("data: [DONE]\n\n", &mut acc);
        assert!(acc.saw_text);
        assert!(!acc.produced_nothing());
    }

    /// 生产实测（2026-10-05 16:10:16，agnes-3.0-flash）：整条回合只有
    /// `reasoning_content`，`content` 与 `tool_calls` 都不出现 ——
    /// `usage=(4926,4096)`、`finish_reason="length"`，即上游确实生成了 4096 个
    /// token，却在第一版判据下被记成 `empty=true` 的**假失败**。
    ///
    /// 根因是只检查了 `reasoning` 一个字段名，而 agnes 用的是
    /// `reasoning_content`（该流里出现 338 次，`reasoning` 0 次）。
    #[test]
    fn reasoning_content_only_stream_is_output_not_empty() {
        let mut acc = StreamAccounting::default();
        for _ in 0..3 {
            observe_and_should_forward(&ev(r#"{"reasoning_content":"thinking…"}"#, "null"), &mut acc);
        }
        observe_and_should_forward(&ev("{}", r#""length""#), &mut acc);
        observe_and_should_forward("data: [DONE]\n\n", &mut acc);

        assert!(acc.saw_text, "reasoning_content IS output");
        assert!(
            !acc.produced_nothing(),
            "a reasoning-only turn must not be booked as an empty response"
        );
    }

    /// 三个字段名都要认：漏掉任何一个都会把该上游的推理回合变成假失败。
    #[test]
    fn every_known_reasoning_field_name_counts_as_output() {
        let delta = |json: &str| format!("data: {{\"choices\":[{{\"index\":0,\"delta\":{json},\"finish_reason\":null}}]}}\n\n");
        for field in [
            r#"{"reasoning":"a"}"#,
            r#"{"reasoning_content":"a"}"#,
            r#"{"reasoning_details":[{"text":"a"}]}"#,
        ] {
            let mut acc = StreamAccounting::default();
            observe_and_should_forward(&delta(field), &mut acc);
            assert!(
                !acc.produced_nothing(),
                "must count as output: {field}"
            );
        }
        // 空值不算产出（否则 `"reasoning":""` 会让真空响应漏判）。
        for empty in [r#"{"reasoning":""}"#, r#"{"reasoning_content":"  "}"#, r#"{"reasoning_details":[]}"#] {
            let mut acc = StreamAccounting::default();
            observe_and_should_forward(&delta(empty), &mut acc);
            assert!(acc.produced_nothing(), "empty value is not output: {empty}");
        }
    }

    /// Regression (2026-11-20): a Responses passthrough stream has no
    /// `choices`, no `finish_reason` and no `[DONE]`; it ends with
    /// `response.completed`. Judged by the Chat-Completions shape it looked
    /// truncated on every single stream (452/452 `gpt-6-luna` rows in prod).
    #[test]
    fn a_completed_responses_stream_is_not_truncated() {
        let mut acc = StreamAccounting::default();
        for frame in [
            "event: response.created\n\
             data: {\"type\":\"response.created\",\"response\":{\"id\":\"r1\",\"status\":\"in_progress\"}}\n\n",
            "event: response.output_text.delta\n\
             data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
            "event: response.completed\n\
             data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":13,\"output_tokens\":5}}}\n\n",
        ] {
            assert!(observe_and_should_forward(frame, &mut acc));
        }
        assert!(acc.saw_done, "response.completed terminates the stream");
        assert!(acc.saw_text, "output_text.delta is output");
        assert!(!acc.produced_nothing());
        let usage = acc.last_usage.expect("usage rides on response.completed");
        assert_eq!(stream_usage_tokens(&usage), (13, 5));
    }

    /// The fix must not blanket-trust any `event:`-prefixed stream: without a
    /// terminal event the response really is truncated.
    #[test]
    fn a_responses_stream_without_terminal_event_stays_truncated() {
        let mut acc = StreamAccounting::default();
        observe_and_should_forward(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
            &mut acc,
        );
        assert!(!acc.saw_done);
        assert!(acc.saw_text, "partial output is still visible");
    }

    /// HTTP 200 + `response.failed` is the Codex private backend's overload
    /// shape. It is terminal, so it must not be reported as a truncation, and
    /// the actual reason must survive into the log/usage row.
    #[test]
    fn responses_failed_event_records_the_upstream_reason() {
        let mut acc = StreamAccounting::default();
        observe_and_should_forward(
            "event: response.failed\n\
             data: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"server_is_overloaded\",\"message\":\"Our servers are currently overloaded.\"}}}\n\n",
            &mut acc,
        );
        assert!(acc.saw_done, "response.failed is a terminal event");
        assert!(acc.failed);
        let msg = acc.failure_message.as_deref().unwrap_or_default();
        assert!(msg.contains("server_is_overloaded"), "got {msg}");
        assert!(msg.contains("overloaded"), "got {msg}");
    }

    /// The flat `{type:"error",code,message}` shape has no `response` wrapper
    /// and no `choices`; it used to fall through and be booked as
    /// `truncated … empty=true`, losing the only diagnostic.
    #[test]
    fn bare_error_event_is_recorded_as_failure() {
        let mut acc = StreamAccounting::default();
        observe_and_should_forward(
            "data: {\"type\":\"error\",\"code\":\"server_is_overloaded\",\"message\":\"try later\"}\n\n",
            &mut acc,
        );
        assert!(acc.saw_done, "a bare error event is terminal");
        assert!(acc.failed);
        let msg = acc.failure_message.as_deref().unwrap_or_default();
        assert!(msg.contains("try later"), "got {msg}");
    }

    /// Tool calls and `incomplete` (max_output_tokens) are legitimate ends; a
    /// no-argument `function_call` item is output even without an args delta.
    #[test]
    fn responses_tool_calls_and_incomplete_are_accounted() {
        let mut tool = StreamAccounting::default();
        observe_and_should_forward(
            "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"name\":\"f\"}}\n\n",
            &mut tool,
        );
        assert!(tool.saw_tool_call);
        assert!(!tool.produced_nothing());

        let mut once = StreamAccounting::default();
        observe_and_should_forward(
            "data: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"incomplete\"}}\n\n",
            &mut once,
        );
        assert!(once.saw_done, "response.incomplete is a terminal event");

        let mut codex = StreamAccounting::default();
        observe_and_should_forward(
            "data: {\"type\":\"response.done\",\"response\":{\"status\":\"completed\"}}\n\n",
            &mut codex,
        );
        assert!(codex.saw_done, "codex private backend uses response.done");
    }

    /// Regression (2026-11-21): the exact stream Copilot's Responses endpoint
    /// returns for a Codex freeform-tool turn — a `custom_tool_call` item and
    /// its input events, with no `output_text` and no `function_call`. It was
    /// booked `empty=true` although the client received and executed the call
    /// (the next request carried the new `custom_tool_call_output`).
    #[test]
    fn a_custom_tool_call_stream_is_output_even_without_text() {
        let mut acc = StreamAccounting::default();
        for frame in [
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"r1\",\"status\":\"in_progress\"}}\n\n",
            "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"custom_tool_call\",\"call_id\":\"c1\",\"name\":\"exec\",\"input\":\"\"}}\n\n",
            "data: {\"type\":\"response.custom_tool_call_input.delta\",\"delta\":\"echo hi\"}\n\n",
            "data: {\"type\":\"response.custom_tool_call_input.done\",\"input\":\"echo hi\"}\n\n",
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"custom_tool_call\",\"call_id\":\"c1\",\"name\":\"exec\",\"input\":\"echo hi\"}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":165,\"output_tokens\":15}}}\n\n",
        ] {
            assert!(observe_and_should_forward(frame, &mut acc));
        }
        assert!(acc.saw_done);
        assert!(acc.saw_tool_call, "custom_tool_call is a tool call");
        assert!(!acc.produced_nothing());
        assert_eq!(
            stream_usage_tokens(&acc.last_usage.expect("usage on completed")),
            (165, 15)
        );
    }

    /// Reasoning-only turns are output; an empty reasoning header is not.
    #[test]
    fn encrypted_reasoning_counts_as_output_but_empty_items_do_not() {
        let mut acc = StreamAccounting::default();
        observe_and_should_forward(
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\",\"summary\":[],\"encrypted_content\":\"gAAA\"}}\n\n",
            &mut acc,
        );
        assert!(acc.saw_text);
        assert!(!acc.produced_nothing());

        let mut empty = StreamAccounting::default();
        observe_and_should_forward(
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\",\"summary\":[],\"encrypted_content\":null}}\n\n",
            &mut empty,
        );
        assert!(empty.produced_nothing(), "an empty reasoning header is not output");

        // `response.reasoning_text.*` (non-summary form) is also output.
        observe_and_should_forward(
            "data: {\"type\":\"response.reasoning_text.delta\",\"delta\":\"thinking\"}\n\n",
            &mut empty,
        );
        assert!(!empty.produced_nothing());
    }

    /// Chat Completions continues to read `prompt/completion`; Responses reads
    /// `input/output`. Mixing the two up books every Responses stream as 0/0.
    #[test]
    fn usage_tokens_understand_both_protocols() {
        assert_eq!(
            stream_usage_tokens(&json!({"prompt_tokens": 7, "completion_tokens": 3})),
            (7, 3)
        );
        assert_eq!(
            stream_usage_tokens(&json!({"input_tokens": 13, "output_tokens": 5})),
            (13, 5)
        );
    }

    // -----------------------------------------------------------------------
    // Aggregate `default` mode: target selection must not depend on the old
    // per-dispatcher endpoint choice. These are network-free: they assert the
    // decision table and the outbound URL that the unified dispatcher builds.
    // (codex's base URL is a compile-time constant, so only unit tests can pin
    // it — e2e mocks cannot redirect it.)
    // -----------------------------------------------------------------------

    use super::{anthropic_fallback_body, build_target_request, coerce_nonstreaming_sse, drain_complete_utf8_lines, forward_and_back, AggregateStreamTracker, StreamOutcome};
    use llmux_core::adapters::Account;
    use llmux_core::protocol::{target_protocol, DownstreamMode, Protocol};

    fn test_account(category: &str) -> Account {
        Account {
            id: 1,
            alias: "test".to_string(),
            provider_id: "test".to_string(),
            api_key: "test-key".to_string(),
            base_url: None,
            anthropic_base_url: None,
            is_active: 1,
            weight: 0,
            openai_compatible: 0,
            chat_endpoint: None,
            responses_endpoint: None,
            messages_endpoint: None,
            default_protocol: None,
            balance_provider: String::new(),
            balance_auth: String::new(),
            codex_auth_json: String::new(),
            dots_auth_json: String::new(),
            category: category.to_string(),
        }
    }

    fn ingress_body(ingress: Protocol) -> Value {
        match ingress {
            Protocol::Chat => json!({
                "model": "m",
                "messages": [{"role": "user", "content": "hello"}]
            }),
            Protocol::Responses => json!({
                "model": "m",
                "input": [{"type": "message", "role": "user",
                           "content": [{"type": "input_text", "text": "hello"}]}]
            }),
            Protocol::Messages => json!({
                "model": "m",
                "max_tokens": 16,
                "messages": [{"role": "user", "content": "hello"}]
            }),
        }
    }

    const ALL_INGRESSES: [Protocol; 3] = [Protocol::Chat, Protocol::Responses, Protocol::Messages];

    /// Regression: `default` mode used to bypass `target_protocol`, so codex
    /// candidates got `/backend-api/codex/chat/completions` (404). Every ingress
    /// must force Responses and hit the codex Responses URL.
    #[test]
    fn implicit_qwen_bridge_respects_explicit_protocol_and_tool_kind() {
        let mut a = test_account("custom");
        a.base_url = Some("http://localhost".into());
        a.default_protocol = Some("chat".into());
        a.responses_endpoint = None;
        let custom = std::collections::HashSet::from(["exec".to_owned()]);
        let qwen = "Qwen4-35B-A3B";
        let route = |a: &Account, mode, model: &str, tools: &std::collections::HashSet<String>| {
            super::tool_aware_target(Protocol::Responses, mode, a, model, tools)
        };
        let auto = DownstreamMode::Default;
        assert_eq!(route(&a, auto, qwen, &custom), Protocol::Chat);
        assert_eq!(route(&a, auto, qwen, &Default::default()), Protocol::Responses);
        assert_eq!(route(&a, auto, "another-model", &custom), Protocol::Responses);
        assert_eq!(route(&a, DownstreamMode::Responses, qwen, &custom), Protocol::Responses);
        a.responses_endpoint = Some("http://localhost/v1".into());
        assert_eq!(route(&a, auto, qwen, &custom), Protocol::Responses);
    }

    #[test]
    fn default_codex_account_targets_codex_responses_for_every_ingress() {
        let account = test_account("codex");
        for ingress in ALL_INGRESSES {
            let target = target_protocol(ingress, DownstreamMode::Default, &account);
            assert_eq!(
                target,
                Protocol::Responses,
                "codex must force Responses from {ingress:?}"
            );
            let body = ingress_body(ingress);
            let (forward, _back) = forward_and_back(ingress, target, &body, "gpt-5-codex", false)
                .expect("ingress→Responses conversion");
            let request = build_target_request(&account, target, &forward, &None);
            assert_eq!(
                request.url,
                "https://chatgpt.com/backend-api/codex/responses",
                "{ingress:?} ingress"
            );
        }
    }

    /// Regression: `default` mode + Messages-only account used to fall back to
    /// `https://api.openai.com/v1` for Chat/Responses ingress. The decision
    /// table must route every ingress to the configured Messages endpoint.
    #[test]
    fn default_messages_only_account_targets_messages_for_every_ingress() {
        let mut account = test_account("custom");
        account.messages_endpoint = Some("https://anthropic.test".to_string());
        account.default_protocol = Some("messages".to_string());
        for ingress in ALL_INGRESSES {
            let target = target_protocol(ingress, DownstreamMode::Default, &account);
            assert_eq!(target, Protocol::Messages, "{ingress:?} ingress");
            let body = ingress_body(ingress);
            let (forward, _back) = forward_and_back(ingress, target, &body, "m", false)
                .expect("ingress→Messages conversion");
            let request = build_target_request(&account, target, &forward, &None);
            assert_eq!(request.url, "https://anthropic.test/v1/messages");
            assert_eq!(
                request.headers.get("x-api-key").map(String::as_str),
                Some("test-key")
            );
        }
    }

    /// Same regression for a Responses-only account: no `base_url`, only
    /// `responses_endpoint` + `default_protocol=responses`.
    #[test]
    fn default_responses_only_account_targets_responses_for_every_ingress() {
        let mut account = test_account("custom");
        account.responses_endpoint = Some("https://openai.test".to_string());
        account.default_protocol = Some("responses".to_string());
        for ingress in ALL_INGRESSES {
            let target = target_protocol(ingress, DownstreamMode::Default, &account);
            assert_eq!(target, Protocol::Responses, "{ingress:?} ingress");
            let body = ingress_body(ingress);
            let (forward, _back) = forward_and_back(ingress, target, &body, "m", false)
                .expect("ingress→Responses conversion");
            let request = build_target_request(&account, target, &forward, &None);
            assert_eq!(request.url, "https://openai.test/responses");
        }
    }

    /// The `unsupported_api_for_model` fallback must SEND an Anthropic body to
    /// `/v1/messages`. It used to call the reverse converter, so a Chat body
    /// went out unchanged (OpenAI-shaped) to an Anthropic endpoint.
    #[test]
    fn anthropic_fallback_converts_chat_into_anthropic_shape() {
        let chat = json!({
            "model": "placeholder",
            "max_tokens": 32,
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "function", "function": {
                "name": "lookup",
                "description": "d",
                "parameters": {"type": "object", "properties": {}}
            }}],
        });
        let converted = anthropic_fallback_body(&chat, "resolved-model")
            .expect("chat→messages conversion");
        assert_eq!(converted["model"], json!("resolved-model"));
        assert_eq!(converted["max_tokens"], json!(32));
        // Anthropic tool shape: flat `name` + `input_schema`, no nested `function`.
        assert_eq!(converted["tools"][0]["name"], json!("lookup"));
        assert!(converted["tools"][0]["input_schema"].is_object(), "{converted}");
        assert!(converted["tools"][0].get("function").is_none(), "{converted}");
    }

    /// Non-streaming requests whose upstream still answers with SSE are
    /// assembled by the TARGET protocol, not by the ingress/`Back` pair.
    #[tokio::test]
    async fn zen_nonstreaming_sse_is_assembled_by_target_protocol() {
        let account = test_account("zen");
        let chat_sse = b"data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n";
        let responses_sse = b"data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_abc\"}}\n\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_abc\",\"model\":\"m\",\"output\":[],\"status\":\"completed\"}}\n\n";
        let parse_err = serde_json::from_slice::<Value>(b"data: {...}").unwrap_err();

        let chat = coerce_nonstreaming_sse(&account, Protocol::Chat, chat_sse, &json!({"model": "m"}), &parse_err)
            .await
            .expect("chat target assembles chat SSE");
        assert_eq!(chat["object"], json!("chat.completion"));

        let responses = coerce_nonstreaming_sse(&account, Protocol::Responses, responses_sse, &json!({"model": "m"}), &parse_err)
            .await
            .expect("Responses target assembles Responses SSE");
        assert_eq!(responses["object"], json!("response"));
        assert_eq!(responses["id"], json!("resp_abc"));

        // zen only forces upstream streaming for Chat/Responses targets; a
        // Messages target is a plain passthrough and must NOT be coerced into
        // the wrong protocol shape.
        assert!(coerce_nonstreaming_sse(&account, Protocol::Messages, chat_sse, &json!({}), &parse_err)
            .await
            .is_err());

        // Plain JSON failure (no SSE frames) stays an error for every target.
        assert!(coerce_nonstreaming_sse(&account, Protocol::Chat, b"{\"error\":\"nope\"}", &json!({}), &parse_err)
            .await
            .is_err());

        // Non-zen/non-codex accounts are never coerced.
        let custom = test_account("custom");
        assert!(coerce_nonstreaming_sse(&custom, Protocol::Chat, chat_sse, &json!({}), &parse_err)
            .await
            .is_err());
    }

    #[test]
    fn gemini_stream_line_decoder_preserves_utf8_split_across_packets() {
        let input = "data: {\"text\":\"你好🙂\"}\n\ndata: [DONE]\n\n";
        let mut buffer = Vec::new();
        let mut lines = Vec::new();
        for chunk in input.as_bytes().chunks(2) {
            buffer.extend_from_slice(chunk);
            lines.extend(drain_complete_utf8_lines(&mut buffer));
        }
        let decoded = lines.concat();
        assert_eq!(decoded, input);
        assert!(!decoded.contains('\u{FFFD}'));
        assert!(buffer.is_empty());
    }

    #[tokio::test]
    async fn aggregate_stream_tracker_finish_is_idempotent() {
        let state = crate::app::test_state().await;
        let tracker = AggregateStreamTracker::new(
            "dup-finish".to_string(),
            1,
            2,
            true,
            state.aggregate_router.clone(),
            state.pool.clone(),
        );

        // The first terminal outcome wins; duplicate reports (including one
        // that would otherwise advance three confirmations) are ignored.
        tracker.finish(StreamOutcome::Cancelled).await;
        for _ in 0..4 {
            tracker.finish(StreamOutcome::Completed).await;
        }
        assert_eq!(
            state.aggregate_router.lock().unwrap().get_active("dup-finish"),
            0,
            "finish() must settle the tracker exactly once"
        );
    }

    #[tokio::test]
    async fn nonstreaming_sse_rejects_partial_error_and_unexpected_eof() {
        let zen = test_account("zen");
        let codex = test_account("codex");
        let parse_err = serde_json::from_slice::<Value>(b"data: {...}").unwrap_err();
        let chat_partial = b"data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\n";
        let chat_error = b"data: {\"error\":{\"message\":\"boom\"}}\n\n";
        let responses_partial = b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n";
        let responses_failed = b"data: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"message\":\"overloaded\"}}}\n\n";

        for body in [
            [chat_partial.as_slice(), chat_error.as_slice()].concat(),
            chat_partial.to_vec(),
        ] {
            assert!(coerce_nonstreaming_sse(&zen, Protocol::Chat, &body, &json!({"model": "m"}), &parse_err)
                .await
                .is_err());
        }
        for body in [
            [responses_partial.as_slice(), responses_failed.as_slice()].concat(),
            responses_partial.to_vec(),
        ] {
            for account in [&zen, &codex] {
                assert!(coerce_nonstreaming_sse(account, Protocol::Responses, &body, &json!({"model": "m"}), &parse_err)
                    .await
                    .is_err());
            }
        }

        // Explicit terminal frames still assemble normally.
        let chat_ok = [chat_partial.as_slice(),
            b"data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"].concat();
        assert!(coerce_nonstreaming_sse(&zen, Protocol::Chat, &chat_ok, &json!({"model": "m"}), &parse_err)
            .await
            .is_ok());
        let responses_ok = [responses_partial.as_slice(),
            b"data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"output\":[]}}\n\n"].concat();
        for account in [&zen, &codex] {
            assert!(coerce_nonstreaming_sse(account, Protocol::Responses, &responses_ok, &json!({"model": "m"}), &parse_err)
                .await
                .is_ok());
        }
    }
}

/// Retry an OpenAI chat/completions request through the account's Anthropic
/// `/v1/messages` endpoint. Used when the upstream rejects `/chat/completions`
/// for a model that IS served on `/v1/messages` (GitHub Copilot GPT-5.x).
/// Returns `None` when the account has no usable anthropic_base_url or the
/// Anthropic attempt fails (the caller keeps the original error).
/// Convert a Chat-completions body into the Anthropic Messages body that the
/// `unsupported_api_for_model` fallback sends upstream.
///
/// Kept as its own function so the DIRECTION is testable without network I/O:
/// this used to call `anthropic_to_openai_request_with` (Anthropic→Chat) on an
/// already-Chat body, which sent an OpenAI-shaped payload to `/v1/messages`.
fn anthropic_fallback_body(openai_body: &Value, model: &str) -> anyhow::Result<Value> {
    openai_to_anthropic_request(openai_body, model)
}

async fn anthropic_fallback_response(
    openai_body: &Value,
    account: &adapters::Account,
    model: &str,
    streaming: bool,
    state: &AppState,
    start: Instant,
) -> Option<Response> {
    // Resolved Messages endpoint (messages_endpoint → anthropic_base_url).
    let anthropic_base =
        llmux_core::protocol::endpoint_for(account, llmux_core::protocol::Protocol::Messages)?;

    let mut anthropic_body = match anthropic_fallback_body(openai_body, model) {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!("↩️ OpenAI→Anthropic conversion failed: {e}");
            return None;
        }
    };

    let mut headers = BTreeMap::new();
    headers.insert("content-type".to_string(), "application/json".to_string());
    headers.insert("x-api-key".to_string(), account.api_key.clone());
    headers.insert("anthropic-version".to_string(), "2023-06-01".to_string());

    // Anthropic Messages 的 body 里 `max_tokens` 是必填字段，同样要按上游上限收敛。
    let max_tokens = llmux_core::max_tokens::clamp_max_tokens(
        &mut anthropic_body,
        &account.provider_id,
        model,
    );
    let provider_request = ProviderRequest {
        method: "POST".to_string(),
        url: build_anthropic_target_url(anthropic_base),
        headers,
        body: anthropic_body,
        // 目标是 Anthropic Messages，没有 reasoning_effort 枚举。
        effort: Default::default(),
        max_tokens,
        first_byte_timeout_secs: None,
        upstream_model: None,
    };

    let response = match execute_provider_request(&provider_request).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("↩️ Anthropic fallback request failed: {e}");
            return None;
        }
    };

    if !response.status().is_success() {
        tracing::warn!(
            "↩️ Anthropic fallback returned {}",
            response.status()
        );
        return None;
    }

    if streaming {
        Some(anthropic_fallback_streaming(response, model, account, state.pool.clone(), start, Some(openai_body.to_string()), None).await)
    } else {
        let bytes = match response.bytes().await {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!("↩️ Anthropic fallback read failed: {e}");
                return None;
            }
        };
        let data: Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("↩️ Anthropic fallback parse failed: {e}");
                return None;
            }
        };
        let openai_resp = anthropic_to_openai_response(&data, model);
        let usage = &data["usage"];
        spawn_log_usage(
            state.pool.clone(),
            (*account).clone(),
            model.to_string(),
            account.provider_id.clone(),
            usage["input_tokens"].as_i64().unwrap_or(0),
            usage["output_tokens"].as_i64().unwrap_or(0),
            0,
            0,
            start.elapsed().as_millis() as i64,
            true,
            None,
            Some(openai_body.to_string()),
            Some(openai_resp.to_string()), None, false, UsageAttribution::current());
        Some(Json(openai_resp).into_response())
    }
}

/// Stream an Anthropic `/v1/messages` SSE response, translating each event to
/// OpenAI chat.completion.chunk SSE frames.
async fn anthropic_fallback_streaming(
    response: reqwest::Response,
    model: &str,
    account: &adapters::Account,
    pool: sqlx::SqlitePool,
    start: Instant,
    request_body: Option<String>,
    tracker: Option<AggregateStreamTracker>,
) -> Response {
    let model = model.to_string();
    let account = account.clone();

    let (tx, rx) = mpsc::channel::<Result<Bytes, axum::Error>>(64);
    let client_ip = super::helpers::current_client_ip();
    // 同 client_ip：流式跑在 tokio::spawn 里，task-local 传不进来，必须在此捕获。
    let api_key_id = super::helpers::current_api_key_id();
    let attribution = UsageAttribution::current();
    tokio::spawn(async move {
        let mut buffer: Vec<u8> = Vec::with_capacity(4096);
        // 有界头尾缓冲：见 helpers::StreamCapture（p99 上游流 615KB，全量缓冲
        // 是 RSS 386MiB 的主因）。头部给详情页，尾部保住结束符与最终 usage。
        let mut received = super::helpers::StreamCapture::new(131072);
        let mut converter = AnthropicSseConverter::new(&model);
        let mut sse = response.bytes_stream();
        let mut usage: Option<Value> = None;
        let mut ttft_ms: Option<i64> = None;
        let mut failed = false;

        loop {
            let chunk = tokio::select! {
                chunk = sse.next() => chunk,
                _ = tx.closed() => {
                    report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                    return;
                }
            };
            let Some(chunk) = chunk else { break; };
            let chunk = match chunk {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("↩️ upstream stream read error: {e}");
                    break;
                }
            };
            buffer.extend_from_slice(&chunk);
            received.push(&chunk);
            for event_text in parse_sse_chunks(&mut buffer, 0) {
                let Some(payload) = sse_data_payload(&event_text) else {
                    continue;
                };
                let Ok(parsed) = serde_json::from_str::<Value>(payload) else {
                    continue;
                };
                match parsed.get("type").and_then(Value::as_str) {
                    Some("message_start") => {
                        usage = parsed
                            .get("message")
                            .and_then(|m| m.get("usage"))
                            .cloned();
                    }
                    Some("message_delta") => {
                        // Merge output_tokens into the running usage.
                        if let Some(out) = parsed
                            .get("usage")
                            .and_then(|u| u.get("output_tokens"))
                            .and_then(Value::as_i64)
                        {
                            let u = usage.get_or_insert_with(|| serde_json::json!({}));
                            u["output_tokens"] = serde_json::json!(out);
                        }
                    }
                    Some("error") => {
                        failed = true;
                    }
                    Some("message_stop") => {
                        // End of the Anthropic stream.
                        for line in converter.finish(usage.as_ref()) {
                            let sent = tx.send(Ok(Bytes::from(format!("{line}\n\n")))).await.is_ok();
                            if sent && ttft_ms.is_none() {
                                ttft_ms = Some(start.elapsed().as_millis() as i64);
                            }
                            if !sent {
                                report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                                return;
                            }
                        }
                        report_stream_outcome(
                            tracker.as_ref(),
                            if failed {
                                StreamOutcome::Failed
                            } else {
                                StreamOutcome::Completed
                            },
                        )
                        .await;
                        let (prompt, completion) = {
                            let u = usage.unwrap_or_default();
                            (
                                u.get("input_tokens").and_then(Value::as_i64).unwrap_or(0),
                                u.get("output_tokens").and_then(Value::as_i64).unwrap_or(0),
                            )
                        };
                        spawn_log_usage_ip(
                            pool.clone(),
                            account.clone(),
                            model.clone(),
                            account.provider_id.clone(),
                            prompt,
                            completion,
                            0,
                            0,
                            start.elapsed().as_millis() as i64,
                            !failed,
                            if failed { Some("Upstream Anthropic SSE reported an error event".to_string()) } else { None },
                            request_body,
                            received.to_body_string(),
                            ttft_ms, true, client_ip, api_key_id, attribution.clone()
                        );
                        return;
                    }
                    _ => {}
                }
                for line in converter.feed(&parsed) {
                    let sent = tx.send(Ok(Bytes::from(format!("{line}\n\n")))).await.is_ok();
                    if sent && ttft_ms.is_none() { ttft_ms = Some(start.elapsed().as_millis() as i64); }
                    if !sent {
                        report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                        return;
                    }
                }
            }
        }

        // Stream ended without message_stop (upstream error / truncation).
        // Drain any complete SSE events still buffered first — otherwise a burst
        // of trailing tool_use/finish_reason frames can be dropped, truncating
        // the turn right before a tool call.
        loop {
            let events = parse_sse_chunks(&mut buffer, 0);
            if events.is_empty() {
                break;
            }
            for event_text in events {
                let Some(payload) = sse_data_payload(&event_text) else {
                    continue;
                };
                let Ok(parsed) = serde_json::from_str::<Value>(payload) else {
                    continue;
                };
                if parsed.get("type").and_then(Value::as_str) == Some("error") {
                    failed = true;
                }
                if parsed.get("type").and_then(Value::as_str) == Some("message_stop") {
                    for line in converter.finish(usage.as_ref()) {
                        if tx.send(Ok(Bytes::from(format!("{line}\n\n")))).await.is_err() {
                            report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                            return;
                        }
                    }
                    report_stream_outcome(
                        tracker.as_ref(),
                        if failed { StreamOutcome::Failed } else { StreamOutcome::Completed },
                    )
                    .await;
                    return;
                }
                for line in converter.feed(&parsed) {
                    let sent = tx.send(Ok(Bytes::from(format!("{line}\n\n")))).await.is_ok();
                    if sent && ttft_ms.is_none() { ttft_ms = Some(start.elapsed().as_millis() as i64); }
                    if !sent {
                        report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                        return;
                    }
                }
            }
        }
        for line in converter.finish(usage.as_ref()) {
            // terminal — not counted as TTFT
            if tx.send(Ok(Bytes::from(format!("{line}\n\n")))).await.is_err() {
                report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                return;
            }
        }
        if failed {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Failed).await;
        } else if tx.is_closed() {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
        } else {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Truncated).await;
        }
    });

    let body = Body::from_stream(ReceiverStream::new(rx));
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .header("connection", "keep-alive")
        .body(body)
        .unwrap()
        .into_response()
}
