//! DSML 工具目录部署里的纯正文恢复：端到端（真实 HTTP/SSE）测试。
//!
//! 单独一个集成测试文件，只考这一件事，自包含——不 `mod` 也不 `use` 别的测试
//! 文件（`text_only_turn*.rs` 是既有用例，是契约，不该为这次改动被动过）。
//!
//! 现场（线上 `no_tool_call` 复发）：kernel 已经**不再在请求体里发 `tools` 数组**。
//! 工具目录改成一段 DSML 文本走 system 消息（`TOOL PROTOCOL — … AVAILABLE TOOLS —
//! \`tool\` (parameters):`，每行 `- \`<name>\` — <desc> (<params>)`；收尾工具那行
//! `- \`suspend\` — End this turn. Call it after your last message; text alone never
//! ends a turn.` 没有括号），模型的工具调用也变成正文里的一整个信封
//! `<|DSML|calls>{…}</|DSML|calls>`，由 kernel 从 content 里解析。
//!
//! 传输层的判据全读 `tools` 数组，`tools` 一没有：`has_tools` 为假 → 纯正文恢复一次
//! 都不会发生 → 草稿原样交回 kernel → `no_tool_call` 死轮。修复后目录从消息文本里
//! 读回来，恢复照旧发生；恢复说明里给模型照抄的那一行、以及恢复预算用尽后的兜底，
//! 都换成正文里的那个信封（`tool_calls` 保持为空——kernel 已经不读那里了）。
//!
//! 反向钉子：正文里已经带着一个解析得开的信封（这一轮已经收尾）时，不许再问一次；
//! 信封字符写坏了（全角竖线 U+FF5C → `unparsed_dsml`）则不算收尾，正好该被恢复；
//! 目录里没有任何 agent 标记（没收尾工具、没有 turn contract）时一声不响。

use serde_json::json;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// 模型写成纯正文、事后被包进信封的那句话。
const DRAFT: &str = "在，啥事";

/// 这轮会话的地址：信封里的 `target` 只能从这里读出来。
const TARGET: &str = "group:12345";

/// 信封的两个 ASCII 标记。`\u{3C}` 是 `<`：写成转义让这个测试源文件里不出现一个
/// 裸的信封开头，免得工具把它当成一次真调用。
const OPEN: &str = "\u{3C}|DSML|calls>";
const CLOSE: &str = "\u{3C}/|DSML|calls>";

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

/// kernel 现在发给模型的 system 消息：工具目录就是这段文本。
fn dsml_catalog() -> String {
    format!(
        "TOOL PROTOCOL — 每轮的最后一条消息是一个工具调用信封 {OPEN}…{CLOSE}；正文永远不会被转发。\n\
         AVAILABLE TOOLS — `tool` (parameters):\n\
         - `qq_send` — Send a message to a QQ group or private chat. (target, message)\n\
         - `qq_get_group_members` — Fetch the group roster. (target)\n\
         - `web_fetch` — Fetch a URL. (url)\n\
         - `suspend` — End this turn. Call it after your last message; text alone never ends a turn.\n\
         END OF TURN — call `suspend` after your last send."
    )
}

/// 一次「把草稿发出去」的 DSML 调用：正文里的那个信封。
fn envelope_for(message: &str) -> String {
    format!(
        "{OPEN}{{\"node_id\":\"qq_send\",\"target\":\"{TARGET}\",\"message\":{}}}{CLOSE}",
        json!(message)
    )
}

/// DSML 目录部署的 agent 轮：请求体里**没有** `tools` 数组，工具目录与收尾约定
/// 都在 system / user 消息的文本里。
fn dsml_agent_turn_request(base_url: &str) -> String {
    json!({
        "node_id": "llm_complete",
        "body": {
            "model": "m",
            "messages": [
                { "role": "system", "content": dsml_catalog() },
                {
                    "role": "user",
                    "content": format!(
                        "[reply policy: enabled] [reply target: {TARGET}] [turn contract: 收尾只有两种：qq_send 或 suspend] 在？"
                    )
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

/// 同上一个部署，但目录里没有收尾工具、历史里也没有 turn contract：这只是一次
/// 普通补全，正文就是答案。
fn dsml_plain_request(base_url: &str) -> String {
    json!({
        "node_id": "llm_complete",
        "body": {
            "model": "m",
            "messages": [
                {
                    "role": "system",
                    "content": "AVAILABLE TOOLS — `tool` (parameters):\n- `web_fetch` — Fetch a URL. (url)"
                },
                { "role": "user", "content": "解释一下二分查找" }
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

/// 核心用例一：`tools` 数组不在，纯正文的一轮也必须被再问一次；恢复说明里给出的
/// 那一行是**正文里可以直接照抄的信封**（拿到就能换来工具调用）。
#[test]
fn a_text_only_turn_under_the_dsml_catalog_is_asked_again() {
    std::env::set_var("LLM_OPENAI_TEST_KEY", "sk-test");
    let (base, reqs, handle) = spawn_upstream(vec![
        (200, sse(&[content_chunk(DRAFT)])),
        (200, sse(&[content_chunk(&envelope_for(DRAFT))])),
    ]);
    let out = invoke(dsml_agent_turn_request(&base));
    assert_eq!(out["ok"], json!(true), "got: {out}");

    // 模型第二次写对了信封：原样交回去，不再合成、不再多问。
    let content = out["message"]["content"]
        .as_str()
        .unwrap_or_else(|| panic!("the envelope must ride in content, got: {out}"));
    assert!(content.contains(OPEN), "got: {out}");
    assert!(content.contains("\"node_id\":\"qq_send\""), "got: {out}");
    let tool_calls = &out["message"]["tool_calls"];
    assert!(
        tool_calls.is_null() || tool_calls.as_array().map(Vec::is_empty).unwrap_or(false),
        "a DSML deployment closes the turn in content, not in tool_calls, got: {out}"
    );

    let first = recv_request(&reqs, "first");
    let second = recv_request(&reqs, "second");
    assert!(
        first.get("tools").is_none(),
        "the kernel no longer sends a tools array: {first}"
    );
    let second_messages = second["messages"].as_array().expect("second messages");
    assert_eq!(
        second_messages.len(),
        first["messages"].as_array().expect("first messages").len() + 2,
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
        note.contains(&envelope_for(DRAFT)),
        "the note must carry a ready-to-copy DSML envelope: {note}"
    );

    // 只恢复一次：上游不该收到第三个请求。
    assert!(
        reqs.recv_timeout(Duration::from_millis(300)).is_err(),
        "exactly one recovery attempt is allowed"
    );
    handle.join().ok();
}

/// 核心用例二：三次都只回正文时，这一轮仍然要**发出去**——兜底写在正文里的那个
/// 信封里（`tool_calls` 保持为空），而不是把裸正文交回 kernel 当 `no_tool_call`
/// 丢掉。DSML 部署里请求体没有函数工具，所以 `tool_choice: "required"` 也不该被
/// 加上（那只会换回一个 400）。
#[test]
fn a_dsml_turn_that_never_ends_in_a_call_is_closed_with_the_envelope() {
    std::env::set_var("LLM_OPENAI_TEST_KEY", "sk-test");
    let (base, reqs, handle) = spawn_upstream(vec![
        (200, sse(&[content_chunk(DRAFT)])),
        (200, sse(&[content_chunk(DRAFT)])),
        (200, sse(&[content_chunk(DRAFT)])),
    ]);
    let out = invoke(dsml_agent_turn_request(&base));
    assert_eq!(out["ok"], json!(true), "got: {out}");

    let tool_calls = &out["message"]["tool_calls"];
    assert!(
        tool_calls.is_null() || tool_calls.as_array().map(Vec::is_empty).unwrap_or(false),
        "the kernel parses calls out of content now — a tool_calls entry would be ignored, \
         got: {out}"
    );
    assert_eq!(
        out["message"]["content"],
        json!(envelope_for(DRAFT)),
        "the last-resort turn must ride in the content envelope, got: {out}"
    );

    recv_request(&reqs, "first");
    recv_request(&reqs, "second");
    let third = recv_request(&reqs, "third");
    assert!(
        third.get("tool_choice").is_none(),
        "there is no tools array to force tool_choice against: {third}"
    );
    assert!(
        reqs.recv_timeout(Duration::from_millis(300)).is_err(),
        "two recoveries is the cap for one llm_complete"
    );
    handle.join().ok();
}

/// 反向钉子一（旧 JSON 信封）：竖线写成全角时，旧信封扫描器不把它当收尾，于是
/// 这一轮会被恢复再问一次；恢复说明里给的是 ASCII 的那一整行。当前
/// `<|DSML|invoke>` 方言走 shared parser，全角/双管道按 kernel 的规则接受，见
/// `text_only_turn_dsml_current_call.rs`。
#[test]
fn a_full_width_bar_envelope_is_not_a_closed_turn() {
    std::env::set_var("LLM_OPENAI_TEST_KEY", "sk-test");
    let mangled = format!(
        "\u{FF5C}|DSML|calls>{{\"node_id\":\"qq_send\",\"target\":\"{TARGET}\",\"message\":{}}}\u{3C}/|DSML|calls>",
        json!(DRAFT)
    );
    let (base, reqs, handle) = spawn_upstream(vec![
        (200, sse(&[content_chunk(&mangled)])),
        (200, sse(&[content_chunk(&envelope_for(DRAFT))])),
    ]);
    let out = invoke(dsml_agent_turn_request(&base));
    assert_eq!(out["ok"], json!(true), "got: {out}");

    recv_request(&reqs, "first");
    let second = recv_request(&reqs, "second");
    let second_messages = second["messages"].as_array().expect("second messages");
    let note = second_messages
        .last()
        .and_then(|message| message["content"].as_str())
        .unwrap_or_else(|| panic!("the recovery note must be plain text: {second}"));
    assert!(
        note.contains(OPEN),
        "the recovery note must hand out the ASCII envelope: {note}"
    );

    // 第二次写对了：信封原样交回，上游只收到两个请求。
    let content = out["message"]["content"]
        .as_str()
        .unwrap_or_else(|| panic!("the envelope must ride in content, got: {out}"));
    assert!(content.starts_with(OPEN), "got: {out}");
    assert!(
        reqs.recv_timeout(Duration::from_millis(300)).is_err(),
        "a recoverable turn gets exactly one extra ask"
    );
    handle.join().ok();
}

/// 反向钉子二：目录里没有任何 agent 标记（没有收尾工具、历史里也没有 turn
/// contract）时，普通补全的正文就是答案——不问第二次，也不合成任何东西。
#[test]
fn a_dsml_catalog_without_agent_markers_is_left_alone() {
    std::env::set_var("LLM_OPENAI_TEST_KEY", "sk-test");
    let (base, reqs, handle) = spawn_upstream(vec![
        (200, sse(&[content_chunk("普通答案")])),
        (200, sse(&[content_chunk(&envelope_for("不该被问到"))])),
    ]);
    let out = invoke(dsml_plain_request(&base));
    assert_eq!(out["ok"], json!(true), "got: {out}");
    assert_eq!(out["message"]["content"], json!("普通答案"), "got: {out}");

    recv_request(&reqs, "only");
    assert!(
        reqs.recv_timeout(Duration::from_millis(300)).is_err(),
        "an ordinary completion must not be re-asked"
    );
    // 不 join：脚本里排了第二段响应而它按预期不会被取用，upstream 线程此刻正卡在
    // accept 上。
    drop(handle);
}
