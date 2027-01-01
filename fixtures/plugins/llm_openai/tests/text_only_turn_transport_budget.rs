//! 传输层重试与纯正文恢复必须各记各的账：一次 5xx 不该吃掉一次恢复机会。
//!
//! 现场：线上某一轮模型写下了一句群聊正文（"和平饭店的炒饭，88刀怕是只够点个配菜"）
//! 就收尾，`qq_send` 一次没调；那一轮前面还夹着一次上游 5xx。旧实现用同一个 attempt
//! 计数同时管重试和恢复，5xx 花掉一格预算，带 `tool_choice: "required"` 的第三次请求
//! 仍回纯正文时已经没有第四次可问，草稿被原样交回 kernel，`no_tool_call` 把整轮丢掉，
//! 群里一个字也看不到。
//!
//! 修复前这条必然失败：第四个上游请求根本不会发生，返回的 `message.tool_calls` 是空的。

use serde_json::json;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// 被模型写成纯正文、事后又被原样塞进发送工具参数的那句话。
const SENTENCE: &str = "和平饭店的炒饭，88刀怕是只够点个配菜";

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

#[test]
fn an_upstream_5xx_does_not_eat_the_text_only_recovery_budget() {
    std::env::set_var("LLM_OPENAI_TEST_KEY", "sk-test");
    let (base, reqs, handle) = spawn_upstream(vec![
        (
            500,
            json!({ "error": { "message": "upstream boom" } }).to_string(),
        ),
        (200, sse(&[content_chunk(SENTENCE)])),
        (200, sse(&[content_chunk(SENTENCE)])),
        (200, sse(&[tool_call_chunk(SENTENCE)])),
    ]);
    let out = invoke(agent_turn_request(&base));
    assert_eq!(out["ok"], json!(true), "got: {out}");

    let tool_calls = out["message"]["tool_calls"]
        .as_array()
        .unwrap_or_else(|| panic!("tool_calls must be an array, got: {out}"));
    assert!(
        !tool_calls.is_empty(),
        "a text-only turn after a transport retry must still be recovered into a tool call, got: {out}"
    );
    assert_eq!(tool_calls[0]["function"]["name"], json!("qq_send"));
    assert!(
        tool_calls[0]["function"]["arguments"]
            .as_str()
            .unwrap_or_default()
            .contains(SENTENCE),
        "the recovered call must carry the sentence verbatim: {out}"
    );

    // 四个上游请求：5xx 一次 → 纯正文 → 恢复 → 恢复。
    let first = recv_request(&reqs, "first");
    let second = recv_request(&reqs, "second");
    let third = recv_request(&reqs, "third");
    let fourth = recv_request(&reqs, "fourth");
    assert!(
        first.get("tool_choice").is_none(),
        "the original request rides unforced: {first}"
    );
    assert!(
        second.get("tool_choice").is_none(),
        "the plain transport retry must not be forced yet: {second}"
    );
    assert_eq!(
        third["tool_choice"],
        json!("required"),
        "the first recovery ask must already be a hard constraint: {third}"
    );
    assert_eq!(
        fourth["tool_choice"],
        json!("required"),
        "the last chance must stay a hard constraint: {fourth}"
    );

    // 两次恢复仍是上限，不该有第五个请求。
    assert!(
        reqs.recv_timeout(Duration::from_millis(300)).is_err(),
        "two text-only recoveries is the cap for one llm_complete"
    );
    handle.join().ok();
}
