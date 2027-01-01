//! Integration tests for the two agent-callable `vision` nodes.
//!
//! They drive the real `api_handle` path through `__test_call_handle`, so the
//! parse → dispatch → error-envelope shape is the one the agent sees. Only the
//! rejection paths are asserted here: a green host may or may not have
//! `tesseract` / `ffmpeg` installed, and the rejection cases have to win
//! regardless of that.

use serde_json::Value;

fn call(payload: Value) -> Value {
    let raw = vision::__test_call_handle(payload.to_string());
    serde_json::from_str(&raw).expect("plugin returned valid JSON")
}

fn error_message(response: &Value) -> String {
    assert_eq!(
        response.get("ok").and_then(Value::as_bool),
        Some(false),
        "expected an in-band failure, got: {response}"
    );
    assert_eq!(
        response.get("node_id").and_then(Value::as_str),
        Some("error"),
        "failures keep the node_id=\"error\" envelope: {response}"
    );
    response
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// A path that certainly does not exist, inside the temp dir so it is the
/// "missing" error and not a path-guard rejection.
fn missing_temp_file(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir()
        .join(format!(
            "cordis_vision_it_{tag}_{}_{nanos}.bin",
            std::process::id()
        ))
        .to_string_lossy()
        .into_owned()
}

#[test]
fn ocr_image_rejects_https_links() {
    let response = call(serde_json::json!({
        "node_id": "ocr_image",
        "image": "https://example.com/a.png"
    }));
    let error = error_message(&response);
    assert!(
        error.contains("unsupported url"),
        "expected url rejection, got: {error}"
    );
}

#[test]
fn video_frames_rejects_https_links() {
    let response = call(serde_json::json!({
        "node_id": "video_frames",
        "video": "http://example.com/clip.mp4",
        "frames": 2
    }));
    let error = error_message(&response);
    assert!(
        error.contains("unsupported url"),
        "expected url rejection, got: {error}"
    );
}

#[test]
fn ocr_image_reports_missing_local_image() {
    let missing = missing_temp_file("missing_image");
    let response = call(serde_json::json!({
        "node_id": "ocr_image",
        "image": missing
    }));
    let error = error_message(&response);
    assert!(
        error.contains("image not found"),
        "expected missing-image error, got: {error}"
    );
}

#[test]
fn video_frames_reports_missing_local_video() {
    let missing = missing_temp_file("missing_video");
    let response = call(serde_json::json!({
        "node_id": "video_frames",
        "video": missing
    }));
    let error = error_message(&response);
    assert!(
        error.contains("video not found"),
        "expected missing-video error, got: {error}"
    );
}

#[test]
fn unknown_node_id_keeps_the_in_band_error_shape() {
    let response = call(serde_json::json!({ "node_id": "vision_describe" }));
    let error = error_message(&response);
    assert!(
        error.contains("unknown node_id: vision_describe"),
        "got: {error}"
    );
}

#[test]
fn malformed_payload_keeps_the_parse_error_shape() {
    // Not JSON at all: the envelope is the same, the message names the plugin.
    let raw = vision::__test_call_handle("{not json".to_string());
    let response: Value = serde_json::from_str(&raw).expect("valid JSON");
    let error = error_message(&response);
    assert!(error.starts_with("vision plugin:"), "got: {error}");
}
