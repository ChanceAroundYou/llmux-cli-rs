use llmux_core::proxy::responses::*;
use serde_json::json;

#[test]
fn token_limit_round_trip() {
    let partial = chat_resp_to_responses_resp(&json!({"choices":[{"finish_reason":"length",
        "message":{"content":"half"}}]}), "m", &Default::default());
    assert_eq!(partial["status"], "incomplete");
    assert_eq!(partial["output"][0]["status"], "incomplete");
    assert_eq!(partial["incomplete_details"]["reason"], "max_output_tokens");
    assert_eq!(responses_to_chat(&partial,"m")["choices"][0]["finish_reason"], "length");
    assert_eq!(responses_to_anthropic(&partial,"m")["stop_reason"], "max_tokens");
}

#[test]
fn preserve_tool_constraints() {
    for (choice, expected) in [("auto","auto"),("none","none"),("any","required")] {
        let chat = chat_to_responses(&json!({"messages":[],"tool_choice":expected}),"m");
        assert_eq!(chat["tool_choice"], expected);
        let anth = anthropic_to_responses(&json!({"messages":[],"tool_choice":{"type":choice,"disable_parallel_tool_use":true}}),"m");
        assert_eq!(anth["tool_choice"], expected);
        assert_eq!(anth["parallel_tool_calls"], false);
    }
}

#[test]
fn mixed_images_are_not_serialized_text() {
    let blocks = json!([{"type":"text","text":"describe"},
        {"type":"image","source":{"type":"base64","media_type":"image/png","data":"AA=="}},
        {"type":"image","source":{"type":"url","url":"https://example.invalid/img"}}]);
    let translated = anthropic_to_responses(&json!({"messages":[{"role":"user","content":blocks},
        {"role":"user","content":[{"type":"tool_result","tool_use_id":"c","content":blocks}]}]}),"m");
    for content in [&translated["input"][0]["content"], &translated["input"][1]["output"]] {
        assert_eq!(content[0]["text"], "describe");
        assert_eq!(content[1], json!({"type":"input_image","image_url":"data:image/png;base64,AA=="}));
        assert_eq!(content[2], json!({"type":"input_image","image_url":"https://example.invalid/img"}));
    }
}
