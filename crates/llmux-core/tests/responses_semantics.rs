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

#[test]
fn codex_exec_guidance_and_validation_follow_the_request() {
    let mut req = json!({"tools":[
        {"type":"custom","name":"exec","description":"Run JavaScript code using tools.exec_command and text(...)",
         "format":{"type":"grammar","syntax":"lark","definition":"start: source"}},
        {"type":"function","name":"wait","parameters":{"type":"object"}}
    ]});
    let chat = responses_req_to_chat_req(&req);
    let desc = chat["tools"][0]["function"]["description"].as_str().unwrap();
    for expected in ["await tools.exec_command", "text(result.output)", "start: source", "Run JavaScript code"] {
        assert!(desc.contains(expected), "{desc}");
    }
    let reply = |name: &str, input: &str| json!({"choices":[{"message":{"tool_calls":[{
        "id":"c", "function":{"name":name,"arguments":json!({"input":input}).to_string()}
    }]}}]});
    let contract = chat_tool_contract(&req);
    let js = r#"const result = await tools.exec_command({cmd: "git status"});"#;
    assert_eq!(chat_reply_with_contract(&reply("exec", js), "m", &contract)["output"][0]["input"], js);
    assert_eq!(chat_reply_with_contract(&reply("wait", "x"), "m", &contract)["output"][0]["type"], "function_call");
    req["tools"][0]["description"] = json!("Run shell commands, not JavaScript");
    let shell = chat_tool_contract(&req);
    assert_eq!(chat_reply_with_contract(&reply("exec", "git status"), "m", &shell)["output"][0]["input"], "git status");
    assert_eq!(responses_req_to_chat_req(&req)["tools"][0]["function"]["description"], req["tools"][0]["description"]);
}

#[test]
fn codex_agent_messages_keep_tasks_and_followups_in_order() {
    let agent = |text: &str| json!({
        "type":"agent_message", "author":"/root", "recipient":"/root/web",
        "content":[{"type":"input_text","text":text}],
        "internal_chat_message_metadata_passthrough":{"turn_id":"private"}
    });
    let req = json!({"input":[
        {"role":"user","content":"workspace"},
        agent("Message Type: NEW_TASK\nPayload: check the UI"),
        {"type":"message","role":"assistant","content":"checking"},
        agent("Message Type: MESSAGE\nPayload: include mobile"),
        {"type":"reasoning","encrypted_content":"private"}
    ]});
    let chat = responses_req_to_chat_req(&req);
    assert_eq!(chat["messages"], json!([
        {"role":"user","content":"workspace"},
        {"role":"user","content":"Message Type: NEW_TASK\nPayload: check the UI"},
        {"role":"assistant","content":"checking"},
        {"role":"user","content":"Message Type: MESSAGE\nPayload: include mobile"}
    ]));
    let messages = responses_req_to_anthropic_req(&req, "m");
    assert_eq!(messages["messages"][0]["content"][1]["text"], "Message Type: NEW_TASK\nPayload: check the UI");
    assert_eq!(messages["messages"][2]["content"][0]["text"], "Message Type: MESSAGE\nPayload: include mobile");
    assert!(!messages.to_string().contains("private"));
}
