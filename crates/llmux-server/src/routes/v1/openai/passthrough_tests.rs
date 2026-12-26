use super::{observe_and_should_forward, responses_body_shape, should_forward_event, stream_usage_tokens, StreamAccounting};
use serde_json::json;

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
