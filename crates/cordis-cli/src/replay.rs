//! Replay the labeled eval cases through the real agent loop.
//!
//! `cordis-runtime replay <fixtures> --cases evals/labeled/cases.jsonl
//! --out /tmp/preds.jsonl [--limit N] [--model X]`
//!
//! This is an evaluation entry point, not a second agent implementation: every
//! case is a fresh `RuntimeHost` session driven through the same
//! `agent_start` / `agent_inject` / `agent_send` path `serve` uses, with the
//! channel-shaped options (`require_end_tool`) the recorded turns ran under.
//! The case's `input` is fed **verbatim** — it is the batch text the model
//! originally saw, and re-rendering it would measure something else.
//!
//! Each case gets its own session so a case cannot see another's context. The
//! case's `context` turns are written into that session's history with
//! `agent_inject` (a user/assistant pair, no model call) before the live input
//! is sent; sending them as turns instead would bill the model for replaying
//! old conversation and could change the live turn's behaviour.
//!
//! Capture rules (read from the existing loop, not invented here):
//!
//! * `calls` is the turn's `tool_events`, in order, projected to
//!   `name` / `arguments` / `ok`.
//! * `text` is the assistant body when the turn ran no tool, and the text the
//!   turn actually delivered when it did — the same rule as
//!   `cordis_agent::delivered_text` with the fallback disabled: a message sent
//!   through a channel tool (`arguments.message` or
//!   `arguments.payload_json.message`), joined with `\n`. A tool turn that
//!   delivered nothing (e.g. a bare `suspend`) says nothing, so its text is
//!   empty.
//!
//! One failing case never aborts the batch: the worker for that case reports
//! its reason, the prediction is emitted with empty `calls` / `text`, and the
//! next case starts a fresh session. A provider hang is bounded by
//! `--case-timeout-secs`, and a panic inside the case worker is caught by the
//! channel disconnect — both become the same empty prediction.

use cordis_runtime::agent_api::{AgentReply, AgentToolEvent};
use cordis_runtime::config::RuntimeConfig;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use std::time::Duration;

/// The default bound on one case, so a provider hang cannot stall the batch.
const DEFAULT_CASE_TIMEOUT_SECS: u64 = 600;

/// One labeled case, reduced to what replay needs.
#[derive(Debug, Clone, PartialEq)]
pub struct Case {
    pub id: String,
    /// The batch text fed to the model, verbatim.
    pub input: String,
    /// Earlier turns, in order, written into the session before `input`.
    pub context: Vec<ContextTurn>,
}

/// One earlier turn: the user-visible input and what the agent said back.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextTurn {
    pub input: String,
    pub text: String,
}

/// One `preds.jsonl` line.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Prediction {
    pub id: String,
    pub calls: Vec<CapturedCall>,
    pub text: String,
}

/// A tool call as `score.py` reads it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CapturedCall {
    pub name: String,
    pub arguments: Value,
    pub ok: bool,
}

/// The agent operations replay needs.
///
/// `main.rs` implements this for `RuntimeHost`; tests implement it for a fake
/// host, which is what keeps the format/ordering/failure tests offline.
pub trait ReplayHost: Send + Sync {
    /// Start an independent conversation and return its session id.
    fn start_session(&self) -> Result<String, String>;
    /// Append one user/assistant pair to the conversation history *without*
    /// running a model turn.
    fn inject_turn(&self, session_id: &str, input: &str, text: &str) -> Result<(), String>;
    /// Run one live turn and return its reply.
    fn send(&self, session_id: &str, input: &str) -> Result<AgentReply, String>;
}

/// Parsed `replay` command line.
#[derive(Debug, Clone, PartialEq)]
pub struct ReplayOptions {
    pub fixtures: PathBuf,
    pub cases: PathBuf,
    pub out: PathBuf,
    pub limit: Option<usize>,
    pub model: Option<String>,
    pub timeout: Duration,
}

impl Default for ReplayOptions {
    fn default() -> Self {
        Self {
            fixtures: PathBuf::from("fixtures"),
            cases: PathBuf::from("evals/labeled/cases.jsonl"),
            out: PathBuf::from("preds.jsonl"),
            limit: None,
            model: None,
            timeout: Duration::from_secs(DEFAULT_CASE_TIMEOUT_SECS),
        }
    }
}

// ---------------------------------------------------------------------------
// arguments
// ---------------------------------------------------------------------------

pub fn parse_args(args: &[String]) -> Result<ReplayOptions, String> {
    let mut options = ReplayOptions::default();
    let mut positional_used = false;
    let mut index = 0usize;
    while index < args.len() {
        let token = args[index].as_str();
        let (flag, inline) = match token.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (token, None),
        };
        match flag {
            "--cases" | "--out" | "--model" | "--limit" | "--case-timeout-secs" => {
                let value = match inline {
                    Some(value) => value.to_string(),
                    None => {
                        index += 1;
                        args.get(index)
                            .cloned()
                            .ok_or_else(|| format!("{flag} needs a value"))?
                    }
                };
                if flag == "--cases" {
                    options.cases = PathBuf::from(value);
                } else if flag == "--out" {
                    options.out = PathBuf::from(value);
                } else if flag == "--model" {
                    options.model = Some(value);
                } else if flag == "--limit" {
                    let limit = value
                        .parse::<usize>()
                        .map_err(|error| format!("--limit: {error}"))?;
                    options.limit = Some(limit);
                } else {
                    let secs = value
                        .parse::<u64>()
                        .map_err(|error| format!("--case-timeout-secs: {error}"))?;
                    options.timeout = Duration::from_secs(secs);
                }
            }
            "--fixtures-root" => {
                let value = match inline {
                    Some(value) => value.to_string(),
                    None => {
                        index += 1;
                        args.get(index)
                            .cloned()
                            .ok_or_else(|| "--fixtures-root needs a value".to_string())?
                    }
                };
                options.fixtures = PathBuf::from(value);
            }
            _ if flag.starts_with("--") => return Err(format!("unknown flag: {flag}")),
            _ => {
                if positional_used {
                    return Err(format!("unexpected positional argument: {token}"));
                }
                options.fixtures = PathBuf::from(token);
                positional_used = true;
            }
        }
        index += 1;
    }
    Ok(options)
}

/// Point every LLM profile at `model`.
///
/// `--model` is for comparing providers without editing `config/llm_api.yaml`;
/// the default profile is read from `llm_profiles` when a session starts, so
/// the direct `llm_api` copy is updated too (they are mirrored on load).
pub fn override_model(config: &mut RuntimeConfig, model: &str) {
    config.llm_api.model = model.to_string();
    for profile in config.llm_profiles.profiles.values_mut() {
        profile.api.model = model.to_string();
    }
}

// ---------------------------------------------------------------------------
// cases
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct RawCase {
    id: String,
    input: String,
    #[serde(default)]
    context: Vec<RawTurn>,
}

#[derive(Deserialize)]
struct RawTurn {
    input: String,
    /// `null` is how a silent turn is recorded — the room saw nothing.
    #[serde(default)]
    text: Option<String>,
}

pub fn load_cases(path: &Path) -> Result<Vec<Case>, String> {
    let text =
        std::fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
    parse_cases(&text)
}

pub fn parse_cases(text: &str) -> Result<Vec<Case>, String> {
    let mut cases = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let raw: RawCase = serde_json::from_str(line)
            .map_err(|error| format!("cases line {}: {error}", index + 1))?;
        if raw.id.is_empty() {
            return Err(format!("cases line {}: empty id", index + 1));
        }
        if raw.input.is_empty() {
            return Err(format!("cases line {}: empty input", index + 1));
        }
        let context = raw
            .context
            .into_iter()
            .map(|turn| ContextTurn {
                input: turn.input,
                text: turn.text.unwrap_or_default(),
            })
            .collect();
        cases.push(Case {
            id: raw.id,
            input: raw.input,
            context,
        });
    }
    if cases.is_empty() {
        return Err("cases file has no cases".to_string());
    }
    Ok(cases)
}

// ---------------------------------------------------------------------------
// running
// ---------------------------------------------------------------------------

/// Replay every case (bounded by `limit`) and return one prediction per case.
///
/// Each case runs on its own worker thread so a hang or a panic inside the
/// agent loop cannot take the batch down. A timed-out worker is abandoned: it
/// keeps its own session, and the batch continues with the next case.
pub fn replay(
    host: Arc<dyn ReplayHost>,
    cases: &[Case],
    limit: Option<usize>,
    timeout: Duration,
) -> Vec<Prediction> {
    cases
        .iter()
        .take(limit.unwrap_or(usize::MAX))
        .map(|case| replay_one(Arc::clone(&host), case, timeout))
        .collect()
}

fn replay_one(host: Arc<dyn ReplayHost>, case: &Case, timeout: Duration) -> Prediction {
    let id = case.id.clone();
    let worker_case = case.clone();
    let (sender, receiver) = std::sync::mpsc::channel();
    // Detached on purpose: the handle is joined through the channel, and a
    // worker that overruns is abandoned rather than joined.
    std::thread::spawn(move || {
        let _ = sender.send(run_case(host.as_ref(), &worker_case));
    });
    match receiver.recv_timeout(timeout) {
        Ok(Ok(prediction)) => prediction,
        Ok(Err(reason)) => failed(&id, &reason),
        Err(RecvTimeoutError::Timeout) => failed(&id, "case timed out"),
        Err(RecvTimeoutError::Disconnected) => failed(&id, "case worker panicked"),
    }
}

fn failed(id: &str, reason: &str) -> Prediction {
    eprintln!("replay: case {id} failed: {reason}");
    Prediction {
        id: id.to_string(),
        calls: Vec::new(),
        text: String::new(),
    }
}

/// Run one isolated case: new session, history, then the live input.
pub fn run_case(host: &dyn ReplayHost, case: &Case) -> Result<Prediction, String> {
    let session_id = host.start_session()?;
    for turn in &case.context {
        host.inject_turn(&session_id, &turn.input, &turn.text)?;
    }
    let reply = host.send(&session_id, &case.input)?;
    Ok(prediction(&case.id, &reply))
}

fn prediction(id: &str, reply: &AgentReply) -> Prediction {
    Prediction {
        id: id.to_string(),
        calls: reply
            .tool_events
            .iter()
            .map(|event| CapturedCall {
                name: event.name.clone(),
                arguments: event.arguments.clone(),
                ok: event.ok,
            })
            .collect(),
        text: captured_text(reply),
    }
}

/// The text a turn actually said.
///
/// A turn that ran no tool answers with its body (shell semantics). A turn
/// that ran tools says only what those calls delivered — the same rule as
/// `delivered_text` with the fallback disabled, so a bare `suspend` is silence
/// rather than its draft.
fn captured_text(reply: &AgentReply) -> String {
    if reply.tool_events.is_empty() {
        return reply.content.clone();
    }
    reply
        .tool_events
        .iter()
        .filter(|event| event.delivered())
        .filter_map(event_message)
        .filter(|message| !message.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The message a delivered tool call carried, if any.
fn event_message(event: &AgentToolEvent) -> Option<&str> {
    let direct = event.arguments.get("message").and_then(Value::as_str);
    match direct {
        Some(message) => Some(message),
        None => event
            .arguments
            .get("payload_json")
            .and_then(|payload| payload.get("message"))
            .and_then(Value::as_str),
    }
}

// ---------------------------------------------------------------------------
// output
// ---------------------------------------------------------------------------

pub fn write_predictions(path: &Path, predictions: &[Prediction]) -> Result<(), String> {
    let mut body = String::new();
    for prediction in predictions {
        body.push_str(&serde_json::to_string(prediction).expect("prediction serializes"));
        body.push('\n');
    }
    std::fs::write(path, body).map_err(|error| format!("{}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cordis_runtime::config::{LlmApiConfig, LlmProfile};
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    // ------------------------------------------------------------------
    // fixtures
    // ------------------------------------------------------------------

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|value| value.to_string()).collect()
    }

    fn temp_path(name: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let serial = NEXT.fetch_add(1, Ordering::SeqCst);
        std::env::temp_dir().join(format!(
            "cordis-replay-test-{}-{serial}-{name}",
            std::process::id()
        ))
    }

    fn reply(content: &str, tool_events: Vec<AgentToolEvent>) -> AgentReply {
        AgentReply {
            response_id: None,
            content: content.to_string(),
            tool_events,
        }
    }

    fn event(name: &str, arguments: Value, ok: bool) -> AgentToolEvent {
        AgentToolEvent {
            name: name.to_string(),
            arguments,
            ok,
            output: None,
            error: None,
        }
    }

    fn delivered(name: &str, message: &str) -> AgentToolEvent {
        event(
            name,
            json!({"plugin_path": "qq", "node_id": "qq_send", "payload_json": {"message": message}}),
            true,
        )
    }

    fn case(id: &str, input: &str) -> Case {
        Case {
            id: id.to_string(),
            input: input.to_string(),
            context: Vec::new(),
        }
    }

    fn case_with_context(id: &str, input: &str, context: &[(&str, &str)]) -> Case {
        Case {
            id: id.to_string(),
            input: input.to_string(),
            context: context
                .iter()
                .map(|(turn_input, text)| ContextTurn {
                    input: (*turn_input).to_string(),
                    text: (*text).to_string(),
                })
                .collect(),
        }
    }

    #[derive(Clone)]
    enum Behavior {
        Reply(AgentReply),
        Fail(String),
        Panic,
        Slow(Duration, AgentReply),
    }

    /// A host that models the two things replay promises: a per-session
    /// history, and one request built from that history plus the live input.
    #[derive(Default)]
    struct FakeHost {
        scripts: Mutex<BTreeMap<String, Behavior>>,
        history: Mutex<BTreeMap<String, Vec<Value>>>,
        requests: Mutex<Vec<Vec<Value>>>,
        sessions: Mutex<Vec<String>>,
        fail_start: bool,
        fail_inject_on_turn: Option<usize>,
        injections: Mutex<usize>,
    }

    impl FakeHost {
        fn new(scripts: &[(&str, Behavior)]) -> Self {
            let mut map = BTreeMap::new();
            for (input, behavior) in scripts {
                map.insert((*input).to_string(), behavior.clone());
            }
            Self {
                scripts: Mutex::new(map),
                ..Self::default()
            }
        }
    }

    impl ReplayHost for FakeHost {
        fn start_session(&self) -> Result<String, String> {
            if self.fail_start {
                return Err("no session available".to_string());
            }
            let mut sessions = self.sessions.lock().unwrap();
            let id = format!("fake-session-{}", sessions.len());
            sessions.push(id.clone());
            Ok(id)
        }

        fn inject_turn(&self, session_id: &str, input: &str, text: &str) -> Result<(), String> {
            let mut injections = self.injections.lock().unwrap();
            if self.fail_inject_on_turn == Some(*injections) {
                return Err("history write failed".to_string());
            }
            *injections += 1;
            self.history
                .lock()
                .unwrap()
                .entry(session_id.to_string())
                .or_default()
                .extend([
                    json!({"role": "user", "content": input}),
                    json!({"role": "assistant", "content": text}),
                ]);
            Ok(())
        }

        fn send(&self, session_id: &str, input: &str) -> Result<AgentReply, String> {
            let mut request = self
                .history
                .lock()
                .unwrap()
                .get(session_id)
                .cloned()
                .unwrap_or_default();
            request.push(json!({"role": "user", "content": input}));
            self.requests.lock().unwrap().push(request);
            let behavior = self
                .scripts
                .lock()
                .unwrap()
                .remove(input)
                .unwrap_or(Behavior::Fail("no scripted response".to_string()));
            match behavior {
                Behavior::Reply(reply) => Ok(reply),
                Behavior::Fail(reason) => Err(reason),
                Behavior::Panic => panic!("scripted panic in case worker"),
                Behavior::Slow(delay, reply) => {
                    std::thread::sleep(delay);
                    Ok(reply)
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // arguments
    // ------------------------------------------------------------------

    #[test]
    fn parse_args_defaults() {
        let options = parse_args(&args(&[])).unwrap();
        assert_eq!(options.fixtures, PathBuf::from("fixtures"));
        assert_eq!(options.cases, PathBuf::from("evals/labeled/cases.jsonl"));
        assert_eq!(options.out, PathBuf::from("preds.jsonl"));
        assert_eq!(options.limit, None);
        assert_eq!(options.model, None);
        assert_eq!(
            options.timeout,
            Duration::from_secs(DEFAULT_CASE_TIMEOUT_SECS)
        );
    }

    #[test]
    fn parse_args_accepts_positional_fixtures_and_every_flag() {
        let options = parse_args(&args(&[
            "some/fixtures",
            "--cases",
            "cases.jsonl",
            "--out",
            "/tmp/preds.jsonl",
            "--limit",
            "3",
            "--model",
            "test-model",
            "--case-timeout-secs",
            "12",
        ]))
        .unwrap();
        assert_eq!(options.fixtures, PathBuf::from("some/fixtures"));
        assert_eq!(options.cases, PathBuf::from("cases.jsonl"));
        assert_eq!(options.out, PathBuf::from("/tmp/preds.jsonl"));
        assert_eq!(options.limit, Some(3));
        assert_eq!(options.model.as_deref(), Some("test-model"));
        assert_eq!(options.timeout, Duration::from_secs(12));
    }

    #[test]
    fn parse_args_accepts_inline_values() {
        let options = parse_args(&args(&[
            "--fixtures-root=/tmp/fx",
            "--cases=a.jsonl",
            "--out=b.jsonl",
            "--limit=1",
        ]))
        .unwrap();
        assert_eq!(options.fixtures, PathBuf::from("/tmp/fx"));
        assert_eq!(options.cases, PathBuf::from("a.jsonl"));
        assert_eq!(options.out, PathBuf::from("b.jsonl"));
        assert_eq!(options.limit, Some(1));
    }

    #[test]
    fn parse_args_accepts_the_fixtures_root_flag() {
        let options = parse_args(&args(&["--fixtures-root", "other/fixtures"])).unwrap();
        assert_eq!(options.fixtures, PathBuf::from("other/fixtures"));
    }

    #[test]
    fn parse_args_rejects_unknown_flag() {
        assert_eq!(
            parse_args(&args(&["--nope"])).unwrap_err(),
            "unknown flag: --nope"
        );
    }

    #[test]
    fn parse_args_rejects_missing_values() {
        assert_eq!(
            parse_args(&args(&["--cases"])).unwrap_err(),
            "--cases needs a value"
        );
        assert_eq!(
            parse_args(&args(&["--fixtures-root"])).unwrap_err(),
            "--fixtures-root needs a value"
        );
    }

    #[test]
    fn parse_args_rejects_bad_numbers() {
        assert!(parse_args(&args(&["--limit", "many"]))
            .unwrap_err()
            .starts_with("--limit: "));
        assert!(parse_args(&args(&["--case-timeout-secs", "soon"]))
            .unwrap_err()
            .starts_with("--case-timeout-secs: "));
    }

    #[test]
    fn parse_args_rejects_a_second_positional() {
        assert_eq!(
            parse_args(&args(&["one", "two"])).unwrap_err(),
            "unexpected positional argument: two"
        );
    }

    #[test]
    fn override_model_updates_the_direct_copy_and_every_profile() {
        let mut config = RuntimeConfig::default();
        config.llm_profiles.profiles.insert(
            "fast".to_string(),
            LlmProfile {
                api: LlmApiConfig::default(),
                fallback: None,
            },
        );
        override_model(&mut config, "test-model");
        assert_eq!(config.llm_api.model, "test-model");
        assert_eq!(config.llm_profiles.profiles.len(), 2);
        for profile in config.llm_profiles.profiles.values() {
            assert_eq!(profile.api.model, "test-model");
        }
    }

    // ------------------------------------------------------------------
    // cases
    // ------------------------------------------------------------------

    #[test]
    fn parse_cases_keeps_context_in_order_and_skips_blank_lines() {
        let text = format!(
            "{}\n\n{}\n",
            json!({"id": "a", "input": "live-a", "context": [
                {"input": "ctx-1", "text": "said-1"},
                {"input": "ctx-2"},
                {"input": "ctx-3", "text": null}
            ]}),
            json!({"id": "b", "input": "live-b"})
        );
        let cases = parse_cases(&text).unwrap();
        assert_eq!(cases.len(), 2);
        assert_eq!(cases[0].id, "a");
        assert_eq!(cases[0].input, "live-a");
        assert_eq!(
            cases[0].context,
            vec![
                ContextTurn {
                    input: "ctx-1".to_string(),
                    text: "said-1".to_string()
                },
                ContextTurn {
                    input: "ctx-2".to_string(),
                    text: String::new()
                },
                ContextTurn {
                    input: "ctx-3".to_string(),
                    text: String::new()
                },
            ]
        );
        assert!(cases[1].context.is_empty());
    }

    #[test]
    fn parse_cases_rejects_bad_lines() {
        assert!(parse_cases("not json")
            .unwrap_err()
            .starts_with("cases line 1: "));
        assert_eq!(
            parse_cases(&json!({"id": "", "input": "x"}).to_string()).unwrap_err(),
            "cases line 1: empty id"
        );
        assert_eq!(
            parse_cases(&json!({"id": "a", "input": ""}).to_string()).unwrap_err(),
            "cases line 1: empty input"
        );
        assert_eq!(parse_cases("\n\n").unwrap_err(), "cases file has no cases");
    }

    #[test]
    fn load_cases_reads_a_file_and_reports_io_errors() {
        let path = temp_path("cases.jsonl");
        std::fs::write(&path, json!({"id": "a", "input": "live"}).to_string()).unwrap();
        let cases = load_cases(&path).unwrap();
        assert_eq!(cases.len(), 1);
        assert_eq!(cases[0].id, "a");
        std::fs::remove_file(&path).unwrap();

        let missing = temp_path("missing.jsonl");
        assert!(load_cases(&missing)
            .unwrap_err()
            .starts_with(&format!("{}: ", missing.display())));
    }

    // ------------------------------------------------------------------
    // capture
    // ------------------------------------------------------------------

    #[test]
    fn captured_text_is_the_body_when_no_tool_ran() {
        assert_eq!(captured_text(&reply("spoken", vec![])), "spoken");
    }

    #[test]
    fn captured_text_joins_only_delivered_tool_messages_in_order() {
        let reply = reply(
            "draft that was never sent",
            vec![
                event("web_search", json!({"query": "q"}), true),
                delivered("invoke_plugin", "first"),
                event(
                    "invoke_plugin",
                    json!({"node_id": "qq_send", "message": "second"}),
                    true,
                ),
            ],
        );
        assert_eq!(captured_text(&reply), "first\nsecond");
    }

    #[test]
    fn captured_text_is_empty_when_tools_delivered_nothing() {
        let reply = reply(
            "draft",
            vec![
                event("invoke_plugin", json!({"message": "   "}), true),
                event("invoke_plugin", json!({"message": "refused"}), false),
                AgentToolEvent {
                    name: "invoke_plugin".to_string(),
                    arguments: json!({"payload_json": {"message": "rejected"}}),
                    ok: true,
                    output: Some(json!({"payload": {"ok": false}})),
                    error: None,
                },
                event("suspend", json!({}), true),
            ],
        );
        assert_eq!(captured_text(&reply), "");
    }

    #[test]
    fn prediction_serializes_calls_in_order() {
        let reply = reply(
            "draft",
            vec![
                event("web_search", json!({"query": "洛谷"}), true),
                delivered("invoke_plugin", "said out loud"),
            ],
        );
        let prediction = prediction("labeled-01", &reply);
        let value = serde_json::to_value(&prediction).unwrap();
        assert_eq!(
            value,
            json!({
                "id": "labeled-01",
                "calls": [
                    {"name": "web_search", "arguments": {"query": "洛谷"}, "ok": true},
                    {
                        "name": "invoke_plugin",
                        "arguments": {
                            "plugin_path": "qq",
                            "node_id": "qq_send",
                            "payload_json": {"message": "said out loud"}
                        },
                        "ok": true
                    }
                ],
                "text": "said out loud"
            })
        );
    }

    // ------------------------------------------------------------------
    // running
    // ------------------------------------------------------------------

    #[test]
    fn context_is_injected_before_the_live_input_and_appears_in_the_request() {
        let case = case_with_context(
            "labeled-01",
            "LIVE-INPUT",
            &[("CTX-ONE", "SAID-ONE"), ("CTX-TWO", "SAID-TWO")],
        );
        let host = Arc::new(FakeHost::new(&[(
            "LIVE-INPUT",
            Behavior::Reply(reply("hi", vec![])),
        )]));
        let predictions = replay(host.clone(), &[case], None, Duration::from_secs(5));
        assert_eq!(predictions.len(), 1);
        assert_eq!(predictions[0].text, "hi");

        let requests = host.requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            1,
            "the live input is the only model request"
        );
        assert_eq!(
            requests[0],
            vec![
                json!({"role": "user", "content": "CTX-ONE"}),
                json!({"role": "assistant", "content": "SAID-ONE"}),
                json!({"role": "user", "content": "CTX-TWO"}),
                json!({"role": "assistant", "content": "SAID-TWO"}),
                json!({"role": "user", "content": "LIVE-INPUT"}),
            ]
        );
    }

    #[test]
    fn each_case_starts_an_independent_session() {
        let cases = vec![case("a", "INPUT-A"), case("b", "INPUT-B")];
        let host = Arc::new(FakeHost::new(&[
            ("INPUT-A", Behavior::Reply(reply("a", vec![]))),
            ("INPUT-B", Behavior::Reply(reply("b", vec![]))),
        ]));
        let predictions = replay(host.clone(), &cases, None, Duration::from_secs(5));
        assert_eq!(predictions.len(), 2);
        assert_eq!(host.sessions.lock().unwrap().len(), 2);
        let requests = host.requests.lock().unwrap();
        assert!(!requests[1]
            .iter()
            .any(|message| message == &json!({"role": "user", "content": "INPUT-A"})));
    }

    #[test]
    fn one_failing_case_does_not_stop_the_batch() {
        let cases = vec![
            case("a", "INPUT-A"),
            case("b", "INPUT-B"),
            case("c", "INPUT-C"),
        ];
        let host = Arc::new(FakeHost::new(&[
            ("INPUT-A", Behavior::Fail("provider exploded".to_string())),
            ("INPUT-B", Behavior::Reply(reply("kept going", vec![]))),
            ("INPUT-C", Behavior::Panic),
        ]));
        let predictions = replay(host.clone(), &cases, None, Duration::from_secs(5));
        assert_eq!(predictions.len(), 3);
        assert_eq!(
            predictions[0],
            Prediction {
                id: "a".to_string(),
                calls: vec![],
                text: String::new()
            }
        );
        assert_eq!(predictions[1].text, "kept going");
        assert_eq!(
            predictions[2],
            Prediction {
                id: "c".to_string(),
                calls: vec![],
                text: String::new()
            }
        );
        assert_eq!(host.sessions.lock().unwrap().len(), 3);
    }

    #[test]
    fn a_hung_case_times_out_without_stopping_the_batch() {
        let cases = vec![case("slow", "INPUT-SLOW"), case("fast", "INPUT-FAST")];
        let host = Arc::new(FakeHost::new(&[
            (
                "INPUT-SLOW",
                Behavior::Slow(Duration::from_millis(250), reply("late", vec![])),
            ),
            ("INPUT-FAST", Behavior::Reply(reply("fast", vec![]))),
        ]));
        let predictions = replay(host.clone(), &cases, None, Duration::from_millis(20));
        assert_eq!(predictions.len(), 2);
        assert_eq!(
            predictions[0],
            Prediction {
                id: "slow".to_string(),
                calls: vec![],
                text: String::new()
            }
        );
        assert_eq!(predictions[1].text, "fast");
    }

    #[test]
    fn limit_bounds_the_batch() {
        let cases = vec![case("a", "INPUT-A"), case("b", "INPUT-B")];
        let host = Arc::new(FakeHost::new(&[(
            "INPUT-A",
            Behavior::Reply(reply("a", vec![])),
        )]));
        let predictions = replay(host.clone(), &cases, Some(1), Duration::from_secs(5));
        assert_eq!(predictions.len(), 1);
        assert_eq!(predictions[0].id, "a");
        assert_eq!(host.sessions.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_session_that_cannot_start_fails_only_its_case() {
        let mut host = FakeHost::new(&[("INPUT-B", Behavior::Reply(reply("b", vec![])))]);
        host.fail_start = true;
        let cases = vec![case("a", "INPUT-A"), case("b", "INPUT-B")];
        let predictions = replay(Arc::new(host), &cases, None, Duration::from_secs(5));
        assert_eq!(predictions.len(), 2);
        assert_eq!(predictions[0].text, "");
        assert_eq!(predictions[1].text, "");
    }

    #[test]
    fn a_history_write_failure_fails_only_its_case() {
        let case = case_with_context("a", "INPUT-A", &[("CTX-1", "SAID-1"), ("CTX-2", "SAID-2")]);
        let mut host = FakeHost::new(&[("INPUT-A", Behavior::Reply(reply("answer", vec![])))]);
        host.fail_inject_on_turn = Some(1);
        let predictions = replay(Arc::new(host), &[case], None, Duration::from_secs(5));
        assert_eq!(predictions.len(), 1);
        assert_eq!(predictions[0].text, "");
    }

    // ------------------------------------------------------------------
    // output
    // ------------------------------------------------------------------

    #[test]
    fn write_predictions_emits_one_json_line_per_case_in_order() {
        let path = temp_path("preds.jsonl");
        let predictions = vec![
            Prediction {
                id: "a".to_string(),
                calls: vec![CapturedCall {
                    name: "web_search".to_string(),
                    arguments: json!({"query": "q"}),
                    ok: true,
                }],
                text: "said".to_string(),
            },
            Prediction {
                id: "b".to_string(),
                calls: vec![],
                text: String::new(),
            },
        ];
        write_predictions(&path, &predictions).unwrap();
        let body = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(
            serde_json::from_str::<Value>(lines[0]).unwrap(),
            json!({
                "id": "a",
                "calls": [{"name": "web_search", "arguments": {"query": "q"}, "ok": true}],
                "text": "said"
            })
        );
        assert_eq!(
            serde_json::from_str::<Value>(lines[1]).unwrap(),
            json!({"id": "b", "calls": [], "text": ""})
        );
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn write_predictions_reports_io_errors() {
        let directory = std::env::temp_dir();
        assert!(write_predictions(&directory, &[])
            .unwrap_err()
            .starts_with(&format!("{}: ", directory.display())));
    }
}
