//! 当前 DSML 方言的调用不能被当成纯正文再问一次。
//!
//! 线上事故：协议在 3.39 改成 `<|DSML|invoke name=…>`，但 provider 的
//! “这一轮已经收尾了吗”只认上一代 `<|DSML|calls>{…}</|DSML|calls>` JSON
//! 信封。于是 GPT-6.3 的第一轮合法 DSML 被判成纯正文，恢复两次、把同一个
//! 调用又抄一遍：3 倍请求、重复发送。现在检测直接复用 kernel 的
//! `cordis_plugin_sdk::dsml::parse`，这里用真实 HTTP/SSE 把“只发一次”钉住。

use serde_json::json;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

const OPEN: &str = "\u{3C}|DSML|calls>";

fn sse(events: &[serde_json::Value]) -> String {
    let mut out = String::new();
    for event in events {
        out.push_str(&format!("data: {event}\n\n"));
    }
    out.push_str("data: [DONE]\n\n");
    out
}

fn content_chunk(text: &str) -> serde_json::Value {
    json!({"id":"resp-1","choices":[{"delta":{"content":text}}]})
}

/// One scripted upstream response; returns (base_url, received-bodies, join).
fn spawn_upstream(body: String) -> (String, mpsc::Receiver<String>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind upstream");
    let addr = listener.local_addr().expect("addr");
    let (tx, rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
        let mut line = String::new();
        reader.read_line(&mut line).ok();
        let mut len = 0usize;
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).unwrap_or(0) == 0 {
                break;
            }
            if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                len = value.trim().parse().unwrap_or(0);
            }
            if header.trim().is_empty() {
                break;
            }
        }
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf).ok();
        let _ = tx.send(String::from_utf8_lossy(&buf).to_string());

        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body.as_bytes());
        let _ = stream.flush();
    });
    (format!("http://{addr}/v1"), rx, handle)
}

fn dsml_catalog() -> String {
    format!(
        "TOOL PROTOCOL — tools are written as DSML calls {OPEN}…</|DSML|calls>.\n\
         AVAILABLE TOOLS — `tool` (parameters):\n\
         - `qq_send` — Send a message. (target, message)\n\
         - `suspend` — End this turn. Call it after your last message; text alone never ends a turn.\n\
         END OF TURN — call `suspend` after your last send."
    )
}

fn current_call(message: &str) -> String {
    format!(
        "{OPEN}\n\
         <|DSML|invoke name=\"qq_send\">\n\
         <|DSML|parameter name=\"target\" string=\"true\">group:42</|DSML|parameter>\n\
         <|DSML|parameter name=\"message\" string=\"true\">{}</|DSML|parameter>\n\
         </|DSML|invoke>\n\
         <|DSML|invoke name=\"suspend\"></|DSML|invoke>\n\
         </|DSML|calls>",
        json!(message)
    )
}

#[test]
fn a_current_dsml_call_is_already_the_end_of_the_turn() {
    std::env::set_var("LLM_OPENAI_TEST_KEY", "sk-test");
    let call = current_call("在，啥事");
    let (base, reqs, handle) = spawn_upstream(sse(&[content_chunk(&call)]));
    let request = json!({
        "node_id": "llm_complete",
        "body": {
            "model": "m",
            "messages": [
                { "role": "system", "content": dsml_catalog() },
                { "role": "user", "content": "在？" }
            ]
        },
        "transport": {
            "base_url": base,
            "api_key_env": "LLM_OPENAI_TEST_KEY",
            "timeout_ms": 5000,
            "stream_timeout_secs": 5
        }
    })
    .to_string();
    let out: serde_json::Value =
        serde_json::from_str(&llm_openai::__test_handle(request)).expect("json response");
    assert_eq!(out["ok"], json!(true), "got: {out}");
    assert_eq!(
        out["message"]["content"],
        json!(call),
        "the DSML call rides in content"
    );

    let first = reqs
        .recv_timeout(Duration::from_secs(5))
        .expect("first request");
    let body: serde_json::Value = serde_json::from_str(&first).expect("request json");
    assert!(body.get("tools").is_none(), "this is the DSML deployment");
    assert!(
        reqs.recv_timeout(Duration::from_millis(300)).is_err(),
        "a parseable DSML call must not trigger a recovery request"
    );
    handle.join().ok();
}
