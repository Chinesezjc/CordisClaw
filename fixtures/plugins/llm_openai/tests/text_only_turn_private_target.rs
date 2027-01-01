//! 私聊（`private:<uid>`）轮的最后一步兜底：端到端（真实 HTTP/SSE）测试。
//!
//! 单独一个集成测试文件，只考这一件事，自包含——不 `mod` 也不 `use` 别的测试
//! 文件（`text_only_turn*.rs` 是既有用例，是契约，不该为这次改动被动过）。
//!
//! 现场：模型看着一张图，三次都只回一段正文，一次都不包进工具调用。轮到恢复
//! 预算用尽时，传输层本该用草稿替它把这一轮说完——可这一轮是**私聊**，会话地址
//! 是 qq 插件给的 `private:789012`（见 `plugins/qq/src/lib.rs`：`reply_target =
//! format!("{}:{}", msg.message_type, msg.sender_id)`，`message_type` 就是 OneBot
//! 的 `group` / `private`）。旧版 `REPLY_TARGET_PREFIXES` 只认 `group:` / `chat:` /
//! `user:`，于是 `find_reply_target` 返回 `None` → `concrete_send_call` 返回 `None`：
//! ① 恢复说明退化成没有那行可照抄调用的弱话术；② 兜底也合成不出调用，纯正文被
//! 原样交回 kernel，整轮按 `no_tool_call` 丢掉。那句
//! 「不知道，图我其实没看，刚才是顺着猜的——别当真」就是这么没发出去的。
//!
//! 修复后这两个前缀表里有了 `private:`：恢复说明带上
//! `"target":"private:789012"` 那一行，兜底也照同一形状拼出 `qq_send`。修复前
//! `a_private_turn_that_never_calls_a_tool_is_still_sent_with_the_draft` 必然失败
//! ——第三次上游请求之后 `message.tool_calls` 是空的。

use serde_json::json;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// 生产现场那句短话：模型每轮都只回它，一次都不包进工具调用。
const DRAFT: &str = "不知道，图我其实没看，刚才是顺着猜的——别当真";

/// 私聊会话的地址形状：qq 插件给 `private:<uid>`。
const TARGET: &str = "private:789012";

/// 一个脚本化的上游：按序对每个连接回放一段响应。
/// 返回 (base_url, 收到的请求体, join handle)。
fn spawn_upstream(
    script: Vec<(u16, String)>,
) -> (String, mpsc::Receiver<String>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind upstream");
    let addr = listener.local_addr().expect("addr");
    let (tx, rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        for (status, body) in script {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            reader.read_line(&mut line).ok();
            let mut len = 0usize;
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).unwrap_or(0) == 0 {
                    break;
                }
                if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
                if h.trim().is_empty() {
                    break;
                }
            }
            let mut buf = vec![0u8; len];
            reader.read_exact(&mut buf).ok();
            let _ = tx.send(String::from_utf8_lossy(&buf).to_string());

            let reason = if status == 200 { "OK" } else { "Error" };
            let head = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body.as_bytes());
            let _ = stream.flush();
        }
    });
    (format!("http://{addr}/v1"), rx, handle)
}

fn sse(events: &[serde_json::Value]) -> String {
    let mut out = String::new();
    for e in events {
        out.push_str(&format!("data: {e}\n\n"));
    }
    out.push_str("data: [DONE]\n\n");
    out
}

fn content_chunk(text: &str) -> serde_json::Value {
    json!({"id":"resp-1","choices":[{"delta":{"content":text}}]})
}

fn invoke(payload: String) -> serde_json::Value {
    let resp = llm_openai::__test_handle(payload);
    serde_json::from_str(&resp).expect("response is json")
}

/// 发送工具的**真实** schema：`find_send_tool` 认的就是
/// `parameters.properties.message.type == "string"`。生产里 qq 插件就是这么声明的，
/// 裸 `{"type":"object"}` 挑不出来。
fn qq_send_tool() -> serde_json::Value {
    json!({
        "type": "function",
        "function": {
            "name": "qq_send",
            "description": "send a message to the room",
            "parameters": {
                "type": "object",
                "properties": {
                    "target": { "type": "string" },
                    "message": { "type": "string" }
                }
            }
        }
    })
}

fn suspend_tool() -> serde_json::Value {
    json!({
        "type": "function",
        "function": {
            "name": "suspend",
            "description": "end the turn without speaking",
            "parameters": { "type": "object" }
        }
    })
}

/// agent 轮的请求（**私聊**）：user 消息带 `[reply policy: enabled]`
/// `[reply target: private:789012]` 与 `[turn contract: …]`，tools 里既有真实的
/// 发送工具也有收尾工具 `suspend`。原请求**不带** `tool_choice`——那个参数是恢复
/// 自己后来加的。
fn private_agent_turn_request(base_url: &str) -> String {
    json!({
        "node_id": "llm_complete",
        "body": {
            "model": "m",
            "messages": [
                { "role": "system", "content": "你是私聊里的助手，每轮以一个工具调用收尾。" },
                {
                    "role": "user",
                    "content": format!(
                        "[reply policy: enabled] [reply target: {TARGET}] [turn contract: 收尾只有两种：qq_send 或 suspend]"
                    )
                }
            ],
            "tools": [qq_send_tool(), suspend_tool()]
        },
        "transport": {
            "base_url": base_url,
            "api_key_env": "LLM_OPENAI_TEST_KEY",
            "timeout_ms": 5000,
            "stream_timeout_secs": 5
        }
    })
    .to_string()
}

fn recv_request(reqs: &mpsc::Receiver<String>, label: &str) -> serde_json::Value {
    serde_json::from_str(
        &reqs
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|err| panic!("{label} request missing: {err}")),
    )
    .unwrap_or_else(|err| panic!("{label} body is not json: {err}"))
}

/// 核心用例：私聊里三次纯正文之后，这一轮仍然要**发出去**，而且发给
/// `private:789012`，而不是把正文交回 kernel 让 `no_tool_call` 丢掉。
///
/// 修复前这条必然失败：`private:` 不在 `REPLY_TARGET_PREFIXES` 里，读不出会话
/// 地址就拼不出调用——恢复说明没有可照抄的那一行，兜底也合成不出 `qq_send`，
/// `message.tool_calls` 是空的。
#[test]
fn a_private_turn_that_never_calls_a_tool_is_still_sent_with_the_draft() {
    std::env::set_var("LLM_OPENAI_TEST_KEY", "sk-test");
    let (base, reqs, handle) = spawn_upstream(vec![
        (200, sse(&[content_chunk(DRAFT)])),
        (200, sse(&[content_chunk(DRAFT)])),
        (200, sse(&[content_chunk(DRAFT)])),
    ]);
    let out = invoke(private_agent_turn_request(&base));
    assert_eq!(out["ok"], json!(true), "got: {out}");

    let tool_calls = out["message"]["tool_calls"]
        .as_array()
        .unwrap_or_else(|| panic!("tool_calls must be an array, got: {out}"));
    assert!(
        !tool_calls.is_empty(),
        "a private text-only turn must still be sent, not handed back as a \
         `no_tool_call` turn, got: {out}"
    );
    assert_eq!(tool_calls[0]["function"]["name"], json!("qq_send"));
    let arguments = tool_calls[0]["function"]["arguments"]
        .as_str()
        .unwrap_or_else(|| panic!("arguments must be a string, got: {out}"));
    let parsed: serde_json::Value =
        serde_json::from_str(arguments).expect("arguments must be json");
    assert_eq!(
        parsed["target"],
        json!(TARGET),
        "the synthesized call must be addressed to the private conversation: {parsed}"
    );
    assert_eq!(
        parsed["message"],
        json!(DRAFT),
        "the synthesized call must carry the draft verbatim: {parsed}"
    );

    let first = recv_request(&reqs, "first");
    let second = recv_request(&reqs, "second");
    // 第一次恢复追加的那条说明里必须有一行可以照抄的具体调用，目标就是私聊地址。
    let second_messages = second["messages"].as_array().expect("second messages");
    let note = second_messages
        .last()
        .and_then(|message| message["content"].as_str())
        .unwrap_or_else(|| panic!("the recovery note must be plain text: {second}"));
    assert!(
        note.contains("\"target\":\"private:789012\""),
        "the first recovery note must carry a ready-to-copy call for the private \
         target, got: {note}"
    );
    assert_eq!(
        first["messages"]
            .as_array()
            .expect("first messages")
            .len()
            + 2,
        second_messages.len(),
        "recovery must attach exactly the draft + the note: {second}"
    );

    // 三次上游请求：原始一次 + 两次恢复。没有第四个。
    let third = recv_request(&reqs, "third");
    assert_eq!(
        third["tool_choice"],
        json!("required"),
        "the second recovery must force the tool call: {third}"
    );
    assert!(
        reqs.recv_timeout(Duration::from_millis(300)).is_err(),
        "two recoveries is the cap for one llm_complete"
    );
    handle.join().ok();
}
