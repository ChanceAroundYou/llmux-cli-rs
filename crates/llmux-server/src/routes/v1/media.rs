use llmux_core::protocol::Protocol;
use serde_json::Value;
use tokio::sync::Semaphore;

pub(super) const NO_VISION: &str = "Upstream does not support image input; select a vision-capable model";
static RESIZE: Semaphore = Semaphore::const_new(1);

#[derive(Default)]
struct Shape { images: usize, text: usize, files: usize }

impl Shape {
    fn add(&mut self, value: &Value) {
        match value {
            Value::Array(parts) => for part in parts { self.add(part); },
            Value::String(s) => self.text += s.len(),
            Value::Object(_) => match value["type"].as_str() {
                Some("image" | "image_url" | "input_image") => self.images += 1,
                Some("file" | "document" | "input_file") => self.files += 1,
                Some("text" | "input_text" | "output_text") => self.add(&value["text"]),
                Some("function_call_output" | "custom_tool_call_output") => self.add(&value["output"]),
                _ => self.add(&value["content"]),
            },
            _ => {}
        }
    }
    fn from_body(v: &Value) -> Self {
        let mut shape = Shape::default();
        shape.add(&v["messages"]);
        shape.add(&v["input"]);
        shape.add(&v["instructions"]);
        shape.add(&v["system"]);
        shape
    }
}

pub(super) async fn prepare(body: Value) -> Value {
    let Some(edge) = std::env::var("LLMUX_IMAGE_MAX_EDGE").ok()
        .and_then(|s| s.parse::<u32>().ok()).filter(|e| (512..=4096).contains(e)) else { return body };
    if Shape::from_body(&body).images == 0 { return body; }
    let Ok(permit) = RESIZE.try_acquire() else { return body };
    let mut body = body;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let resized = llmux_core::media::resize_messages(&mut body, edge);
        if resized > 0 { tracing::info!(resized, edge, "resized message images"); }
        body
    }).await.expect("image resize worker failed")
}

pub(super) fn check_conversion(before: &Value, after: &Value, ingress: Protocol, target: Protocol) -> Result<(), String> {
    let a = Shape::from_body(before);
    let b = Shape::from_body(after);
    let expanded = b.text > a.text.saturating_mul(2).saturating_add(65536);
    let lost = b.images < a.images || b.files < a.files;
    if expanded || lost {
        tracing::warn!(?ingress, ?target, images_in=a.images, images_out=b.images, files_in=a.files,
            files_out=b.files, text_in=a.text, text_out=b.text, "unexpected media conversion");
    }
    if lost { return Err("Target protocol cannot preserve all images or documents".into()); }
    Ok(())
}

pub(super) fn vision_rejection(status: u16, body: &str, request: &Value) -> bool {
    if !matches!(status, 400 | 415 | 422) || Shape::from_body(request).images == 0 { return false; }
    let Ok(v) = serde_json::from_str::<Value>(body) else { return false };
    let e = v.get("error").unwrap_or(&v);
    let message = e["message"].as_str().unwrap_or("").to_ascii_lowercase();
    e["code"] == "vision_disabled" || ["vision is disabled", "does not support image", "image input is not supported"]
        .iter().any(|s| message.contains(s))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn lost_tool_media_cannot_reach_upstream_as_text() {
        let input = json!({"messages":[{"content":[{"type":"tool_result","content":[{"type":"image"}]}]}]});
        let text = json!({"messages":[{"content":"A".repeat(70000)}]});
        assert!(check_conversion(&input,&text,Protocol::Messages,Protocol::Chat).is_err());
        let err = r#"{"error":{"code":"vision_disabled"}}"#;
        assert!(vision_rejection(400,err,&input));
        assert!(!vision_rejection(400,err,&text));
        assert!(!vision_rejection(503,err,&input));
    }
}
