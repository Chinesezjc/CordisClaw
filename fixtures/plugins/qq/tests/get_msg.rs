//! `qq_get_msg`：按 message_id 反查一条消息的完整消息体（OneBot v11 `get_msg`）。
//!
//! 入站事件里的引用（reply 段）只有 `[reply to msg_id=<id>]`：被引用那条消息说了
//! 什么、图是什么，模型看不到，只能猜。这个节点把那个 id 换成
//! `{message_id, text, images}`：
//!   - `images` 里必须有原消息那张图的 URL（kernel 靠它下载 + 内联成多模态）；
//!   - `text` 必须非空（否则模型会以为原消息没有正文）。
//!
//! 走 kernel 的同一个入口（`qq::__test_call_handle` → `api_handle`），用一个本地
//! OneBot stub 冒充渠道，不连任何真实地址。

use serde_json::{json, Value};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

/// 被引用那张图的地址（真实 NapCat 的 URL 就是这种形状，带查询串）。
const IMAGE_URL: &str = "https://multimedia.nt.qq.com.cn/download?appid=1407&fileid=abc&rkey=xyz";

type SeenCalls = Arc<Mutex<Vec<(String, Value)>>>;

/// 最小 OneBot v11 stub：记录每次 (path, 参数)，按 `retcode` 回包。
///   - `retcode == 0` → 原消息（引用段 + 文字 + 图片）；
///   - 其它值 → `{status: "ok", retcode: <n>, wording: ...}`：这正是「消息不存在」
///     在某些后端上的形状（`onebot_call` 不判它，节点自己必须判）。
struct FakeOneBot {
    url: String,
    calls: SeenCalls,
    retcode: Arc<AtomicI64>,
}

impl FakeOneBot {
    fn spawn() -> Self {
        let server = tiny_http::Server::http("127.0.0.1:0").expect("bind fake OneBot");
        let port = server
            .server_addr()
            .to_ip()
            .expect("fake server must listen on an IP socket")
            .port();
        let calls: SeenCalls = Arc::new(Mutex::new(Vec::new()));
        let recorder = calls.clone();
        let retcode = Arc::new(AtomicI64::new(0));
        let code = retcode.clone();
        thread::spawn(move || {
            for mut request in server.incoming_requests() {
                let mut body = String::new();
                let _ = request.as_reader().read_to_string(&mut body);
                let params: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                recorder
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .push((request.url().to_string(), params));
                let reply = match code.load(Ordering::SeqCst) {
                    0 => original_message(),
                    failure => json!({
                        "status": "ok",
                        "retcode": failure,
                        "wording": "get_msg failed: message not found"
                    }),
                };
                let header =
                    tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
                        .expect("static header is valid");
                let _ = request
                    .respond(tiny_http::Response::from_string(reply.to_string()).with_header(header));
            }
        });
        Self {
            url: format!("http://127.0.0.1:{port}"),
            calls,
            retcode,
        }
    }

    fn fail_with(&self, retcode: i64) {
        self.retcode.store(retcode, Ordering::SeqCst);
    }

    fn calls(&self) -> Vec<(String, Value)> {
        self.calls
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }
}

/// OneBot `get_msg` 的响应：被引用的原消息自己也是一条「引用 + 文字 + 图片」的消息。
fn original_message() -> Value {
    json!({
        "status": "ok",
        "retcode": 0,
        "data": {
            "message_id": 4242,
            "message_type": "group",
            "group_id": 123456,
            "time": 1_793_300_000,
            "raw_message": "看这个[CQ:image,file=abc.image]",
            "sender": { "user_id": 789, "nickname": "小红", "card": "小红" },
            "message": [
                { "type": "reply", "data": { "id": "1111" } },
                { "type": "text", "data": { "text": "看这个" } },
                { "type": "image", "data": { "url": IMAGE_URL } }
            ]
        }
    })
}

/// 经 kernel 的同一个入口调一个节点，返回解析后的响应。
fn call(request: Value) -> Value {
    let raw = qq::__test_call_handle(request.to_string());
    serde_json::from_str(&raw)
        .unwrap_or_else(|e| panic!("plugin response is not JSON ({e}): {raw}"))
}

#[test]
fn reads_the_quoted_message_text_and_image_url() {
    let fake = FakeOneBot::spawn();

    // message_id 数字与数字字符串都接受（字符串是 kernel / 模型最常传的形态）。
    for message_id in [json!(4242), json!("4242")] {
        let resp = call(json!({
            "node_id": "qq_get_msg",
            "message_id": message_id,
            "payload": { "onebot_url": fake.url },
        }));
        assert_eq!(resp["ok"], true, "{resp}");
        assert_eq!(resp["node_id"], "qq_get_msg", "{resp}");
        assert!(resp["error"].is_null(), "{resp}");

        let data = &resp["data"];
        assert_eq!(data["message_id"], json!(4242), "{resp}");

        // 引用段里那张图必须原样出现在 images 里：kernel 只认这个数组。
        let images = data["images"].as_array().expect("images array");
        assert_eq!(images.len(), 1, "{resp}");
        assert_eq!(images[0], IMAGE_URL, "{resp}");

        // 正文非空，并且与入站消息同一套渲染（引用 + 文字 + 图片占位符）。
        let text = data["text"].as_str().expect("text string");
        assert!(!text.trim().is_empty(), "text must not be empty: {resp}");
        assert!(text.contains("看这个"), "{resp}");
        assert!(text.contains("[reply to msg_id=1111]"), "{resp}");
        assert!(text.contains(IMAGE_URL), "{resp}");

        // 消息头里的 message 字段也说清读的是哪一条。
        let message = resp["message"].as_str().unwrap_or_default();
        assert!(message.contains("4242"), "{resp}");
    }

    let calls = fake.calls();
    assert_eq!(calls.len(), 2, "each call is one get_msg request: {calls:?}");
    for (path, params) in calls.iter() {
        assert!(path.ends_with("/get_msg"), "path: {path}");
        // 能当整数就发整数：go-cqhttp / NapCat 都按 int 解析 message_id。
        assert_eq!(params["message_id"], json!(4242), "{params}");
    }
}

#[test]
fn message_not_found_is_ok_false_with_the_upstream_reason() {
    let fake = FakeOneBot::spawn();
    fake.fail_with(1404);
    let resp = call(json!({
        "node_id": "qq_get_msg",
        "payload": { "message_id": 4242, "onebot_url": fake.url },
    }));
    assert_eq!(resp["ok"], false, "{resp}");
    assert_eq!(resp["node_id"], "qq_get_msg", "{resp}");
    assert_eq!(resp["message"], "failed to read message 4242", "{resp}");
    let error = resp["error"].as_str().unwrap_or_default();
    assert!(error.contains("retcode=1404"), "{resp}");
    assert!(
        error.contains("get_msg failed: message not found"),
        "the upstream wording must survive verbatim: {resp}"
    );
    // 实际发出去的参数也回给调用方，便于核对读的是哪一条。
    assert_eq!(resp["data"]["message_id"], json!(4242), "{resp}");
}

#[test]
fn transport_failure_is_ok_false_with_the_upstream_text() {
    let resp = call(json!({
        "node_id": "qq_get_msg",
        "payload": { "message_id": 1, "onebot_url": "http://127.0.0.1:1" },
    }));
    assert_eq!(resp["ok"], false, "{resp}");
    let error = resp["error"].as_str().unwrap_or_default();
    assert!(error.contains("HTTP POST"), "{resp}");
}

#[test]
fn missing_message_id_is_a_clear_local_error() {
    for request in [
        json!({ "node_id": "qq_get_msg" }),
        json!({ "node_id": "qq_get_msg", "payload": { "message_id": "   " } }),
        json!({ "node_id": "qq_get_msg", "message_id": null }),
    ] {
        let resp = call(request);
        assert_eq!(resp["ok"], false, "{resp}");
        let error = resp["error"].as_str().unwrap_or_default();
        assert!(
            error.starts_with("message_id is required for qq_get_msg"),
            "{resp}"
        );
    }
}
