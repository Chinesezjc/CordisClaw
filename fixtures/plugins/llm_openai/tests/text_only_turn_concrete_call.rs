//! 纯正文 agent 轮的恢复说明必须**具体**：端到端（真实 HTTP/SSE）测试。
//!
//! 单独一个集成测试文件，只考这一件事，自包含——不 `mod` 也不 `use` 别的测试
//! 文件（`text_only_turn*.rs` 是既有用例，是契约，不该为这次改动被动过）。
//!
//! 现场：模型回了一句五个字的短话（"刚回过了，在呢"），没有包进 tool_call。
//! 恢复说明旧版只说「把它原样放进发送工具的 message 参数并立刻调用（例如
//! qq_send / feishu_send）」——五个字的草稿摊在两千字的 turn contract 旁边，
//! 模型还得自己重新推一遍该调哪个工具、发给谁，而那一步正是它刚才没做的。
//! 现在说明里直接附一行可以照抄的调用：工具名从本次请求的 `tools` 里挑（参数
//! 声明了 `message` 字符串、且不是收尾工具），目标从历史消息里的 `group:<id>`
//! 读出来，草稿用 JSON 转义后原样拼进去。
//!
//! 修复前这条必然失败：恢复说明里既有没那句草稿，也没有工具名和目标。

use serde_json::json;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// 模型写成纯正文、事后又被原样塞进发送工具参数的那句话。
const DRAFT: &str = "刚回过了，在呢";

/// 这轮会话的地址：恢复说明里的 `target` 只能从这里读出来。
const TARGET: &str = "group:514";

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
                        "arguments": format!("{{\"target\":\"{TARGET}\",\"message\":{}}}", json!(message))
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

/// 声明成 agent 轮的请求：用户消息里带着会话地址（`group:514`），tools 里既有
/// 真正的发送工具 `qq_send`（参数声明了 `message` 字符串）也有收尾工具
/// `suspend`。生产环境里 agent 轮就是这副形状。
fn agent_turn_request(base_url: &str) -> String {
    json!({
        "node_id": "llm_complete",
        "body": {
            "model": "m",
            "messages": [
                { "role": "system", "content": "你是群里的助手，每轮以一个工具调用收尾。" },
                {
                    "role": "user",
                    "content": format!(
                        "[turn contract: 收尾只有两种——调用一个工具，或调用 suspend] 在？回我一句（{TARGET}）"
                    )
                }
            ],
            "tools": [
                {
                    "type": "function",
                    "function": {
                        "name": "qq_send",
                        "description": "send a message to the room",
                        "parameters": {
                            "type": "object",
                            "required": ["target", "message"],
                            "properties": {
                                "target": { "type": "string" },
                                "message": { "type": "string" }
                            }
                        }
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

/// 核心用例：第一次恢复追加的那条说明必须自带「工具 + 目标 + 草稿」拼好的
/// 一行调用，模型只需要照抄。
///
/// 修复前这条必然失败：旧说明只有话术，既不提 `qq_send`，也不提 `group:514`，
/// 更不会把那句五个字的话原样写进说明里。
#[test]
fn the_recovery_note_carries_a_ready_to_copy_send_call() {
    std::env::set_var("LLM_OPENAI_TEST_KEY", "sk-test");
    let (base, reqs, handle) = spawn_upstream(vec![
        (200, sse(&[content_chunk(DRAFT)])),
        (200, sse(&[tool_call_chunk(DRAFT)])),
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

    let first = recv_request(&reqs, "first");
    let second = recv_request(&reqs, "second");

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
        json!({ "role": "assistant", "content": DRAFT }),
        "the abandoned draft must be attached verbatim: {second}"
    );

    let note = second_messages[n - 1]["content"]
        .as_str()
        .unwrap_or_else(|| panic!("the recovery note must be plain text: {second}"));
    assert!(
        note.contains("没有任何工具调用"),
        "the first recovery note must still explain that the turn will be dropped: {note}"
    );
    assert!(
        note.contains("\"node_id\":\"qq_send\""),
        "the note must name the send tool so the model does not have to pick one: {note}"
    );
    assert!(
        note.contains(TARGET),
        "the note must carry the reply target read from the conversation: {note}"
    );
    assert!(
        note.contains(DRAFT),
        "the note must carry the abandoned draft verbatim: {note}"
    );
    let call = format!(
        "{{\"node_id\":\"qq_send\",\"target\":\"{TARGET}\",\"message\":{}}}",
        json!(DRAFT)
    );
    assert!(
        note.contains(&call),
        "the note must carry a ready-to-copy call ({call}): {note}"
    );
    // 那行调用本身必须是合法 JSON（模型会把它当工具参数照抄）。
    let parsed: serde_json::Value =
        serde_json::from_str(&call).expect("the advertised call must be valid json");
    assert_eq!(parsed["node_id"], json!("qq_send"));

    // 只恢复一次：上游不该收到第三个请求。
    assert!(
        reqs.recv_timeout(Duration::from_millis(300)).is_err(),
        "exactly one recovery attempt is allowed"
    );
    handle.join().ok();
}
