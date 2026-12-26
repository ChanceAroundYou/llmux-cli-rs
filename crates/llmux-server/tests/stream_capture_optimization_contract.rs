use llmux_server::routes::v1::helpers::StreamCapture;

#[test]
fn complete_capture_preserves_bytes_across_head_tail_boundary() {
    let mut capture = StreamCapture::new(16);
    capture.push(b"abcdefghijklmno");
    assert!(capture.is_complete());
    assert_eq!(capture.to_body_string().as_deref(), Some("abcdefghijklmno"));
}

#[test]
fn complete_capture_preserves_utf8_split_across_buffers() {
    let mut capture = StreamCapture::new(16);
    capture.push("abcdefghijk🙂".as_bytes());
    assert_eq!(capture.to_body_string().as_deref(), Some("abcdefghijk🙂"));
}
