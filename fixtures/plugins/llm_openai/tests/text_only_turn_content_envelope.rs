//! 内容信封部署（飞书渠道）里的最后兜底：端到端（真实 HTTP/SSE）测试。
//!
//! 单独一个集成测试文件，只考这一件事，自包含——不 `mod` 也不 `use` 别的测试
//! 文件（`text_only_turn*.rs` 是既有用例，是契约，不该为这次改动被动过）。
//!
//! 现场：飞书渠道的 turn contract 规定回复不是函数工具，而是 content 里的一行信封
//! `{"action":"respond","message":"<正文>"}`。历史里没有 `"node_id":"…_send"` 这样的
//! 示例（只有散文里提到 `feishu_send`），于是合成发送调用必然落空，旧实现把裸正文
//! 原样交回 kernel，整轮按 `no_tool_call` 丢掉——那句
//! 「一下亏500m，这是打输了还是手滑点错」就是这么没发出去的。
//!
//! 修复后：恢复说明里给出可照抄的一行 `{"action":"respond","message":<草稿>}`；恢复
//! 预算用尽仍是纯正文时，返回消息的 content 被改写成那个信封（工具调用保持为空），
//! 而不是交回裸正文。修复前
//! `an_envelope_turn_that_never_calls_a_tool_is_still_answered_with_the_envelope`
//! 必然失败——第三次上游请求之后 content 是裸正文。
//!
//! 另外两条反向钉子：能拼出委派发送调用时仍然走调用（信封不抢）；读不出信封动作时
//! 正文原样交回 kernel，行为与从前逐字节一致。

use serde_json::json;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// 生产现场那句短话：模型每轮都只回它，一次都不包进工具调用。
const DRAFT: &str = "一下亏500m，这是打输了还是手滑点错";

/// 这轮会话的地址（飞书点对点）。
const TARGET: &str = "chat:oc_7";

/// turn contract 规定的信封动作：飞书渠道的回复就是这个信封。
const ACTION: &str = "respond";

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

/// 这个部署唯一给模型的委派工具：参数 `plugin_path` / `node_id` / `payload_json`。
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

fn agent_request(base_url: &str, contract: &str) -> String {
    json!({
        "node_id": "llm_complete",
        "body": {
            "model": "m",
            "messages": [
                { "role": "system", "content": "你是飞书群里的助手，每轮以一个工具调用或一行信封收尾。" },
                { "role": "user", "content": contract }
            ],
            "tools": [invoke_plugin_tool(), suspend_tool()]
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

/// 信封部署的 agent 轮：回复就是正文里的一行信封，tools 里没有发送函数工具
/// （只有委派工具与收尾工具），历史里也没有 `"node_id":"…_send"` 示例。
fn envelope_agent_turn_request(base_url: &str) -> String {
    agent_request(
        base_url,
        &format!(
            "[reply policy: enabled] [reply target: {TARGET}] [turn contract: 收尾只有两种——\
在正文里写一行 {{\"action\":\"{ACTION}\",\"message\":\"<正文>\"}}，或调用 suspend]\
发送接口是 feishu_send（就在那一行信封里给出）"
        ),
    )
}

/// 同一个部署，但 turn contract 里同时给了可委派的 `_send` 节点示例：那条路优先。
fn delegated_request_with_envelope(base_url: &str) -> String {
    agent_request(
        base_url,
        &format!(
            "[reply policy: enabled] [reply target: {TARGET}] [turn contract: 收尾只有两种——\
用 invoke_plugin 委派一次 {{\"plugin_path\":\"qq\",\"node_id\":\"qq_send\"}}，\
或在正文里写一行 {{\"action\":\"{ACTION}\",\"message\":\"<正文>\"}}]"
        ),
    )
}

/// 读不出信封动作的委派部署（契约里没有 `"action"`，也没有 `_send` 节点）：正文
/// 原样交回 kernel，行为与从前一致。
fn envelope_less_request(base_url: &str) -> String {
    agent_request(
        base_url,
        &format!(
            "[reply policy: enabled] [reply target: {TARGET}] [turn contract: 收尾只有两种——\
调用一个工具，或调用 suspend]"
        ),
    )
}

fn recv_request(reqs: &mpsc::Receiver<String>, label: &str) -> serde_json::Value {
    serde_json::from_str(
        &reqs
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|err| panic!("{label} request missing: {err}")),
    )
    .unwrap_or_else(|err| panic!("{label} body is not json: {err}"))
}

/// 核心用例：三次纯正文之后，这一轮仍然要**发出去**，而且是按 turn contract 规定的
/// 信封形状发出去（content 里的一行 `{"action":"respond","message":<草稿>}`），不是
/// 把裸正文交回 kernel 让 `no_tool_call` 丢掉。
///
/// 修复前这条必然失败：第三次上游请求之后 `message.content` 是那句裸正文（而且没有
/// 任何合成调用——委派那条路要有 `"node_id":"…_send"` 示例才走得通）。
#[test]
fn an_envelope_turn_that_never_calls_a_tool_is_still_answered_with_the_envelope() {
    std::env::set_var("LLM_OPENAI_TEST_KEY", "sk-test");
    let (base, reqs, handle) = spawn_upstream(vec![
        (200, sse(&[content_chunk(DRAFT)])),
        (200, sse(&[content_chunk(DRAFT)])),
        (200, sse(&[content_chunk(DRAFT)])),
    ]);
    let out = invoke(envelope_agent_turn_request(&base));
    assert_eq!(out["ok"], json!(true), "got: {out}");

    let tool_calls = &out["message"]["tool_calls"];
    assert!(
        tool_calls.is_null() || tool_calls.as_array().map(Vec::is_empty).unwrap_or(false),
        "an envelope deployment closes the turn with content, not a function call, got: {out}"
    );
    let content = out["message"]["content"]
        .as_str()
        .unwrap_or_else(|| panic!("the envelope must ride in content, got: {out}"));
    let parsed: serde_json::Value =
        serde_json::from_str(content).expect("the envelope must be json");
    assert_eq!(
        parsed,
        json!({ "action": ACTION, "message": DRAFT }),
        "got: {parsed}"
    );

    // 第一次恢复追加的那条说明里必须有一整行可以照抄的信封。
    let first = recv_request(&reqs, "first");
    let second = recv_request(&reqs, "second");
    let second_messages = second["messages"].as_array().expect("second messages");
    assert_eq!(
        second_messages.len(),
        first["messages"].as_array().expect("first messages").len() + 2,
        "recovery must attach exactly the draft + the note: {second}"
    );
    let note = second_messages
        .last()
        .and_then(|message| message["content"].as_str())
        .unwrap_or_else(|| panic!("the recovery note must be plain text: {second}"));
    assert!(
        note.contains("没有任何工具调用"),
        "the first recovery note must still explain that the turn will be dropped: {note}"
    );
    let line = format!(
        "{{\"action\":\"{ACTION}\",\"message\":{}}}",
        json!(DRAFT)
    );
    assert!(
        note.contains(&line),
        "the recovery note must carry a ready-to-copy envelope ({line}): {note}"
    );
    assert!(
        !note.contains("把下面这一整行原样复制成它的参数"),
        "this deployment has no function send tool to call: {note}"
    );

    let third = recv_request(&reqs, "third");
    assert_eq!(
        third["tool_choice"],
        json!("required"),
        "the second recovery must force a tool call: {third}"
    );
    assert!(
        reqs.recv_timeout(Duration::from_millis(300)).is_err(),
        "two recoveries is the cap for one llm_complete"
    );
    handle.join().ok();
}

/// 反向保证一：发送调用路径优先。契约里同时写了 `"node_id":"qq_send"` 的委派示例与
/// 信封示例时，仍然合成委派调用，而不是把草稿包进信封。
#[test]
fn a_synthesizable_send_call_wins_over_the_envelope() {
    std::env::set_var("LLM_OPENAI_TEST_KEY", "sk-test");
    let (base, reqs, handle) = spawn_upstream(vec![
        (200, sse(&[content_chunk(DRAFT)])),
        (200, sse(&[content_chunk(DRAFT)])),
        (200, sse(&[content_chunk(DRAFT)])),
    ]);
    let out = invoke(delegated_request_with_envelope(&base));
    assert_eq!(out["ok"], json!(true), "got: {out}");

    let tool_calls = out["message"]["tool_calls"]
        .as_array()
        .unwrap_or_else(|| panic!("tool_calls must be an array, got: {out}"));
    assert_eq!(
        tool_calls[0]["function"]["name"],
        json!("invoke_plugin"),
        "a readable `_send` node keeps the delegation path, got: {out}"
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
            "node_id": "qq_send",
            "payload_json": {
                "node_id": "qq_send",
                "target": TARGET,
                "message": DRAFT,
            },
        }),
        "got: {parsed}"
    );
    assert!(
        out["message"]["content"]
            .as_str()
            .map(str::trim)
            .unwrap_or_default()
            .is_empty(),
        "the draft rides inside the call, not as an envelope, got: {out}"
    );

    recv_request(&reqs, "first");
    recv_request(&reqs, "second");
    recv_request(&reqs, "third");
    handle.join().ok();
}

/// 反向保证二：读不出信封动作时行为完全不变——正文原样交回 kernel，不编信封，也不
/// 编一个这个部署不认的调用。
#[test]
fn without_a_readable_envelope_action_the_draft_is_handed_back_untouched() {
    std::env::set_var("LLM_OPENAI_TEST_KEY", "sk-test");
    let (base, reqs, handle) = spawn_upstream(vec![
        (200, sse(&[content_chunk(DRAFT)])),
        (200, sse(&[content_chunk(DRAFT)])),
        (200, sse(&[content_chunk(DRAFT)])),
    ]);
    let out = invoke(envelope_less_request(&base));
    assert_eq!(out["ok"], json!(true), "got: {out}");

    let tool_calls = &out["message"]["tool_calls"];
    assert!(
        tool_calls.is_null() || tool_calls.as_array().map(Vec::is_empty).unwrap_or(false),
        "no envelope, no call: nothing may be fabricated, got: {out}"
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
