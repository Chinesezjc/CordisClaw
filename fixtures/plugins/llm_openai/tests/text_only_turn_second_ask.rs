//! 纯正文 agent 轮的**第二次**恢复：端到端（真实 HTTP/SSE）测试。
//!
//! 单独一个集成测试文件，只考这一件事，自包含——不 `mod` 也不 `use` 别的测试
//! 文件（`text_only_turn.rs` 是既有用例，是契约，不该为这次改动被动过）。
//!
//! 现场：模型回的是一句短话（"在，啥事"），而且**连着两次**都只回正文、零个
//! 工具调用。第一次恢复只是把话说清楚；对这种一句话的回复，第二次纯正文非常
//! 常见。旧实现把恢复钉成一次性（`text_only_recovery_done`），于是第二次正文被
//! 原样交给 kernel，`no_tool_call` 把整轮丢掉。现在恢复可以重复，但仍受 attempts
//! 预算约束：最多两次恢复、上游请求最多 3 次。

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
fn tool_call_chunk(message: &str) -> serde_json::Value {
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
                        "arguments": format!("{{\"target\":\"group:1\",\"message\":{}}}", json!(message))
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
                    "content": "[turn contract: 收尾只有两种——调用一个工具，或调用 suspend] 在？"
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

fn recv_request(reqs: &mpsc::Receiver<String>, label: &str) -> serde_json::Value {
    serde_json::from_str(
        &reqs
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|err| panic!("{label} request missing: {err}")),
    )
    .unwrap_or_else(|err| panic!("{label} body is not json: {err}"))
}

/// 核心用例：两次纯正文之后仍然要把草稿问成工具调用，而不是把第二次正文交回去
/// 让 kernel 丢掉整轮。
///
/// 修复前这条必然失败：恢复只允许一次，第三个上游请求根本不会发生，返回的
/// `message.tool_calls` 是空的。
#[test]
fn a_second_text_only_agent_turn_is_asked_again_instead_of_being_dropped() {
    std::env::set_var("LLM_OPENAI_TEST_KEY", "sk-test");
    let (base, reqs, handle) = spawn_upstream(vec![
        (200, sse(&[content_chunk("在，啥事")])),
        (200, sse(&[content_chunk("在，啥事")])),
        (200, sse(&[tool_call_chunk("在，啥事")])),
    ]);
    let out = invoke(agent_turn_request(&base));
    assert_eq!(out["ok"], json!(true), "got: {out}");

    let tool_calls = out["message"]["tool_calls"]
        .as_array()
        .unwrap_or_else(|| panic!("tool_calls must be an array, got: {out}"));
    assert!(
        !tool_calls.is_empty(),
        "a second text-only agent turn must be recovered into a tool call, got: {out}"
    );
    assert_eq!(tool_calls[0]["function"]["name"], json!("qq_send"));
    assert!(
        tool_calls[0]["function"]["arguments"]
            .as_str()
            .unwrap_or_default()
            .contains("在，啥事"),
        "the recovered call must carry the sentence verbatim: {out}"
    );

    // 三次上游请求：原始一次 + 两次恢复。
    let first = recv_request(&reqs, "first");
    let second = recv_request(&reqs, "second");
    let third = recv_request(&reqs, "third");

    let first_messages = first["messages"].as_array().expect("first messages");
    let second_messages = second["messages"].as_array().expect("second messages");
    let third_messages = third["messages"].as_array().expect("third messages");
    assert_eq!(
        second_messages.len(),
        first_messages.len() + 2,
        "the first recovery attaches exactly the draft + the first note: {second}"
    );
    assert_eq!(
        third_messages.len(),
        second_messages.len() + 2,
        "the second recovery attaches exactly the second draft + the second note: {third}"
    );

    let n = third_messages.len();
    assert_eq!(
        third_messages[n - 2],
        json!({ "role": "assistant", "content": "在，啥事" }),
        "the second abandoned draft must be attached verbatim: {third}"
    );
    let note = &third_messages[n - 1];
    assert_eq!(note["role"], json!("user"));
    let note_text = note["content"].as_str().unwrap_or_default();
    assert!(
        !note_text.contains("没有任何工具调用"),
        "the second recovery must escalate past the first note: {note_text}"
    );
    assert!(
        note_text.contains("第一个输出"),
        "the second note must demand the tool call as the first output: {note_text}"
    );

    // 预算用尽：恢复次数到顶，不该有第四个请求。
    assert!(
        reqs.recv_timeout(Duration::from_millis(300)).is_err(),
        "two recoveries is the cap for one llm_complete"
    );
    handle.join().ok();
}

/// 反向保证：一旦恢复就换来工具调用，就不再第三次问上游。恢复的目的达成了，
/// 多问一次只是白烧一轮。
#[test]
fn a_recovered_turn_that_already_calls_a_tool_does_not_trigger_a_third_request() {
    std::env::set_var("LLM_OPENAI_TEST_KEY", "sk-test");
    let (base, reqs, handle) = spawn_upstream(vec![
        (200, sse(&[content_chunk("学我说话呢")])),
        (200, sse(&[tool_call_chunk("学我说话呢")])),
    ]);
    let out = invoke(agent_turn_request(&base));
    assert_eq!(out["ok"], json!(true), "got: {out}");
    let tool_calls = out["message"]["tool_calls"]
        .as_array()
        .unwrap_or_else(|| panic!("tool_calls must be an array, got: {out}"));
    assert!(!tool_calls.is_empty(), "got: {out}");
    assert_eq!(tool_calls[0]["function"]["name"], json!("qq_send"));

    recv_request(&reqs, "first");
    recv_request(&reqs, "second");
    assert!(
        reqs.recv_timeout(Duration::from_millis(300)).is_err(),
        "recovery must stop as soon as a tool call arrives"
    );
    handle.join().ok();
}
