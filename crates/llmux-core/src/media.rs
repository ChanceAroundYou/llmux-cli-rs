//! Bounded local handling of Messages images. Never fetch remote URLs.
use base64::{engine::general_purpose::STANDARD, Engine};
use image::{ImageFormat, ImageReader};
use serde_json::Value;
use std::io::Cursor;

fn format(source: &Value) -> Option<ImageFormat> {
    match source["media_type"].as_str()? {
        "image/png" => Some(ImageFormat::Png),
        "image/jpeg" => Some(ImageFormat::Jpeg),
        _ => None,
    }
}

// Header only, including for count_tokens on large histories.
pub fn image_tokens(source: &Value) -> Option<u64> {
    let encoded = source["data"].as_str()?;
    let prefix = encoded.get(..encoded.len().min(8192))?;
    let bytes = STANDARD.decode(prefix).ok()?;
    let (w, h) = ImageReader::with_format(Cursor::new(bytes), format(source)?).into_dimensions().ok()?;
    Some((u64::from(w) * u64::from(h)).div_ceil(750).clamp(1, 1600))
}

fn smaller(source: &Value, edge: u32) -> Option<String> {
    let format = format(source)?;
    let data = source["data"].as_str()?;
    if data.len() > 12 * 1024 * 1024 { return None; }
    let bytes = STANDARD.decode(data).ok()?;
    let reader = || ImageReader::with_format(Cursor::new(&bytes), format);
    let (w, h) = reader().into_dimensions().ok()?;
    if w.max(h) <= edge || w.max(h) > 8192 || w.saturating_mul(h) > 8_000_000 { return None; }
    // Preserve animation and EXIF orientation by leaving such files unchanged.
    if bytes.windows(4).any(|w| matches!(w, b"acTL" | b"eXIf" | b"Exif")) { return None; }
    let mut decoder = reader();
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(48 << 20);
    decoder.limits(limits);
    let img = decoder.decode().ok()?;
    let mut out = Cursor::new(Vec::new());
    img.thumbnail(edge, edge).write_to(&mut out, format).ok()?;
    (out.get_ref().len() < bytes.len()).then(|| STANDARD.encode(out.into_inner()))
}

pub fn resize_messages(body: &mut Value, edge: u32) -> usize {
    let mut changed = 0;
    let mut budget = 4;
    for msg in body.get_mut("messages").and_then(Value::as_array_mut).into_iter().flatten().rev() {
        let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) else { continue };
        for block in blocks.iter_mut().rev() {
            let parts = if block["type"] == "tool_result" {
                let Some(content) = block.get_mut("content").and_then(Value::as_array_mut) else { continue };
                content.as_mut_slice()
            } else { std::slice::from_mut(block) };
            for part in parts {
                if part["type"] != "image" || part["source"]["type"] != "base64" { continue; }
                if budget == 0 { return changed; }
                budget -= 1;
                if let Some(encoded) = smaller(&part["source"], edge) {
                    part["source"]["data"] = Value::String(encoded);
                    changed += 1;
                }
            }
        }
    }
    changed
}
