//! `qq_fetch_image_url`：把入站消息里的裸图片链接落盘成本地文件，好让随后
//! 的 `view_image` 有东西可看。
//!
//! 链路走 kernel 的同一个入口（`qq::__test_call_handle` → `api_handle`），图床
//! 用本地 tiny_http stub 冒充，所以这里不连任何真实地址。回环地址在测试构建里
//! 默认可放行，但显式打开一次更稳（集成测试编译 lib 时不带 `cfg(test)`）。
//!
//! 三条硬约束各有一个断言：
//!   1. 落盘的 path 真的存在，内容就是 stub 发的那段字节；
//!   2. `sha256` 与字节一致，而且文件名就是它（内容寻址）；
//!   3. 同一份字节二次调用复用同一路径（目录里只有一份文件）。

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::thread;

/// 1×1 PNG：magic + IHDR + IDAT + IEND。只要文件头对，嗅探结果就是 image/png。
fn png_bytes() -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.extend_from_slice(&[0, 0, 0, 13]);
    bytes.extend_from_slice(b"IHDR");
    bytes.extend_from_slice(&[0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0]);
    bytes.extend_from_slice(&[0x1f, 0x15, 0xc4, 0x89]);
    bytes.extend_from_slice(&[0, 0, 0, 13]);
    bytes.extend_from_slice(b"IDAT");
    bytes.extend_from_slice(&[
        0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4,
    ]);
    bytes.extend_from_slice(&[0, 0, 0, 0]);
    bytes.extend_from_slice(b"IEND");
    bytes.extend_from_slice(&[0xae, 0x42, 0x60, 0x82]);
    bytes
}

fn temp_root(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let dir = std::env::temp_dir().join(format!(
        "qq-fetch-image-{}-{}-{}",
        std::process::id(),
        tag,
        nanos
    ));
    std::fs::create_dir_all(&dir).expect("create temp root");
    dir
}

/// 一个回 `status` + `body` 的极简图床 stub，答任意多次请求（二次调用要复用
/// 同一条路径，但仍会重新下载一次字节来算 sha256）。
fn spawn_stub(body: Vec<u8>, status: u16) -> String {
    let server = tiny_http::Server::http("127.0.0.1:0").expect("bind image stub");
    let port = server
        .server_addr()
        .to_ip()
        .expect("stub must listen on an IP socket")
        .port();
    thread::spawn(move || {
        for request in server.incoming_requests() {
            let response = tiny_http::Response::from_data(body.clone()).with_status_code(status);
            let _ = request.respond(response);
        }
    });
    // 真实 NapCat 的图片链接也是 `.../download?...` 这种带查询串的形状。
    format!("http://127.0.0.1:{port}/download?appid=1407&fileid=abc&rkey=xyz")
}

fn call(request: Value) -> Value {
    let raw = qq::__test_call_handle(request.to_string());
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("plugin response is not JSON ({e}): {raw}"))
}

fn fetch(dir: &Path, url: &str) -> Value {
    call(json!({
        "node_id": "qq_fetch_image_url",
        "url": url,
        "data_dir": dir.to_str().expect("utf-8 temp dir"),
    }))
}

#[test]
fn downloads_the_image_into_the_content_addressed_cache() {
    qq::__test_allow_loopback_image_urls(true);
    let root = temp_root("store");
    let png = png_bytes();
    let url = spawn_stub(png.clone(), 200);

    let resp = fetch(&root, &url);
    assert_eq!(resp["ok"], true, "{resp}");
    assert_eq!(resp["node_id"], "qq_fetch_image_url", "{resp}");
    assert!(resp["error"].is_null(), "{resp}");

    let data = &resp["data"];
    let path = PathBuf::from(data["path"].as_str().expect("path string"));
    assert!(path.is_file(), "the cached file must exist: {resp}");
    assert_eq!(
        std::fs::read(&path).expect("read cached file"),
        png,
        "the file must hold exactly the served bytes"
    );

    // 内容寻址：sha256 与字节一致，文件名就是它，扩展名来自嗅探结果。
    let sha = data["sha256"].as_str().expect("sha256 string");
    assert_eq!(sha, qq::__test_sha256_hex(&png), "{resp}");
    assert_eq!(sha.len(), 64, "{resp}");
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    assert_eq!(name, format!("{sha}.png"), "{resp}");
    assert_eq!(
        path.parent(),
        Some(root.join("media").as_path()),
        "the cache lives in <data_dir>/media: {resp}"
    );

    assert_eq!(data["bytes"], json!(png.len()), "{resp}");
    assert_eq!(data["mime"], "image/png", "mime is sniffed from the bytes: {resp}");
    assert_eq!(data["url"], json!(url), "{resp}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_second_call_reuses_the_same_path() {
    qq::__test_allow_loopback_image_urls(true);
    let root = temp_root("reuse");
    let png = png_bytes();
    let url = spawn_stub(png.clone(), 200);

    let first = fetch(&root, &url);
    assert_eq!(first["ok"], true, "{first}");
    let second = fetch(&root, &url);
    assert_eq!(second["ok"], true, "{second}");

    assert_eq!(
        first["data"]["path"], second["data"]["path"],
        "identical bytes must land on the identical path"
    );
    assert_eq!(first["data"]["sha256"], second["data"]["sha256"]);

    let media = root.join("media");
    let files: Vec<String> = std::fs::read_dir(&media)
        .expect("media dir")
        .flatten()
        .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
        .filter(|name| !name.starts_with('.'))
        .collect();
    assert_eq!(files.len(), 1, "one copy per byte string: {files:?}");
    assert_eq!(
        std::fs::read(media.join(&files[0])).expect("read"),
        png,
        "the single copy is still intact (no truncating rewrite)"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn expired_rkey_is_reported_as_rkey_expired() {
    qq::__test_allow_loopback_image_urls(true);
    let root = temp_root("forbidden");
    let url = spawn_stub(png_bytes(), 403);

    let resp = fetch(&root, &url);
    assert_eq!(resp["ok"], false, "{resp}");
    let error = resp["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("rkey expired or forbidden"),
        "403 means the rkey went stale: {resp}"
    );
    assert!(error.contains("HTTP 403"), "{resp}");
    assert!(resp["data"]["path"].is_null(), "{resp}");
    // 被拒时不留半截文件。
    assert!(!root.join("media").exists(), "{resp}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn foreign_hosts_are_refused_before_any_download() {
    qq::__test_allow_loopback_image_urls(true);
    let root = temp_root("outside");
    // 域名闸门在触网之前就拒绝：这个域名根本不存在也无所谓。
    let resp = fetch(&root, "https://evil.example.com/a.png");
    assert_eq!(resp["ok"], false, "{resp}");
    let error = resp["error"].as_str().unwrap_or_default();
    assert!(error.starts_with("outside:"), "{resp}");
    assert!(error.contains("evil.example.com"), "{resp}");
    assert!(!root.join("media").exists(), "{resp}");

    // 真实 QQ 图床形状的 host 不在测试里真的下载——只确认闸门放行它。
    assert_eq!(
        qq::__test_call_handle(
            json!({
                "node_id": "qq_fetch_image_url",
                "url": "not-a-url",
                "data_dir": root.to_str().expect("utf-8"),
            })
            .to_string()
        )
        .contains("outside"),
        true,
        "a scheme-less string is refused"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// QQ 小程序卡片的封面挂在腾讯自家 UGC 图床 `pic.ugcimg.cn` / `qq.ugcimg.cn`
/// 上：这两个 host 必须过域名闸门，而只是"长得像"的域名
/// （`evil-ugcimg.cn` / `ugcimg.cn.evil.com`）仍然被拒为 `outside`，报错文案还要
/// 点明白名单里有 `*.ugcimg.cn`，模型才知道该找什么样的链接。
///
/// 直接走域名闸门（`__test_image_url_check`），不走 `fetch`：放行的 host 会真的
/// 去下载，单测不该连真实图床。
#[test]
fn ugcimg_card_covers_pass_the_host_gate_and_lookalikes_do_not() {
    for url in [
        "https://pic.ugcimg.cn/cover/a.png",
        "https://qq.ugcimg.cn/cover/a.png",
        "https://PIC.UGCIMG.CN/cover/a.png",
    ] {
        qq::__test_image_url_check(url)
            .unwrap_or_else(|error| panic!("{url} must pass the host gate: {error}"));
    }

    for host in ["evil-ugcimg.cn", "ugcimg.cn.evil.com", "notugcimg.cn"] {
        let url = format!("https://{host}/cover/a.png");
        let error = qq::__test_image_url_check(&url).expect_err("a look-alike host must be refused");
        assert!(error.starts_with("outside:"), "{error}");
        assert!(
            error.contains(host),
            "the refusal must name the host: {error}"
        );
        assert!(
            error.contains("*.ugcimg.cn"),
            "the refusal must list the UGC image host: {error}"
        );
    }
}
