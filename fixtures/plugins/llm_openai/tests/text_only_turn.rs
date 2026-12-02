//! 纯正文 agent 轮的恢复：端到端（真实 HTTP/SSE）测试。
//!
//! 单独一个集成测试文件，只考这一件事，自包含——不 `mod` `transport.rs`
//! （那是既有用例，不该为这次改动被动过），需要的小工具就地重写一份。
//!
//! 生产里最痛的那种失败：模型的正文已经写好（"学我说话呢"），但没有包进
//! tool_call。kernel 会按 `no_tool_call` 整轮丢掉，房间里什么都看不到。传输层
//! 此刻正握着这份草稿，所以由它把草稿附回对话、**只**再问一次。

use serde_json::json;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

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

/// 一个完整的函数工具调用事件（发送工具，参数已一次给全）。
fn tool_call_chunk() -> serde_json::Value {
    json!({
        "id": "resp-2",
        "choices": [{
            "delta": {
                "tool_calls": [{
                    "index": 0,
                    "id": "call-1",
                    "type": "function",
                    "function": {
                        "name": "qq_send",
                        "arguments": "{\"target\":\"group:1\",\"message\":\"学我说话呢\"}"
                    }
                }]
            },
            "finish_reason": "tool_calls"
        }]
    })
}

fn invoke(payload: String) -> serde_json::Value {
    let resp = llm_openai::__test_handle(payload);
    serde_json::from_str(&resp).expect("response is json")
}

/// 声明成 agent 轮的请求：user 消息带 `[turn contract: …]` 标记，tools 里既有
/// 发送工具也有收尾工具 `suspend`。生产环境里 agent 轮就是这副形状。
fn agent_turn_request(base_url: &str) -> String {
    json!({
        "node_id": "llm_complete",
        "body": {
            "model": "m",
            "messages": [
                { "role": "system", "content": "你是群里的助手，每轮以一个工具调用收尾。" },
                {
                    "role": "user",
                    "content": "[turn contract: 收尾只有两种——调用一个工具，或调用 suspend] 学我说话呢"
                }
            ],
            "tools": [
                {
                    "type": "function",
                    "function": {
                        "name": "qq_send",
                        "description": "send a message to the room",
                        "parameters": { "type": "object" }
                    }
                },
                {
                    "type": "function",
                    "function": {
                        "name": "suspend",
                        "description": "end the turn without speaking",
                        "parameters": { "type": "object" }
                    }
                }
            ]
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

/// 普通补全请求：带 tools，但没有收尾工具、也没有 turn contract 标记——
/// 这里的正文本身就是答案，transport 不该多问一次。
fn plain_completion_request_with_tools(base_url: &str) -> String {
    json!({
        "node_id": "llm_complete",
        "body": {
            "model": "m",
            "messages": [{ "role": "user", "content": "解释一下二分查找" }],
            "tools": [
                {
                    "type": "function",
                    "function": {
                        "name": "qq_send",
                        "description": "send a message to the room",
                        "parameters": { "type": "object" }
                    }
                }
            ]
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

/// 第一段响应只有正文、零个工具调用（生产里的失败现场）；恢复那一次必须换来
/// 一个 `qq_send` 工具调用，否则整轮会被 kernel 丢掉。
#[test]
fn a_text_only_agent_turn_is_retried_once_so_the_reply_is_not_dropped() {
    std::env::set_var("LLM_OPENAI_TEST_KEY", "sk-test");
    let (base, reqs, handle) = spawn_upstream(vec![
        (200, sse(&[content_chunk("学我说话呢")])),
        (200, sse(&[tool_call_chunk()])),
    ]);
    let out = invoke(agent_turn_request(&base));
    assert_eq!(out["ok"], json!(true), "got: {out}");
    let tool_calls = out["message"]["tool_calls"]
        .as_array()
        .unwrap_or_else(|| panic!("tool_calls must be an array, got: {out}"));
    assert!(
        !tool_calls.is_empty(),
        "a text-only agent turn must be recovered into a tool call, got: {out}"
    );
    assert_eq!(tool_calls[0]["function"]["name"], json!("qq_send"));

    let first: serde_json::Value =
        serde_json::from_str(&reqs.recv_timeout(Duration::from_secs(5)).expect("first request"))
            .expect("first body json");
    let second: serde_json::Value =
        serde_json::from_str(&reqs.recv_timeout(Duration::from_secs(5)).expect("second request"))
            .expect("second body json");

    let first_messages = first["messages"].as_array().expect("first messages");
    let second_messages = second["messages"].as_array().expect("second messages");
    assert_eq!(
        second_messages.len(),
        first_messages.len() + 2,
        "recovery must attach exactly the draft + the note: {second}"
    );
    let n = second_messages.len();
    assert_eq!(
        second_messages[n - 2],
        json!({ "role": "assistant", "content": "学我说话呢" }),
        "the abandoned draft must be attached verbatim: {second}"
    );
    let note = &second_messages[n - 1];
    assert_eq!(note["role"], json!("user"));
    assert!(
        note["content"]
            .as_str()
            .unwrap_or_default()
            .contains("没有任何工具调用"),
        "the note must explain that the turn will be dropped: {note}"
    );

    // 只恢复一次：上游不该收到第三个请求。
    assert!(
        reqs.recv_timeout(Duration::from_millis(300)).is_err(),
        "exactly one recovery attempt is allowed"
    );
    handle.join().ok();
}

/// 反向保证：普通补全（没有收尾工具、也没有 turn contract 标记）的正文就是
/// 答案，不能被"恢复"多问一次。
#[test]
fn a_text_only_completion_without_agent_markers_is_left_alone() {
    std::env::set_var("LLM_OPENAI_TEST_KEY", "sk-test");
    let (base, reqs, handle) = spawn_upstream(vec![
        (200, sse(&[content_chunk("普通答案")])),
        (200, sse(&[tool_call_chunk()])),
    ]);
    let out = invoke(plain_completion_request_with_tools(&base));
    assert_eq!(out["ok"], json!(true), "got: {out}");
    assert_eq!(out["message"]["content"], json!("普通答案"));
    // 空 tool_calls 在 wire 上被省略（反序列化成 null）；两者都算「没有工具调用」。
    let calls = &out["message"]["tool_calls"];
    assert!(
        calls.is_null() || calls.as_array().map(Vec::is_empty).unwrap_or(false),
        "an ordinary completion keeps its empty tool_calls: {out}"
    );

    assert!(reqs.recv_timeout(Duration::from_secs(5)).is_ok());
    assert!(
        reqs.recv_timeout(Duration::from_millis(300)).is_err(),
        "an ordinary completion must not be re-asked"
    );
    // 不 join：脚本里排了第二段响应而它按预期不会被取用，upstream 线程此刻正
    // 卡在 accept 上（与 `does_not_retry_permanent_4xx` 同理）。
    drop(handle);
}
