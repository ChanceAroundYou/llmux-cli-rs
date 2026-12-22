use llmux_core::{media, usage_estimate::estimate_anthropic_tokens};
use serde_json::json;
use base64::{Engine, engine::general_purpose::STANDARD};

#[test]
fn bounded_read_image() {
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2400,1200).write_to(&mut bytes, image::ImageFormat::Png).unwrap();
    let mut body = json!({"messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"read","content":[{"type":"image","source":{"type":"base64","media_type":"image/png","data":STANDARD.encode(bytes.into_inner())}}]}]}]});
    assert_eq!(media::resize_messages(&mut body, 1200),1);
    assert_eq!(media::resize_messages(&mut body, 1200),0);
    let raw = STANDARD.decode(body["messages"][0]["content"][0]["content"][0]["source"]["data"].as_str().unwrap()).unwrap();
    assert_eq!(image::ImageReader::new(std::io::Cursor::new(raw)).with_guessed_format().unwrap().into_dimensions().unwrap(),(1200,600));
    assert_eq!(estimate_anthropic_tokens(&body),960);
}

#[test]
fn chat_tool_image_is_native_on_messages() {
    let chat=json!({"messages":[{"role":"tool","tool_call_id":"r","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,AA=="}}]}]});
    let anth=llmux_core::proxy::openai_anthropic::openai_to_anthropic_request(&chat,"m").unwrap();
    assert_eq!(anth["messages"][0]["content"][0]["content"][0]["source"]["data"],"AA==");
}
