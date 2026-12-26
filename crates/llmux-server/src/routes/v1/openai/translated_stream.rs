use super::*;

pub(super) async fn responses_to_chat_streaming(
    response: UpstreamByteStream,
    model: &str,
    account: &adapters::Account,
    pool: sqlx::SqlitePool,
    start: Instant,
    tracker: Option<AggregateStreamTracker>,
) -> Response {
    let model = model.to_string();
    let account = account.clone();
    let (tx, rx) = mpsc::channel::<Result<Bytes, axum::Error>>(64);
    let client_ip = crate::routes::v1::helpers::current_client_ip();
    // 同 client_ip：流式跑在 tokio::spawn 里，task-local 传不进来，必须在此捕获。
    let api_key_id = crate::routes::v1::helpers::current_api_key_id();
    let attribution = UsageAttribution::current();
    tokio::spawn(async move {
        let mut buffer: Vec<u8> = Vec::with_capacity(4096);
        // 有界头尾缓冲：见 helpers::StreamCapture（p99 上游流 615KB，全量缓冲
        // 是 RSS 386MiB 的主因）。头部给详情页，尾部保住结束符与最终 usage。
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
                    for event_text in parse_sse_chunks(&mut buffer, 0) {
                        for out in converter.feed(&event_text) {
                            let sent = send_event(&tx, Bytes::from(out), &mut ttft_ms, start).await;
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
                        let sent = send_event(&tx, Bytes::from(out), &mut ttft_ms, start).await;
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
            let sent = send_event(&tx, Bytes::from(out), &mut ttft_ms, start).await;
            if !sent {
                report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                return;
            }
        }
        let (prompt_tokens, completion_tokens) = converter.usage_tokens();
        let (cache_read, cache_create) = converter.usage_cache();
        let complete = converter.is_done() && !converter.is_failed();
        let latency_ms = start.elapsed().as_millis() as i64;
        if let Some(tracker) = tracker.as_ref() {
            tracker.note_metrics(completion_tokens, ttft_ms, latency_ms, complete);
        }
        if complete {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Completed).await;
        } else if converter.is_failed() {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Failed).await;
        } else if tx.is_closed() {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
        } else {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Truncated).await;
        }
        spawn_log_usage_ip(pool.clone(), account.clone(), model.clone(), account.provider_id.clone(), prompt_tokens, completion_tokens, cache_read, cache_create, latency_ms, complete, if complete { None } else if converter.is_failed() { Some("Upstream SSE reported a failure event".to_string()) } else { Some(format!("Responses upstream ended without terminal event after {chunks} chunks")) }, ttft_ms, true, client_ip, api_key_id, attribution.clone())
    });
    let body = Body::from_stream(ReceiverStream::new(rx));
    Response::builder().status(StatusCode::OK).header("content-type", "text/event-stream").header("cache-control", "no-cache").header("connection", "keep-alive").body(body).unwrap().into_response()
}

/// Stream a Chat Completions SSE upstream to a Responses client. Each Chat
/// chunk is translated by `ChatToResponsesConverter` and forwarded immediately,
/// so `stream=true` stays streaming across the protocol boundary.
pub(super) async fn chat_to_responses_streaming(
    response: UpstreamByteStream,
    model: &str,
    account: &adapters::Account,
    pool: sqlx::SqlitePool,
    start: Instant,
    custom_tools: HashSet<String>,
    tracker: Option<AggregateStreamTracker>,
) -> Response {
    let model = model.to_string();
    let account = account.clone();
    let (tx, rx) = mpsc::channel::<Result<Bytes, axum::Error>>(64);
    let client_ip = crate::routes::v1::helpers::current_client_ip();
    // 同 client_ip：流式跑在 tokio::spawn 里，task-local 传不进来，必须在此捕获。
    let api_key_id = crate::routes::v1::helpers::current_api_key_id();
    let attribution = UsageAttribution::current();
    tokio::spawn(async move {
        let mut buffer: Vec<u8> = Vec::with_capacity(4096);
        // 有界头尾缓冲：见 helpers::StreamCapture。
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
                            let sent = send_event(&tx, Bytes::from(out), &mut ttft_ms, start).await;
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
                        let sent = send_event(&tx, Bytes::from(out), &mut ttft_ms, start).await;
                        if !sent {
                            report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                            return;
                        }
                    }
                }
            }
        }
        for out in converter.finish() {
            let sent = send_event(&tx, Bytes::from(out), &mut ttft_ms, start).await;
            if !sent {
                report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                return;
            }
        }
        let (prompt_tokens, completion_tokens) = converter.usage_tokens();
        let (cache_read, cache_create) = converter.usage_cache();
        let complete = converter.is_done() && !converter.is_failed();
        let latency_ms = start.elapsed().as_millis() as i64;
        if let Some(tracker) = tracker.as_ref() {
            tracker.note_metrics(completion_tokens, ttft_ms, latency_ms, complete);
        }
        if complete {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Completed).await;
        } else if converter.is_failed() {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Failed).await;
        } else if tx.is_closed() {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
        } else {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Truncated).await;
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
            complete,
            if complete {
                None
            } else if converter.is_failed() {
                Some("Upstream SSE reported a failure event".to_string())
            } else {
                Some(format!("Chat upstream ended without terminal event after {chunks} chunks"))
            },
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
pub(super) async fn anthropic_to_responses_streaming(
    response: UpstreamByteStream,
    model: &str,
    account: &adapters::Account,
    pool: sqlx::SqlitePool,
    start: Instant,
    tracker: Option<AggregateStreamTracker>,
) -> Response {
    let model = model.to_string();
    let account = account.clone();
    let (tx, rx) = mpsc::channel::<Result<Bytes, axum::Error>>(64);
    let client_ip = crate::routes::v1::helpers::current_client_ip();
    // 同 client_ip：流式跑在 tokio::spawn 里，task-local 传不进来，必须在此捕获。
    let api_key_id = crate::routes::v1::helpers::current_api_key_id();
    let attribution = UsageAttribution::current();
    tokio::spawn(async move {
        let mut buffer: Vec<u8> = Vec::with_capacity(4096);
        // 有界头尾缓冲：见 helpers::StreamCapture。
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
                    for event_text in parse_sse_chunks(&mut buffer, 0) {
                        let Some(payload) = sse_data_payload(&event_text) else {
                            continue;
                        };
                        let Ok(parsed) = serde_json::from_str::<Value>(payload) else {
                            continue;
                        };
                        for out in converter.feed(&parsed) {
                            let sent = send_event(&tx, Bytes::from(out), &mut ttft_ms, start).await;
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
                        let sent = send_event(&tx, Bytes::from(out), &mut ttft_ms, start).await;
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
            let sent = send_event(&tx, Bytes::from(out), &mut ttft_ms, start).await;
            if !sent {
                report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                return;
            }
        }
        let (prompt_tokens, completion_tokens) = converter.usage_tokens();
        let (cache_read, cache_create) = converter.usage_cache();
        let complete = converter.is_done() && !converter.is_failed();
        let latency_ms = start.elapsed().as_millis() as i64;
        if let Some(tracker) = tracker.as_ref() {
            tracker.note_metrics(completion_tokens, ttft_ms, latency_ms, complete);
        }
        if complete {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Completed).await;
        } else if converter.is_failed() {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Failed).await;
        } else if tx.is_closed() {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
        } else {
            report_stream_outcome(tracker.as_ref(), StreamOutcome::Truncated).await;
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
            complete,
            if complete {
                None
            } else if converter.is_failed() {
                Some("Upstream SSE reported a failure event".to_string())
            } else {
                Some(format!("Anthropic upstream ended without terminal event after {chunks} chunks"))
            },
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

fn chat_frame(line: String) -> Bytes {
    if line == "[DONE]" { return Bytes::from_static(b"data: [DONE]\n\n"); }
    Bytes::from(format!("{line}\n\n"))
}

/// Stream an Anthropic `/v1/messages` SSE response, translating each event to
/// OpenAI chat.completion.chunk SSE frames.
pub(super) async fn messages_to_chat_streaming(
    response: UpstreamByteStream,
    model: &str,
    account: &adapters::Account,
    pool: sqlx::SqlitePool,
    start: Instant,
    tracker: Option<AggregateStreamTracker>,
) -> Response {
    let model = model.to_string();
    let account = account.clone();

    let (tx, rx) = mpsc::channel::<Result<Bytes, axum::Error>>(64);
    let client_ip = crate::routes::v1::helpers::current_client_ip();
    // 同 client_ip：流式跑在 tokio::spawn 里，task-local 传不进来，必须在此捕获。
    let api_key_id = crate::routes::v1::helpers::current_api_key_id();
    let attribution = UsageAttribution::current();
    tokio::spawn(async move {
        let mut buffer: Vec<u8> = Vec::with_capacity(4096);
        // 有界头尾缓冲：见 helpers::StreamCapture（p99 上游流 615KB，全量缓冲
        // 是 RSS 386MiB 的主因）。头部给详情页，尾部保住结束符与最终 usage。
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
                            let sent = send_event(&tx, chat_frame(line), &mut ttft_ms, start).await;
                            if !sent {
                                report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                                return;
                            }
                        }
                        let (prompt, completion) = {
                            let u = usage.unwrap_or_default();
                            (
                                u.get("input_tokens").and_then(Value::as_i64).unwrap_or(0),
                                u.get("output_tokens").and_then(Value::as_i64).unwrap_or(0),
                            )
                        };
                        let latency_ms = start.elapsed().as_millis() as i64;
                        if let Some(tracker) = tracker.as_ref() {
                            tracker.note_metrics(completion, ttft_ms, latency_ms, !failed);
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
                        spawn_log_usage_ip(
                            pool.clone(),
                            account.clone(),
                            model.clone(),
                            account.provider_id.clone(),
                            prompt,
                            completion,
                            0,
                            0,
                            latency_ms,
                            !failed,
                            if failed { Some("Upstream Anthropic SSE reported an error event".to_string()) } else { None },
                            ttft_ms, true, client_ip, api_key_id, attribution.clone()
                        );
                        return;
                    }
                    _ => {}
                }
                for line in converter.feed(&parsed) {
                    let sent = send_event(&tx, chat_frame(line), &mut ttft_ms, start).await;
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
                        if tx.send(Ok(chat_frame(line))).await.is_err() {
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
                    let sent = send_event(&tx, chat_frame(line), &mut ttft_ms, start).await;
                    if !sent {
                        report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                        return;
                    }
                }
            }
        }
        for line in converter.finish(usage.as_ref()) {
            // terminal — not counted as TTFT
            if tx.send(Ok(chat_frame(line))).await.is_err() {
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
