use super::*;

pub(crate) async fn dispatch_with_conversion(
    ingress: Protocol,
    state: AppState,
    _auth: AuthContext,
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
    let mut attempts = Attempts::new();
    let mut attempted_account = None;

    // Load accounts.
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

    if !patched["previous_response_id"].is_null() && ordered_accounts.len() != 1 {
        return middleware::send_error("Ambiguous previous_response_id binding", "invalid_request_error", StatusCode::BAD_REQUEST, is_anthropic);
    }
    'candidate: for account in &ordered_accounts {
        if llmux_core::adapters::retired_model(account, &model_name) {
            last_error = Some("This account or model is retired".into());
            continue;
        }
        let usage_override = prompt_estimate.filter(|_| state.usage_estimate_enabled(account.id));
        // 配额/限流冷却中的账户跳过。裸模型名走的就是这条路径 —— Ling
        // 每日 100 次配额耗尽后，不跳的话每次请求都原样吃一个 429。
        if crate::routes::v1::helpers::rate_limit_suspended(&state.pool, account.id, &model_name).await {
            tracing::debug!("⏸️  跳过 {} | 账户 {}：冷却中", model_name, account.alias);
            crate::routes::v1::helpers::note_skip_reason(&mut last_error, format!("Account {} rate limited, cooling down", account.alias));
            cooled_skips += 1;
            continue;
        }
        let add_bp = state.cache_breakpoint_ok(&account.provider_id);
        let effective_model = attempt::effective_model(account, &model_name, &patched);
        let mut patched = patched.clone();
        patched["model"] = Value::String(effective_model.clone());
        let targets = attempts.targets(ingress, account, &effective_model, &custom_tools, &patched);
        for target in targets {
            let observed_at = Instant::now();
            attempts.capacity = false;
            let (forward_body, back) = match forward_and_back(ingress, target, &patched, &effective_model, add_bp) {
                Ok(pair) => pair,
                Err(e) => {
                    last_error = Some(format!("Request conversion failed: {e}"));
                    continue;
                }
            };

            let mut owned = match refresh_for_dispatch(&state, account).await {
                Ok(fresh) => fresh.unwrap_or_else(|| (*account).clone()),
                Err(error) => { last_error = Some(error); failed_candidates += 1; continue 'candidate; }
            };
            let account = &mut owned;
            let gemini_upstream = adapters::is_gemini_pro(account);
            let upstream = attempt::Upstream { state: &state, target, body: &forward_body,
                model: &model_name, streaming, beta: &anthropic_beta, timeout: res.first_byte_timeout_secs };
            let mut provider_request = match upstream.build(&account).await {
                Ok(req) => req,
                Err(e) => {
                    last_error = Some(format!("Gemini Pro request build failed: {e}"));
                    failed_candidates += 1;
                    continue 'candidate;
                }
            };
            tracing::info!("⚡ {} → {} [ingress={:?} target={:?}]", account.alias, model_name, ingress, target);
            upstream.notify_dispatch(account, &provider_request, dispatch_tag.clone());
            attempted_account = Some(account.id);
            note_protocol_attempt(ingress, target, &effective_model, observed_at);
            let outcome = match upstream.send(account, &mut provider_request, None, &mut attempts).await {
                Err(GatedExecError::Refresh) => {
                    last_error = Some("Upstream authentication refresh or rebuild failed".into());
                    failed_candidates += 1;
                    continue 'candidate;
                }
                Ok(r) => r,
                Err(GatedExecError::Timeout) => unreachable!("ungated execution cannot time out at the gate"),
                Err(GatedExecError::Error(e)) => {
                        tracing::error!("Account {} request failed: {e}", account.id);
                        last_error = Some(format!("Provider request failed: {e}"));
                        if account.id == preferred_id { let mut r = state.dispatch_router.lock().unwrap(); r.record_result(&dispatch_key, &dispatch_meta, None, false); }
                        failed_candidates += 1;
                        if !definitely_not_connected(&e) { break 'candidate; }
                        continue 'candidate;
                }
            };
            let account = &*account;
            let response = match outcome {
                attempt::Outcome::Success(response) => response,
                attempt::Outcome::UnsupportedProtocol => {
                    llmux_core::protocol::observe_protocol(account, &effective_model, target, false, observed_at);
                    last_error = Some(format!("Upstream rejected {target:?} for {}", effective_model));
                    continue;
                }
                attempt::Outcome::NoVision => {
                    last_error = Some(crate::routes::v1::media::NO_VISION.into());
                    failed_candidates += 1;
                    continue 'candidate;
                }
                attempt::Outcome::Rejected(status, error_body, _, rejection) => {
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
                    last_error = Some(format!("Provider returned {status}: {error_body}"));
                    last_status = Some(status.as_u16());
                    if rejection == Rejection::Candidate {
                        // 429 → 记冷却，见 anthropic.rs 同处注释。
                        crate::routes::v1::helpers::note_upstream_throttle(&state.pool, account.id, &model_name, &error_body).await;
                        if account.id == preferred_id { let mut r = state.dispatch_router.lock().unwrap(); r.record_result(&dispatch_key, &dispatch_meta, None, false); }
                        failed_candidates += 1;
                        continue 'candidate;
                    }
                    let latency_ms = start.elapsed().as_millis() as i64;
                    spawn_log_usage(state.pool.clone(), (*account).clone(), provider_request.logged_model(&effective_model).to_string(), res.provider_id.clone(), attempts.usage.0, attempts.usage.1, attempts.usage.2, attempts.usage.3, latency_ms, false, last_error.clone(), Some(latency_ms), streaming, UsageAttribution::current());
                    send_tui_request(&state.tui_tx, normalized_uri.path(), status.as_u16(), start, &model_name);
                    if let Ok(v) = serde_json::from_str::<Value>(&error_body) { return (status, Json(v)).into_response(); }
                    return (status, error_body).into_response();
                }

            };
            let status = response.status();
            if streaming {
                provider_request.effort.record_success();
                if gemini_upstream || !matches!(back, Back::Passthrough) {
                    state.dispatch_router.lock().unwrap().record_result(&dispatch_key, &dispatch_meta, Some(account.id), true);
                    send_tui_request(&state.tui_tx, normalized_uri.path(), 200, start, &model_name);
                }
                return stream_reply(response.into(), StreamReply {
                    back, messages: is_anthropic, model: &model_name, account,
                    pool: state.pool.clone(), start, usage_override,
                    body: if gemini_upstream { &provider_request.body } else { &forward_body },
                    gemini_model: gemini_upstream.then(|| provider_request.logged_model(&effective_model)),
                    custom_tools: &custom_tools, tracker: None,
                }).await;
            }
            let (mut payload, pt, ct, cr, cc) = match nonstream_reply(response, account, &provider_request.body,
                target, observed_at, &mut attempts, back, gemini_upstream, &effective_model, &custom_tools).await {
                Ok(reply) => reply,
                Err(reason) => {
                    last_error = Some(reason);
                    last_status = Some(status.as_u16());
                    if account.id == preferred_id {
                        state.dispatch_router.lock().unwrap().record_result(&dispatch_key, &dispatch_meta, None, false);
                    }
                    failed_candidates += 1;
                    if !attempts.capacity { break 'candidate; }
                    continue 'candidate;
                }
            };
            provider_request.effort.record_success();
            let latency = start.elapsed().as_millis() as i64;
            let (logged_model, provider) = if gemini_upstream {
                (provider_request.logged_model(&effective_model).to_string(), account.provider_id.clone())
            } else { (effective_model.clone(), res.provider_id.clone()) };
            spawn_log_usage(state.pool.clone(), (*account).clone(), logged_model, provider,
                pt, ct, cr, cc, latency, true, None, Some(latency), false, UsageAttribution::current());
            state.dispatch_router.lock().unwrap().record_result(&dispatch_key, &dispatch_meta, Some(account.id), true);
            send_tui_request(&state.tui_tx, normalized_uri.path(), 200, start, &model_name);
            if let (Some(tokens), true) = (usage_override, is_anthropic) {
                crate::routes::v1::anthropic::apply_estimated_usage(&mut payload, tokens);
            }
            return Json(payload).into_response();
        }
        failed_candidates += 1;
        last_error.get_or_insert_with(|| "No compatible upstream protocol".to_owned());
    }
    if let (None, Some(reason)) = (attempted_account, attempts.incompatible) {
        return middleware::send_error(reason, "invalid_request_error", StatusCode::BAD_REQUEST, is_anthropic);
    }
    { let mut r = state.dispatch_router.lock().unwrap(); r.record_result(&dispatch_key, &dispatch_meta, None, false); }
    let error_msg = last_error.clone().unwrap_or_else(|| "All accounts exhausted".to_string());
    // 耗尽也要落库 —— 之前这条路径不记，前端失败率面板完全看不到这些 502。
    if let Some(account) = ordered_accounts.iter().find(|a| Some(a.id) == attempted_account).or_else(|| ordered_accounts.first()) {
        let latency_ms = start.elapsed().as_millis() as i64;
        spawn_log_usage(state.pool.clone(), (*account).clone(), model_name.clone(), res.provider_id.clone(), attempts.usage.0, attempts.usage.1, attempts.usage.2, attempts.usage.3, latency_ms, false, Some(error_msg.clone()), Some(latency_ms), streaming, UsageAttribution::current());
    }
    let exhausted_status = crate::routes::v1::helpers::exhausted_status(
        cooled_skips,
        cooled_skips + failed_candidates,
        last_status,
    );
    send_tui_request(&state.tui_tx, normalized_uri.path(), if exhausted_status == Some(429) { 429 } else { 502 }, start, &model_name);
    // 全部账户都因 429 耗尽（冷却跳过 or 上游回 429）→ 回 429 + Retry-After，
    // 让调用方退避。502 对它是「网关坏了」，会立刻重试再吃一次 429。
    if exhausted_status == Some(429) {
        return crate::routes::v1::helpers::rate_limited_response(&error_msg, is_anthropic);
    }
    middleware::send_error(&error_msg, "upstream_error", StatusCode::BAD_GATEWAY, is_anthropic)
}
