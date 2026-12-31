use super::*;
use super::first_frame::*;

fn settle_trial_failure(
    state: &AppState,
    account_id: i64,
    model: &str,
    trial: &mut Option<llmux_core::adaptive::TrialToken>,
) {
    if let Some(token) = trial.take() {
        let now = Instant::now();
        state
            .aggregate_router
            .lock()
            .unwrap()
            .adaptive
            .circuit_mut(account_id, model, now)
            .settle_trial(token, false, now);
    }
}

fn release_unused_trial(
    state: &AppState,
    account_id: i64,
    model: &str,
    trial: &mut Option<llmux_core::adaptive::TrialToken>,
) {
    if let Some(token) = trial.take() {
        let now = Instant::now();
        state
            .aggregate_router
            .lock()
            .unwrap()
            .adaptive
            .circuit_mut(account_id, model, now)
            .release_trial(token, now);
    }
}

pub(crate) async fn dispatch_aggregate_with_conversion(
    ingress: Protocol,
    state: AppState,
    _auth: AuthContext,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Value,
    raw_ingress_body: Option<Bytes>,
    agg: llmux_core::aggregate::AggregateResolution,
) -> Response {
    dispatch_aggregate_inner(ingress, state, _auth, uri, headers, body, raw_ingress_body, agg, 0).await
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_aggregate_inner(
    ingress: Protocol,
    state: AppState,
    _auth: AuthContext,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Value,
    raw_ingress_body: Option<Bytes>,
    agg: llmux_core::aggregate::AggregateResolution,
    depth: usize,
) -> Response {
    let normalized_uri = crate::app::normalize_gateway_uri(&uri);
    let is_anthropic = ingress == Protocol::Messages;
    let streaming = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let len = agg.candidates.len();
    let alias = agg.alias.clone();

    if len == 0 {
        return middleware::send_error("Aggregate alias has no candidates", "server_error", StatusCode::INTERNAL_SERVER_ERROR, is_anthropic);
    }
    let anthropic_beta = headers
        .get("anthropic-beta")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let active = agg.active.min(len.saturating_sub(1));
    if depth > 32 {
        return middleware::send_error("Aggregate reference depth exceeded", "server_error", StatusCode::BAD_GATEWAY, is_anthropic);
    }
    let adaptive_enabled = agg.adaptive_split
        && agg.candidates.iter().all(|c| c.account_id > 0 || c.via_aggregate.is_none());
    let mut attempts = Attempts::new();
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
        llmux_core::proxy::responses::chat_tool_contract(&body)
    } else {
        ChatToolContract::default()
    };
    let mut last_error: Option<String> = None;
    let mut last_status: Option<u16> = None;
    // 耗尽成因分类：全因配额冷却 vs 掺了别的原因（见 helpers::exhausted_status）
    let mut cooled_skips = 0usize;
    let mut failed_candidates = 0usize;
    let mut stale_skips = 0usize;
    let mut unavailable_skips = 0usize;
    use llmux_core::smart_route::DispatchStatus;
    let mut last_attempt = None;
    // 推进 3-confirm 的唯一证据形态：这一轮**真的尝试了锚点**（active）且它真的失败了。
    // 被跳过不算证据 —— 冷却 / 装不下 / max_tokens 不合规都是「没试过」，不是「坏了」。
    // 此前只要最终落到下游就推进计数，所以一次 30 分钟的限流休息就能把主候选挤下线。
    let mut anchor_attempted = false;
    // 锁定 = 硬钉：只发锁定的那个候选，失败就如实报错。以前锁只冻结「迁移」，
    // 单次请求失败仍会顺着列表往下故障转移 —— 下游看到的模型照样换来换去，
    // 锁形同虚设（2026-10-31 用户明确要求「失败也不切换」）。
    // 自适应主节点软断路 / 粘性路由 / 溢出切换的完整顺序由 core planner
    // 给出；硬失败 3-confirm 迁移、冷却与 stale 跳过语义保持不变。
    if !body["previous_response_id"].is_null() && agg.candidates.len() != 1 {
        return middleware::send_error("Ambiguous previous_response_id binding", "invalid_request_error", StatusCode::BAD_REQUEST, is_anthropic);
    }
    let analysis = crate::routes::v1::smart_route::analyze_for_ingress(ingress, &headers, &body);
    let strategy = if adaptive_enabled {
        llmux_core::smart_route::RouteStrategy::Adaptive
    } else {
        llmux_core::smart_route::RouteStrategy::Fallback
    };
    let was_degraded = state
        .aggregate_router
        .lock()
        .unwrap()
        .is_degraded(&alias);
    let recovered = was_degraded
        && !state
            .aggregate_router
            .lock()
            .unwrap()
            .is_degraded(&alias);
    let smart_plan = crate::routes::v1::smart_route::evaluate_aggregate(
        &state,
        &alias,
        &agg.candidates,
        strategy,
        active,
        agg.locked,
        recovered,
        ingress,
        &body,
        !custom_tools.custom_names.is_empty(),
        streaming,
        adaptive_enabled,
        analysis,
        crate::routes::v1::smart_route::now_ms(),
    )
    .await;
    let order = smart_plan.order.clone();
    let smart_mode = smart_plan.decision.mode;
    let live_adaptive = smart_mode == llmux_core::smart_route::SmartRouteMode::Live;
    let active_cand = &agg.candidates[active];
    let mut unconsumed_trial = smart_plan.trial;
    if adaptive_enabled {
        tracing::debug!(
            "🧠 [agg:{}] mode={:?} order={:?} planned={:?} reason={}",
            alias,
            smart_mode,
            order,
            smart_plan.planned_target,
            smart_plan.decision.reason.as_str()
        );
    }
    let mut visited = 0;
    'candidate: for (pos, &i) in order.iter().enumerate() {
        visited = pos + 1;
        let cand = &agg.candidates[i];
        // One aggregate reference occupies one slot in the parent. The child
        // owns its active index, lock, adaptive state, and internal fallback loop.
        if cand.account_id == 0 && cand.model.is_empty() && cand.via_aggregate.is_some() {
            let child_name = cand.via_aggregate.as_deref().unwrap_or_default();
            let child_resolution = llmux_core::aggregate::resolve_aggregate_reference(
                &state.pool,
                child_name,
                &llmux_core::aggregate::AggregateRouter::default(),
            ).await;
            match child_resolution {
                Ok(Some(mut child)) => {
                    {
                        let router = state.aggregate_router.lock().unwrap();
                        if router.entries.contains_key(child_name) {
                            child.active = router.get_active(child_name).min(child.candidates.len().saturating_sub(1));
                        }
                        child.locked = child.locked || router.is_locked(child_name);
                    }
                    let response = Box::pin(dispatch_aggregate_inner(
                        ingress,
                        state.clone(),
                        _auth.clone(),
                        uri.clone(),
                        headers.clone(),
                        body.clone(),
                        raw_ingress_body.clone(),
                        child,
                        depth + 1,
                    ))
                    .await;
                    if response.status().is_success() {
                        state.aggregate_router.lock().unwrap().note_candidate_success(&alias, i, len);
                        let switched = state.aggregate_router.lock().unwrap()
                            .record_request_outcome(&alias, i, len, Instant::now(), anchor_attempted);
                        if switched { llmux_core::aggregate::persist_active(&state.pool, &alias, i).await; }
                        return response;
                    }
                    last_status = Some(response.status().as_u16());
                    last_error = Some(format!("Nested aggregate '{child_name}' returned HTTP {}", response.status()));
                    state.aggregate_router.lock().unwrap().note_candidate_failure(&alias, i, len);
                    failed_candidates += 1;
                    continue 'candidate;
                }
                Ok(None) => {
                    last_error = Some(format!("Referenced aggregate alias '{child_name}' no longer exists"));
                    stale_skips += 1;
                    continue 'candidate;
                }
                Err(error) => {
                    last_error = Some(format!("Failed to resolve aggregate '{child_name}': {error}"));
                    unavailable_skips += 1;
                    continue 'candidate;
                }
            }
        }
        // 来源普通别名已被删除 → 配置失效，跳过且不计失败（见 helpers::stale_candidate_reason）。
        if let Some(reason) = crate::routes::v1::helpers::stale_candidate_reason(cand) {
            tracing::debug!("🚫  [agg:{}] 跳过 {} | 账户 {}：{reason}", alias, cand.model, cand.account_id);
            crate::routes::v1::helpers::note_skip_reason(&mut last_error, reason);
            stale_skips += 1;
            continue;
        }
        let mut account = match get_account_by_id(&state.pool, cand.account_id, &state.master_key).await {
            Ok(Some(account)) if !adapters::retired_model(&account, &cand.model) => account,
            result => {
                let reason = match result {
                    Ok(Some(_)) => "retired model",
                    Ok(None) => "not found or inactive, retired or unusable",
                    Err(_) => "account lookup failed",
                };
                crate::routes::v1::helpers::note_skip_reason(&mut last_error, format!("Candidate {i} account {}: {reason}", cand.account_id));
                unavailable_skips += 1;
                continue;
            }
        };
        // 配额/限流冷却中的候选跳过，见 670 行同处注释。
        if crate::routes::v1::helpers::rate_limit_suspended(&state.pool, cand.account_id, &cand.model).await {
            tracing::debug!("⏸️  [agg:{}] 跳过 {} | 账户 {}：冷却中", alias, cand.model, cand.account_id);
            crate::routes::v1::helpers::note_skip_reason(&mut last_error, format!("Candidate {} ({}) rate limited, cooling down", i, cand.model));
            cooled_skips += 1;
            continue;
        }
        match refresh_for_dispatch(&state, &account).await {
            Ok(Some(fresh)) => account = fresh,
            Ok(None) => {}
            Err(error) => { last_error = Some(error); unavailable_skips += 1; continue; }
        }
        let candidate = attempt::Candidate::plan(&state, &mut attempts, ingress,
            &account, &cand.model, &body, &custom_tools.custom_names);
        for &target in &candidate.targets {
            let observed_at = Instant::now();
            let (forward_body, back) = match candidate.convert(target, &mut attempts) {
                Ok(pair) => pair,
                Err(error) => { last_error = Some(error); continue; }
            };
            let gemini_upstream_agg = llmux_core::adapters::is_gemini_pro(&account);
            let upstream = attempt::Upstream { state: &state, target, body: &forward_body,
                model: &cand.model, streaming, beta: &anthropic_beta, timeout: cand.first_byte_timeout_secs.or(agg.first_byte_timeout_secs) };
            let mut provider_request = match upstream.build(&account).await {
                Ok(req) => req,
                Err(e) => {
                    last_error = Some(format!("Gemini Pro request build failed: {e}"));
                    failed_candidates += 1;
                    continue 'candidate;
                }
            };
            tracing::info!("🔀 [agg:{} V={}] {} → {} [{:?}→{:?}] outbound_shape={}", alias, active, account.alias, cand.model, ingress, target, responses_body_shape(&forward_body));
            upstream.notify_dispatch(&account, &provider_request, Some(format!("agg:{alias}")));
            let mut request_capture = if ingress == Protocol::Messages {
                if let Some(raw_body) = raw_ingress_body.as_ref() {
                    let log_dir = std::env::var("LOG_DIR")
                        .map(std::path::PathBuf::from)
                        .unwrap_or_else(|_| state.data_dir.clone());
                    crate::routes::v1::request_capture::RequestCapture::claim(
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
            UsageAttribution::note_aggregate_candidate(&alias, i);
            last_attempt = Some(i);
            note_protocol_attempt(ingress, target, &candidate.model, observed_at);
            if i == active { anchor_attempted = true; }
            let adaptive_enabled = adaptive_enabled && !agg.locked;
            let gate_now = Instant::now();
            let cached_est = if adaptive_enabled {
                analysis
                    .prefix_hash
                    .and_then(|prefix| {
                        llmux_core::session_affinity::global()
                            .lock()
                            .ok()
                            .and_then(|aff| aff.lookup_warm(cand.account_id, prefix, gate_now))
                            .map(|rec| rec.cached_tokens)
                    })
                    .unwrap_or(0)
            } else {
                0
            };
            let uncached_est_tokens = if adaptive_enabled {
                analysis.est_prompt_tokens.saturating_sub(cached_est.min(analysis.est_prompt_tokens))
            } else {
                0
            };
            let gate_health = llmux_core::perf::global()
                .lock()
                .ok()
                .map(|reg| reg.node_health(cand.account_id, &cand.model, gate_now))
                .unwrap_or_default();
            let alias_timeout_ms = provider_request
                .first_byte_timeout_secs
                .map(|secs| secs as f64 * 1000.0);
            let has_later = order[pos + 1..].iter().any(|&j| {
                smart_plan
                    .candidate_usable
                    .get(j)
                    .copied()
                    .unwrap_or_else(|| {
                        crate::routes::v1::helpers::stale_candidate_reason(&agg.candidates[j]).is_none()
                    })
            });
            let gate_candidate =
                streaming && adaptive_enabled && live_adaptive && has_later;
            let gate = gate_candidate.then(|| {
                let escape = llmux_core::adaptive::escape_budget(
                    &gate_health,
                    uncached_est_tokens,
                    alias_timeout_ms,
                );
                GateRuntime {
                    started: gate_now,
                    deadline: tokio::time::Instant::now()
                        + std::time::Duration::from_secs_f64(escape.budget_ms.max(1.0) / 1000.0),
                    escape,
                    uncached_est_tokens,
                }
            });
            let gate_deadline = gate.as_ref().map(|g| g.deadline);
            let mut candidate_trial = if i == active {
                unconsumed_trial.take()
            } else {
                None
            };
            // Track bounded in-flight concurrency through this upstream call and,
            // for streaming hits, until the streaming task finishes (outer guard).
            let in_flight_guard = llmux_core::smart_route::begin_in_flight(
                cand.account_id,
                &cand.model,
            );
            let outcome = match upstream.send(&mut account, &mut provider_request, gate_deadline, &mut attempts).await {
                Err(GatedExecError::Refresh) => {
                    last_error = Some("Upstream authentication refresh or rebuild failed".into());
                    settle_trial_failure(&state, account.id, &cand.model, &mut candidate_trial);
                    failed_candidates += 1;
                    continue 'candidate;
                }
                Ok(r) => r,
                Err(GatedExecError::Timeout) => {
                    if let Some(capture) = request_capture.take() {
                        capture
                            .finish(None, None, Some("streaming first frame timeout".to_string()))
                            .await;
                    }
                    drop(in_flight_guard);
                    let gate = gate.expect("gated timeout must carry gate runtime");
                    handle_stream_escape_timeout(
                        &state,
                        &alias,
                        i,
                        active,
                        &account,
                        &cand.model,
                        &gate,
                        &mut candidate_trial,
                        &mut anchor_attempted,
                        &mut last_error,
                        &mut failed_candidates,
                        &smart_plan.decision,
                    );
                    break 'candidate;
                }
                Err(GatedExecError::Error(e)) => {
                    if let Some(capture) = request_capture.take() {
                        capture.finish(None, None, Some(e.to_string())).await;
                    }
                    settle_trial_failure(&state, account.id, &cand.model, &mut candidate_trial);
                    state.aggregate_router.lock().unwrap().note_candidate_failure(&alias, i, len);
                    last_error = Some(format!("Provider request failed: {e}"));
                    if let Some(tx) = &state.tui_tx {
                        let _ = tx.send(TuiEvent::Retry { account: account.alias.clone(), status: 0, message: format!("Network error: {e}") });
                    }
                    failed_candidates += 1;
                    if !definitely_not_connected(&e) { break 'candidate; }
                    continue 'candidate;
                }
            };
            let response = match outcome {
                attempt::Outcome::Success(response) => response,
                attempt::Outcome::UnsupportedProtocol => {
                    llmux_core::protocol::observe_protocol(&account, &candidate.model, target, false, observed_at);
                    last_error = Some(format!("Upstream rejected {target:?} for {}", candidate.model));
                    drop(in_flight_guard);
                    if i == active { anchor_attempted = false; unconsumed_trial = candidate_trial.take(); }
                    continue;
                }
                attempt::Outcome::NoVision => {
                    last_error = Some(crate::routes::v1::media::NO_VISION.into());
                    failed_candidates += 1;
                    if i == active { anchor_attempted = false; }
                    release_unused_trial(&state, account.id, &cand.model, &mut candidate_trial);
                    continue 'candidate;
                }
                attempt::Outcome::Rejected(status, error_body, error_data, rejection) => {
                    if let Some(capture) = request_capture.take() {
                        capture.finish(Some(status.as_u16()), Some(error_body.clone()), None).await;
                    }
                    last_error = Some(format!("Provider returned {status}: {error_body}"));
                    last_status = Some(status.as_u16());
                    // 「装不下」不等于「坏了」：跳过这个候选去试更大的，但**不记失败**。
                    // 记失败会触发 3-confirm 迁移，把本来能服务其余请求的候选挤下线，
                    // 而且会自锁（迁移后别名报更大的窗口，客户端不再压缩）。见
                    // helpers::is_request_side_rejection 的实测说明。
                    if status.is_client_error() && llmux_core::protocol::rejection_only(&error_data) && crate::routes::v1::helpers::is_request_side_rejection(&error_body) {
                        tracing::warn!(
                            "🔀 [agg:{}] {} 的拒绝属于请求侧（上下文/ max_tokens 不合规）— 试下一个，不记失败",
                            alias,
                            account.alias
                        );
                        // 请求侧的拒绝不是「这个候选坏了」→ 撤掉刚才那一笔尝试记录。
                        if i == active { anchor_attempted = false; }
                        release_unused_trial(&state, account.id, &cand.model, &mut candidate_trial);
                        failed_candidates += 1;
                        continue 'candidate;
                    }
                    if rejection == Rejection::Candidate {
                        // 429 → 记冷却，见 anthropic.rs 同处注释。
                        crate::routes::v1::helpers::note_upstream_throttle(&state.pool, account.id, &cand.model, &error_body).await;
                        settle_trial_failure(&state, account.id, &cand.model, &mut candidate_trial);
                        state.aggregate_router.lock().unwrap().note_candidate_failure(&alias, i, len);
                        if let Some(tx) = &state.tui_tx {
                            let _ = tx.send(TuiEvent::Retry { account: account.alias.clone(), status: status.as_u16(), message: error_body.clone() });
                        }
                        failed_candidates += 1;
                        continue 'candidate;
                    }
                    tracing::warn!("🔀 [agg:{}] Account {} (id={}) failed ({}) — stopping (execution uncertain): {}", alias, account.alias, account.id, status.as_u16(), error_body.chars().take(200).collect::<String>());
                    settle_trial_failure(&state, account.id, &cand.model, &mut candidate_trial);
                    state.aggregate_router.lock().unwrap().note_candidate_failure(&alias, i, len);
                    failed_candidates += 1;
                    break 'candidate;
                }
            };
            let status = response.status();
            if let Some(capture) = request_capture.take() {
                capture.finish(Some(status.as_u16()), None, None).await;
            }
            if streaming {
                let stream_resp;
                let mut first_frame_excess_ms: Option<f64> = None;
                if let Some(gate) = gate.as_ref() {
                    match read_first_stream_frame(response, gate.deadline, gemini_upstream_agg).await {
                        FirstFrameRead::Arrived { prefix, rest } => {
                            let ttft_ms = start.elapsed().as_secs_f64() * 1000.0;
                            let now = Instant::now();
                            let health_after = if let Ok(mut reg) = llmux_core::perf::global().lock() {
                                reg.record_first_token(
                                    account.id,
                                    &cand.model,
                                    ttft_ms,
                                    gate.uncached_est_tokens,
                                    now,
                                );
                                reg.node_health(account.id, &cand.model, now)
                            } else {
                                gate_health
                            };
                            if i == active {
                                let opened = state
                                    .aggregate_router
                                    .lock()
                                    .unwrap()
                                    .adaptive
                                    .observe_first_token(
                                        account.id,
                                        &cand.model,
                                        ttft_ms,
                                        gate.uncached_est_tokens,
                                        health_after,
                                        now,
                                    );
                                if opened {
                                    tracing::info!(
                                        "⛔ [agg:{}] 主候选 #{} ({}/{}) 首帧排队过慢 → 软断路 Open",
                                        alias,
                                        i,
                                        account.alias,
                                        cand.model
                                    );
                                }
                            }
                            let prefill_ms =
                                f64::from(gate.uncached_est_tokens) * 1000.0 / 2200.0;
                            let excess_ms = (ttft_ms - prefill_ms).max(0.0);
                            first_frame_excess_ms = Some(excess_ms);
                            if adaptive_enabled {
                                if let Ok(mut aff) =
                                    llmux_core::session_affinity::global().lock()
                                {
                                    aff.pin_session(
                                        &alias,
                                        &analysis,
                                        account.id,
                                        &cand.model,
                                        now,
                                    );
                                    aff.preupdate_warm(account.id, &analysis, now);
                                }
                                UsageAttribution::note_adaptive_context(
                                    analysis.prefix_hash,
                                    analysis.est_prompt_tokens,
                                    gate.uncached_est_tokens,
                                    true,
                                );
                            }
                            stream_resp = UpstreamByteStream::from_parts(prefix, rest);
                        }
                        FirstFrameRead::Timeout => {
                            drop(in_flight_guard);
                            handle_stream_escape_timeout(
                                &state,
                                &alias,
                                i,
                                active,
                                &account,
                                &cand.model,
                                gate,
                                &mut candidate_trial,
                                &mut anchor_attempted,
                                &mut last_error,
                                &mut failed_candidates,
                                &smart_plan.decision,
                            );
                            break 'candidate;
                        }
                        FirstFrameRead::Failed(detail) => {
                            settle_trial_failure(&state, account.id, &cand.model, &mut candidate_trial);
                            state.aggregate_router.lock().unwrap().note_candidate_failure(&alias, i, len);
                            last_error = Some(format!("Candidate {i} ({}) {detail}", account.alias));
                            failed_candidates += 1;
                            break 'candidate;
                        }
                    }
                } else {
                    stream_resp = UpstreamByteStream::from_response(response);
                    if adaptive_enabled {
                        UsageAttribution::note_adaptive_context(
                            analysis.prefix_hash,
                            analysis.est_prompt_tokens,
                            uncached_est_tokens,
                            false,
                        );
                    }
                }
                // Transfer this exact attempt to the stream. HTTP 200 alone does
                // not settle the trial or promote a candidate.
                provider_request.effort.record_success();
                release_unused_trial(&state, active_cand.account_id, &active_cand.model, &mut unconsumed_trial);
                let mut tracker = AggregateStreamTracker::new(
                    alias.clone(), i, len, anchor_attempted,
                    state.aggregate_router.clone(), state.pool.clone(),
                );
                tracker.set_in_flight(in_flight_guard);
                tracker.set_trial(candidate_trial);
                if adaptive_enabled {
                    tracker.set_adaptive(adaptive_enabled, live_adaptive, analysis,
                        uncached_est_tokens, first_frame_excess_ms, active, account.id, cand.model.clone());
                }
                send_tui_request(&state.tui_tx, normalized_uri.path(), 200, start, &cand.model);
                tracker.decision = Some(smart_plan.decision.start_stream(i));
                return stream_reply(stream_resp, StreamReply {
                    back, messages: is_anthropic, model: &cand.model, account: &account,
                    pool: state.pool.clone(), start, body: &body,
                    usage_override: prompt_estimate.filter(|_| state.usage_estimate_enabled(account.id)),
                    gemini_model: gemini_upstream_agg.then(|| provider_request.logged_model(&cand.model)),
                    custom_tools: &custom_tools, tracker: Some(tracker),
                }).await;
            }
            let (converted, pt, ct, cr, cc) = match nonstream_reply(response, &account, &provider_request.body,
                target, observed_at, &mut attempts, back, gemini_upstream_agg, &candidate.model, &custom_tools).await {
                Ok(reply) => reply,
                Err(reason) => {
                    settle_trial_failure(&state, account.id, &cand.model, &mut candidate_trial);
                    state.aggregate_router.lock().unwrap().note_candidate_failure(&alias, i, len);
                    last_error = Some(reason);
                    last_status = Some(status.as_u16());
                    failed_candidates += 1;
                    if !attempts.capacity { break 'candidate; }
                    continue 'candidate;
                }
            };
            let latency_ms = start.elapsed().as_millis() as i64;
            if adaptive_enabled {
                let now = Instant::now();
                if let Ok(mut aff) = llmux_core::session_affinity::global().lock() {
                    aff.pin_session(&alias, &analysis, account.id, &cand.model, now);
                    let warm_tokens = (pt + cr).clamp(0, i64::from(u32::MAX)) as u32;
                    aff.overwrite_warm(account.id, &analysis, warm_tokens, now);
                }
            }
            spawn_log_usage(state.pool.clone(), account.clone(), provider_request.logged_model(&candidate.model).to_string(), account.provider_id.clone(), pt, ct, cr, cc, latency_ms, true, None, Some(latency_ms), false, UsageAttribution::current());
            provider_request.effort.record_success();
            state.aggregate_router.lock().unwrap().note_candidate_success(&alias, i, len);
            release_unused_trial(&state, account.id, &cand.model, &mut candidate_trial);
            release_unused_trial(&state, active_cand.account_id, &active_cand.model, &mut unconsumed_trial);
            let switched = state.aggregate_router.lock().unwrap()
                .record_request_outcome(&alias, i, len, Instant::now(), anchor_attempted);
            if switched {
                tracing::info!("🔀 [agg:{}] V migrated -> {} (after 3-confirm，降级)", alias, i);
                llmux_core::aggregate::persist_active(&state.pool, &alias, i).await;
            }
            send_tui_request(&state.tui_tx, normalized_uri.path(), 200, start, &cand.model);
            let mut data = converted;
            if let Some(tokens) = prompt_estimate.filter(|_| state.usage_estimate_enabled(account.id)) {
                crate::routes::v1::anthropic::apply_estimated_usage(&mut data, tokens);
            }
            smart_plan.decision.record_dispatch(DispatchStatus::Response, Some(i));
            return Json(data).into_response();
        }
        failed_candidates += 1;
        last_error.get_or_insert_with(|| "No compatible upstream protocol".to_owned());
    }
    release_unused_trial(&state, active_cand.account_id, &active_cand.model, &mut unconsumed_trial);
    smart_plan.decision.record_dispatch(
        if last_attempt.is_some() { DispatchStatus::Failed } else { DispatchStatus::NotSent }, last_attempt);
    if let (None, Some(reason)) = (last_attempt, attempts.incompatible) {
        return middleware::send_error(reason, "invalid_request_error", StatusCode::BAD_REQUEST, is_anthropic);
    }
    // A non-replayable error stops early. Unvisited backups did not fail.
    let switched = visited == order.len() && state.aggregate_router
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
    // A skipped configuration never owns an upstream failure.
    if let Some(i) = last_attempt {
        let cand = &agg.candidates[i];
        crate::routes::v1::helpers::record_exhausted_with_usage(&state.pool, cand.account_id, &cand.model, latency_ms, streaming, error_msg.clone(), attempts.usage);
    }
    let exhausted_status = crate::routes::v1::helpers::exhausted_status(
        cooled_skips,
        // 配置失效的候选进分母不进分子：全冷却才回 429（明确该等），掺着「来源别名
        // 已删」时回 502 + 那条诊断串，而不是让客户端按 Retry-After 干等一个不会
        // 自愈的配置问题。
        cooled_skips + failed_candidates + stale_skips + unavailable_skips,
        last_status,
    );
    if stale_skips > 0 {
        tracing::warn!("🚫  [agg:{}] 本轮 {} 个候选因来源别名已不存在被跳过（共 {}）—— 到别名页重新保存", alias, stale_skips, len);
    }
    send_tui_request(&state.tui_tx, normalized_uri.path(), if exhausted_status == Some(429) { 429 } else { 502 }, start, &agg.alias);
    // 全部候选都因 429 耗尽（冷却跳过 or 上游回 429）→ 回 429 + Retry-After，让调用方退避而不是立刻重试
    if exhausted_status == Some(429) {
        return crate::routes::v1::helpers::rate_limited_response(&error_msg, is_anthropic);
    }
    middleware::send_error(&error_msg, "upstream_error", StatusCode::BAD_GATEWAY, is_anthropic)
}
