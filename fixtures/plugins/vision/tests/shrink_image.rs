//! Integration tests for the `shrink_image` node, driven through the real
//! `api_handle` path via `__test_call_handle` so the parse → dispatch →
//! response shape is exactly what the agent sees.
//!
//! The source fixtures are generated here with the same `image` crate the node
//! uses: a large noisy PNG (noise does not compress, so the encoder has real
//! work to do) and a couple of rejection cases.

use image::ImageEncoder;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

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
    response
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// One writable `data/media` stand-in per test process, installed once as
/// `CORDIS_VISION_MEDIA_DIR` so the node never writes into the repo. The value
/// is identical for every caller, so the parallel test threads cannot race into
/// different directories.
fn media_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    static LOCK: Mutex<()> = Mutex::new(());
    DIR.get_or_init(|| {
        let _guard = LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        // The path keeps a `data/media` tail so the written file really does
        // sit in a `data/media` directory, exactly like the node's default.
        let dir = std::env::temp_dir()
            .join(format!(
                "cordis_vision_shrink_media_{}_{nanos:x}",
                std::process::id()
            ))
            .join("data")
            .join("media");
        std::fs::create_dir_all(&dir).expect("create test media dir");
        // SAFETY-equivalent: single-threaded guard plus one fixed value.
        std::env::set_var("CORDIS_VISION_MEDIA_DIR", &dir);
        dir
    })
    .as_path()
}

/// A noisy RGB picture straight into the temp dir, written with fast PNG
/// compression. Noise keeps the file large enough that the shrink ladder has to
/// do more than one step.
fn noisy_png(tag: &str, width: u32, height: u32) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path = std::env::temp_dir().join(format!(
        "cordis_vision_shrink_{tag}_{}_{seq:x}_{nanos:x}.png",
        std::process::id()
    ));

    // Deterministic LCG: a fixed seed keeps the fixture reproducible while the
    // bytes stay incompressible.
    let mut state: u64 = 0x2545_f491_4f6c_dd1d;
    let mut img = image::RgbImage::new(width, height);
    for pixel in img.pixels_mut() {
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        let bits = (state >> 33) as u32;
        *pixel = image::Rgb([(bits & 0xff) as u8, ((bits >> 8) & 0xff) as u8, ((bits >> 16) & 0xff) as u8]);
    }

    let file = std::fs::File::create(&path).expect("create fixture");
    let encoder = image::codecs::png::PngEncoder::new_with_quality(
        std::io::BufWriter::new(file),
        image::codecs::png::CompressionType::Fast,
        image::codecs::png::FilterType::NoFilter,
    );
    encoder
        .write_image(img.as_raw(), width, height, image::ExtendedColorType::Rgb8)
        .expect("encode fixture png");
    path
}

fn missing_temp_file(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir()
        .join(format!(
            "cordis_vision_shrink_{tag}_{}_{nanos}.bin",
            std::process::id()
        ))
        .to_string_lossy()
        .into_owned()
}

#[test]
fn shrink_image_writes_a_jpeg_under_data_media() {
    let media = media_dir().to_path_buf();
    let source = noisy_png("ok", 2400, 1600);
    let response = call(serde_json::json!({
        "node_id": "shrink_image",
        "image": source.to_string_lossy(),
        "max_bytes": 400_000usize,
        "max_edge": 1568
    }));
    let _ = std::fs::remove_file(&source);

    assert_eq!(
        response.get("ok").and_then(Value::as_bool),
        Some(true),
        "expected success, got: {response}"
    );

    let bytes = response
        .get("bytes")
        .and_then(Value::as_u64)
        .expect("bytes present") as usize;
    assert!(bytes <= 400_000, "budget respected, got {bytes}");

    let path = response
        .get("path")
        .and_then(Value::as_str)
        .expect("path present");
    assert!(path.ends_with(".jpg"), "jpeg name, got {path}");
    assert!(
        path.contains("data/media") || path.starts_with(media.to_string_lossy().as_ref()),
        "written under the media dir, got {path}"
    );
    let written = std::fs::metadata(path).expect("written file exists");
    assert_eq!(written.len() as usize, bytes, "reported size is real");

    let sha = response
        .get("sha256")
        .and_then(Value::as_str)
        .expect("sha256 present");
    assert!(sha.starts_with("sha256:"), "prefixed digest, got {sha}");
    assert_eq!(sha.len(), "sha256:".len() + 64, "hex digest, got {sha}");
    assert!(
        path.contains(&sha["sha256:".len()..]),
        "content-addressed name, got {path} for {sha}"
    );

    assert_eq!(
        response.get("mime").and_then(Value::as_str),
        Some("image/jpeg")
    );
    let width = response
        .get("width")
        .and_then(Value::as_u64)
        .expect("width present");
    let height = response
        .get("height")
        .and_then(Value::as_u64)
        .expect("height present");
    assert!(width.max(height) <= 1568, "edge capped, got {width}x{height}");
}

#[test]
fn shrink_image_reports_a_missing_local_image() {
    let missing = missing_temp_file("missing");
    let response = call(serde_json::json!({
        "node_id": "shrink_image",
        "image": missing
    }));
    let error = error_message(&response);
    assert!(!error.is_empty(), "error message is not empty");
    assert!(
        error.contains("image not found"),
        "expected missing-image error, got: {error}"
    );
}

#[test]
fn shrink_image_rejects_https_links() {
    let response = call(serde_json::json!({
        "node_id": "shrink_image",
        "image": "https://example.com/a.png"
    }));
    let error = error_message(&response);
    assert!(
        error.contains("unsupported url"),
        "expected url rejection, got: {error}"
    );
}

#[test]
fn shrink_image_gives_up_when_the_budget_is_impossible() {
    let _ = media_dir();
    let source = noisy_png("tiny_budget", 2000, 1400);
    let response = call(serde_json::json!({
        "node_id": "shrink_image",
        "image": source.to_string_lossy(),
        "max_bytes": 200usize
    }));
    let _ = std::fs::remove_file(&source);

    let error = error_message(&response);
    assert!(
        error.contains("cannot shrink below max_bytes"),
        "expected budget failure, got: {error}"
    );
}
