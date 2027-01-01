//! 委派部署（kernel 只给模型一个 `invoke_plugin`）里的最后兜底：端到端
//! （真实 HTTP/SSE）测试。
//!
//! 单独一个集成测试文件，只考这一件事，自包含——不 `mod` 也不 `use` 别的测试
//! 文件（`text_only_turn*.rs` 是既有用例，是契约，不该为这次改动被动过）。
//!
//! 现场：这个部署的 kernel **不给**模型每节点一个 `qq_send` 函数工具，只给一个
//! `invoke_plugin`（参数 `plugin_path` / `node_id` / `payload_json`），旁边还有
//! 会话中继工具 `send_to_session` 与收尾工具 `suspend`。模型回了一句纯正文
//! （"一点见，明天败者组好好打"），恢复两次仍是正文，最后一步该由传输层替它把
//! 这一轮说完——可旧实现挑「发送工具」的判据是「声明了 `message` 字符串」，于是
//! 挑中 `send_to_session`（它收的 `message` 是字符串，`target` 却是会话 id 而不是
//! 房间地址），拼出来的 `{"node_id":"qq_send","target":"group:2024","message":…}`
//! 这个部署根本不认；有时干脆一个都挑不出，正文原样交回 kernel，整轮按
//! `no_tool_call` 丢掉。
//!
//! 修复后：请求里存在委派工具（`parameters` 声明了 `plugin_path` + `node_id` +
//! `payload_json`/`payload`）时，发送节点 id 从历史里的 turn contract 示例读出
//! （`"node_id":"qq_send"`，只认 `_send` 结尾），目标仍来自 `find_reply_target`，
//! 合成的调用就是
//! `{"plugin_path":"qq","node_id":"qq_send","payload_json":{"node_id":"qq_send",
//! "target":"group:2024","message":<草稿原文>}}`。
//!
//! 修复前 `a_delegated_text_only_turn_is_still_sent_through_invoke_plugin` 必然
//! 失败：第三次上游请求之后 `message.tool_calls` 要么空，要么是一个
//! `send_to_session` 调用。

use serde_json::json;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// 生产现场那句短话：模型每轮都只回它，一次都不包进工具调用。
const DRAFT: &str = "一点见，明天败者组好好打";

/// 这轮会话的地址：合成调用的 `target` 只能从这里读出来。
const TARGET: &str = "group:2024";

/// 委派部署里的发送节点 id：从 turn contract 的示例里读出来的那一个。
const SEND_NODE: &str = "qq_send";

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

/// 这个部署真正给模型的委派工具：一个 `invoke_plugin`，参数是
/// `plugin_path` + `node_id` + `payload_json`。
fn invoke_plugin_tool() -> serde_json::Value {
    json!({
        "type": "function",
        "function": {
            "name": "invoke_plugin",
            "description": "invoke one plugin node",
            "parameters": {
                "type": "object",
                "required": ["plugin_path", "node_id", "payload_json"],
                "properties": {
                    "plugin_path": { "type": "string" },
                    "node_id": { "type": "string" },
                    "payload_json": { "type": "object" }
                }
            }
        }
    })
}

/// 会话中继工具：它也声明了 `message` 字符串，所以旧版「挑第一个带 message 的
/// 工具」会把它当发送工具——但它的 `target` 是会话 id，不是房间地址。
fn send_to_session_tool() -> serde_json::Value {
    json!({
        "type": "function",
        "function": {
            "name": "send_to_session",
            "description": "relay a message to another session",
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

/// 直接的发送工具（只有非委派部署才有它）。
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

/// 委派部署里的 agent 轮：user 消息带着会话地址与 turn contract，contract 里
/// 有 kernel 自己写的发送示例（`"node_id":"qq_send"`），tools 是
/// `send_to_session` + `invoke_plugin` + `suspend`。
fn delegated_agent_turn_request(base_url: &str) -> String {
    delegated_request(
        base_url,
        &format!(
            "[reply policy: enabled] [reply target: {TARGET}] [turn contract: 收尾只有两种——\
用 invoke_plugin 委派一次，或调用 suspend] 发送示例：\
{{\"plugin_path\":\"qq\",\"node_id\":\"{SEND_NODE}\",\"target\":\"{TARGET}\",\"message\":\"<正文>\"}}"
        ),
        vec![send_to_session_tool(), invoke_plugin_tool(), suspend_tool()],
    )
}

/// 同一个部署，但 kernel 另外还暴露了同名直接工具 `qq_send`：这时要**保持现有
/// 形状**（直接调 `qq_send`），不该再套一层委派。
fn delegated_request_with_direct_tool(base_url: &str) -> String {
    delegated_request(
        base_url,
        &format!(
            "[reply policy: enabled] [reply target: {TARGET}] [turn contract: 收尾只有两种：\
qq_send 或 suspend] 发送示例：{{\"node_id\":\"{SEND_NODE}\",\"target\":\"{TARGET}\",\"message\":\"<正文>\"}}"
        ),
        vec![qq_send_tool(), invoke_plugin_tool(), suspend_tool()],
    )
}

/// 委派工具在、但 turn contract 里没有可读的发送节点 id（没有 `_send` 结尾的
/// 例子）：不许拿 `send_to_session` 顶上。
fn delegated_request_without_send_node(base_url: &str) -> String {
    delegated_request(
        base_url,
        &format!(
            "[reply policy: enabled] [reply target: {TARGET}] [turn contract: 收尾只有两种——\
调用一个工具，或调用 suspend]"
        ),
        vec![send_to_session_tool(), invoke_plugin_tool(), suspend_tool()],
    )
}

fn delegated_request(base_url: &str, contract: &str, tools: Vec<serde_json::Value>) -> String {
    json!({
        "node_id": "llm_complete",
        "body": {
            "model": "m",
            "messages": [
                { "role": "system", "content": "你是群里的助手，每轮以一个工具调用收尾。" },
                { "role": "user", "content": contract }
            ],
            "tools": tools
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

/// 三次纯正文之后，这一轮仍然要**发出去**，而且要走这个部署真正认的委派形状。
#[test]
fn a_delegated_text_only_turn_is_still_sent_through_invoke_plugin() {
    std::env::set_var("LLM_OPENAI_TEST_KEY", "sk-test");
    let (base, reqs, handle) = spawn_upstream(vec![
        (200, sse(&[content_chunk(DRAFT)])),
        (200, sse(&[content_chunk(DRAFT)])),
        (200, sse(&[content_chunk(DRAFT)])),
    ]);
    let out = invoke(delegated_agent_turn_request(&base));
    assert_eq!(out["ok"], json!(true), "got: {out}");

    let tool_calls = out["message"]["tool_calls"]
        .as_array()
        .unwrap_or_else(|| panic!("tool_calls must be an array, got: {out}"));
    assert!(
        !tool_calls.is_empty(),
        "the last-resort turn must carry the synthesized delegation call, not an empty \
         tool_calls (that is the `no_tool_call` turn the kernel drops), got: {out}"
    );
    assert_eq!(
        tool_calls[0]["function"]["name"],
        json!("invoke_plugin"),
        "the deployment only exposes `invoke_plugin`; `send_to_session` is a session relay, \
         not a room send, got: {out}"
    );
    let arguments = tool_calls[0]["function"]["arguments"]
        .as_str()
        .unwrap_or_else(|| panic!("arguments must be a string, got: {out}"));
    let parsed: serde_json::Value =
        serde_json::from_str(arguments).expect("arguments must be json");
    assert_eq!(
        parsed,
        json!({
            "plugin_path": "qq",
            "node_id": SEND_NODE,
            "payload_json": {
                "node_id": SEND_NODE,
                "target": TARGET,
                "message": DRAFT,
            },
        }),
        "got: {parsed}"
    );

    // 三次上游请求：原始一次 + 两次恢复。没有第四个。
    let first = recv_request(&reqs, "first");
    let second = recv_request(&reqs, "second");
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
    assert_eq!(
        second["messages"]
            .as_array()
            .expect("second messages")
            .len(),
        first["messages"]
            .as_array()
            .expect("first messages")
            .len()
            + 2,
        "recovery must attach exactly the draft + the note: {second}"
    );
    // 恢复说明里让模型照抄的那一行也必须换成委派形状：它要是还写着
    // `{"node_id":"qq_send",…}`，模型照抄下来的就是 `invoke_plugin` 不认的参数。
    let second_messages = second["messages"].as_array().expect("second messages");
    let note = second_messages
        .last()
        .and_then(|message| message["content"].as_str())
        .unwrap_or_else(|| panic!("the recovery note must be plain text: {second}"));
    assert!(
        note.contains("\"plugin_path\":\"qq\""),
        "the recovery note must carry the delegation shape: {note}"
    );
    assert!(
        note.contains("\"payload_json\""),
        "the recovery note must wrap the draft in payload_json: {note}"
    );
    assert!(
        note.contains("invoke_plugin"),
        "the recovery note must name the delegation tool: {note}"
    );
    assert!(
        note.contains(TARGET),
        "the recovery note must carry the reply target: {note}"
    );
    assert!(
        note.contains(DRAFT),
        "the recovery note must carry the abandoned draft verbatim: {note}"
    );

    handle.join().ok();
}

/// 反向保证一：有同名直接工具（`qq_send`）时保持现有形状，不要给委派再套一层。
#[test]
fn a_direct_send_tool_with_the_same_node_name_keeps_the_direct_shape() {
    std::env::set_var("LLM_OPENAI_TEST_KEY", "sk-test");
    let (base, reqs, handle) = spawn_upstream(vec![
        (200, sse(&[content_chunk(DRAFT)])),
        (200, sse(&[content_chunk(DRAFT)])),
        (200, sse(&[content_chunk(DRAFT)])),
    ]);
    let out = invoke(delegated_request_with_direct_tool(&base));
    assert_eq!(out["ok"], json!(true), "got: {out}");

    let tool_calls = out["message"]["tool_calls"]
        .as_array()
        .unwrap_or_else(|| panic!("tool_calls must be an array, got: {out}"));
    assert_eq!(
        tool_calls[0]["function"]["name"],
        json!(SEND_NODE),
        "a same-name direct tool keeps the old shape, got: {out}"
    );
    let arguments = tool_calls[0]["function"]["arguments"]
        .as_str()
        .unwrap_or_else(|| panic!("arguments must be a string, got: {out}"));
    let parsed: serde_json::Value =
        serde_json::from_str(arguments).expect("arguments must be json");
    assert_eq!(
        parsed,
        json!({ "node_id": SEND_NODE, "target": TARGET, "message": DRAFT }),
        "got: {parsed}"
    );

    recv_request(&reqs, "first");
    recv_request(&reqs, "second");
    recv_request(&reqs, "third");
    handle.join().ok();
}

/// 反向保证二：委派工具在、但 turn contract 里读不出 `_send` 节点 id 时，宁可不
/// 合成调用，也不许拿 `send_to_session` 顶上——那个工具的中继目标是会话 id，
/// 用房间地址去调它只会把整轮换成另一次失败。
#[test]
fn without_a_contract_send_node_the_session_relay_is_never_called() {
    std::env::set_var("LLM_OPENAI_TEST_KEY", "sk-test");
    let (base, reqs, handle) = spawn_upstream(vec![
        (200, sse(&[content_chunk(DRAFT)])),
        (200, sse(&[content_chunk(DRAFT)])),
        (200, sse(&[content_chunk(DRAFT)])),
    ]);
    let out = invoke(delegated_request_without_send_node(&base));
    assert_eq!(out["ok"], json!(true), "got: {out}");

    let tool_calls = &out["message"]["tool_calls"];
    assert!(
        tool_calls.is_null() || tool_calls.as_array().map(Vec::is_empty).unwrap_or(false),
        "no send node means no synthesized call at all — never `send_to_session`, got: {out}"
    );
    assert_eq!(
        out["message"]["content"],
        json!(DRAFT),
        "the draft is handed back untouched so the kernel can decide, got: {out}"
    );

    recv_request(&reqs, "first");
    recv_request(&reqs, "second");
    recv_request(&reqs, "third");
    assert!(
        reqs.recv_timeout(Duration::from_millis(300)).is_err(),
        "two recoveries is the cap for one llm_complete"
    );
    handle.join().ok();
}
