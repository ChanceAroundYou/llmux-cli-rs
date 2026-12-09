use std::collections::BTreeMap;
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
use llmux_core::dispatcher::{self, get_accounts_by_ids, get_active_accounts, is_retryable_status};

use crate::app::{AppState, TuiEvent};
use crate::middleware::{self, AuthContext};

use super::helpers::{UsageAttribution, spawn_log_usage, normalize_base_url, send_tui_request};

// ---------------------------------------------------------------------------
// /v1beta/models/{model}:{action}  — Gemini native protocol passthrough
// ---------------------------------------------------------------------------

pub async fn gemini(
    Extension(state): Extension<AppState>,
    Extension(auth): Extension<AuthContext>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    axum::extract::Path(path): axum::extract::Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let trimmed = path.trim_start_matches('/');
    let rest = trimmed.strip_prefix("models/").unwrap_or(trimmed);
    let requested_model = rest.split_once(':').map(|(m, _)| m).unwrap_or(rest).to_string();
    super::helpers::with_usage_attribution(
        Some(&requested_model),
        None,
        gemini_inner(Extension(state), Extension(auth), OriginalUri(uri), headers, axum::extract::Path(path), Json(body)),
    )
    .await
}

async fn gemini_inner(
    Extension(state): Extension<AppState>,
    Extension(auth): Extension<AuthContext>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    axum::extract::Path(path): axum::extract::Path<String>,
    Json(body): Json<Value>,
) -> Response {
    // Parse the captured path segment: "gemini-2.0-flash:generateContent"
    // Extract model name and action.
    let path = path.trim_start_matches('/');
    let (raw_model, action) = if path.starts_with("models/") {
        let rest = &path["models/".len()..];
        rest.split_once(':').unwrap_or((rest, "generateContent"))
    } else {
        // Allow direct "model:action" without the models/ prefix
        path.split_once(':').unwrap_or((path, "generateContent"))
    };
    let model_name = dispatcher::sanitize_model_name(raw_model);

    if model_name.is_empty() {
        return middleware::send_error(
            "Missing model name in URL path",
            "invalid_request_error",
            StatusCode::BAD_REQUEST,
            false,
        );
    }

    // Check allowed_models
    if !middleware::is_model_allowed(&auth.allowed_models, &model_name) {
        return middleware::send_error(
            &format!("Model '{}' is not allowed for this API key", model_name),
            "permission_error",
            StatusCode::UNAUTHORIZED,
            false,
        );
    }

    // Resolve model alias
    let model_resolution = match state.resolve_model_cached(&model_name).await {
        Ok(r) => r,
        Err(e) => {
            return middleware::send_error(
                &format!("Model resolution failed: {e}"),
                "server_error",
                StatusCode::INTERNAL_SERVER_ERROR,
                false,
            );
        }
    };

    // Get accounts — prefer account_ids from alias, fall back to provider
    let accounts = if !model_resolution.account_ids.is_empty() {
        match get_accounts_by_ids(&state.pool, &model_resolution.account_ids, &state.master_key).await {
            Ok(a) => a,
            Err(e) => return middleware::send_error(&format!("Failed to load accounts: {e}"), "server_error", StatusCode::INTERNAL_SERVER_ERROR, false),
        }
    } else {
        match get_active_accounts(&state.pool, Some(&model_resolution.provider_id), &state.master_key).await {
            Ok(a) => a,
            Err(e) => return middleware::send_error(&format!("Failed to load accounts: {e}"), "server_error", StatusCode::INTERNAL_SERVER_ERROR, false),
        }
    };

    if accounts.is_empty() {
        return middleware::send_error(
            &format!("No active accounts available for model '{}'", model_resolution.target_model),
            "server_error",
            StatusCode::SERVICE_UNAVAILABLE,
            false,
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
    // 耗尽成因分类：全因配额冷却 vs 掺了别的原因（见 helpers::exhausted_status）
    let mut cooled_skips = 0usize;
    let mut failed_candidates = 0usize;

    for account_ref in &ordered_accounts {
        let mut account = if llmux_core::adapters::is_gemini_pro(account_ref) {
            // 空闲账户 token 到期不能自我锁死：每次真实请求前刷新一次。
            llmux_core::gemini_auth::ensure_fresh(&state.pool, account_ref, &state.master_key).await
        } else {
            account_ref.clone()
        };
        let gemini_pro = llmux_core::adapters::is_gemini_pro(&account);
        // 配额/限流冷却中的账户跳过，见 openai.rs 183 行同处注释。
        if super::helpers::rate_limit_suspended(&state.pool, account.id, &model_resolution.target_model).await {
            tracing::debug!("⏸️  跳过 {} | 账户 {}：冷却中", model_resolution.target_model, account.alias);
            super::helpers::note_skip_reason(&mut last_error, format!("Account {} rate limited, cooling down", account.alias));
            cooled_skips += 1;
            continue;
        }
        let is_custom_base = account.base_url.as_deref().is_some_and(|u| !u.is_empty());
        let default_base = "https://generativelanguage.googleapis.com/v1beta";
        let base_url = normalize_base_url(
            account
                .base_url
                .as_deref()
                .filter(|u| !u.is_empty())
                .unwrap_or(default_base),
        );

        // Rebuild URL with resolved model and API key
        let target_model = if model_resolution.target_model.starts_with("models/") {
            model_resolution.target_model.clone()
        } else {
            format!("models/{}", model_resolution.target_model)
        };
        let new_path = format!("{target_model}:{action}");

        // Google AI Pro 账户不认 generativelanguage.googleapis.com： subscriptions
        // 的额度只在 Antigravity 私有后端，请求/响应都要包一层。
        let ca_request = if gemini_pro {
            let is_stream = action.contains("streamGenerateContent");
            match llmux_core::code_assist::build_request(
                &state.pool,
                &account,
                &model_resolution.target_model,
                &body,
                is_stream,
            )
            .await
            {
                Ok(req) => Some(req),
                Err(e) => {
                    tracing::warn!("🔀 gemini-pro 账户 {} 请求构造失败：{e}", account.alias);
                    super::helpers::note_skip_reason(&mut last_error, format!("{e}"));
                    failed_candidates += 1;
                    continue;
                }
            }
        } else {
            None
        };

        // Preserve x-goog-api-client from the incoming request (gemini-cli sets this).
        let goog_api_client = headers
            .get("x-goog-api-client")
            .and_then(|v| v.to_str().ok());

        // Auth: for default Google API, use x-goog-api-key header.
        // For custom proxies, use Bearer header (common proxy convention).
        let (url, req_headers) = if is_custom_base {
            let url = format!("{base_url}/{new_path}");
            let mut h = BTreeMap::from([(
                "content-type".to_string(),
                "application/json".to_string(),
            )]);
            h.insert("authorization".to_string(), format!("Bearer {}", account.api_key));
            if let Some(v) = goog_api_client {
                h.insert("x-goog-api-client".to_string(), v.to_string());
            }
            (url, h)
        } else {
            let query = uri.query().map(|q| format!("?{q}")).unwrap_or_default();
            let url = format!("{base_url}/{new_path}{query}");
            let mut h = BTreeMap::from([(
                "content-type".to_string(),
                "application/json".to_string(),
            )]);
            h.insert("x-goog-api-key".to_string(), account.api_key.clone());
            if let Some(v) = goog_api_client {
                h.insert("x-goog-api-client".to_string(), v.to_string());
            }
            (url, h)
        };

        let mut provider_request = ProviderRequest {
            method: "POST".to_string(),
            url,
            headers: req_headers,
            body: body.clone(),
            // Gemini 原生协议用 thinkingConfig.thinkingBudget，没有 effort 枚举。
            effort: Default::default(),
            // 本路径的 body 是 Gemini 原生形状（上限在 generationConfig.maxOutputTokens），
            // 不含 max_tokens，所以这里无需收敛；OpenAI 兼容形状走 adapters 的构建器。
            max_tokens: Default::default(),
            first_byte_timeout_secs: None,
            upstream_model: None,
        };
        if let Some(req) = ca_request {
            provider_request = req;
        }
        let dispatch_url = provider_request.url.clone();

        tracing::info!(
            "⚡ {} → {} → {}",
            account.alias,
            model_resolution.target_model,
            base_url,
        );
        if let Some(tx) = &state.tui_tx {
            let _ = tx.send(TuiEvent::Dispatch {
                timestamp: time::OffsetDateTime::now_utc().format(&DISPATCH_TIME_FMT).unwrap_or_default(),
                account: account.alias.clone(),
                model: model_resolution.target_model.clone(),
                url: dispatch_url,
                tag: dispatch_tag.clone(),
            });
        }

        let mut response = match execute_provider_request(&provider_request).await {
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

        // 401 只重试一次：刷新 token 后重建 CA 请求；仍 401 就按普通失败处理。
        if gemini_pro && response.status() == axum::http::StatusCode::UNAUTHORIZED {
            match llmux_core::gemini_auth::refresh_and_save(&state.pool, &account, &state.master_key)
                .await
            {
                Ok(fresh) => {
                    account = fresh;
                    let is_stream = action.contains("streamGenerateContent");
                    match llmux_core::code_assist::build_request(
                        &state.pool,
                        &account,
                        &model_resolution.target_model,
                        &body,
                        is_stream,
                    )
                    .await
                    {
                        Ok(req) => {
                            provider_request = req;
                            match execute_provider_request(&provider_request).await {
                                Ok(retried) => response = retried,
                                Err(e) => {
                                    last_error = Some(format!("Provider request failed after 401 refresh: {e}"));
                                    failed_candidates += 1;
                                    continue;
                                }
                            }
                        }
                        Err(e) => {
                            last_error = Some(format!("Provider request rebuild failed after 401: {e}"));
                            failed_candidates += 1;
                            continue;
                        }
                    }
                }
                Err(e) => {
                    last_error = Some(format!("Gemini token refresh failed after 401: {e}"));
                    failed_candidates += 1;
                    continue;
                }
            }
        }

        let status = response.status();
        if !status.is_success() {
            let error_body = response.text().await.unwrap_or_default();
            // 上游拒了这个档位 → 记下来，后续请求不再重复失败。
            // 没有这一步，请求前解析只生效一次，整个机制等于空操作。
            provider_request.effort.record_rejection(&error_body);
            // 同一处回错顺便学 max_tokens 上限：客户端发 65536、上游只收
            // 32768 时整轮 400，不学会就会一直白打（见 max_tokens 模块注释）。
            provider_request.max_tokens.record_rejection(&error_body);

            last_error = Some(format!("Provider returned {status}: {error_body}"));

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
            let latency_ms = start.elapsed().as_millis() as i64;
            spawn_log_usage(
                state.pool.clone(),
                account.clone(),
                provider_request
                    .logged_model(&model_resolution.target_model)
                    .to_string(),
                model_resolution.provider_id.clone(),
                0,
                0,
                0,
                0,
                latency_ms,
                false,
                last_error.clone(),
                Some(body.to_string()),
                None, Some(latency_ms), false, UsageAttribution::current());
            send_tui_request(&state.tui_tx, uri.path(), status.as_u16(), start, &model_resolution.target_model);
            return (status, Json(serde_json::from_str::<Value>(&error_body)
                .unwrap_or(Value::String(error_body))))
                .into_response();
        }

        // Check content-type — Gemini returns JSON or SSE depending on ?alt=sse
        provider_request.effort.record_success();
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/json");
        let is_stream = content_type.contains("text/event-stream");

        if is_stream {
            {
                let mut router = state.dispatch_router.lock().unwrap();
                router.record_result(&dispatch_key, &dispatch_meta, Some(account.id), true);
            }
            send_tui_request(&state.tui_tx, "/v1beta/models/...", status.as_u16(), start, &model_resolution.target_model);
            return gemini_streaming_passthrough(
                response,
                provider_request.logged_model(&model_resolution.target_model),
                &account,
                state.pool.clone(),
                &model_resolution.provider_id,
                start,
                Some(body.to_string()),
                gemini_pro,
            )
            .await;
        }

        // Non-streaming: read body, extract usage, return as-is
        let body_bytes = match response.bytes().await {
            Ok(b) => b,
            Err(e) => {
                last_error = Some(format!("Failed to read response: {e}"));
                failed_candidates += 1;
                continue;
            }
        };

        let mut data: Value = match serde_json::from_slice(&body_bytes) {
            Ok(v) => v,
            Err(e) => {
                last_error = Some(format!("Failed to parse response: {e}"));
                failed_candidates += 1;
                continue;
            }
        };
        if gemini_pro {
            if let Some(reason) = llmux_core::code_assist::failure_reason(&data) {
                last_error = Some(format!("Antigravity upstream failed: {reason}"));
                failed_candidates += 1;
                continue;
            }
            data = llmux_core::code_assist::unwrap_response(&data);
            if data.get("candidates").is_none() {
                last_error = Some("Antigravity returned no candidates".to_string());
                failed_candidates += 1;
                continue;
            }
        }

        // Extract usage from Gemini format: usageMetadata.{promptTokenCount, candidatesTokenCount}
        let (prompt_tokens, completion_tokens) = gemini_usage(&data);
        let latency_ms = start.elapsed().as_millis() as i64;
        spawn_log_usage(
            state.pool.clone(),
            account.clone(),
            provider_request
                .logged_model(&model_resolution.target_model)
                .to_string(),
            model_resolution.provider_id.clone(),
            prompt_tokens,
            completion_tokens,
            0,
            0,
            latency_ms,
            true,
            None,
            Some(body.to_string()),
            Some(data.to_string()), Some(latency_ms), false, UsageAttribution::current());
        {
            let mut router = state.dispatch_router.lock().unwrap();
            router.record_result(&dispatch_key, &dispatch_meta, Some(account.id), true);
        }
        send_tui_request(&state.tui_tx, "/v1beta/models/...", 200, start, &model_resolution.target_model);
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
            account.clone(),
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
    // 与其余 5 个 dispatcher 同一套判定：全因配额冷却 → 429 + Retry-After，
    // 掺了别的原因 → 按那个状态。此前 Gemini 无条件回 502，全冷却时客户端
    // 会当成「网关坏了」立刻重试，再吃一轮 429。
    let exhausted_status = super::helpers::exhausted_status(
        cooled_skips,
        cooled_skips + failed_candidates,
        None,
    );
    if exhausted_status == Some(429) {
        send_tui_request(&state.tui_tx, "/v1beta/models/...", 429, start, &model_resolution.target_model);
        return super::helpers::rate_limited_response(&error_msg, false);
    }
    send_tui_request(&state.tui_tx, "/v1beta/models/...", 502, start, &model_resolution.target_model);
    middleware::send_error(
        &error_msg,
        "upstream_error",
        StatusCode::BAD_GATEWAY,
        false,
    )
}

/// Extract token counts from Gemini response format.
fn gemini_usage(data: &Value) -> (i64, i64) {
    let meta = &data["usageMetadata"];
    let prompt = meta["promptTokenCount"].as_i64().unwrap_or_default();
    let candidates = meta["candidatesTokenCount"].as_i64();
    let thoughts = meta["thoughtsTokenCount"].as_i64().unwrap_or_default();
    let completion = candidates.unwrap_or_else(|| {
        meta["totalTokenCount"]
            .as_i64()
            .map(|t| t.saturating_sub(prompt).saturating_sub(thoughts))
            .unwrap_or_default()
    });
    (prompt, completion)
}

/// 拆掉 Antigravity SSE 每条 `data:` 的 `{"response": ...}` 外壳。
///
/// 保留未成行的尾部到 `carry`；只替换完整行，避免把一个 JSON 从中间切开。
fn unwrap_ca_sse_chunk(chunk: Bytes, carry: &mut String) -> Bytes {
    let text = format!("{}{}", carry, String::from_utf8_lossy(&chunk));
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(idx) = rest.find('\n') {
        let (line, tail) = rest.split_at(idx + 1);
        rest = tail;
        if let Some(payload) = line.trim_end().strip_prefix("data:") {
            let payload = payload.trim();
            if let Ok(v) = serde_json::from_str::<Value>(payload) {
                let unwrapped = llmux_core::code_assist::unwrap_stream_chunk(&v);
                out.push_str("data: ");
                out.push_str(&unwrapped.to_string());
                out.push('\n');
                continue;
            }
        }
        out.push_str(line);
    }
    *carry = rest.to_string();
    Bytes::from(out)
}

/// Passthrough streaming for Gemini responses (SSE).
async fn gemini_streaming_passthrough(
    response: reqwest::Response,
    model: &str,
    account: &adapters::Account,
    pool: sqlx::SqlitePool,
    provider_id: &str,
    start: Instant,
    request_body: Option<String>,
    unwrap_ca: bool,
) -> Response {
    let model = model.to_string();
    let account = account.clone();
    let provider_id = provider_id.to_string();
    // Antigravity 的 SSE 每条 data 是 `{"response": {...}}`，必须拆包后再交给
    // 下游；跨 chunk 的行尾要保留 carry，不能假设一条 SSE 落在一个 bytes chunk 里。
    let mut ca_carry = String::new();

    tracing::info!(
        "⚡ streaming {} → {}",
        provider_id,
        model,
    );

    let (tx, rx) = mpsc::channel::<Result<Bytes, axum::Error>>(64);
    let client_ip = super::helpers::current_client_ip();
    // 同 client_ip：流式跑在 tokio::spawn 里，task-local 传不进来，必须在此捕获。
    let api_key_id = super::helpers::current_api_key_id();
    let attribution = UsageAttribution::current();
    tokio::spawn(async move {
        // 有界头尾缓冲：见 helpers::StreamCapture（p99 上游流 615KB，全量缓冲
        // 是 RSS 386MiB 的主因）。头部给详情页，尾部保住结束符与最终 usage。
        let mut received = super::helpers::StreamCapture::new(131072);
        let mut sse = response.bytes_stream();
        let mut ttft_ms: Option<i64> = None;
        // 成功与否必须推导，不能写死 true —— 读错误 break 出去之后照样会走到
        // 下面的记账，之前那行字面量 `true` 把「流到一半断了」也记成了成功。
        let mut stream_failed: Option<String> = None;
        while let Some(chunk) = sse.next().await {
            let chunk = match chunk {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("[gemini:{model}] upstream stream read error: {e}");
                    stream_failed = Some(format!("Upstream stream read error: {e}"));
                    break;
                }
            };
            let chunk = if unwrap_ca {
                unwrap_ca_sse_chunk(chunk, &mut ca_carry)
            } else {
                chunk
            };
            received.push(&chunk);
            let sent = tx.send(Ok(chunk)).await.is_ok();
            if sent && ttft_ms.is_none() {
                ttft_ms = Some(start.elapsed().as_millis() as i64);
            }
            if !sent { return; }
        }
        // 上游一秒都没吐就 EOF：空 200，不算服务成功。
        if stream_failed.is_none() && received.is_empty() {
            stream_failed = Some("Upstream stream closed without sending any data".to_string());
        }
        let latency_ms = start.elapsed().as_millis() as i64;
        let resp_body = received.to_body_string().unwrap_or_default();
        super::helpers::spawn_log_usage_ip(
            pool.clone(),
            account.clone(),
            model.clone(),
            provider_id.clone(),
            0,
            0,
            0,
            0,
            latency_ms,
            stream_failed.is_none(),
            stream_failed,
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
