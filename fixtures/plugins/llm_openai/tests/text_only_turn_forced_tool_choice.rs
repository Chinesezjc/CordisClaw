//! 纯正文 agent 轮的**最后一次**恢复：端到端（真实 HTTP/SSE）测试。
//!
//! 单独一个集成测试文件，只考这一件事，自包含——不 `mod` 也不 `use` 别的测试
//! 文件（`text_only_turn.rs` / `text_only_turn_second_ask.rs` 是既有用例，是
//! 契约，不该为这次改动被动过）。
//!
//! 现场：模型连着回纯正文，说明「把后果解释清楚」这种话术不管用。所以第一次
//! 恢复用掉之后再问上游时，请求体上直接加 `tool_choice: "required"`，让上游
//! **必须**产出工具调用；万一供应商不认这个参数（4xx unknown parameter），
//! 就把它剥掉、原样重发一次——那次重发不消耗恢复次数。

use serde_json::json;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// 被模型写成纯正文、事后又被原样塞进发送工具参数的那句话。
const SENTENCE: &str = "四小时里夹着等，那这活儿更熬人";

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

/// 核心用例一：三次都只回正文时，**最后一次机会**的请求必须带上
/// `tool_choice: "required"`，并且最终仍然把草稿问成工具调用。
///
/// 修复前这条必然失败：请求体里从来没有 `tool_choice`，第三次上游请求的断言
/// 直接落空。
#[test]
fn the_last_chance_recovery_forces_tool_choice_required() {
    std::env::set_var("LLM_OPENAI_TEST_KEY", "sk-test");
    let (base, reqs, handle) = spawn_upstream(vec![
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
        "the last-chance recovery must come back as a tool call, got: {out}"
    );
    assert_eq!(tool_calls[0]["function"]["name"], json!("qq_send"));
    assert!(
        tool_calls[0]["function"]["arguments"]
            .as_str()
            .unwrap_or_default()
            .contains(SENTENCE),
        "the forced call must carry the sentence verbatim: {out}"
    );

    // 三次上游请求：原始一次 + 两次恢复。
    let first = recv_request(&reqs, "first");
    recv_request(&reqs, "second");
    let third = recv_request(&reqs, "third");

    assert!(
        first.get("tool_choice").is_none(),
        "the original request must ride unforced: {first}"
    );
    assert_eq!(
        third["tool_choice"],
        json!("required"),
        "the last chance must be a hard constraint, not another polite note: {third}"
    );

    assert!(
        reqs.recv_timeout(Duration::from_millis(300)).is_err(),
        "two recoveries is the cap for one llm_complete"
    );
    handle.join().ok();
}

/// 核心用例二：供应商不认 `tool_choice`（4xx unknown parameter）。带这个参数的
/// 请求被拒后，把它从请求体里剥掉、原样重发一次——这次重发不消耗恢复次数，
/// 也不该再带 `tool_choice`，而且结果必须照常拿到工具调用。
#[test]
fn a_provider_that_rejects_tool_choice_gets_one_retry_without_it() {
    std::env::set_var("LLM_OPENAI_TEST_KEY", "sk-test");
    let (base, reqs, handle) = spawn_upstream(vec![
        (200, sse(&[content_chunk(SENTENCE)])),
        (
            400,
            json!({
                "error": {
                    "message": "unknown parameter tool_choice",
                    "type": "invalid_request_error",
                    "param": "tool_choice"
                }
            })
            .to_string(),
        ),
        (200, sse(&[tool_call_chunk(SENTENCE)])),
    ]);
    let out = invoke(agent_turn_request(&base));
    assert_eq!(out["ok"], json!(true), "got: {out}");

    let tool_calls = out["message"]["tool_calls"]
        .as_array()
        .unwrap_or_else(|| panic!("tool_calls must be an array, got: {out}"));
    assert!(
        !tool_calls.is_empty(),
        "dropping tool_choice must not cost the turn its tool call, got: {out}"
    );
    assert_eq!(tool_calls[0]["function"]["name"], json!("qq_send"));
    assert!(
        tool_calls[0]["function"]["arguments"]
            .as_str()
            .unwrap_or_default()
            .contains(SENTENCE),
        "the recovered call must carry the sentence verbatim: {out}"
    );

    let first = recv_request(&reqs, "first");
    let second = recv_request(&reqs, "second");
    let third = recv_request(&reqs, "third");

    assert!(
        first.get("tool_choice").is_none(),
        "the original request must ride unforced: {first}"
    );
    assert_eq!(
        second["tool_choice"],
        json!("required"),
        "the second request is the one the provider rejects: {second}"
    );
    assert!(
        third.get("tool_choice").is_none(),
        "the retried request must drop tool_choice entirely: {third}"
    );

    // 只剥掉重发一次：不该有第四个请求。
    assert!(
        reqs.recv_timeout(Duration::from_millis(300)).is_err(),
        "one strip-and-retry is the whole fallback"
    );
    handle.join().ok();
}
