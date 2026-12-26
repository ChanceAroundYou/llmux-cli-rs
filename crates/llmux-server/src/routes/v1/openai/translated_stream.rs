use super::*;
use llmux_core::proxy::responses::{AnthropicToResponsesConverter, ChatToResponsesConverter, ResponsesToChatConverter};

pub(super) enum Translation {
    Chat(ResponsesToChatConverter),
    Responses(ChatToResponsesConverter),
    FromMessages(AnthropicToResponsesConverter),
    MessagesToChat {
        converter: AnthropicSseConverter,
        usage: Option<Value>,
        stopped: bool,
        failed: bool,
    },
}

struct Settlement {
    source: &'static str,
    done: bool,
    failed: bool,
    tokens: (i64, i64),
    cache: (i64, i64),
}

fn chat_frames(lines: Vec<String>) -> Vec<String> {
    lines.into_iter().map(|mut line| {
        if line == "[DONE]" { line.insert_str(0, "data: "); }
        line.push_str("\n\n");
        line
    }).collect()
}

impl Translation {
    pub(super) fn responses_to_chat(model: &str) -> Self {
        Self::Chat(ResponsesToChatConverter::new(model))
    }

    pub(super) fn chat_to_responses(model: &str, tools: HashSet<String>) -> Self {
        let mut converter = ChatToResponsesConverter::new(model);
        converter.set_custom_tools(tools);
        Self::Responses(converter)
    }

    pub(super) fn messages_to_responses(model: &str) -> Self {
        Self::FromMessages(AnthropicToResponsesConverter::new(model))
    }

    pub(super) fn messages_to_chat(model: &str) -> Self {
        Self::MessagesToChat { converter: AnthropicSseConverter::new(model),
            usage: None, stopped: false, failed: false }
    }

    fn done(&self) -> bool {
        match self {
            Self::Chat(c) => c.is_done(),
            Self::Responses(c) => c.is_done(),
            Self::FromMessages(c) => c.is_done(),
            Self::MessagesToChat { stopped, .. } => *stopped,
        }
    }

    fn feed(&mut self, event: &str) -> Vec<String> {
        // Responses uses the SSE event name as well as its data payload.
        if let Self::Chat(c) = self { return c.feed(event); }
        let Some(payload) = sse_data_payload(event) else { return vec![] };
        if payload.trim() == "[DONE]" {
            if let Self::Responses(c) = self { c.mark_done(); }
            return vec![];
        }
        let Ok(data) = serde_json::from_str::<Value>(payload) else { return vec![] };
        match self {
            Self::Chat(_) => unreachable!(),
            Self::Responses(c) => c.feed(&data),
            Self::FromMessages(c) => c.feed(&data),
            Self::MessagesToChat { converter, usage, stopped, failed } => {
                match data["type"].as_str() {
                    Some("message_start") => *usage = data.pointer("/message/usage").cloned(),
                    Some("message_delta") => {
                        if let Some(out) = data["usage"]["output_tokens"].as_i64() {
                            usage.get_or_insert_with(|| serde_json::json!({}))["output_tokens"] = out.into();
                        }
                    }
                    Some("error") => *failed = true,
                    Some("message_stop") => { *stopped = true; return vec![]; }
                    _ => {}
                }
                chat_frames(converter.feed(&data))
            }
        }
    }

    fn finish(&mut self) -> (Vec<String>, Settlement) {
        match self {
            Self::Chat(c) => (c.finish(), Settlement { source: "Responses", done: c.is_done(),
                failed: c.is_failed(), tokens: c.usage_tokens(), cache: c.usage_cache() }),
            Self::Responses(c) => (c.finish(), Settlement { source: "Chat", done: c.is_done(),
                failed: c.is_failed(), tokens: c.usage_tokens(), cache: c.usage_cache() }),
            Self::FromMessages(c) => (c.finish(), Settlement { source: "Anthropic", done: c.is_done(),
                failed: c.is_failed(), tokens: c.usage_tokens(), cache: c.usage_cache() }),
            Self::MessagesToChat { converter, usage, stopped, failed } => {
                let frames = chat_frames(converter.finish(usage.as_ref()));
                let u = usage.take().unwrap_or_default();
                (frames, Settlement { source: "Anthropic", done: *stopped, failed: *failed,
                    tokens: (u["input_tokens"].as_i64().unwrap_or(0), u["output_tokens"].as_i64().unwrap_or(0)),
                    cache: (0, 0) })
            }
        }
    }
}

pub(super) fn translated_stream(
    response: UpstreamByteStream, mut converter: Translation, model: &str,
    account: &adapters::Account, pool: sqlx::SqlitePool, start: Instant,
    tracker: Option<AggregateStreamTracker>,
) -> Response {
    let model = model.to_owned();
    let account = account.clone();
    let (tx, rx) = mpsc::channel::<Result<Bytes, axum::Error>>(64);
    // These task locals are unavailable inside the spawned stream.
    let client_ip = crate::routes::v1::helpers::current_client_ip();
    let api_key_id = crate::routes::v1::helpers::current_api_key_id();
    let attribution = UsageAttribution::current();
    tokio::spawn(async move {
        let mut buffer = Vec::with_capacity(4096);
        let mut sse = response.bytes_stream();
        let mut chunks = 0u64;
        let mut ttft_ms = None;
        let messages_to_chat = matches!(converter, Translation::MessagesToChat { .. });
        'read: loop {
            let chunk = tokio::select! {
                chunk = sse.next() => chunk,
                _ = tx.closed() => return report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await,
            };
            match chunk {
                Some(Ok(bytes)) => { chunks += 1; buffer.extend_from_slice(&bytes); }
                Some(Err(e)) => { tracing::warn!("[translate:{model}] read error: {e}"); break; }
                None => break,
            }
            // Zero drains every complete event. Only a partial event remains at EOF.
            for event in parse_sse_chunks(&mut buffer, 0) {
                for out in converter.feed(&event) {
                    if !send_event(&tx, Bytes::from(out), &mut ttft_ms, start).await {
                        return report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
                    }
                }
                if converter.done() { break 'read; }
            }
        }
        let (frames, result) = converter.finish();
        for frame in frames {
            if !send_event(&tx, Bytes::from(frame), &mut ttft_ms, start).await {
                return report_stream_outcome(tracker.as_ref(), StreamOutcome::Cancelled).await;
            }
        }
        let complete = result.done && !result.failed;
        let latency_ms = start.elapsed().as_millis() as i64;
        let outcome = if complete { StreamOutcome::Completed }
            else if result.failed { StreamOutcome::Failed }
            else if tx.is_closed() { StreamOutcome::Cancelled }
            else { StreamOutcome::Truncated };
        // Messages→Chat only settles usage at message_stop, not a synthetic finish.
        if messages_to_chat && !result.done {
            return report_stream_outcome(tracker.as_ref(), outcome).await;
        }
        let (prompt, completion) = result.tokens;
        if let Some(tracker) = tracker.as_ref() {
            tracker.note_metrics(completion, ttft_ms, latency_ms, complete);
        }
        report_stream_outcome(tracker.as_ref(), outcome).await;
        let error = if complete { None } else if result.failed {
            Some(if messages_to_chat { "Upstream Anthropic SSE reported an error event" }
                else { "Upstream SSE reported a failure event" }.to_owned())
        } else {
            Some(format!("{} upstream ended without terminal event after {chunks} chunks", result.source))
        };
        let provider = account.provider_id.clone();
        spawn_log_usage_ip(pool, account, model, provider, prompt, completion, result.cache.0,
            result.cache.1, latency_ms, complete, error, ttft_ms, true, client_ip, api_key_id, attribution);
    });
    Response::builder().status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .header("connection", "keep-alive")
        .body(Body::from_stream(ReceiverStream::new(rx))).unwrap()
}
