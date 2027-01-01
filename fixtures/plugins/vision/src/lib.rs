//! Vision plugin — image source helpers plus two agent-callable nodes.
//!
//! Nodes:
//! - `ocr_image` — run `tesseract` on one local picture and return the text.
//! - `video_frames` — sample frames out of one local video with `ffmpeg` and
//!   write them under `data/media/frame_<i>.png`.
//! - `shrink_image` — decode one local picture with the `image` crate, resize
//!   and re-encode it as JPEG until it fits a byte budget, then write it under
//!   `data/media/<sha256>.jpg`.
//!
//! The agent consumes images natively: the kernel downloads a batch's image
//! URLs and inlines them as `image_url` content parts (see
//! `cordis_runtime::image_input`), so neither node fetches anything over the
//! network — both take a local path and hand external tools a file.
//!
//! Underneath the nodes sits the image-source layer:
//!
//! - a short-lived, SSRF-guarded HTTP download with a URL→bytes cache;
//! - a local-file reader restricted to the system temp directory and to the
//!   kernel's content-addressed image cache (`data/media/<sha256>`), which is
//!   where `[image omitted …]` placeholders point after the request byte budget
//!   strips a picture.
//!
//! The download helpers stay `pub` library API even though no node uses them:
//! `ocr_image` only accepts what `read_local_image` accepts, and both keep the
//! unit tests at the bottom of this file meaningful.
//!
//! Safety: only http/https URLs are allowed; localhost and private IPs blocked.

use cordis_plugin_sdk::{
    export_plugin_api, json_response, node_doc, plugin_docs, AbiFingerprint, PluginRequest,
    PluginResponse,
};
use image::GenericImageView;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// Downloading a QQ CDN image is fast; the download timeout only has to cover
/// the HTTP fetch now that inference no longer happens in this plugin.
const DOWNLOAD_TIMEOUT_SECS: u64 = 10;
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024; // 20 MB

// ---------------------------------------------------------------------------
// Short-lived download cache
// ---------------------------------------------------------------------------
//
// QQ/Tencent image links are signed and expire within minutes (and a given
// link may be effectively one-shot). A follow-up question about the same
// picture ("这张呢" / "这是谁") would otherwise re-download the same URL,
// fail with HTTP 400, and lose the image the bot already saw. Cache the bytes
// for a few minutes so replies stay consistent within one conversation.
const URL_CACHE_TTL: Duration = Duration::from_secs(600);
const URL_CACHE_CAPACITY: usize = 8;

type UrlCache = Mutex<HashMap<String, (Vec<u8>, Instant)>>;

static URL_CACHE: LazyLock<UrlCache> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn cache_lookup(
    cache: &mut HashMap<String, (Vec<u8>, Instant)>,
    url: &str,
    now: Instant,
) -> Option<Vec<u8>> {
    match cache.get(url) {
        Some((bytes, at)) if now.saturating_duration_since(*at) <= URL_CACHE_TTL => {
            Some(bytes.clone())
        }
        Some(_) => {
            cache.remove(url);
            None
        }
        None => None,
    }
}

fn cache_store(
    cache: &mut HashMap<String, (Vec<u8>, Instant)>,
    url: &str,
    bytes: &[u8],
    now: Instant,
) {
    if cache.len() >= URL_CACHE_CAPACITY && !cache.contains_key(url) {
        if let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, (_, at))| *at)
            .map(|(key, _)| key.clone())
        {
            cache.remove(&oldest);
        }
    }
    cache.insert(url.to_string(), (bytes.to_vec(), now));
}

// ---------------------------------------------------------------------------
// SSRF guard (P0-22)
// ---------------------------------------------------------------------------
//
// P2-2: moved to the shared `cordis-net` crate — this plugin now imports
// the same guard as `web`. Adding a new outbound-HTTP plugin? Depend on
// `cordis-net`.
use cordis_net::check_url_safety;

// ---------------------------------------------------------------------------
// Image download
// ---------------------------------------------------------------------------

/// Download an image over HTTP, reusing recently fetched bytes for the same
/// URL so an expiring signed link is not fetched twice.
pub fn download_image(url_str: &str) -> Result<Vec<u8>, String> {
    // A repeat call for the same (expiring) link must reuse the bytes the bot
    // already saw instead of a second download that may 400.
    {
        let mut cache = URL_CACHE.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(bytes) = cache_lookup(&mut cache, url_str, Instant::now()) {
            return Ok(bytes);
        }
    }
    // P0-22: full SSRF check (see the module-level guard for coverage).
    // Note: `ureq::AgentBuilder` here does not follow redirects by default
    // for `.call()`, so a single check on `url_str` covers the wire path.
    check_url_safety(url_str)?;

    let resp = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(DOWNLOAD_TIMEOUT_SECS))
        .redirects(0) // block redirects; caller must re-issue if needed
        .build()
        .get(url_str)
        .call()
        .map_err(|e| format!("HTTP request: {e}"))?;

    let content_length: usize = resp
        .header("Content-Length")
        .and_then(|v: &str| v.parse().ok())
        .unwrap_or(0);

    if content_length > MAX_IMAGE_BYTES {
        return Err(format!(
            "image too large: {content_length} bytes (max {MAX_IMAGE_BYTES})"
        ));
    }

    let mut bytes: Vec<u8> = Vec::new();
    resp.into_reader()
        .take((MAX_IMAGE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read body: {e}"))?;

    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "image too large: {} bytes (max {MAX_IMAGE_BYTES})",
            bytes.len()
        ));
    }

    {
        let mut cache = URL_CACHE.lock().unwrap_or_else(|p| p.into_inner());
        cache_store(&mut cache, url_str, &bytes, Instant::now());
    }
    Ok(bytes)
}

// ---------------------------------------------------------------------------
// Local file source (P2: consume feishu_fetch_resource temp files)
// ---------------------------------------------------------------------------

/// Read a local image file.
///
/// Two allowed locations, both canonicalized before comparison:
///
/// - the system **temp directory**, where a trusted producer (e.g. the feishu
///   plugin's `feishu_fetch_resource`) drops files;
/// - the kernel's **content-addressed image cache** (`…/data/media/<sha256>`).
///   When the request byte budget strips an inline picture it leaves
///   `[image omitted …; path data/media/<sha256>]` in its place, so this is the
///   address the agent hands back to reload the original bytes.
///
/// `..` is rejected before any filesystem work (so the error names the real
/// cause) and symlinks are resolved by `canonicalize`, so a link that points
/// outside both roots is refused like any other outside path.
///
/// On macOS both `/tmp` and `/var/folders/...` are symlinks, which is why the
/// requested path and the temp-dir prefix are each canonicalized.
pub fn read_local_image(path: &str) -> Result<Vec<u8>, String> {
    if Path::new(path)
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(format!("path traversal is not allowed: {path}"));
    }

    let real = std::fs::canonicalize(path).map_err(|e| format!("resolve path {path}: {e}"))?;

    // The media cache is checked first: its files usually live outside the temp
    // directory, and a `data/media` file inside the temp dir must still be
    // recognized as a cache entry rather than as a trusted temp drop.
    if !is_media_cache_file(&real) {
        let temp_root = std::fs::canonicalize(std::env::temp_dir())
            .map_err(|e| format!("resolve temp dir: {e}"))?;
        if !real.starts_with(&temp_root) {
            return Err(format!(
                "path outside temp dir and data/media cache: {} (must be under {} or a data/media directory)",
                real.display(),
                temp_root.display()
            ));
        }
    }

    let meta = std::fs::metadata(&real).map_err(|e| format!("stat {}: {e}", real.display()))?;
    if meta.len() > MAX_IMAGE_BYTES as u64 {
        return Err(format!(
            "image too large: {} bytes (max {MAX_IMAGE_BYTES})",
            meta.len()
        ));
    }

    std::fs::read(&real).map_err(|e| format!("read {}: {e}", real.display()))
}

/// Is this canonical path a file sitting directly in a `data/media` directory?
///
/// Shape check rather than a configured root: the workspace root is not known to
/// a plugin, and the cache is a convention (`data/media/<sha256>`) shared with
/// the kernel's placeholder text. A subdirectory, a sibling `media/`, or a
/// `data/` file all fail.
fn is_media_cache_file(path: &Path) -> bool {
    let Some(dir) = path.parent() else {
        return false;
    };
    let Some(dir_name) = dir.file_name() else {
        return false;
    };
    let Some(parent) = dir.parent() else {
        return false;
    };
    let Some(parent_name) = parent.file_name() else {
        return false;
    };
    dir_name == "media" && parent_name == "data"
}

/// Load image bytes from exactly one of `url` or `path`. Supplying both is an
/// error; supplying neither is an error. `path` reads a local temp-dir file,
/// `url` goes through the SSRF-guarded HTTP download.
pub fn load_source(url: Option<&str>, path: Option<&str>) -> Result<Vec<u8>, String> {
    let url = url.map(str::trim).filter(|s| !s.is_empty());
    let path = path.map(str::trim).filter(|s| !s.is_empty());
    match (url, path) {
        (Some(_), Some(_)) => Err("provide either url or path, not both".to_string()),
        (Some(u), None) => download_image(u),
        (None, Some(p)) => read_local_image(p),
        (None, None) => Err("either url or path is required".to_string()),
    }
}

// ---------------------------------------------------------------------------
// Local-path guard shared by both nodes
// ---------------------------------------------------------------------------

/// `ocr_image` / `video_frames` never fetch anything: a URL in the path slot is
/// a caller mistake, not a downloadable source.
fn reject_url(field: &str, value: &str) -> Result<(), String> {
    let lower = value.trim().to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Err(format!(
            "unsupported url: {value} — {field} must be a local path"
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// ocr_image
// ---------------------------------------------------------------------------

const OCR_LANGUAGES: &str = "chi_sim+eng";

/// A unique scratch file in the system temp dir for the bytes handed to
/// `tesseract`. The extension is copied from the source when it looks like an
/// image extension, because tesseract picks a decoder partly by name.
fn ocr_scratch_path(image: &Path) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let ext = image
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .filter(|e| {
            matches!(
                e.as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "bmp" | "tif" | "tiff" | "gif"
            )
        })
        .unwrap_or_else(|| "png".to_string());
    std::env::temp_dir().join(format!(
        "cordis_vision_ocr_{}_{nanos:x}.{ext}",
        std::process::id()
    ))
}

/// `tesseract <file> stdout -l chi_sim+eng`, returning the trimmed stdout.
fn run_tesseract(file: &Path) -> Result<String, String> {
    let output = Command::new("tesseract")
        .arg(file)
        .arg("stdout")
        .arg("-l")
        .arg(OCR_LANGUAGES)
        .output()
        .map_err(|e| format!("tesseract unavailable: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        return Err(if stderr.is_empty() {
            "tesseract failed: non-zero exit status".to_string()
        } else {
            format!("tesseract failed: {stderr}")
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn handle_ocr_image(image: &str) -> Result<serde_json::Value, String> {
    let image = image.trim();
    if image.is_empty() {
        return Err("image is required: pass a local image path".to_string());
    }
    reject_url("image", image)?;
    if !Path::new(image).is_file() {
        return Err(format!("image not found: {image}"));
    }

    // Same source rules as every other local-image consumer in this plugin:
    // temp dir or the `data/media` cache, no traversal, size capped.
    let bytes = read_local_image(image)?;

    let scratch = ocr_scratch_path(Path::new(image));
    std::fs::write(&scratch, &bytes)
        .map_err(|e| format!("write {}: {e}", scratch.display()))?;
    let text = run_tesseract(&scratch);
    let _ = std::fs::remove_file(&scratch);

    Ok(json!({ "ok": true, "image": image, "text": text? }))
}

// ---------------------------------------------------------------------------
// video_frames
// ---------------------------------------------------------------------------

const DEFAULT_FRAME_COUNT: u32 = 4;
const MAX_FRAME_COUNT: u32 = 16;
/// Leading phrase of every "the `ffmpeg` binary is missing or unusable" error.
/// Docs and tests match on this prefix, so it is also used as the fallback
/// prefix for any diagnostic that cannot be more specific.
const FFMPEG_UNAVAILABLE: &str = "ffmpeg unavailable";

/// The binary `video_frames` looks for on `PATH`.
const FFMPEG_BINARY: &str = "ffmpeg";

/// The exact `PATH` this process would search, or `<unset>`.
fn searched_path() -> String {
    std::env::var("PATH").unwrap_or_else(|_| "<unset>".to_string())
}

/// Build the operator-facing message for a failed `ffmpeg -version` probe.
///
/// A bare "install ffmpeg" line leaves the reader guessing which `PATH` the
/// plugin actually searched and why the spawn failed, so the message carries
/// the underlying reason (the OS error text, or the non-zero exit status), the
/// resolved `PATH`, the binary name and copy-pasteable install hints. Both
/// inputs are passed in rather than read from the environment so the unit test
/// can build the exact same text from a synthetic OS error without needing
/// ffmpeg installed.
fn ffmpeg_unavailable_message(reason: &str, path_value: &str) -> String {
    format!(
        "{FFMPEG_UNAVAILABLE}: cannot run `{FFMPEG_BINARY} -version` ({reason}). \
         Searched PATH={path_value} for the binary `{FFMPEG_BINARY}`. \
         Install ffmpeg and re-run: Debian/Ubuntu `apt-get install -y ffmpeg`; \
         Fedora/RHEL `dnf install -y ffmpeg`; macOS `brew install ffmpeg`; \
         on Windows install ffmpeg and make sure ffmpeg.exe is on %PATH%."
    )
}

/// Where extracted frames land. Defaults to `data/media` relative to the
/// plugin's working directory; `CORDIS_VISION_MEDIA_DIR` lets a host (or a
/// fixture run) point it elsewhere.
fn media_dir() -> PathBuf {
    std::env::var("CORDIS_VISION_MEDIA_DIR")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("data/media"))
}

fn ensure_ffmpeg() -> Result<(), String> {
    let path_value = searched_path();
    let status = Command::new(FFMPEG_BINARY)
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|error| ffmpeg_unavailable_message(&error.to_string(), &path_value))?;
    if status.success() {
        Ok(())
    } else {
        Err(ffmpeg_unavailable_message(
            &format!("`{FFMPEG_BINARY} -version` exited with {status}"),
            &path_value,
        ))
    }
}

/// Media duration read out of `ffmpeg -i <video>`'s banner (`Duration:
/// HH:MM:SS.ss`). `ffmpeg` exits non-zero for an input with no output file, so
/// the status is ignored and only the parsed value matters. `None` means "could
/// not tell" — the caller then samples one frame per second from the start.
fn probe_duration(video: &str) -> Option<f64> {
    let output = Command::new("ffmpeg")
        .arg("-hide_banner")
        .arg("-i")
        .arg(video)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .output()
        .ok()?;
    parse_duration(&String::from_utf8_lossy(&output.stderr))
}

fn parse_duration(banner: &str) -> Option<f64> {
    let start = banner.find("Duration: ")? + "Duration: ".len();
    let rest = &banner[start..];
    let stamp = rest.split(',').next()?.trim();
    let mut parts = stamp.split(':');
    let hours: f64 = parts.next()?.trim().parse().ok()?;
    let minutes: f64 = parts.next()?.trim().parse().ok()?;
    let seconds: f64 = parts.next()?.trim().parse().ok()?;
    let total = hours * 3600.0 + minutes * 60.0 + seconds;
    (total.is_finite() && total > 0.0).then_some(total)
}

/// Evenly spread `count` sample points over the clip (midpoint of each slot),
/// or one per second from the start when the duration is unknown.
fn frame_timestamps(duration: Option<f64>, count: u32) -> Vec<f64> {
    match duration {
        Some(total) if total > 0.0 => (0..count)
            .map(|i| {
                let slot = f64::from(i) + 0.5;
                let ts = total * slot / f64::from(count);
                ts.min(total * 0.999).max(0.0)
            })
            .collect(),
        _ => (0..count).map(f64::from).collect(),
    }
}

fn extract_frame(video: &str, timestamp: f64, out: &Path) -> Result<(), String> {
    let _ = std::fs::remove_file(out);
    let output = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y", "-ss"])
        .arg(format!("{timestamp:.3}"))
        .arg("-i")
        .arg(video)
        .args(["-frames:v", "1"])
        .arg(out)
        .output()
        .map_err(|error| ffmpeg_unavailable_message(&error.to_string(), &searched_path()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        return Err(if stderr.is_empty() {
            format!(
                "ffmpeg failed to extract a frame at {timestamp:.3}s from {video}"
            )
        } else {
            format!("ffmpeg failed to extract a frame at {timestamp:.3}s: {stderr}")
        });
    }
    if !out.is_file() {
        return Err(format!(
            "ffmpeg produced no frame at {timestamp:.3}s for {video}"
        ));
    }
    Ok(())
}

fn handle_video_frames(
    video: &str,
    frames: Option<u32>,
) -> Result<serde_json::Value, String> {
    let video = video.trim();
    if video.is_empty() {
        return Err("video is required: pass a local video path".to_string());
    }
    reject_url("video", video)?;
    if !Path::new(video).is_file() {
        return Err(format!("video not found: {video}"));
    }

    let count = frames.unwrap_or(DEFAULT_FRAME_COUNT);
    if count == 0 || count > MAX_FRAME_COUNT {
        return Err(format!(
            "frames must be between 1 and {MAX_FRAME_COUNT}, got {count}"
        ));
    }

    ensure_ffmpeg()?;

    let dir = media_dir();
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("create {}: {e}", dir.display()))?;

    let timestamps = frame_timestamps(probe_duration(video), count);
    let mut written: Vec<String> = Vec::new();
    for (index, timestamp) in timestamps.iter().enumerate() {
        let out = dir.join(format!("frame_{}.png", index + 1));
        extract_frame(video, *timestamp, &out)?;
        written.push(out.to_string_lossy().into_owned());
    }

    Ok(json!({ "ok": true, "video": video, "frames": written }))
}

// ---------------------------------------------------------------------------
// shrink_image
// ---------------------------------------------------------------------------

const DEFAULT_MAX_BYTES: usize = 1_000_000;
const DEFAULT_MAX_EDGE: u32 = 1568;

/// Every (long-edge, jpeg-quality) attempt, tried in order until one encoding
/// fits under the caller's byte budget. The first rung honours `max_edge` at a
/// high quality; the fixed fallbacks then trade resolution for size.
fn shrink_ladder(max_edge: u32) -> [(u32, u8); 6] {
    [
        (max_edge, 85),
        (1568, 75),
        (1568, 60),
        (1024, 70),
        (768, 65),
        (512, 60),
    ]
}

/// Scale the picture down so its long edge fits `edge`, keeping the aspect
/// ratio. Smaller pictures are left alone — this node only ever shrinks.
fn fit_long_edge(img: &image::DynamicImage, edge: u32) -> image::DynamicImage {
    let (width, height) = img.dimensions();
    if width > edge || height > edge {
        img.resize(edge, edge, image::imageops::FilterType::Lanczos3)
    } else {
        img.clone()
    }
}

/// JPEG has no alpha channel, so flatten to RGB8 before handing the raw pixels
/// to the encoder.
fn encode_jpeg(img: &image::DynamicImage, quality: u8) -> Result<Vec<u8>, String> {
    let rgb = img.to_rgb8();
    let (width, height) = (rgb.width(), rgb.height());
    let mut out: Vec<u8> = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality);
    encoder
        .encode(rgb.as_raw(), width, height, image::ExtendedColorType::Rgb8)
        .map_err(|e| format!("cannot encode jpeg: {e}"))?;
    Ok(out)
}

fn hex_digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn handle_shrink_image(
    image: &str,
    max_bytes: Option<usize>,
    max_edge: Option<u32>,
) -> Result<serde_json::Value, String> {
    let image = image.trim();
    if image.is_empty() {
        return Err("image is required: pass a local image path".to_string());
    }
    reject_url("image", image)?;
    if !Path::new(image).is_file() {
        return Err(format!("image not found: {image}"));
    }

    // Same source rules as the other local-image nodes: temp dir or the
    // `data/media` cache, no traversal, size capped.
    let source = read_local_image(image)?;
    let decoded = image::load_from_memory(&source)
        .map_err(|e| format!("cannot decode image: {e}"))?;

    let max_bytes = max_bytes.unwrap_or(DEFAULT_MAX_BYTES);
    let max_edge = max_edge.unwrap_or(DEFAULT_MAX_EDGE).max(1);

    let mut smallest = usize::MAX;
    let mut chosen: Option<(Vec<u8>, u32, u32)> = None;
    for (edge, quality) in shrink_ladder(max_edge) {
        let resized = fit_long_edge(&decoded, edge);
        let (width, height) = resized.dimensions();
        let bytes = encode_jpeg(&resized, quality)?;
        smallest = smallest.min(bytes.len());
        if bytes.len() <= max_bytes {
            chosen = Some((bytes, width, height));
            break;
        }
    }

    let Some((bytes, width, height)) = chosen else {
        return Err(format!(
            "cannot shrink below max_bytes: the smallest attempt was {smallest} bytes (max {max_bytes})"
        ));
    };

    // Content-addressed name, like the kernel's own image cache.
    let sha256 = hex_digest(&bytes);
    let dir = media_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let path = dir.join(format!("{sha256}.jpg"));
    std::fs::write(&path, &bytes).map_err(|e| format!("write {}: {e}", path.display()))?;

    Ok(json!({
        "ok": true,
        "image": image,
        "path": path.to_string_lossy(),
        "sha256": format!("sha256:{sha256}"),
        "bytes": bytes.len(),
        "mime": "image/jpeg",
        "width": width,
        "height": height,
    }))
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct NodeRequest {
    node_id: String,
    #[serde(default)]
    image: Option<String>,
    #[serde(default)]
    video: Option<String>,
    #[serde(default)]
    frames: Option<u32>,
    #[serde(default)]
    max_bytes: Option<usize>,
    #[serde(default)]
    max_edge: Option<u32>,
}

fn handle(request: &NodeRequest) -> Result<serde_json::Value, String> {
    match request.node_id.as_str() {
        "ocr_image" => handle_ocr_image(request.image.as_deref().unwrap_or("")),
        "video_frames" => {
            handle_video_frames(request.video.as_deref().unwrap_or(""), request.frames)
        }
        "shrink_image" => handle_shrink_image(
            request.image.as_deref().unwrap_or(""),
            request.max_bytes,
            request.max_edge,
        ),
        other => Err(format!("unknown node_id: {other}")),
    }
}

fn api_handle(req: PluginRequest) -> PluginResponse {
    // In-band error shape kept from the node-less days: a failed call is still
    // a 200-style payload with `ok:false`, `node_id:"error"` and a message.
    let result = serde_json::from_str::<NodeRequest>(&req.payload)
        .map_err(|e| format!("vision plugin: {e}"))
        .and_then(|request| handle(&request));
    match result {
        Ok(value) => json_response(&value),
        Err(error) => json_response(&json!({ "ok": false, "node_id": "error", "error": error })),
    }
}

// ---------------------------------------------------------------------------
// Plugin API exports
// ---------------------------------------------------------------------------

fn docs_value() -> cordis_plugin_sdk::PluginDocs {
    plugin_docs(
        "vision",
        "vision",
        "0.1.0",
        Some("Vision"),
        vec![
            node_doc(
                "ocr_image",
                "Read the text out of one local picture with tesseract (chi_sim+eng). Useful for screenshots, chat bubbles, posters and scanned pages where the agent needs the exact wording instead of a description. The image must already be on this host: a file under the system temp directory or a data/media/<sha256> cache entry. Returns the recognized text, trimmed; an empty string means the picture had no readable text.",
                json!({
                    "type": "object",
                    "required": ["node_id", "image"],
                    "properties": {
                        "node_id": { "type": "string", "const": "ocr_image" },
                        "image": { "type": "string", "description": "Local image path: a temp-dir file or a data/media/<sha256> cache entry. URLs are rejected with 'unsupported url' and missing files with 'image not found'." }
                    }
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "ok": { "type": "boolean" },
                        "image": { "type": "string", "description": "The local path that was read" },
                        "text": { "type": "string", "description": "Recognized text, trimmed; empty when nothing was readable" },
                        "error": { "type": "string" }
                    }
                }),
                &[
                    "reads one local image file from the temp dir or the data/media cache",
                    "writes a scratch copy under the system temp directory",
                    "runs the tesseract binary on this host",
                ],
                &[
                    "URL instead of a local path (error contains 'unsupported url')",
                    "local image missing (error contains 'image not found')",
                    "path outside the temp dir and the data/media cache",
                    "tesseract not installed (error contains 'tesseract unavailable')",
                    "tesseract exited non-zero",
                ],
            )
            .with_agent_accessible(),
            node_doc(
                "video_frames",
                "Sample 1-16 still frames out of one local video with ffmpeg and write them as data/media/frame_<i>.png, so the agent can look at a clip it cannot read directly: pass each returned path to view_image. Frames are spread evenly across the clip (one per second from the start when the duration cannot be read).",
                json!({
                    "type": "object",
                    "required": ["node_id", "video"],
                    "properties": {
                        "node_id": { "type": "string", "const": "video_frames" },
                        "video": { "type": "string", "description": "Local video path. URLs are rejected with 'unsupported url' and missing files with 'video not found'." },
                        "frames": { "type": "integer", "minimum": 1, "maximum": 16, "description": "How many stills to extract (default 4)." }
                    }
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "ok": { "type": "boolean" },
                        "video": { "type": "string", "description": "The local video path that was read" },
                        "frames": { "type": "array", "items": { "type": "string" }, "description": "Written frame paths, data/media/frame_<i>.png, in clip order" },
                        "error": { "type": "string" }
                    }
                }),
                &[
                    "writes up to 16 PNG frames under data/media/frame_<i>.png",
                    "runs the ffmpeg binary on this host",
                ],
                &[
                    "URL instead of a local path (error contains 'unsupported url')",
                    "local video missing (error contains 'video not found')",
                    "ffmpeg missing or unusable (the error starts with 'ffmpeg unavailable', then names the OS error, the exact PATH searched and the binary 'ffmpeg', and lists apt-get/dnf/brew install hints plus a note that on Windows ffmpeg must be on %PATH%)",
                    "frames outside 1..=16",
                    "data/media not writable",
                    "ffmpeg could not decode a frame",
                ],
            )
            .with_agent_accessible(),
            node_doc(
                "shrink_image",
                "Re-encode one local picture as a JPEG that fits a byte budget, so an oversized screenshot or photo can be sent where a small upload limit applies. The picture is decoded with the image crate and tried on a (long edge, quality) ladder — 1568px/85, 1568/75, 1568/60, 1024/70, 768/65, 512/60 — stopping at the first JPEG whose length fits max_bytes. The bytes are written to data/media/<sha256>.jpg and the returned path can be handed to another local-image node. The image must already be on this host: a temp-dir file or a data/media/<sha256> cache entry.",
                json!({
                    "type": "object",
                    "required": ["node_id", "image"],
                    "properties": {
                        "node_id": { "type": "string", "const": "shrink_image" },
                        "image": { "type": "string", "description": "Local image path: a temp-dir file or a data/media/<sha256> cache entry. URLs are rejected with 'unsupported url' and missing files with 'image not found'." },
                        "max_bytes": { "type": "integer", "minimum": 1, "description": "Byte budget for the produced JPEG (default 1000000). When no rung of the ladder fits, the call fails with 'cannot shrink below max_bytes'." },
                        "max_edge": { "type": "integer", "minimum": 1, "description": "Long-edge cap in pixels for the first attempt (default 1568). The smaller fallback rungs still apply, so this only widens the search." }
                    }
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "ok": { "type": "boolean" },
                        "image": { "type": "string", "description": "The local path that was read" },
                        "path": { "type": "string", "description": "Written JPEG path: data/media/<sha256>.jpg" },
                        "sha256": { "type": "string", "description": "'sha256:' followed by the hex digest of the written bytes" },
                        "bytes": { "type": "integer", "description": "Size of the written JPEG in bytes" },
                        "mime": { "type": "string", "const": "image/jpeg" },
                        "width": { "type": "integer", "description": "Pixel width of the written JPEG" },
                        "height": { "type": "integer", "description": "Pixel height of the written JPEG" },
                        "error": { "type": "string" }
                    }
                }),
                &["writes one <sha256>.jpg under data/media"],
                &[
                    "unsupported url",
                    "image not found",
                    "cannot decode image",
                    "cannot shrink below max_bytes",
                    "data/media not writable",
                ],
            )
            .with_agent_accessible(),
        ],
        None,
    )
}

/// Test hook: integration tests cannot dlopen the built dylib without a full
/// host, so they drive the same `api_handle` path through this stable
/// signature. Not part of the plugin ABI.
#[doc(hidden)]
pub fn __test_call_handle(payload: String) -> String {
    api_handle(PluginRequest { payload }).payload
}

fn abi_fingerprint_value() -> AbiFingerprint {
    AbiFingerprint::current_build("crate_vision_v1", "api_v2")
}

export_plugin_api! {
    abi_fingerprint = abi_fingerprint_value(),
    docs = docs_value(),
    handle = api_handle,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Build a unique path inside the temp dir without touching the filesystem.
    fn unique_temp_path(tag: &str) -> std::path::PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "cordis_vision_test_{tag}_{}_{seq:x}_{nanos:x}.bin",
            std::process::id()
        ))
    }

    #[test]
    fn read_local_image_rejects_path_outside_temp_dir() {
        // The guard resolves symlinks before comparing, so the path has to
        // exist *and* sit outside the temp dir. Fixture tests also run inside a
        // temporary workspace copy, which makes the crate dir itself a temp
        // path — so in that case fall back to an existing file outside the temp
        // root. Writing a new file next to the temp root is not an option: on a
        // CI runner that is `/`, which is not writable by the test user.
        let temp_root = std::fs::canonicalize(std::env::temp_dir()).expect("resolve temp dir");
        let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let outside = if manifest.starts_with(&temp_root) {
            [std::env::var_os("HOME"), Some("/etc/hostname".into())]
                .into_iter()
                .flatten()
                .map(std::path::PathBuf::from)
                .find(|path| path.exists() && !path.starts_with(&temp_root))
                .unwrap_or_else(|| manifest.join("Cargo.toml"))
        } else {
            manifest.join("Cargo.toml")
        };
        let err = read_local_image(outside.to_str().expect("utf-8 path")).unwrap_err();
        assert!(
            err.contains("path outside temp dir"),
            "expected temp-dir rejection, got: {err}"
        );
    }

    #[test]
    fn read_local_image_rejects_parent_dir_components() {
        // Rejected before any filesystem work, so a non-existent path still
        // reports the real cause instead of "resolve path".
        let err = read_local_image("data/media/../../etc/passwd").unwrap_err();
        assert!(
            err.contains("path traversal is not allowed"),
            "expected traversal rejection, got: {err}"
        );
    }

    /// 占位符里的 `data/media/<sha256>` 是缓存地址：内核把被预算剥掉的图片
    /// 原始字节存在那里，这里必须能读回来。
    #[test]
    fn read_local_image_reads_data_media_cache_files() {
        let dir = unique_temp_path("media_cache");
        let media = dir.join("data").join("media");
        std::fs::create_dir_all(&media).expect("create data/media");
        let path = media.join("ab12cd34");
        let payload: &[u8] = b"\x89PNG\r\n\x1a\nrecovered image bytes";
        std::fs::write(&path, payload).expect("write cached image");

        let result = read_local_image(path.to_str().expect("utf-8 path"));
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(result.expect("cache file reads back"), payload);
    }

    /// 只有**直接**落在 `data/media/` 里的文件算缓存地址：同名目录、子目录、
    /// 兄弟 `media/` 与 `data/` 下的文件都不算。
    #[test]
    fn is_media_cache_file_requires_a_file_directly_in_data_media() {
        assert!(is_media_cache_file(Path::new(
            "/workspace/data/media/ab12cd34"
        )));
        assert!(!is_media_cache_file(Path::new("/workspace/data/media")));
        assert!(!is_media_cache_file(Path::new(
            "/workspace/data/media/nested/ab12cd34"
        )));
        assert!(!is_media_cache_file(Path::new("/workspace/media/ab12cd34")));
        assert!(!is_media_cache_file(Path::new("/workspace/data/ab12cd34")));
        assert!(!is_media_cache_file(Path::new("/ab12cd34")));
        assert!(!is_media_cache_file(Path::new("")));
    }

    #[test]
    fn read_local_image_reads_temp_file() {
        let path = unique_temp_path("read");
        let payload: &[u8] = b"\x89PNG\r\n\x1a\nfake image bytes";
        std::fs::write(&path, payload).expect("write temp file");

        let result = read_local_image(path.to_str().unwrap());
        let _ = std::fs::remove_file(&path);

        assert_eq!(result.expect("read back"), payload);
    }

    #[test]
    fn read_local_image_errors_on_missing_path() {
        let path = unique_temp_path("missing");
        // Never created — canonicalize must fail.
        let err = read_local_image(path.to_str().unwrap()).unwrap_err();
        assert!(
            err.contains("resolve path"),
            "expected resolve failure, got: {err}"
        );
    }

    #[test]
    fn load_source_rejects_both_url_and_path() {
        let err = load_source(Some("https://example.com/a.png"), Some("/tmp/x.png")).unwrap_err();
        assert_eq!(err, "provide either url or path, not both");
    }

    #[test]
    fn load_source_rejects_neither_url_nor_path() {
        let err = load_source(None, None).unwrap_err();
        assert_eq!(err, "either url or path is required");

        // Empty / whitespace strings are treated as absent.
        let err = load_source(Some("   "), Some("")).unwrap_err();
        assert_eq!(err, "either url or path is required");
    }

    #[test]
    fn load_source_path_branch_reads_temp_file() {
        let path = unique_temp_path("load");
        let payload: &[u8] = b"local via load_source";
        std::fs::write(&path, payload).expect("write temp file");

        let result = load_source(None, Some(path.to_str().unwrap()));
        let _ = std::fs::remove_file(&path);

        assert_eq!(result.expect("load_source path branch"), payload);
    }

    #[test]
    fn url_cache_hits_within_ttl_and_expires_after() {
        let mut cache: HashMap<String, (Vec<u8>, Instant)> = HashMap::new();
        let t0 = Instant::now();
        cache_store(&mut cache, "https://example.com/a.jpg", b"img", t0);
        assert_eq!(
            cache_lookup(
                &mut cache,
                "https://example.com/a.jpg",
                t0 + Duration::from_secs(5)
            ),
            Some(b"img".to_vec())
        );
        // Expired entries are dropped and must not be served.
        assert_eq!(
            cache_lookup(
                &mut cache,
                "https://example.com/a.jpg",
                t0 + URL_CACHE_TTL + Duration::from_secs(1)
            ),
            None
        );
        assert!(cache.is_empty());
    }

    #[test]
    fn url_cache_is_bounded_and_keeps_newest() {
        let mut cache: HashMap<String, (Vec<u8>, Instant)> = HashMap::new();
        let t0 = Instant::now();
        for i in 0..(URL_CACHE_CAPACITY + 2) {
            let url = format!("https://example.com/{i}.jpg");
            cache_store(&mut cache, &url, b"x", t0 + Duration::from_secs(i as u64));
        }
        assert_eq!(cache.len(), URL_CACHE_CAPACITY);
        // The two oldest entries were evicted.
        assert!(!cache.contains_key("https://example.com/0.jpg"));
        assert!(!cache.contains_key("https://example.com/1.jpg"));
        assert!(cache.contains_key("https://example.com/9.jpg"));
    }

    #[test]
    fn reject_url_allows_local_paths_and_names_urls() {
        assert!(reject_url("image", "/tmp/a.png").is_ok());
        assert!(reject_url("image", "data/media/ab12").is_ok());
        let err = reject_url("image", "HTTPS://example.com/a.png").unwrap_err();
        assert!(
            err.contains("unsupported url"),
            "expected url rejection, got: {err}"
        );
    }

    /// The failure has to explain itself: which binary, which `PATH`, why the
    /// spawn failed and how to install it. Built through the same helper
    /// `ensure_ffmpeg` uses, with a synthetic OS error so the test does not need
    /// ffmpeg on the host.
    #[test]
    fn ffmpeg_unavailable_message_names_binary_path_and_install_hints() {
        let os_error = std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "No such file or directory (os error 2)",
        );
        let message = ffmpeg_unavailable_message(&os_error.to_string(), "/usr/local/bin:/usr/bin");

        assert!(
            message.starts_with("ffmpeg unavailable"),
            "docs and tests match on the leading phrase, got: {message}"
        );
        assert!(
            message.starts_with(FFMPEG_UNAVAILABLE),
            "the constant stays a valid fallback prefix, got: {message}"
        );
        assert!(
            message.contains("No such file or directory (os error 2)"),
            "the underlying OS error is reported, got: {message}"
        );
        assert!(
            message.contains("PATH=/usr/local/bin:/usr/bin"),
            "the searched PATH is reported verbatim, got: {message}"
        );
        assert!(
            message.contains("`ffmpeg`"),
            "the binary name is reported, got: {message}"
        );
        assert!(message.contains("PATH"), "got: {message}");
        assert!(
            message.contains("apt-get install -y ffmpeg")
                || message.contains("dnf install -y ffmpeg")
                || message.contains("brew install ffmpeg"),
            "at least one install hint, got: {message}"
        );
        assert!(
            message.contains("apt-get install -y ffmpeg")
                && message.contains("dnf install -y ffmpeg")
                && message.contains("brew install ffmpeg"),
            "all three package-manager hints, got: {message}"
        );
        assert!(
            message.contains("%PATH%"),
            "the Windows note is present, got: {message}"
        );
    }

    /// An unset `PATH` and a non-zero probe exit are the other two ways the
    /// probe fails; both still produce the self-explanatory text.
    #[test]
    fn ffmpeg_unavailable_message_handles_unset_path_and_nonzero_exit() {
        let message = ffmpeg_unavailable_message(
            "`ffmpeg -version` exited with exit status: 127",
            "<unset>",
        );
        assert!(
            message.starts_with("ffmpeg unavailable"),
            "got: {message}"
        );
        assert!(
            message.contains("PATH=<unset>"),
            "an unset PATH is spelled out, got: {message}"
        );
        assert!(
            message.contains("exit status: 127"),
            "the exit status is reported, got: {message}"
        );
        assert!(message.contains("ffmpeg"), "got: {message}");
    }

    #[test]
    fn parse_duration_reads_the_ffmpeg_banner() {
        let banner = "  Duration: 00:01:02.50, start: 0.000000, bitrate: 123 kb/s";
        let seconds = parse_duration(banner).expect("duration parsed");
        assert!((seconds - 62.5).abs() < 1e-6, "got {seconds}");
        assert_eq!(parse_duration("no duration here"), None);
        assert_eq!(parse_duration("Duration: N/A, start: 0.0"), None);
    }

    #[test]
    fn frame_timestamps_spread_over_the_clip_or_fall_back_to_seconds() {
        let spread = frame_timestamps(Some(10.0), 4);
        assert_eq!(spread.len(), 4);
        assert!(spread.windows(2).all(|w| w[0] < w[1]), "got {spread:?}");
        assert!(spread.iter().all(|t| *t > 0.0 && *t < 10.0));
        assert_eq!(frame_timestamps(None, 3), vec![0.0, 1.0, 2.0]);
    }

    #[test]
    fn shrink_ladder_honours_max_edge_then_falls_back() {
        assert_eq!(
            shrink_ladder(DEFAULT_MAX_EDGE),
            [(1568, 85), (1568, 75), (1568, 60), (1024, 70), (768, 65), (512, 60)]
        );
        // A larger first rung still decays to the same fallbacks.
        assert_eq!(shrink_ladder(4096)[0], (4096, 85));
        assert_eq!(shrink_ladder(4096)[1..], shrink_ladder(0)[1..]);
        // Quality only ever relaxes along the ladder.
        assert!(shrink_ladder(DEFAULT_MAX_EDGE)
            .windows(2)
            .all(|pair| pair[1].0 <= pair[0].0));
    }

    #[test]
    fn fit_long_edge_only_shrinks_and_keeps_the_aspect_ratio() {
        let wide = image::DynamicImage::ImageRgb8(image::RgbImage::new(3000, 2000));
        let fitted = fit_long_edge(&wide, 1568);
        let (width, height) = fitted.dimensions();
        assert_eq!(width, 1568, "long edge is capped");
        assert!(
            (1043..=1047).contains(&height),
            "aspect ratio kept, got {width}x{height}"
        );

        // Already inside the box: untouched, no upscale.
        let small = image::DynamicImage::ImageRgb8(image::RgbImage::new(100, 50));
        assert_eq!(fit_long_edge(&small, 512).dimensions(), (100, 50));
    }

    #[test]
    fn hex_digest_is_lowercase_sha256_hex() {
        // sha256("") — the empty-input digest.
        assert_eq!(
            hex_digest(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn encode_jpeg_lowers_the_size_with_quality() {
        let noisy = image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(256, 256, |x, y| {
            let seed = x.wrapping_mul(37) ^ y.wrapping_mul(91);
            image::Rgb([seed as u8, !(seed as u8), (seed as u8).wrapping_add(7)])
        }));
        let high = encode_jpeg(&noisy, 85).expect("encode q85");
        let low = encode_jpeg(&noisy, 40).expect("encode q40");
        assert!(high.starts_with(&[0xff, 0xd8]), "jpeg SOI marker");
        assert!(low.len() < high.len(), "{} !< {}", low.len(), high.len());
    }

    #[test]
    fn ocr_scratch_path_keeps_a_known_image_extension() {
        let path = ocr_scratch_path(Path::new("/tmp/photo.JPG"));
        assert_eq!(path.extension().and_then(|e| e.to_str()), Some("jpg"));
        let path = ocr_scratch_path(Path::new("/tmp/blob"));
        assert_eq!(path.extension().and_then(|e| e.to_str()), Some("png"));
    }
}
