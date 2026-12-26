use super::*;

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
pub(super) async fn openai_streaming_passthrough(
    response: UpstreamByteStream,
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
    let client_ip = crate::routes::v1::helpers::current_client_ip();
    // 同 client_ip：流式跑在 tokio::spawn 里，task-local 传不进来，必须在此捕获。
    let api_key_id = crate::routes::v1::helpers::current_api_key_id();
    let attribution = UsageAttribution::current();
    tokio::spawn(async move {
        let mut buffer: Vec<u8> = Vec::with_capacity(4096);
        // 有界头尾缓冲：见 helpers::StreamCapture（p99 上游流 615KB，全量缓冲
        // 是 RSS 386MiB 的主因）。头部给详情页，尾部保住结束符与最终 usage。
        let mut received = request_body.as_ref().map(|_| crate::routes::v1::helpers::StreamCapture::new(131072));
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
                    if let Some(received) = &mut received { received.push(&c); }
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
        let latency_ms = start.elapsed().as_millis() as i64;
        if let Some(tracker) = tracker.as_ref() {
            tracker.note_metrics(completion_tokens, acc.ttft_ms, latency_ms, !final_truncated);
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
        let overflow = llmux_core::context::lookup_context_length(&model)
            .is_some_and(|limit| (prompt_tokens as u64) > limit);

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
        if let Some(received) = received {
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

#[path = "gemini_stream.rs"]
mod gemini;
pub(super) use gemini::gemini_pro_chat_streaming;
#[cfg(test)]
pub(super) use gemini::drain_complete_utf8_lines;

#[cfg(test)]
#[path = "passthrough_tests.rs"]
mod tests;
