use std::collections::BTreeMap;
use std::sync::LazyLock;
use std::time::Instant;

static DISPATCH_TIME_FMT: LazyLock<Vec<time::format_description::BorrowedFormatItem<'static>>> = LazyLock::new(|| time::format_description::parse_borrowed::<1>("[hour]:[minute]:[second]").unwrap());

use axum::{
    body::Body,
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
use llmux_core::dispatcher::{self, get_accounts_by_ids, get_active_accounts, is_retryable_status};
use llmux_core::proxy::anthropic_openai::{
    anthropic_to_openai_request_with, cache_usage_from_openai,
    openai_to_anthropic_response, parse_sse_chunks, sse_data_payload, OpenAISseConverter,
};
use llmux_core::proxy::{build_anthropic_passthrough_request, extract_anthropic_usage_from_sse};

use crate::app::{AppState, TuiEvent};
use crate::middleware::{self, AuthContext};

use super::helpers::{UsageAttribution, spawn_log_usage, spawn_log_usage_ip, send_tui_request};

// ---------------------------------------------------------------------------
// /v1/messages  (Anthropic Messages API)
//
// Two outbound protocols per account:
//   - Anthropic passthrough (upstream speaks Anthropic natively, configured
//     via a non-empty `anthropic_base_url`) — body forwarded as-is.
//   - Anthropic → OpenAI conversion (upstream is OpenAI-compatible, only
//     `base_url` set) — request translated to /chat/completions, response
//     translated back to Anthropic Messages format (including SSE streaming).
// ---------------------------------------------------------------------------

pub async fn messages(
    Extension(state): Extension<AppState>,
    Extension(auth): Extension<AuthContext>,
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    headers: HeaderMap,
    raw_body: Bytes,
) -> Response {
    let parsed = serde_json::from_slice::<Value>(&raw_body).ok();
    let requested_model = parsed
        .as_ref()
        .and_then(|v| v.get("model").and_then(Value::as_str).map(str::to_string));
    let prefix_hashes = parsed.as_ref().map(super::cache_attr::hashes);
    super::helpers::with_usage_attribution(
        requested_model.as_deref(),
        prefix_hashes,
        messages_inner(Extension(state), Extension(auth), axum::extract::OriginalUri(uri), headers, raw_body),
    )
    .await
}

async fn messages_inner(
    Extension(state): Extension<AppState>,
    Extension(auth): Extension<AuthContext>,
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    headers: HeaderMap,
    raw_body: Bytes,
) -> Response {
    let body: Value = match serde_json::from_slice(&raw_body) {
        Ok(body) => body,
        Err(error) => {
            return middleware::send_error(
                &format!("Invalid JSON request body: {error}"),
                "invalid_request_error",
                StatusCode::BAD_REQUEST,
                true,
            );
        }
    };
    let mut body = super::media::prepare(body).await;
    // Messages ingress 同样可能带畸形 `tool_calls: []` / 字符串化的
    // `reasoning_details`（ingress==target 时走 Passthrough 原样转发）。
    // 无该字段即 no-op。
    llmux_core::proxy::sanitize_chat_messages(&mut body);
    let raw_model = body["model"].as_str().unwrap_or_default().to_string();
    // Aggregate aliases share the unified dispatcher (all `upstream_api` modes,
    // including `default`); the target protocol is computed per candidate.
    if let Ok(Some(agg)) = state.resolve_aggregate_cached(&raw_model).await {
        return super::openai::dispatch_aggregate_with_conversion(
            llmux_core::protocol::Protocol::Messages,
            state, auth, uri, headers, body, Some(raw_body), agg,
        ).await;
    }
    // Ordinary alias resolved → unified per-account decision table
    // (target_protocol(Messages ingress, mode, account)). Subsumes the legacy
    // URL-based passthrough/convert choice and messages_via_responses: Default
    // mode passes Messages through when the account supports it (endpoint_for
    // legacy fallback), else converts to the account default; forced modes
    // always target the forced protocol.
    let model_for_check = dispatcher::sanitize_model_name(body.get("model").and_then(Value::as_str).unwrap_or(""));
    if !model_for_check.is_empty() {
        if let Ok(res) = state.resolve_model_cached(&model_for_check).await {
            // 重定向别名指向聚合别名 → 按聚合路径走（与 Chat/Responses 入口同一判据）。
            if res.account_ids.is_empty() {
                if let Some(agg) = super::openai::aggregate_for_alias_target(&state, &model_for_check).await {
                    return super::openai::dispatch_aggregate_with_conversion(
                        llmux_core::protocol::Protocol::Messages,
                        state, auth, uri, headers, body, Some(raw_body), agg,
                    ).await;
                }
            }
            return super::openai::dispatch_with_conversion(
                llmux_core::protocol::Protocol::Messages,
                state, auth, uri, headers, body, res,
            ).await;
        }
    }
    let is_anthropic = true;

    let model_name = dispatcher::sanitize_model_name(
        body["model"].as_str().unwrap_or_default()
    );
    if model_name.is_empty() {
        return middleware::send_error(
            "Missing required field: model",
            "invalid_request_error",
            StatusCode::BAD_REQUEST,
            true,
        );
    }
    tracing::info!("📨 model={model_name} key={}", auth.key_name);
    let anthropic_beta = headers
        .get("anthropic-beta")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    // Check allowed_models
    if !middleware::is_model_allowed(&auth.allowed_models, &model_name)
    {
        return middleware::send_error(
            &format!("Model '{}' is not allowed for this API key", model_name),
            "permission_error",
            StatusCode::UNAUTHORIZED,
            is_anthropic,
        );
    }

    let streaming = body["stream"].as_bool().unwrap_or(false);

    // Resolve model
    let model_resolution = match state.resolve_model_cached(&model_name).await {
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

    // Get accounts — prefer account_ids from alias, fall back to provider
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

    let start = Instant::now();
    let mut last_error: Option<String> = None;
    // 上游最后回的状态码，耗尽时据此回 429 还是 502（见 openai.rs 同处注释）。
    let mut last_status: Option<u16> = None;
    // 耗尽成因分类：全因配额冷却 vs 掺了别的原因（见 helpers::exhausted_status）
    let mut cooled_skips = 0usize;
    let mut failed_candidates = 0usize;

    for account in &ordered_accounts {
        // 配额/限流冷却中的账户跳过，见 openai.rs 183 行同处注释。
        if super::helpers::rate_limit_suspended(&state.pool, account.id, &model_resolution.target_model).await {
            tracing::debug!("⏸️  跳过 {} | 账户 {}：冷却中", model_resolution.target_model, account.alias);
            super::helpers::note_skip_reason(&mut last_error, format!("Account {} rate limited, cooling down", account.alias));
            cooled_skips += 1;
            continue;
        }
        // Endpoint resolution via protocol::endpoint_for: Messages prefers
        // messages_endpoint/anthropic_base_url; Chat reads base_url (0012).
        let anthropic_base = llmux_core::protocol::endpoint_for(
            account,
            llmux_core::protocol::Protocol::Messages,
        )
        .map(str::trim)
        .filter(|u| !u.is_empty());
        let openai_base = llmux_core::protocol::endpoint_for(
            account,
            llmux_core::protocol::Protocol::Chat,
        )
        .map(str::trim)
        .filter(|u| !u.is_empty());

        let (provider_request, is_conversion) = if let Some(anthropic_base) = anthropic_base {
            (
                build_anthropic_passthrough_request(
                    &body,
                    account,
                    anthropic_base,
                    &model_resolution.target_model,
                    anthropic_beta.as_deref(),
                ),
                false,
            )
        } else if let Some(openai_base) = openai_base {
            // Anthropic → OpenAI protocol translation.
            // zen 原生走同一条转换路：build_passthrough 包了 UA+ses_ 与
            // stream/tools 改写，手拼就会漏（`of` 别名的 Messages 入口就挂
            // 在这个账户上，漏一次就是一次生产 403）。
            if llmux_core::adapters::is_zen_native(account) {
                let add_bp = state.cache_breakpoint_ok(&account.provider_id);
                match anthropic_to_openai_request_with(&body, &model_resolution.target_model, add_bp) {
                    Ok(openai_body) => (
                        Ok(llmux_core::adapters::build_passthrough_with_beta(
                            account,
                            llmux_core::protocol::Protocol::Chat,
                            &openai_body,
                            None,
                        )),
                        true,
                    ),
                    Err(e) => (Err(anyhow::anyhow!(e)), true),
                }
            } else {
                let add_bp = state.cache_breakpoint_ok(&account.provider_id);
                match anthropic_to_openai_request_with(&body, &model_resolution.target_model, add_bp) {
                    Ok(mut openai_body) => {
                        let mut req_headers = BTreeMap::new();
                        req_headers.insert(
                            "content-type".to_string(),
                            "application/json".to_string(),
                        );
                        req_headers.insert(
                            "authorization".to_string(),
                            format!("Bearer {}", account.api_key),
                        );
                        let effort = llmux_core::reasoning_effort::apply_reasoning_effort(
                            &mut openai_body,
                            &account.provider_id,
                            &model_resolution.target_model,
                            llmux_core::protocol::Protocol::Chat,
                        );
                        let max_tokens = llmux_core::max_tokens::clamp_max_tokens(
                            &mut openai_body,
                            &account.provider_id,
                            &model_resolution.target_model,
                        );
                        (
                            Ok(ProviderRequest {
                                method: "POST".to_string(),
                                url: format!(
                                    "{}/chat/completions",
                                    openai_base.trim_end_matches('/')
                                ),
                                headers: req_headers,
                                body: openai_body,
                                effort,
                                max_tokens,
                                first_byte_timeout_secs: None,
                                upstream_model: None,
                            }),
                            true,
                        )
                    }
                    Err(e) => (Err(e), true),
                }
            }
        } else {
            (
                build_anthropic_passthrough_request(
                    &body,
                    account,
                    "https://api.anthropic.com/v1",
                    &model_resolution.target_model,
                    anthropic_beta.as_deref(),
                ),
                false,
            )
        };

        let mut provider_request = match provider_request {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("📡 Failed to build provider request: {e}");
                last_error = Some(format!("Failed to build provider request: {e}"));
                failed_candidates += 1;
                if let Some(tx) = &state.tui_tx {
                    let _ = tx.send(TuiEvent::Retry {
                        account: account.alias.clone(),
                        status: 0,
                        message: format!("Build error: {e}"),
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
        provider_request.first_byte_timeout_secs = model_resolution.first_byte_timeout_secs;

        tracing::info!(
            "⚡ {} → {} → {} {}",
            account.alias,
            model_resolution.target_model,
            provider_request.url,
            if is_conversion { "[anthropic→openai]" } else { "" },
        );
        if let Some(tx) = &state.tui_tx {
            let _ = tx.send(TuiEvent::Dispatch {
                timestamp: time::OffsetDateTime::now_utc().format(&DISPATCH_TIME_FMT).unwrap_or_default(),
                account: account.alias.clone(),
                model: model_resolution.target_model.clone(),
                url: provider_request.url.clone(),
                tag: dispatch_tag.clone(),
            });
        }

        let response = match execute_provider_request(&provider_request).await {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("📡 provider request failed: {e}");
                last_error = Some(format!("Provider request failed: {e}"));
                failed_candidates += 1;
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
            // 上游拒了这个档位 → 记下来，后续请求不再重复失败。
            // 没有这一步，请求前解析只生效一次，整个机制等于空操作。
            provider_request.effort.record_rejection(&error_body);
            // 同一处回错顺便学 max_tokens 上限：客户端发 65536、上游只收
            // 32768 时整轮 400，不学会就会一直白打（见 max_tokens 模块注释）。
            provider_request.max_tokens.record_rejection(&error_body);
            // 上游拒了 prompt_cache_breakpoint → 记下来，后续不再发。
            if error_body.contains("prompt_cache_breakpoint") || error_body.contains("cache_breakpoint") {
                state.note_cache_breakpoint_unsupported(&account.provider_id);
                tracing::info!("🚫 {} rejected prompt_cache_breakpoint — will not send again", account.alias);
            }

            last_error = Some(format!("Provider returned {status}: {error_body}"));
            last_status = Some(status.as_u16());

            if is_retryable_status(status.as_u16()) {
                tracing::warn!(
                    "🔀 Account {} (id={}) failed ({}) — trying next...",
                    account.alias,
                    account.id,
                    status.as_u16()
                );
                // 429 = 配额/限流。这条分支直接 continue 不落库，所以冷却
                // 得在这儿记 —— 否则重打一次吃一次 429，配额耗尽的模型会被
                // 反复打一整天。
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

            // Non-retryable — return upstream error in Anthropic format
            let error_type = if status == StatusCode::UNAUTHORIZED {
                "authentication_error"
            } else {
                "api_error"
            };
            let message = serde_json::from_str::<Value>(&error_body)
                .ok()
                .and_then(|v| {
                    v["error"]["message"]
                        .as_str()
                        .or_else(|| v["error"].as_str())
                        .map(str::to_string)
                })
                .unwrap_or_else(|| error_body.clone());
            send_tui_request(&state.tui_tx, "/v1/messages", status.as_u16(), start, &model_resolution.target_model);
            return (
                status,
                Json(serde_json::json!({
                    "type": "error",
                    "error": {
                        "type": error_type,
                        "message": message,
                    }
                })),
            )
                .into_response();
        }

        // Success — streaming or non-streaming
        provider_request.effort.record_success();
        // usage 不可信的账户：下发客户端前把 prompt 侧换成本地估算（见
        // llmux_core::usage_estimate）。落库仍用上游原值。
        let usage_override = if state.usage_estimate_enabled(account.id) {
            Some(llmux_core::usage_estimate::estimate_anthropic_tokens(&body) as i64)
        } else {
            None
        };
        if streaming {
            {
                let mut router = state.dispatch_router.lock().unwrap();
                router.record_result(&dispatch_key, &dispatch_meta, Some(account.id), true);
            }
            send_tui_request(&state.tui_tx, "/v1/messages", status.as_u16(), start, &model_resolution.target_model);
            if is_conversion {
                return anthropic_to_openai_streaming(
                    response,
                    &model_resolution.target_model,
                    account,
                    state.pool.clone(),
                    &model_resolution.provider_id,
                    start,
                    Some(body.to_string()),
                    usage_override,
                    None,
                )
                .await;
            }
            return anthropic_streaming_passthrough(
                response,
                &model_resolution.target_model,
                account,
                state.pool.clone(),
                &model_resolution.provider_id,
                start,
                Some(body.to_string()),
                usage_override,
                None,
            )
            .await;
        }

        // Non-streaming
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

        let latency_ms = start.elapsed().as_millis() as i64;

        if is_conversion {
            // Translate OpenAI response → Anthropic Messages response.
            let anthropic_resp = openai_to_anthropic_response(&data, &model_resolution.target_model);
            let usage = &data["usage"];
            let (cache_read, _) = cache_usage_from_openai(usage);
            let fresh_input = (usage["prompt_tokens"].as_i64().unwrap_or(0) - cache_read).max(0);
            spawn_log_usage(
                state.pool.clone(),
                (*account).clone(),
                model_resolution.target_model.clone(),
                model_resolution.provider_id.clone(),
                fresh_input,
                usage["completion_tokens"].as_i64().unwrap_or(0),
                cache_read,
                0,
                latency_ms,
                true,
                None,
                Some(body.to_string()),
                Some(anthropic_resp.to_string()), Some(latency_ms), false, UsageAttribution::current());
            {
                let mut router = state.dispatch_router.lock().unwrap();
                router.record_result(&dispatch_key, &dispatch_meta, Some(account.id), true);
            }
            send_tui_request(&state.tui_tx, "/v1/messages", 200, start, &model_resolution.target_model);
            return Json(anthropic_resp).into_response();
        }

        // Passthrough: extract usage and return upstream body as-is.
        let usage =
            extract_anthropic_usage_from_sse(&String::from_utf8_lossy(&body_bytes));
        tracing::info!(
            account = account.id,
            model = %model_resolution.target_model,
            input = usage.input_tokens,
            output = usage.output_tokens,
            cache_read = usage.cache_read_input_tokens,
            cache_create = usage.cache_creation_input_tokens,
            "📊 account={} model={} input={} cacheRead={} cacheCreate={} output={}",
            account.id,
            model_resolution.target_model,
            usage.input_tokens,
            usage.cache_read_input_tokens,
            usage.cache_creation_input_tokens,
            usage.output_tokens,
        );
        spawn_log_usage(
            state.pool.clone(),
            (*account).clone(),
            model_resolution.target_model.clone(),
            model_resolution.provider_id.clone(),
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_read_input_tokens,
            usage.cache_creation_input_tokens,
            latency_ms,
            true,
            None,
            Some(body.to_string()),
            Some(data.to_string()), Some(latency_ms), false, UsageAttribution::current());
        {
            let mut router = state.dispatch_router.lock().unwrap();
            router.record_result(&dispatch_key, &dispatch_meta, Some(account.id), true);
        }
        send_tui_request(&state.tui_tx, "/v1/messages", 200, start, &model_resolution.target_model);
        if let Some(tokens) = usage_override {
            let mut data = data;
            apply_estimated_usage(&mut data, tokens);
            return Json(data).into_response();
        }
        return Json(data).into_response();
    }

    // All accounts exhausted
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
            Some(body.to_string()),
            None, Some(latency_ms), false, UsageAttribution::current());
    }
    let exhausted_status = super::helpers::exhausted_status(
        cooled_skips,
        cooled_skips + failed_candidates,
        last_status,
    );
    send_tui_request(&state.tui_tx, "/v1/messages", if exhausted_status == Some(429) { 429 } else { 502 }, start, &model_resolution.target_model);
    if exhausted_status == Some(429) {
        return super::helpers::rate_limited_response(&error_msg, is_anthropic);
    }
    middleware::send_error(&error_msg, "upstream_error", StatusCode::BAD_GATEWAY, is_anthropic)
}

/// POST /v1/messages/count_tokens — Claude Code calls this every turn before
/// dispatching. When the requested model's accounts speak Anthropic Messages
/// natively, forward to the first Messages-capable account for an exact count
/// (a single non-streamed round-trip); otherwise answer with a local estimate.
/// Any network/auth failure silently falls back to the local estimate:
/// over- vs under-counting a few % is fine — the client only uses it for UI
/// display and compaction thresholds, and the request must never hard-fail.
pub async fn count_tokens(
    Extension(state): Extension<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let body = super::media::prepare(body).await;
    let raw_model = body["model"].as_str().unwrap_or_default();
    let model_name = dispatcher::sanitize_model_name(raw_model);

    // Aggregate aliases keep the local estimate (V-anchored failover spans
    // multiple protocols; exactness isn't worth a special path here).
    let is_aggregate = matches!(state.resolve_aggregate_cached(&model_name).await, Ok(Some(_)));
    let resolution = if is_aggregate { None } else { state.resolve_model_cached(&model_name).await.ok() };
    if let Some(res) = resolution {
        if let Some(upstream) = forward_count_tokens(&state, &model_name, &headers, &body, &res).await {
            return upstream;
        }
    }
    let tokens = estimate_anthropic_tokens(&body);
    Json(serde_json::json!({ "input_tokens": tokens })).into_response()
}

/// Try a best-effort upstream count against the first Messages-capable account
/// of the alias. Returns None (caller falls back to the local estimate) when no
/// such account exists or the request fails for any reason.
async fn forward_count_tokens(
    state: &AppState,
    model_name: &str,
    headers: &HeaderMap,
    body: &Value,
    res: &llmux_core::dispatcher::ModelResolution,
) -> Option<Response> {
    let accounts = if !res.account_ids.is_empty() {
        get_accounts_by_ids(&state.pool, &res.account_ids, &state.master_key)
            .await
            .ok()?
    } else {
        get_active_accounts(&state.pool, Some(&res.provider_id), &state.master_key)
            .await
            .ok()?
    };
    let account = accounts
        .into_iter()
        .find(|a| llmux_core::protocol::supports(a, llmux_core::protocol::Protocol::Messages))?;

    let anthropic_beta = headers
        .get("anthropic-beta")
        .and_then(|v| v.to_str().ok());
    let patched = {
        let mut b = body.clone();
        b["model"] = Value::String(model_name.to_string());
        b
    };
    let provider_request =
        adapters::build_passthrough_with_beta(&account, llmux_core::protocol::Protocol::Messages, &patched, anthropic_beta);

    let response = execute_provider_request(&provider_request).await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let data: Value = response.json().await.ok()?;
    let tokens = data["usage"]["input_tokens"].as_i64().unwrap_or_default();
    if tokens <= 0 {
        return None; // upstream didn't report usable token counts
    }
    tracing::debug!("🔢 count_tokens {model_name} → {} exact={}", account.alias, tokens);
    Some(Json(serde_json::json!({ "input_tokens": tokens })).into_response())
}

fn anthropic_text_len(content: &Value) -> usize {
    match content {
        Value::String(s) => s.len(),
        Value::Array(blocks) => blocks
            .iter()
            .map(|b| {
                b["text"].as_str().map(str::len).unwrap_or(0)
                    + b["input"].to_string().len() // tool_use args
                    + anthropic_text_len(&b["content"])
            })
            .sum(),
        _ => 0,
    }
}

/// Prompt 体积估算的统一入口（含 CJK 口径），实现在 `llmux_core::usage_estimate`。
/// 这里保留薄封装是因为 `/count_tokens` 与「usage 不可信账户」的下发修正必须
/// 用同一口径，两处各写一份迟早分叉。
fn estimate_anthropic_tokens(body: &Value) -> u64 {
    llmux_core::usage_estimate::estimate_anthropic_tokens(body)
}

#[cfg(test)]
mod tests {
    use super::estimate_anthropic_tokens;
    use serde_json::json;

    #[test]
    fn passthrough_requires_a_framed_terminal_event() {
        let mut end = super::MessageEnd::default();
        end.push(b"data: {\"type\":\"content_block_delta\",\"text\":\"message_stop\"}\n\n");
        assert!(!end.stopped);
        for &byte in b"data:{\"type\":\"message_stop\"}\r\n\r" {
            end.push(&[byte]);
        }
        assert!(!end.stopped);
        end.push(b"\n");
        assert!(end.stopped);
        end.push(b"data: {\"type\":\"error\"}\n\n");
        assert!(end.failed);
    }

    #[test]
    fn estimate_counts_messages_system_tools() {
        let body = json!({
            "model": "x",
            "system": "abcdabcdabcdabcd",
            "tools": [{"name": "t", "description": "desc"}],
            "messages": [
                {"role": "user", "content": "hello world foo"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "1", "name": "t", "input": {"a": 1}}]}
            ]
        });
        let t = estimate_anthropic_tokens(&body);
        assert!(t > 10);
        assert_eq!(estimate_anthropic_tokens(&json!({"messages": []})), 1);
    }

    /// Gemini 的 functionCall 回合回 `finishReason: STOP`，Anthropic 侧必须是
    /// `stop_reason: tool_use`，否则 Claude Code 把工具调用当成回合结束。
    #[tokio::test]
    async fn gemini_stream_tool_call_becomes_anthropic_tool_use() {
        use super::{feed_gemini_event, GeminiFeedOutcome};
        use llmux_core::proxy::anthropic_openai::OpenAISseConverter;
        use std::time::Instant;

        let (tx, mut rx) = tokio::sync::mpsc::channel(32);
        let mut conv = OpenAISseConverter::new("gemini-4-hydrogen");
        let mut saw_tool = false;
        let mut ttft = None;
        let payload = json!({
            "response": {"candidates": [{
                "finishReason": "STOP",
                "content": {"parts": [
                    {"functionCall": {"name": "get_weather", "args": {"city": "Paris"}}}
                ]}
            }]}
        })
        .to_string();
        let outcome = feed_gemini_event(
            &payload,
            &mut conv,
            "gemini-4-hydrogen",
            &mut saw_tool,
            &tx,
            None,
            &mut ttft,
            Instant::now(),
        )
        .await;
        assert!(matches!(outcome, GeminiFeedOutcome::Done));
        for out in conv.finish() {
            tx.send(Ok(bytes::Bytes::from(out))).await.unwrap();
        }
        drop(tx);
        let mut all = String::new();
        while let Some(ev) = rx.recv().await {
            all.push_str(&String::from_utf8_lossy(&ev.unwrap()));
        }
        assert!(all.contains("\"type\":\"tool_use\""), "{all}");
        assert!(all.contains("\"stop_reason\":\"tool_use\""), "{all}");
    }

    #[tokio::test]
    async fn gemini_stream_text_becomes_anthropic_message() {
        use super::{feed_gemini_event, GeminiFeedOutcome};
        use llmux_core::proxy::anthropic_openai::OpenAISseConverter;
        use std::time::Instant;

        let (tx, mut rx) = tokio::sync::mpsc::channel(32);
        let mut conv = OpenAISseConverter::new("gemini-4-hydrogen");
        let mut saw_tool = false;
        let mut ttft = None;
        let start = Instant::now();
        for payload in [
            json!({"response": {"candidates": [{"content": {"parts": [{"text": "hel"}]}}]}}),
            json!({"response": {"candidates": [{"finishReason": "STOP", "content": {"parts": [{"text": "lo"}]}}]}}),
        ] {
            let outcome = feed_gemini_event(
                &payload.to_string(),
                &mut conv,
                "gemini-4-hydrogen",
                &mut saw_tool,
                &tx,
                None,
                &mut ttft,
                start,
            )
            .await;
            assert!(matches!(
                outcome,
                GeminiFeedOutcome::Continue | GeminiFeedOutcome::Done
            ));
        }
        for out in conv.finish() {
            tx.send(Ok(bytes::Bytes::from(out))).await.unwrap();
        }
        drop(tx);
        let mut all = String::new();
        while let Some(ev) = rx.recv().await {
            all.push_str(&String::from_utf8_lossy(&ev.unwrap()));
        }
        assert!(all.contains("\"text\":\"hel\"") && all.contains("\"text\":\"lo\""), "{all}");
        assert!(all.contains("\"stop_reason\":\"end_turn\""), "{all}");
    }
}

/// 非流式响应：把 usage 里的 prompt 侧数字换成本地估算，`output_tokens` 保留上游值。
/// Anthropic 语义里 `input + cache_read + cache_creation` 才是整条 prompt 的大小，
/// 所以缓存拆分一并归零 —— 上游那份拆分本身是假的，留着只会继续把总量抬上去。
pub(crate) fn apply_estimated_usage(data: &mut Value, prompt_tokens: i64) {
    let Some(usage) = data.get("usage").filter(|u| u.is_object()) else { return };
    if usage.get("input_tokens").is_none() && usage.get("cache_read_input_tokens").is_none() {
        return; // 不是 Anthropic 形状的 usage，不动
    }
    let output_tokens = usage.get("output_tokens").and_then(Value::as_i64).unwrap_or(0);
    data["usage"] = serde_json::json!({
        "input_tokens": prompt_tokens,
        "output_tokens": output_tokens,
        "cache_read_input_tokens": 0,
        "cache_creation_input_tokens": 0,
    });
}

/// 流式 passthrough 的 usage 改写器。
///
/// 只重写带 usage 的事件（`message_start` / `message_delta`），其余字节原样
/// 送出；不完整的事件一直攒到分隔符到达，chunk 边界落在事件中间也不会发出
/// 半截 JSON。
struct UsageOverrideStream {
    pending: Vec<u8>,
    prompt_tokens: i64,
}

impl UsageOverrideStream {
    fn new(prompt_tokens: i64) -> Self {
        Self { pending: Vec::new(), prompt_tokens }
    }

    fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.pending.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(end) = sse_event_boundary(&self.pending) {
            let event: Vec<u8> = self.pending.drain(..end).collect();
            out.extend_from_slice(&rewrite_usage_event(&event, self.prompt_tokens));
        }
        out
    }

    /// 上游结束时仍未闭合的尾巴：原样送出（不是合法 SSE 的话客户端自己会忽略，
    /// 但我们不能替它吞掉字节）。
    fn finish(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending)
    }
}

// Observe complete SSE frames without buffering generated text or inspecting the log capture.
#[derive(Default)]
struct MessageEnd {
    line: Vec<u8>,
    oversized: bool,
    pending_stop: bool,
    stopped: bool,
    failed: bool,
}

impl MessageEnd {
    fn push(&mut self, chunk: &[u8]) {
        for part in chunk.split_inclusive(|b| *b == b'\n') {
            // Only terminal control frames matter here. Skip oversized data lines.
            self.oversized |= self.line.len() + part.len() > 8192;
            if !self.oversized { self.line.extend_from_slice(part); }
            if !part.ends_with(b"\n") { continue; }
            if !self.oversized { self.observe_line(); }
            self.line.clear();
            self.oversized = false;
        }
    }

    fn observe_line(&mut self) {
        if self.line == b"\n" || self.line == b"\r\n" {
            self.stopped |= std::mem::take(&mut self.pending_stop);
            return;
        }
        let Some(data) = self.line.strip_prefix(b"data:") else { return };
        if !data.windows(12).any(|w| w == b"message_stop") && !data.windows(5).any(|w| w == b"error") { return; }
        if let Ok(event) = serde_json::from_slice::<Value>(data) {
            self.pending_stop |= event["type"] == "message_stop";
            self.failed |= event["type"] == "error";
        }
    }
}

/// 返回事件分隔符之后的下标（`\n\n` 或 `\r\n\r\n`）。
fn sse_event_boundary(buf: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i < buf.len() {
        if i + 1 < buf.len() && buf[i] == b'\n' && buf[i + 1] == b'\n' {
            return Some(i + 2);
        }
        if i + 4 <= buf.len() && &buf[i..i + 4] == b"\r\n\r\n" {
            return Some(i + 4);
        }
        i += 1;
    }
    None
}

/// 转换器吐出的每个事件都是完整 SSE 帧，逐帧改写 usage 即可；不是 Anthropic
/// 形状的帧原样返回（见 [`rewrite_usage_event`]）。
/// OpenAI/Responses SSE event that explicitly reports an upstream failure.
/// Covered here instead of relying only on converter state so aggregate
/// streaming never treats a later `[DONE]` as success after an error frame.
fn openai_sse_event_failed(parsed: &Value) -> bool {
    if matches!(
        parsed.get("type").and_then(Value::as_str),
        Some("error" | "response.failed" | "response.error")
    ) {
        return true;
    }
    if parsed.get("error").is_some_and(|e| !e.is_null()) {
        return true;
    }
    parsed
        .pointer("/response/status")
        .and_then(Value::as_str)
        == Some("failed")
}

fn outbound_event(ev: String, prompt_tokens: Option<i64>) -> Bytes {
    match prompt_tokens {
        Some(tokens) => Bytes::from(rewrite_usage_event(ev.as_bytes(), tokens)),
        None => Bytes::from(ev),
    }
}

fn rewrite_usage_event(event: &[u8], prompt_tokens: i64) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(event) else { return event.to_vec() };
    let mut event_line: Option<String> = None;
    let mut data: Option<(usize, String)> = None;
    let mut data_lines = 0usize;
    for (index, raw) in text.split('\n').enumerate() {
        let line = raw.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("event:") {
            event_line = Some(format!("event:{rest}"));
        } else if let Some(rest) = line.strip_prefix("data:") {
            data_lines += 1;
            data = Some((index, rest.trim_start().to_string()));
        }
    }
    // 一个事件里多条 data 行不是 Anthropic 的写法；遇到就整体放行，不猜。
    let Some((_, payload)) = data.filter(|_| data_lines == 1) else { return event.to_vec() };
    let Ok(mut value) = serde_json::from_str::<Value>(&payload) else { return event.to_vec() };

    let kind = value["type"].as_str().unwrap_or_default();
    let usage = match kind {
        "message_start" => value.get_mut("message").and_then(|m| m.get_mut("usage")),
        "message_delta" => value.get_mut("usage"),
        _ => None,
    };
    let Some(usage) = usage.filter(|u| u.is_object()) else { return event.to_vec() };
    let has_prompt_side = ["input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"]
        .iter()
        .any(|key| usage.get(*key).is_some());
    if !has_prompt_side {
        return event.to_vec(); // 只有 output_tokens 的增量事件，没什么可改
    }
    let output_tokens = usage.get("output_tokens").cloned().unwrap_or(Value::from(0));
    *usage = serde_json::json!({
        "input_tokens": prompt_tokens,
        "output_tokens": output_tokens,
        "cache_read_input_tokens": 0,
        "cache_creation_input_tokens": 0,
    });

    let mut rebuilt = String::new();
    if let Some(line) = event_line {
        rebuilt.push_str(&line);
        rebuilt.push('\n');
    }
    rebuilt.push_str("data: ");
    rebuilt.push_str(&value.to_string());
    rebuilt.push_str("\n\n");
    rebuilt.into_bytes()
}

/// Streaming passthrough for Anthropic responses. Bytes are forwarded as-is;
/// usage is extracted from the buffered stream at EOF (message_start carries
/// the cache breakdown, message_delta the output) and logged with real values.
///
/// `usage_override` 是「这个上游的 usage 不可信」时（见
/// [`llmux_core::usage_estimate`]）要下发给客户端的 prompt token 数：
/// 流里带 usage 的事件会被改写成它，其余字节原样转发。**落库日志仍用上游原值**
/// —— 那是上游实际计费口径，改它就等于篡改账单。
pub(crate) async fn anthropic_streaming_passthrough(
    response: reqwest::Response,
    model: &str,
    account: &adapters::Account,
    pool: sqlx::SqlitePool,
    provider_id: &str,
    start: Instant,
    request_body: Option<String>,
    usage_override: Option<i64>,
    tracker: Option<super::openai::AggregateStreamTracker>,
) -> Response {
    let model = model.to_string();
    let account = account.clone();
    let provider_id = provider_id.to_string();

    tracing::info!(
        "⚡ streaming {} → {}",
        account.alias,
        model,
    );

    let (tx, rx) = mpsc::channel::<Result<Bytes, axum::Error>>(64);
    let client_ip = crate::routes::v1::helpers::current_client_ip();
    // 同 client_ip：流式跑在 tokio::spawn 里，task-local 传不进来，必须在此捕获。
    let api_key_id = super::helpers::current_api_key_id();
    let attribution = UsageAttribution::current();

    tokio::spawn(async move {
        // 有界头尾缓冲：见 helpers::StreamCapture（p99 上游流 615KB，全量缓冲
        // 是 RSS 386MiB 的主因）。头部给详情页，尾部保住结束符与最终 usage。
        let mut received = crate::routes::v1::helpers::StreamCapture::new(131072);
        let mut sse = response.bytes_stream();
        let mut ttft_ms: Option<i64> = None;
        let mut rewriter = usage_override.map(UsageOverrideStream::new);
        let mut end = MessageEnd::default();
        let mut cancelled = false;
        loop {
            let chunk = tokio::select! {
                _ = tx.closed() => { cancelled = true; break; }
                next_chunk = sse.next() => match next_chunk { Some(chunk) => chunk, None => break },
            };
            let chunk = match chunk {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("[stream:{model}] upstream stream read error: {e}");
                    break;
                }
            };
            end.push(&chunk);
            received.push(&chunk);
            let outbound: Bytes = match rewriter.as_mut() {
                Some(rw) => Bytes::from(rw.push(&chunk)),
                None => chunk,
            };
            if outbound.is_empty() {
                continue; // 事件还没收完，等下一个 chunk 再发
            }
            let sent = tx.send(Ok(outbound)).await.is_ok();
            if sent && ttft_ms.is_none() {
                ttft_ms = Some(start.elapsed().as_millis() as i64);
            }
            if !sent {
                cancelled = true;
                break;
            }
        }
        if let Some(rw) = rewriter.as_mut() {
            let tail = rw.finish();
            if !tail.is_empty() {
                cancelled |= tx.send(Ok(Bytes::from(tail))).await.is_err();
            }
        }

        let latency_ms = start.elapsed().as_millis() as i64;
        let resp_body = received.to_body_string().unwrap_or_default();
        // 头尾视图落文件日志（DB 里另有 smart_truncate_body 的二次封顶）
        // —— 同 anthropic_to_openai_streaming。
        if tracing::enabled!(tracing::Level::TRACE) || std::env::var("LLMUX_BODY_DUMP").as_deref() == Ok("1") {
            if let Some(rb) = &request_body {
                tracing::info!(
                    "[stream:{model}] full request body ({} bytes, account={}): {}",
                    rb.len(),
                    account.alias,
                    rb
                );
            }
            tracing::info!(
                "[stream:{model}] full upstream body ({} bytes, account={}): {}",
                received.len(),
                account.alias,
                resp_body
            );
        }
        let usage = extract_anthropic_usage_from_sse(&resp_body);
        let done = end.stopped && !end.failed && !cancelled;
        let outcome = if cancelled {
            super::openai::StreamOutcome::Cancelled
        } else if end.failed {
            super::openai::StreamOutcome::Failed
        } else if done {
            super::openai::StreamOutcome::Completed
        } else if tx.is_closed() {
            super::openai::StreamOutcome::Cancelled
        } else {
            super::openai::StreamOutcome::Truncated
        };
        super::openai::report_stream_outcome(tracker.as_ref(), outcome).await;
        spawn_log_usage_ip(
            pool.clone(),
            account.clone(),
            model.clone(),
            provider_id.clone(),
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_read_input_tokens,
            usage.cache_creation_input_tokens,
            latency_ms,
            done,
            if cancelled {
                Some("client_cancelled".to_string())
            } else if end.failed {
                Some("upstream error event".to_string())
            } else if done {
                None
            } else {
                Some("upstream stream ended without message_stop".to_string())
            },
            request_body,
            Some(resp_body),
            ttft_ms, true, client_ip, api_key_id, attribution.clone()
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

/// Streaming Anthropic→OpenAI conversion. Reads OpenAI SSE chunks from the
/// upstream, translates them to Anthropic SSE events via `OpenAISseConverter`,
/// and forwards them to the client. Real usage is captured from the
/// `include_usage` tail chunk (when the provider emits one) and logged.
pub(crate) async fn anthropic_to_openai_streaming(
    response: reqwest::Response,
    model: &str,
    account: &adapters::Account,
    pool: sqlx::SqlitePool,
    provider_id: &str,
    start: Instant,
    request_body: Option<String>,
    usage_override: Option<i64>,
    tracker: Option<super::openai::AggregateStreamTracker>,
) -> Response {
    let model = model.to_string();
    let account = account.clone();
    let provider_id = provider_id.to_string();

    let (tx, rx) = mpsc::channel::<Result<Bytes, axum::Error>>(64);
    let mut converter = OpenAISseConverter::new(&model);
    let client_ip = crate::routes::v1::helpers::current_client_ip();
    // 同 client_ip：流式跑在 tokio::spawn 里，task-local 传不进来，必须在此捕获。
    let api_key_id = crate::routes::v1::helpers::current_api_key_id();
    let attribution = UsageAttribution::current();

    tokio::spawn(async move {
        let mut buffer: Vec<u8> = Vec::with_capacity(4096);
        // 有界头尾缓冲：见 helpers::StreamCapture（p99 上游流 615KB，全量缓冲
        // 是 RSS 386MiB 的主因）。头部给详情页，尾部保住结束符与最终 usage。
        let mut received = crate::routes::v1::helpers::StreamCapture::new(131072);
        let mut sse = response.bytes_stream();
        let mut done = false;
        let mut failed = false;
        let mut chunks_received: u64 = 0;
        let mut ttft_ms: Option<i64> = None;

        tracing::debug!("[stream:{model}] upstream stream started");
        while !done {
            let chunk = tokio::select! {
                chunk = sse.next() => chunk,
                _ = tx.closed() => {
                    super::openai::report_stream_outcome(tracker.as_ref(), super::openai::StreamOutcome::Cancelled).await;
                    return;
                }
            };
            let chunk = match chunk {
                Some(Ok(c)) => c,
                Some(Err(e)) => {
                    tracing::warn!("[stream:{model}] upstream stream read error: {e}");
                    break;
                }
                None => {
                    tracing::debug!("[stream:{model}] upstream EOF after {chunks_received} chunks, buffer={} bytes", buffer.len());
                    break;
                }
            };
            chunks_received += 1;
            buffer.extend_from_slice(&chunk);
            received.push(&chunk);

            for event_text in parse_sse_chunks(&mut buffer, 0) {
                let Some(payload) = sse_data_payload(&event_text) else {
                    continue;
                };
                if payload.trim() == "[DONE]" {
                    tracing::debug!("[stream:{model}] received [DONE] in main loop");
                    done = true;
                    break;
                }
                let Ok(parsed) = serde_json::from_str::<Value>(payload) else {
                    continue;
                };
                if openai_sse_event_failed(&parsed) {
                    failed = true;
                }
                for ev in converter.feed(&parsed) {
                    let sent = tx.send(Ok(outbound_event(ev, usage_override))).await.is_ok();
                    if sent && ttft_ms.is_none() {
                        ttft_ms = Some(start.elapsed().as_millis() as i64);
                    }
                    if !sent {
                        super::openai::report_stream_outcome(tracker.as_ref(), super::openai::StreamOutcome::Cancelled).await;
                        return;
                    }
                }
            }

            if done {
                break;
            }
        }

        // Drain any complete SSE events still buffered (e.g. more than one read
        // worth arrived, or `[DONE]` trailed content in the same TCP read). Every
        // frame here may carry a tool_use arg delta / finish_reason — dropping it
        // would truncate the assistant turn right before a tool call.
        loop {
            let events = parse_sse_chunks(&mut buffer, 0);
            if events.is_empty() {
                break;
            }
            for event_text in events {
                let Some(payload) = sse_data_payload(&event_text) else {
                    continue;
                };
                if payload.trim() == "[DONE]" {
                    done = true;
                    continue;
                }
                let Ok(parsed) = serde_json::from_str::<Value>(payload) else {
                    continue;
                };
                if openai_sse_event_failed(&parsed) {
                    failed = true;
                }
                for ev in converter.feed(&parsed) {
                    let sent = tx.send(Ok(outbound_event(ev, usage_override))).await.is_ok();
                    if sent && ttft_ms.is_none() {
                        ttft_ms = Some(start.elapsed().as_millis() as i64);
                    }
                    if !sent {
                        super::openai::report_stream_outcome(tracker.as_ref(), super::openai::StreamOutcome::Cancelled).await;
                        return;
                    }
                }
            }
            if done {
                break;
            }
        }

        // Handle one trailing partial event that lacked a blank-line terminator.
        if !buffer.is_empty() {
            tracing::debug!("[stream:{model}] partial event handler: {} bytes remaining", buffer.len());
            let text = String::from_utf8_lossy(&buffer).to_string();
            if let Some(payload) = sse_data_payload(&text) {
                if payload.trim() != "[DONE]" {
                    if let Ok(parsed) = serde_json::from_str::<Value>(payload) {
                        if openai_sse_event_failed(&parsed) {
                            failed = true;
                        }
                        for ev in converter.feed(&parsed) {
                            let sent = tx.send(Ok(outbound_event(ev, usage_override))).await.is_ok();
                            if sent && ttft_ms.is_none() {
                                ttft_ms = Some(start.elapsed().as_millis() as i64);
                            }
                            if !sent {
                                super::openai::report_stream_outcome(tracker.as_ref(), super::openai::StreamOutcome::Cancelled).await;
                                return;
                            }
                        }
                    }
                }
            }
        }

        for ev in converter.finish() {
            // terminal frame (finish_reason / [DONE]) — not counted as TTFT
            if tx.send(Ok(outbound_event(ev, usage_override))).await.is_err() {
                tracing::debug!("[stream:{model}] client gone during finish send");
                super::openai::report_stream_outcome(tracker.as_ref(), super::openai::StreamOutcome::Cancelled).await;
                return;
            }
        }

        tracing::debug!("[stream:{model}] stream complete: done={done}, chunks={chunks_received}, buffer_remaining={}", buffer.len());
        // 把**完整**上游流落进文件日志。DB 里的 response_body 是截断视图
        // （成功仅 16KB，且历史上还砍过中段），排查 tool_call 缺 id/name 这类问题
        // 必须看得到 tool_call 的开场块——它常落在 DB 存不到的中段。
        // 受 RUST_LOG 控制：TRACE 才打（2026-10-05 前挂在 DEBUG，一天能烧掉
        // 130MB+），日常 `llmux=info` 关闭，排查时临时设 `llmux=trace`。
        if tracing::enabled!(tracing::Level::TRACE) || std::env::var("LLMUX_BODY_DUMP").as_deref() == Ok("1") {
            if let Some(rb) = &request_body {
                tracing::info!(
                    "[stream:{model}] full request body ({} bytes, account={}): {}",
                    rb.len(),
                    account.alias,
                    rb
                );
            }
            tracing::info!(
                "[stream:{model}] full upstream body ({} bytes, account={}): {}",
                received.len(),
                account.alias,
                &received.to_body_string().unwrap_or_default()
            );
        }
        let (input_tokens, output_tokens, cache_read, cache_create) = converter.usage_tokens();
        // Truncation = the stream never finished. Empty response = it finished
        // but emitted no text, no thinking and no tool call.
        //
        // Both are read off the payload, not inferred from token counts: a
        // tool-call-only or thinking-only turn legitimately reports zero
        // completion tokens, and an empty upstream response spans more than
        // four chunks once keep-alives are counted. The old
        // `output_tokens == 0 && chunks_received <= 4` proxy was wrong in both
        // directions — same fix and same rationale as `openai.rs`.
        let empty_content = done && !converter.produced_output();
        let raw_truncated = !done || failed;
        let truncated = raw_truncated || empty_content;
        if failed {
            super::openai::report_stream_outcome(tracker.as_ref(), super::openai::StreamOutcome::Failed).await;
        } else if !truncated {
            super::openai::report_stream_outcome(tracker.as_ref(), super::openai::StreamOutcome::Completed).await;
        } else if tx.is_closed() {
            super::openai::report_stream_outcome(tracker.as_ref(), super::openai::StreamOutcome::Cancelled).await;
        } else {
            super::openai::report_stream_outcome(tracker.as_ref(), super::openai::StreamOutcome::Truncated).await;
        }
        let overflow = llmux_core::context::lookup_context_length(&model)
            .is_some_and(|limit| (input_tokens as u64) > limit);
        if truncated {
            tracing::warn!("[stream:{model}] stream truncated: account={} chunks={chunks_received} empty={empty_content} overflow={overflow}", account.alias);
        }
        let latency_ms = start.elapsed().as_millis() as i64;
        spawn_log_usage_ip(
            pool.clone(),
            account.clone(),
            model.clone(),
            provider_id.clone(),
            input_tokens,
            output_tokens,
            cache_read,
            cache_create,
            latency_ms,
            !truncated,
            if truncated {
                Some(format!("truncated: done={done} empty={empty_content} overflow={overflow} chunks={chunks_received}"))
            } else {
                None
            },
            request_body,
            received.to_body_string(),
            ttft_ms, true, client_ip, api_key_id, attribution.clone()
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

pub(crate) async fn responses_to_anthropic_streaming(
    response: reqwest::Response,
    model: &str,
    account: &adapters::Account,
    pool: sqlx::SqlitePool,
    provider_id: &str,
    start: Instant,
    request_body: Option<String>,
    usage_override: Option<i64>,
    tracker: Option<super::openai::AggregateStreamTracker>,
) -> Response {
    let model = model.to_string();
    let account = account.clone();
    let provider_id = provider_id.to_string();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, axum::Error>>(64);
    let client_ip = crate::routes::v1::helpers::current_client_ip();
    // 同 client_ip：流式跑在 tokio::spawn 里，task-local 传不进来，必须在此捕获。
    let api_key_id = crate::routes::v1::helpers::current_api_key_id();
    let attribution = UsageAttribution::current();
    tokio::spawn(async move {
        let mut buffer: Vec<u8> = Vec::with_capacity(4096);
        // 有界头尾缓冲：见 helpers::StreamCapture（p99 上游流 615KB，全量缓冲
        // 是 RSS 386MiB 的主因）。头部给详情页，尾部保住结束符与最终 usage。
        let mut received = crate::routes::v1::helpers::StreamCapture::new(131072);
        let mut conv = llmux_core::proxy::responses::ResponsesToAnthropicConverter::new(&model);
        let mut sse = response.bytes_stream();
        let mut ttft_ms: Option<i64> = None;
        loop {
            let chunk = tokio::select! {
                chunk = sse.next() => chunk,
                _ = tx.closed() => {
                    super::openai::report_stream_outcome(tracker.as_ref(), super::openai::StreamOutcome::Cancelled).await;
                    return;
                }
            };
            let Some(chunk) = chunk else { break; };
            let c = match chunk { Ok(c) => c, Err(_) => break };
            buffer.extend_from_slice(&c);
            received.push(&c);
            for ev in llmux_core::proxy::anthropic_openai::parse_sse_chunks(&mut buffer, 0) {
                for out in conv.feed(&ev) {
                    let sent = tx.send(Ok(outbound_event(out, usage_override))).await.is_ok();
                    if sent && ttft_ms.is_none() { ttft_ms = Some(start.elapsed().as_millis() as i64); }
                    if !sent {
                        super::openai::report_stream_outcome(tracker.as_ref(), super::openai::StreamOutcome::Cancelled).await;
                        return;
                    }
                }
                if conv.is_done() { break; }
            }
            if conv.is_done() { break; }
        }
        // drain buffered events
        if !conv.is_done() {
            for ev in llmux_core::proxy::anthropic_openai::parse_sse_chunks(&mut buffer, 0) {
                for out in conv.feed(&ev) {
                    let sent = tx.send(Ok(outbound_event(out, usage_override))).await.is_ok();
                    if sent && ttft_ms.is_none() { ttft_ms = Some(start.elapsed().as_millis() as i64); }
                    if !sent {
                        super::openai::report_stream_outcome(tracker.as_ref(), super::openai::StreamOutcome::Cancelled).await;
                        return;
                    }
                }
                if conv.is_done() { break; }
            }
        }
        for out in conv.finish() {
            let sent = tx.send(Ok(outbound_event(out, usage_override))).await.is_ok();
            if sent && ttft_ms.is_none() { ttft_ms = Some(start.elapsed().as_millis() as i64); }
            if !sent {
                let outcome = if conv.is_failed() {
                    super::openai::StreamOutcome::Failed
                } else {
                    super::openai::StreamOutcome::Cancelled
                };
                super::openai::report_stream_outcome(tracker.as_ref(), outcome).await;
                return;
            }
        }
        let (input_tokens, output_tokens) = conv.usage_tokens();
        let (cache_read, cache_create) = conv.usage_cache();
        let latency_ms = start.elapsed().as_millis() as i64;
        // 完整流落文件日志（DB 里是截断视图）—— 同 anthropic_to_openai_streaming。
        if tracing::enabled!(tracing::Level::TRACE) || std::env::var("LLMUX_BODY_DUMP").as_deref() == Ok("1") {
            if let Some(rb) = &request_body {
                tracing::info!(
                    "[stream:{model}] full request body ({} bytes, account={}): {}",
                    rb.len(),
                    account.alias,
                    rb
                );
            }
            tracing::info!(
                "[stream:{model}] full upstream body ({} bytes, account={}): {}",
                received.len(),
                account.alias,
                &received.to_body_string().unwrap_or_default()
            );
        }
        let complete = conv.is_done() && !conv.is_failed();
        if complete {
            super::openai::report_stream_outcome(tracker.as_ref(), super::openai::StreamOutcome::Completed).await;
        } else if conv.is_failed() {
            super::openai::report_stream_outcome(tracker.as_ref(), super::openai::StreamOutcome::Failed).await;
        } else if tx.is_closed() {
            super::openai::report_stream_outcome(tracker.as_ref(), super::openai::StreamOutcome::Cancelled).await;
        } else {
            super::openai::report_stream_outcome(tracker.as_ref(), super::openai::StreamOutcome::Truncated).await;
        }
        crate::routes::v1::helpers::spawn_log_usage_ip(pool.clone(), account.clone(), model.clone(), provider_id.clone(), input_tokens, output_tokens, cache_read, cache_create, latency_ms, complete, if complete { None } else if conv.is_failed() { Some("Upstream SSE reported a failure event".to_string()) } else { Some("Responses upstream ended without terminal event".to_string()) }, request_body, received.to_body_string(), ttft_ms, true, client_ip, api_key_id, attribution.clone())
    });
    let body = Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx));
    Response::builder().status(StatusCode::OK).header("content-type", "text/event-stream").header("cache-control", "no-cache").header("connection", "keep-alive").body(body).unwrap().into_response()
}

/// 一条 Gemini SSE 事件喂给 Anthropic 转换器的结果。
enum GeminiFeedOutcome {
    Continue,
    /// 已见到 finishReason；调用方应停止读取并 `finish()`。
    Done,
    UpstreamFailed(String),
    ClientGone,
}

/// 拆 `{response:…}` 外壳 → Chat chunk → Anthropic SSE 事件。
///
/// Gemini 的工具调用和 `finishReason: STOP` 可能分两帧到；先见过 functionCall
/// 之后，后续的 `stop` 要改写成 `tool_calls`，Anthropic 客户端才会回
/// `stop_reason: tool_use` 并继续跑工具。
#[allow(clippy::too_many_arguments)]
async fn feed_gemini_event(
    payload: &str,
    converter: &mut OpenAISseConverter,
    model: &str,
    saw_tool: &mut bool,
    tx: &mpsc::Sender<Result<Bytes, axum::Error>>,
    usage_override: Option<i64>,
    ttft_ms: &mut Option<i64>,
    start: Instant,
) -> GeminiFeedOutcome {
    let payload = payload.trim();
    if payload.is_empty() || payload == "[DONE]" {
        return GeminiFeedOutcome::Continue;
    }
    let Ok(parsed) = serde_json::from_str::<Value>(payload) else {
        return GeminiFeedOutcome::Continue;
    };
    if let Some(reason) = llmux_core::code_assist::failure_reason(&parsed) {
        let out = format!(
            "event: error\ndata: {}\n\n",
            serde_json::json!({
                "type": "error",
                "error": {
                    "type": "api_error",
                    "message": format!("Upstream stream failed: {reason}"),
                }
            })
        );
        if tx.send(Ok(outbound_event(out, usage_override))).await.is_err() {
            return GeminiFeedOutcome::ClientGone;
        }
        return GeminiFeedOutcome::UpstreamFailed(reason);
    }
    let inner = llmux_core::code_assist::unwrap_stream_chunk(&parsed);
    let mut chunks =
        llmux_core::proxy::gemini_openai::gemini_chunk_to_openai(&inner, model);
    *saw_tool |= chunks
        .iter()
        .any(|c| c.pointer("/choices/0/delta/tool_calls").is_some());
    if *saw_tool {
        for c in &mut chunks {
            if c.pointer("/choices/0/finish_reason").and_then(Value::as_str) == Some("stop") {
                c["choices"][0]["finish_reason"] = serde_json::json!("tool_calls");
            }
        }
    }
    let mut terminal = false;
    for chunk in &chunks {
        terminal |= chunk
            .pointer("/choices/0/finish_reason")
            .map(|r| !r.is_null())
            .unwrap_or(false);
        for out in converter.feed(chunk) {
            let sent = tx.send(Ok(outbound_event(out, usage_override))).await.is_ok();
            if sent && ttft_ms.is_none() {
                *ttft_ms = Some(start.elapsed().as_millis() as i64);
            }
            if !sent {
                return GeminiFeedOutcome::ClientGone;
            }
        }
    }
    if terminal {
        GeminiFeedOutcome::Done
    } else {
        GeminiFeedOutcome::Continue
    }
}

/// Gemini Pro 流式响应 → Anthropic SSE。
///
/// 上游是 `streamGenerateContent?alt=sse`，每条 `data:` 是 `{response:{…}}`。
/// 拆壳后转成 Chat chunk，复用 `OpenAISseConverter` 生成 Anthropic 事件与
/// usage —— 与「Chat target」共用同一条回程，不再维护第二套 SSE 语义。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn gemini_to_anthropic_streaming(
    response: reqwest::Response,
    model: &str,
    usage_model: &str,
    account: &adapters::Account,
    pool: sqlx::SqlitePool,
    provider_id: &str,
    start: Instant,
    request_body: Option<String>,
    usage_override: Option<i64>,
    tracker: Option<super::openai::AggregateStreamTracker>,
) -> Response {
    let model = model.to_string();
    let usage_model = usage_model.to_string();
    let account = account.clone();
    let provider_id = provider_id.to_string();
    let (tx, rx) = mpsc::channel::<Result<Bytes, axum::Error>>(64);
    let client_ip = crate::routes::v1::helpers::current_client_ip();
    let api_key_id = crate::routes::v1::helpers::current_api_key_id();
    let attribution = UsageAttribution::current();
    tokio::spawn(async move {
        let mut received = super::helpers::StreamCapture::new(131072);
        let mut sse = response.bytes_stream();
        let mut converter = OpenAISseConverter::new(&model);
        let mut buffer: Vec<u8> = Vec::new();
        let mut ttft_ms: Option<i64> = None;
        let mut saw_tool = false;
        let mut chunks_received = 0usize;
        let mut done = false;
        let mut failed: Option<String> = None;

        while !done {
            let chunk = tokio::select! {
                chunk = sse.next() => chunk,
                _ = tx.closed() => {
                    super::openai::report_stream_outcome(tracker.as_ref(), super::openai::StreamOutcome::Cancelled).await;
                    return;
                }
            };
            let chunk = match chunk {
                Some(Ok(c)) => c,
                Some(Err(e)) => {
                    failed = Some(format!("Upstream stream read error: {e}"));
                    break;
                }
                None => break,
            };
            received.push(&chunk);
            buffer.extend_from_slice(&chunk);
            for event_text in parse_sse_chunks(&mut buffer, 0) {
                let Some(payload) = sse_data_payload(&event_text) else {
                    continue;
                };
                chunks_received += 1;
                match feed_gemini_event(
                    payload,
                    &mut converter,
                    &model,
                    &mut saw_tool,
                    &tx,
                    usage_override,
                    &mut ttft_ms,
                    start,
                )
                .await
                {
                    GeminiFeedOutcome::Continue => {}
                    GeminiFeedOutcome::Done => {
                        done = true;
                        break;
                    }
                    GeminiFeedOutcome::UpstreamFailed(reason) => {
                        failed = Some(reason);
                        done = true;
                        break;
                    }
                    GeminiFeedOutcome::ClientGone => {
                        super::openai::report_stream_outcome(tracker.as_ref(), super::openai::StreamOutcome::Cancelled).await;
                        return;
                    }
                }
            }
        }

        // 最后一帧可能没有空行结尾。
        if !done && !buffer.is_empty() {
            let text = String::from_utf8_lossy(&buffer).to_string();
            if let Some(payload) = sse_data_payload(&text) {
                chunks_received += 1;
                match feed_gemini_event(
                    payload,
                    &mut converter,
                    &model,
                    &mut saw_tool,
                    &tx,
                    usage_override,
                    &mut ttft_ms,
                    start,
                )
                .await
                {
                    GeminiFeedOutcome::Continue => {}
                    GeminiFeedOutcome::Done => done = true,
                    GeminiFeedOutcome::UpstreamFailed(reason) => failed = Some(reason),
                    GeminiFeedOutcome::ClientGone => {
                        super::openai::report_stream_outcome(tracker.as_ref(), super::openai::StreamOutcome::Cancelled).await;
                        return;
                    }
                }
            }
        }

        // 工具调用之后上游没给 finishReason 时补一个，否则 message_delta 会报
        // `end_turn`，客户端不跑工具。
        if failed.is_none() && saw_tool && !done {
            let synthetic = serde_json::json!({
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }]
            });
            for out in converter.feed(&synthetic) {
                let sent = tx.send(Ok(outbound_event(out, usage_override))).await.is_ok();
                if sent && ttft_ms.is_none() {
                    ttft_ms = Some(start.elapsed().as_millis() as i64);
                }
                if !sent {
                    super::openai::report_stream_outcome(tracker.as_ref(), super::openai::StreamOutcome::Cancelled).await;
                    return;
                }
            }
        }
        for out in converter.finish() {
            let sent = tx.send(Ok(outbound_event(out, usage_override))).await.is_ok();
            if sent && ttft_ms.is_none() {
                ttft_ms = Some(start.elapsed().as_millis() as i64);
            }
            if !sent {
                let outcome = if failed.is_some() {
                    super::openai::StreamOutcome::Failed
                } else {
                    super::openai::StreamOutcome::Cancelled
                };
                super::openai::report_stream_outcome(tracker.as_ref(), outcome).await;
                return;
            }
        }

        let (input_tokens, output_tokens, cache_read, cache_create) = converter.usage_tokens();
        let latency_ms = start.elapsed().as_millis() as i64;
        if tracing::enabled!(tracing::Level::TRACE)
            || std::env::var("LLMUX_BODY_DUMP").as_deref() == Ok("1")
        {
            if let Some(rb) = &request_body {
                tracing::info!(
                    "[stream:{model}] full request body ({} bytes, account={}): {}",
                    rb.len(),
                    account.alias,
                    rb
                );
            }
            tracing::info!(
                "[stream:{model}] full upstream body ({} bytes, account={}): {}",
                received.len(),
                account.alias,
                &received.to_body_string().unwrap_or_default()
            );
        }
        let empty_content = done && !converter.produced_output();
        let complete = done && failed.is_none() && !empty_content;
        if failed.is_some() {
            super::openai::report_stream_outcome(tracker.as_ref(), super::openai::StreamOutcome::Failed).await;
        } else if complete {
            super::openai::report_stream_outcome(tracker.as_ref(), super::openai::StreamOutcome::Completed).await;
        } else if tx.is_closed() {
            super::openai::report_stream_outcome(tracker.as_ref(), super::openai::StreamOutcome::Cancelled).await;
        } else {
            super::openai::report_stream_outcome(tracker.as_ref(), super::openai::StreamOutcome::Truncated).await;
        }
        let error_message = if let Some(reason) = &failed {
            Some(format!("upstream failed: {reason}"))
        } else if !complete {
            Some(format!(
                "truncated: done={done} empty={empty_content} chunks={chunks_received}"
            ))
        } else {
            None
        };
        spawn_log_usage_ip(
            pool.clone(),
            account.clone(),
            usage_model,
            provider_id,
            input_tokens,
            output_tokens,
            cache_read,
            cache_create,
            latency_ms,
            complete,
            error_message,
            request_body,
            received.to_body_string(),
            ttft_ms,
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
