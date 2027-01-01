//! 纯正文 agent 轮的**最后一步**：端到端（真实 HTTP/SSE）测试。
//!
//! 单独一个集成测试文件，只考这一件事，自包含——不 `mod` 也不 `use` 别的测试
//! 文件（`text_only_turn*.rs` 是既有用例，是契约，不该为这次改动被动过）。
//!
//! 现场：模型连续两次被要求之后仍然只回正文。旧实现把那段正文原样交回 kernel，
//! 于是这一轮变成 `no_tool_call` 死轮——房间里的那句话从头到尾没发出去过。可草稿、
//! 发送工具（`qq_send`，参数声明了 `message` 字符串）、会话地址（`group:12345`）
//! 三样都还握在传输层手里。
//!
//! 修复后：恢复预算用尽时传输层用草稿自己拼出那次发送调用（与恢复说明里让它照抄
//! 的那一行同一形状）交回去。修复前 `a_text_only_agent_turn_that_never_calls_a_tool_is_still_sent_with_the_draft`
//! 必然失败——第三个上游请求之后 `message.tool_calls` 是空的——它防的正是
//! `no_tool_call` 把整轮丢掉这个故障。
//!
//! 第二个用例是反向钉子：普通补全（没有 turn contract、没有 `suspend` 工具）的正文
//! 就是答案，最后这一步合成调用绝不能漏到这里。

use serde_json::json;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// 生产现场那句短话：模型每轮都只回它，一次都不包进工具调用。
const SENTENCE: &str = "亚太南全挤败者组，这签运有点惨";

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

/// agent 轮的请求：user 消息带 `[reply policy: enabled] [reply target: group:12345]`
/// 与 `[turn contract: …]`，tools 里既有真实的发送工具也有收尾工具 `suspend`。
/// 原请求**不带** `tool_choice`——那个参数是恢复自己后来加的。
fn agent_turn_request(base_url: &str) -> String {
    json!({
        "node_id": "llm_complete",
        "body": {
            "model": "m",
            "messages": [
                { "role": "system", "content": "你是群里的助手，每轮以一个工具调用收尾。" },
                {
                    "role": "user",
                    "content": "[reply policy: enabled] [reply target: group:12345] [turn contract: 收尾只有两种：qq_send 或 suspend]"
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

/// 普通补全：同样声明了发送工具，但历史里没有 turn contract、也没有 `suspend`。
fn plain_completion_request(base_url: &str) -> String {
    json!({
        "node_id": "llm_complete",
        "body": {
            "model": "m",
            "messages": [
                { "role": "system", "content": "你是一个简洁的助手。" },
                { "role": "user", "content": "解释一下二分查找" }
            ],
            "tools": [qq_send_tool()]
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

/// 核心用例：三次纯正文之后，这一轮仍然要**发出去**，而不是把正文交回 kernel 让
/// `no_tool_call` 丢掉。
///
/// 修复前这条必然失败：前两次恢复各换来一次纯正文，第三次回复原样返回，
/// `message.tool_calls` 是空的，kernel 于是把整轮丢掉——房间里的那句话谁也没看到。
#[test]
fn a_text_only_agent_turn_that_never_calls_a_tool_is_still_sent_with_the_draft() {
    std::env::set_var("LLM_OPENAI_TEST_KEY", "sk-test");
    let (base, reqs, handle) = spawn_upstream(vec![
        (200, sse(&[content_chunk(SENTENCE)])),
        (200, sse(&[content_chunk(SENTENCE)])),
        (200, sse(&[content_chunk(SENTENCE)])),
    ]);
    let out = invoke(agent_turn_request(&base));
    assert_eq!(out["ok"], json!(true), "got: {out}");

    let tool_calls = out["message"]["tool_calls"]
        .as_array()
        .unwrap_or_else(|| panic!("tool_calls must be an array, got: {out}"));
    assert!(
        !tool_calls.is_empty(),
        "the last-resort turn must carry the synthesized send call, not an empty \
         tool_calls (that is the `no_tool_call` turn the kernel drops), got: {out}"
    );
    assert_eq!(tool_calls[0]["function"]["name"], json!("qq_send"));
    let arguments = tool_calls[0]["function"]["arguments"]
        .as_str()
        .unwrap_or_else(|| panic!("arguments must be a string, got: {out}"));
    assert!(
        arguments.contains(SENTENCE),
        "the synthesized call must carry the draft verbatim: {arguments}"
    );
    let parsed: serde_json::Value =
        serde_json::from_str(arguments).expect("arguments must be json");
    assert_eq!(parsed["target"], json!("group:12345"), "got: {parsed}");
    assert_eq!(parsed["message"], json!(SENTENCE), "got: {parsed}");

    // 三次上游请求：原始一次 + 两次恢复。没有第四个。
    recv_request(&reqs, "first");
    recv_request(&reqs, "second");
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

/// 反向保证：普通补全的正文本身就是答案。没有 agent 标记时，最后这条「用草稿拼
/// 出一次发送」的路径绝不能漏进来——否则一次问答会被凭空变成一个群发。
#[test]
fn a_plain_completion_with_no_agent_markers_is_never_turned_into_a_send() {
    std::env::set_var("LLM_OPENAI_TEST_KEY", "sk-test");
    let (base, reqs, handle) =
        spawn_upstream(vec![(200, sse(&[content_chunk("解释一下二分查找")]))]);
    let out = invoke(plain_completion_request(&base));
    assert_eq!(out["ok"], json!(true), "got: {out}");

    // 空 tool_calls 在 wire 上被省略（反序列化成 null）；两者都算「没有工具调用」。
    let tool_calls = &out["message"]["tool_calls"];
    assert!(
        tool_calls.is_null() || tool_calls.as_array().map(Vec::is_empty).unwrap_or(false),
        "a plain completion must never be turned into a send call, got: {out}"
    );
    assert_eq!(out["message"]["content"], json!("解释一下二分查找"), "got: {out}");

    // 只问一次：普通补全没有恢复，也没有最后那一步。
    recv_request(&reqs, "only");
    assert!(
        reqs.recv_timeout(Duration::from_millis(300)).is_err(),
        "a plain completion must be a single upstream request"
    );
    handle.join().ok();
}
