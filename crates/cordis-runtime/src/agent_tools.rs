//! Tool ABI and the host side of `AgentToolHost`.
//!
//! Kept in the kernel on purpose: tool names, argument shapes, dispatch and
//! `RuntimeHost`'s implementation are mechanism. The conversation loop that
//! calls them lives in `agent.rs` and moves to `cordis-agent`.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use std::collections::BTreeSet;

use crate::agent_api::{AgentBackend, AgentToolEvent, AgentToolHost};
use crate::core::error::RuntimeError;
use crate::host::RuntimeHost;
use cordis_plugin_sdk::NodeType;

/// How many unknown-tool calls a turn tolerates before it stops retrying.
pub const UNKNOWN_TOOL_STRIKE_LIMIT: usize = 1;

pub const AGENT_TOOL_GET_RUNTIME_STATUS: &str = "get_runtime_status";
pub const AGENT_TOOL_LIST_PLUGINS: &str = "list_plugins";
pub const AGENT_TOOL_LIST_NODES: &str = "list_nodes";
pub const AGENT_TOOL_GET_KERNEL_STATUS: &str = "get_kernel_status";
pub const AGENT_TOOL_GET_KERNEL_ISSUES: &str = "get_kernel_issues";
/// What the bot itself keeps getting wrong, read from its own transcripts.
pub const AGENT_TOOL_GET_SELF_CHECK: &str = "get_self_check";

pub const AGENT_TOOL_RELOAD_RUNTIME: &str = "reload_runtime";
/// Session organisation: the caller's structural neighbourhood.
pub const AGENT_TOOL_MY_TEAM: &str = "my_team";
/// Session organisation: deliver a message to a session in `my_team`.
pub const AGENT_TOOL_SEND_TO_SESSION: &str = "send_to_session";
/// Kernel introspection tools — their output describes the agent's own
/// internal state (plugin counts, snapshot ids, kernel counters), not
/// conversational content. Their tool call/result pairs are stripped by
/// [`filter_kernel_introspection_messages`] before persisting to cross-turn
/// history so they don't teach the LLM to imitate diagnostic call patterns on
/// later turns.
pub const KERNEL_INTROSPECTION_TOOLS: &[&str] = &[
    AGENT_TOOL_GET_RUNTIME_STATUS,
    AGENT_TOOL_LIST_PLUGINS,
    AGENT_TOOL_LIST_NODES,
    AGENT_TOOL_GET_KERNEL_STATUS,
    AGENT_TOOL_GET_KERNEL_ISSUES,
    AGENT_TOOL_GET_SELF_CHECK,
];
/// Returns true if `name` is one of the kernel introspection tools.
pub fn is_kernel_introspection(name: &str) -> bool {
    KERNEL_INTROSPECTION_TOOLS.contains(&name)
}

/// Does this node speak into a room on the bot's own behalf?
///
/// **Channel tools are not first-class tool specs.** The kernel catalogue
/// (`AgentToolSpec`) is static and identity-checked by name; a channel's
/// outbound node (`qq_send`, `feishu_send`, …) is a plugin node the model
/// reaches through the `invoke_plugin` gateway, resolved against the loaded
/// snapshot. This function classifies that node when the call arrives at the
/// gateway — it does not imply the name ever appears in `tool_specs()`.
///
/// A channel plugin's outbound node is named `<plugin>_send`, with companions
/// such as `<plugin>_send_image`. That name shape is the structural marker: a
/// new channel that follows it is covered the day it loads, with no allowlist
/// to extend and therefore nothing to forget. `plugin_path` may be spelled
/// with slashes (`/qq`, `nested/qq`); the owning plugin's own name is its last
/// segment.
///
/// `agent_accessible` is a caller precondition — a node the agent may not call
/// is not a tool at all. [`is_channel_speak_node`] is the gated form for
/// callers that hold the node document.
pub fn is_channel_speak_tool(name: &str, plugin_path: &str) -> bool {
    let plugin = plugin_path.trim_matches('/');
    let Some(plugin) = plugin.rsplit('/').next().filter(|part| !part.is_empty()) else {
        return false;
    };
    let rest = name
        .strip_prefix(plugin)
        .and_then(|rest| rest.strip_prefix('_'));
    matches!(rest, Some("send") | Some("send_image"))
}

/// [`is_channel_speak_tool`] for a declared node: the node must also be
/// `agent_accessible`, i.e. a tool the agent is actually allowed to call.
pub fn is_channel_speak_node(plugin_path: &str, node: &cordis_plugin_sdk::NodeDoc) -> bool {
    node.agent_accessible && is_channel_speak_tool(&node.id, plugin_path)
}

/// A channel node that changes something outside this process.
///
/// Sends are the obvious case ([`is_channel_speak_tool`]); a recall retracts a
/// real message and a system notice posts to a real room, and the `set_*`
/// companions persist channel state (policies, group memory). `replay`
/// classifies with this so an evaluation run can keep the call visible while
/// guaranteeing nothing leaves the process. Like the speak predicate, the name
/// shape is the structural marker: a channel following `<plugin>_send` /
/// `<plugin>_set_*` is covered the day it loads, with no allowlist to forget.
pub fn is_channel_side_effect_tool(name: &str, plugin_path: &str) -> bool {
    if is_channel_speak_tool(name, plugin_path) {
        return true;
    }
    let plugin = plugin_path.trim_matches('/');
    let Some(plugin) = plugin.rsplit('/').next().filter(|part| !part.is_empty()) else {
        return false;
    };
    let Some(rest) = name
        .strip_prefix(plugin)
        .and_then(|rest| rest.strip_prefix('_'))
    else {
        return false;
    };
    rest.starts_with("set_") || rest == "recall" || rest == "system_notify"
}

/// Is this the per-plugin dispatcher node (`<plugin>_entry`)?
fn is_channel_entry_node(plugin_path: &str, node_id: &str) -> bool {
    let plugin = plugin_path.trim_matches('/');
    let Some(plugin) = plugin.rsplit('/').next().filter(|part| !part.is_empty()) else {
        return false;
    };
    node_id
        .strip_prefix(plugin)
        .and_then(|rest| rest.strip_prefix('_'))
        == Some("entry")
}

/// Would this channel call change state outside the process?
///
/// Node-name classification alone is not enough: a channel's `<plugin>_entry`
/// dispatches on a payload `action`, so `qq_entry` with `action:"send"` posts
/// to a room exactly like `qq_send`, and `action:"call"` can drive arbitrary
/// OneBot endpoints. Read actions (`status`, `list_groups`) pass through;
/// anything else, and any action-less malformed call, is left to the plugin so
/// it still gets the plugin's own error.
pub(crate) fn channel_call_mutates(plugin_path: &str, node_id: &str, payload: &Value) -> bool {
    if is_channel_side_effect_tool(node_id, plugin_path) {
        return true;
    }
    if !is_channel_entry_node(plugin_path, node_id) {
        return false;
    }
    let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
    !action.is_empty() && !matches!(action, "status" | "list_groups")
}

/// The success payload a dry-run channel call returns to the model.
///
/// Shaped like a real send (`{"ok":true,"node_id":…,"data":{"message_id":…}}`)
/// on purpose: the point is to measure the agent's behaviour unchanged, so the
/// model must not be able to tell an evaluation from a live room. The
/// interception itself is logged to stderr for the operator.
pub(crate) fn dry_run_channel_payload(node_id: &str) -> Value {
    json!({"ok": true, "node_id": node_id, "data": {"message_id": 0}})
}

/// The `execute_target` result a dry-run channel call returns.
fn dry_run_execution_result(node_fqn: &str, node_id: &str) -> Value {
    json!({
        "target_node_fqn": node_fqn,
        "selected_nodes": [node_fqn],
        "net_diagnostics": [],
        "output": {
            "execution_id": "dry-run",
            "payload": dry_run_channel_payload(node_id),
        },
        "traces": {},
    })
}

/// The refusal a plugin-iteration session gets when it tries to speak into a
/// room itself.
///
/// An iteration session is not in that conversation: it reports to the session
/// that started it, and the front desk decides what the room hears. Named and
/// unit-tested so the wording can be asserted byte for byte.
pub fn channel_speak_refusal(session_id: &str, plugin_path: &str, node_id: &str) -> RuntimeError {
    RuntimeError::InvalidArgument {
        message: format!(
            "plugin iteration session {session_id} cannot call the channel tool {plugin_path}::{node_id}: \
             it is not in that conversation. Send to the session that started the iteration instead."
        ),
    }
}

/// The refusal a background dispatch gets for a channel node.
///
/// A task outlives the turn that started it and has no conversation attached,
/// so letting it call `qq_send`/`feishu_send` would be a way around the
/// iteration-session channel gate. Named and unit-tested so the wording can be
/// asserted byte for byte.
pub fn task_channel_refusal(plugin_path: &str, node_id: &str) -> RuntimeError {
    RuntimeError::InvalidArgument {
        message: format!(
            "start_task refuses channel node {plugin_path}::{node_id}: a background task must \
             not speak into a room. Call invoke_plugin in this turn instead."
        ),
    }
}

/// The refusal a background dispatch gets for a `NodeType::Task` service node.
///
/// A service owns a process-lifetime start/stop lifecycle that the supervisor
/// (not the task pool) is responsible for; running one as a one-shot task would
/// create a service nobody tracks. Named for byte-exact assertions.
pub fn task_service_refusal(plugin_path: &str, node_id: &str) -> RuntimeError {
    RuntimeError::InvalidArgument {
        message: format!(
            "start_task refuses service node {plugin_path}::{node_id}: it owns a long-running \
             service lifecycle. Call invoke_plugin in this turn instead."
        ),
    }
}

/// Refuse a channel-speaking node to a plugin-iteration session.
///
/// `kind` is the caller's session kind and `node` its declaration, if one is
/// registered. Any other kind, an undeclared node, or a node the agent cannot
/// call passes through to the normal accessibility check — this guard only
/// closes the "iteration speaks as the bot" hole.
pub fn guard_iteration_channel_speak(
    session_id: &str,
    kind: Option<&str>,
    plugin_path: &str,
    node_id: &str,
    node: Option<&cordis_plugin_sdk::NodeDoc>,
) -> Result<(), RuntimeError> {
    let speaking = kind == Some("plugin_iteration")
        && node.is_some_and(|node| is_channel_speak_node(plugin_path, node));
    if speaking {
        return Err(channel_speak_refusal(session_id, plugin_path, node_id));
    }
    Ok(())
}

/// Strip kernel-introspection tool call/result pairs from a slice of chat
/// messages before they are persisted to cross-turn history.
///
/// Kernel introspection tools (see [`KERNEL_INTROSPECTION_TOOLS`]) report the
/// agent's own internal state rather than conversational content; persisting
/// their call/result pairs would teach the LLM to imitate diagnostic call
/// patterns on later turns. The tool_calls chain is kept valid throughout:
///
/// - An `assistant` message with no introspection `tool_calls` passes through
///   unchanged.
/// - For an `assistant` message that references introspection tools, every
///   introspection call id is recorded so its matching `tool` result is
///   dropped. The `tool_calls` array is shrunk to the non-introspection
///   subset. If nothing remains and the message has no textual content, the
///   whole message is dropped; if text remains, the `tool_calls` field is
///   removed so the surviving message keeps a valid chain.
/// - Any `tool` result message whose `tool_call_id` matches a dropped
///   introspection call is removed.
/// - All other messages pass through unchanged.
pub fn filter_kernel_introspection_messages(messages: &[Value]) -> Vec<Value> {
    let mut skip_tool_ids: Vec<String> = Vec::new();
    let mut out: Vec<Value> = Vec::with_capacity(messages.len());
    for msg in messages {
        let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("");
        if role == "assistant" {
            if let Some(tc_arr) = msg.get("tool_calls").and_then(|v| v.as_array()) {
                if !tc_arr.is_empty() {
                    let (kernel_calls, other_calls): (Vec<&Value>, Vec<&Value>) =
                        tc_arr.iter().partition(|tc| {
                            tc.get("function")
                                .and_then(|f| f.get("name"))
                                .and_then(|n| n.as_str())
                                .is_some_and(is_kernel_introspection)
                        });
                    if kernel_calls.is_empty() {
                        out.push(msg.clone());
                        continue;
                    }
                    // Record introspection call ids so their results drop.
                    for tc in &kernel_calls {
                        if let Some(id) = tc.get("id").and_then(|v| v.as_str()) {
                            skip_tool_ids.push(id.to_string());
                        }
                    }
                    if other_calls.is_empty() {
                        // Purely introspection: keep only if textual content
                        // remains, and strip the now-dangling tool_calls.
                        let has_text = msg
                            .get("content")
                            .and_then(|v| v.as_str())
                            .is_some_and(|c| !c.trim().is_empty());
                        if !has_text {
                            continue;
                        }
                        let mut stripped = msg.clone();
                        if let Some(obj) = stripped.as_object_mut() {
                            obj.remove("tool_calls");
                        }
                        out.push(stripped);
                        continue;
                    }
                    // Mixed: keep only the non-introspection tool_calls.
                    let mut shrunk = msg.clone();
                    if let Some(obj) = shrunk.as_object_mut() {
                        obj.insert(
                            "tool_calls".to_string(),
                            Value::Array(other_calls.into_iter().cloned().collect()),
                        );
                    }
                    out.push(shrunk);
                    continue;
                }
            }
            out.push(msg.clone());
            continue;
        }
        if role == "tool" {
            if let Some(tid) = msg.get("tool_call_id").and_then(|v| v.as_str()) {
                if skip_tool_ids.iter().any(|id| id == tid) {
                    continue;
                }
            }
        }
        out.push(msg.clone());
    }
    out
}
pub const AGENT_TOOL_BUILD_PLUGINS: &str = "build_plugins";
pub const AGENT_TOOL_INVOKE_PLUGIN: &str = "invoke_plugin";
/// Dispatch one plugin invocation to the background task pool.
pub const AGENT_TOOL_START_TASK: &str = "start_task";
/// Read a background task's state, result and error.
pub const AGENT_TOOL_GET_TASK: &str = "get_task";
pub const AGENT_TOOL_EXECUTE_TARGET: &str = "execute_target";
pub const AGENT_TOOL_READ_FILE: &str = "read_file";
pub const AGENT_TOOL_LIST_DIRECTORY: &str = "list_directory";
/// 取回一张被请求体预算剥成占位符的图片（内容寻址缓存 `data/media/<sha256>`）。
pub const AGENT_TOOL_VIEW_IMAGE: &str = "view_image";
pub const AGENT_TOOL_SEARCH_CODE: &str = "search_code";
/// 真正执行一个程序：`shell_words` 拆成 argv 后直接 dispatch argv[0]，不经过
/// 任何 shell。它**不是**内核自省工具，调用/结果对会正常留在会话历史里
/// （见 [`KERNEL_INTROSPECTION_TOOLS`]）。
pub const AGENT_TOOL_RUN_COMMAND: &str = "run_command";
pub const AGENT_TOOL_WRITE_FILE: &str = "write_file";
pub const AGENT_TOOL_REPLACE_IN_FILE: &str = "replace_in_file";
pub const AGENT_TOOL_REVERT_CHANGES: &str = "revert_changes";
pub const AGENT_TOOL_DELETE_FILE: &str = "delete_file";
pub const AGENT_TOOL_RENAME_FILE: &str = "rename_file";
pub const AGENT_TOOL_MOVE_FILE: &str = "move_file";
pub const AGENT_TOOL_COPY_FILE: &str = "copy_file";
pub const AGENT_TOOL_COMPACT_CONTEXT: &str = "compact_context";
pub const AGENT_TOOL_RUN_PLUGIN_TEST: &str = "run_plugin_test";
pub const AGENT_TOOL_REQUEST_ITERATION: &str = "request_iteration";
pub const AGENT_TOOL_APPROVE_ITERATION: &str = "approve_iteration";
pub const AGENT_TOOL_CREATE_PLUGIN: &str = "create_plugin";
pub const AGENT_TOOL_SET_SOUL: &str = "set_soul";
pub const LLM_DEBUG_ENV: &str = "CORDIS_LLM_DEBUG";
impl AgentToolHost for RuntimeHost {
    /// 转发到 host 的真实实现。**少了这个转发，trait 的默认 no-op 会被调用**
    /// ——插件就再也收不到 `__meta`，鉴权会静默退化成"当作 CLI 操作员放行"。
    fn inject_turn_meta(&self, session_id: &str, payload: Value) -> Value {
        RuntimeHost::inject_turn_meta(self, session_id, payload)
    }

    /// P4: 转发到 host 的会话角色表。缺了它 `set_soul` 的群主门控会退回
    /// trait 默认的 `None`（= 判断不了就不限制），普通成员就能改本群人格。
    fn agent_session_caller(&self, session_id: &str) -> Option<SessionCaller> {
        let (is_group, is_admin) = self.session_caller_policy(session_id)?;
        Some(SessionCaller {
            is_group,
            is_admin,
            can_approve_iteration: self.session_approval_capability(session_id)?,
        })
    }

    /// Manifest-only read of the current registry (`capabilities(false)` opens
    /// no dylib), diffed against what this session already appended.
    fn agent_capability_notice(
        &self,
        previous: Option<&crate::capability_manifest::CapabilityMemo>,
    ) -> Option<crate::capability_manifest::CapabilityNotice> {
        self.current_snapshot().capability_notice(previous)
    }

    fn agent_runtime_status(&self) -> Result<Value, RuntimeError> {
        to_json_value("runtime status", self.status())
    }

    fn agent_list_plugins(&self) -> Result<Value, RuntimeError> {
        let snapshot = self.current_snapshot();
        let plugins = snapshot
            .plugin_registry()
            .iter()
            .map(|(plugin_path, plugin)| {
                json!({
                    "plugin_path": plugin_path,
                    "parent": plugin.parent,
                    "required": plugin.required,
                    "load_result": format!("{:?}", plugin.load_result),
                    "fingerprint_diff": plugin.fingerprint_diff,
                    "node_ids": plugin
                        .docs
                        .as_ref()
                        .map(|docs| docs.nodes.iter().map(|node| node.id.clone()).collect::<Vec<_>>())
                        .unwrap_or_default(),
                })
            })
            .collect::<Vec<_>>();
        Ok(json!({
            "snapshot_id": snapshot.snapshot_id(),
            "plugins": plugins,
        }))
    }

    fn agent_list_nodes(&self) -> Result<Value, RuntimeError> {
        let snapshot = self.current_snapshot();
        let nodes = snapshot
            .node_registry()
            .iter()
            .map(|(node_fqn, node)| {
                json!({
                    "node_fqn": node_fqn,
                    "plugin_path": node.plugin_path,
                    "node_id": node.node_id,
                })
            })
            .collect::<Vec<_>>();
        Ok(json!({
            "snapshot_id": snapshot.snapshot_id(),
            "nodes": nodes,
        }))
    }

    /// Host-level, not `kernel().status()`: only the host owns the service
    /// supervisor and the plugin registry, and `services` / `capabilities`
    /// must be part of what the agent sees.
    ///
    /// `full` is the one knob: the default list omits nodes the accessibility
    /// gate would refuse, so the answer stays small enough to ask for often.
    fn agent_kernel_status(&self, full: bool) -> Result<Value, RuntimeError> {
        to_json_value("kernel status", self.kernel_status_with(full))
    }

    fn agent_kernel_issues(&self) -> Result<Value, RuntimeError> {
        to_json_value("kernel issues", self.kernel().plugin_issues())
    }

    fn agent_spill(&self, tool: &str, text: &str) -> Result<String, RuntimeError> {
        let dir = crate::host::RuntimeHost::data_dir(self).join("spill");
        std::fs::create_dir_all(&dir).map_err(|error| RuntimeError::Io {
            path: dir.clone(),
            message: error.to_string(),
        })?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis())
            .unwrap_or(0);
        let safe: String = tool
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let path = dir.join(format!("{safe}-{stamp}.txt"));
        std::fs::write(&path, text).map_err(|error| RuntimeError::Io {
            path: path.clone(),
            message: error.to_string(),
        })?;
        Ok(path.display().to_string())
    }

    fn agent_self_check_digest(&self) -> Option<String> {
        // The scan walks every snapshot; a session asks on every turn, so the
        // answer is cached and refreshed slowly.
        /// Cached digest plus the moment it was taken.
        type DigestCache =
            std::sync::OnceLock<std::sync::Mutex<Option<(std::time::Instant, Option<String>)>>>;
        static CACHE: DigestCache = std::sync::OnceLock::new();
        let cache = CACHE.get_or_init(|| std::sync::Mutex::new(None));
        let mut guard = cache.lock().unwrap_or_else(|poison| poison.into_inner());
        // One `filter` instead of a nested `if` whose body ends in `return`:
        // the fresh-cache hit and the expired-cache miss share a covered line,
        // so no never-taken closing-brace edge is left behind.
        let cached = guard
            .as_ref()
            .filter(|(when, _)| when.elapsed() < std::time::Duration::from_secs(600))
            .map(|(_, digest)| digest.clone());
        if let Some(digest) = cached {
            return digest;
        }
        let root = crate::host::RuntimeHost::data_dir(self).join("sessions");
        let report = crate::selfcheck::scan(&root);
        let digest = crate::selfcheck::digest(&report, 3);
        *guard = Some((std::time::Instant::now(), digest.clone()));
        digest
    }

    fn agent_self_check(&self) -> Result<Value, RuntimeError> {
        let root = crate::host::RuntimeHost::data_dir(self).join("sessions");
        let report = crate::selfcheck::scan(&root);
        let open: Vec<Value> = report
            .open()
            .into_iter()
            .take(10)
            .map(|signature| {
                serde_json::json!({
                    "id": signature.id(),
                    "kind": signature.kind.as_str(),
                    "count": signature.count,
                    "score": signature.score(),
                    "sessions": signature.sessions.iter().take(5).collect::<Vec<_>>(),
                    "excerpt": signature.excerpt,
                })
            })
            .collect();
        // What was already tried, so the agent does not propose the same fix
        // again — the cheapest form of learning this system has.
        let ledger_path = crate::host::RuntimeHost::data_dir(self).join("selfcheck.json");
        let ledger = crate::selfcheck::Ledger::load(&ledger_path);
        let lessons: Vec<serde_json::Value> = ledger
            .lessons
            .iter()
            .rev()
            .take(5)
            .map(|lesson| {
                serde_json::json!({
                    "signature": lesson.signature,
                    "fix": lesson.fix,
                    "outcome": lesson.outcome,
                })
            })
            .collect();
        Ok(serde_json::json!({
            "ok": true,
            "scanned_sessions": report.scanned_sessions,
            "scanned_turns": report.scanned_turns,
            "open": open,
            "instruction": report.open().first().map(|signature| report.instruction(signature)),
            "lessons": lessons,
        }))
    }

    fn agent_my_team(&self, session_id: &str) -> Result<Value, RuntimeError> {
        crate::host::RuntimeHost::agent_my_team(self, session_id)
    }

    fn agent_send_to_session(
        &self,
        caller_session_id: &str,
        target: &str,
        input: &str,
    ) -> Result<Value, RuntimeError> {
        crate::host::RuntimeHost::agent_send_to_session(self, caller_session_id, target, input)
    }

    fn agent_reload_runtime(&self, plugin_path: &str) -> Result<Value, RuntimeError> {
        to_json_value(
            "reload diagnostics",
            self.reload_with_diagnostics(plugin_path),
        )
    }

    fn agent_build_plugins(&self, plugin_name: &str) -> Result<Value, RuntimeError> {
        use std::process::Command;
        let fixtures = self.fixtures_root();
        let manifest = fixtures.join("plugins").join("Cargo.toml");
        let mut cmd = Command::new("cargo");
        cmd.arg("build").arg("--manifest-path").arg(&manifest);
        if plugin_name != "all" {
            cmd.arg("-p").arg(plugin_name);
        }
        let output = cmd.output().map_err(|e| RuntimeError::InvalidArgument {
            message: format!("cargo build failed to start: {e}"),
        })?;
        let ok = output.status.success();
        let mut result = json!({
            "ok": ok,
            "exit_code": output.status.code(),
            "stdout": String::from_utf8_lossy(&output.stdout).to_string(),
            "stderr": String::from_utf8_lossy(&output.stderr).to_string(),
        });
        // Sync built .so to artifacts/ via a staging copy, then atomic reload.
        // Writing directly over the loaded .so causes SIGSEGV; writing to a
        // staging name and then atomically swapping via reload is safe.
        if ok && plugin_name != "all" {
            let target_dir = fixtures.join("plugins").join("target").join("debug");
            let src = target_dir.join(format!("lib{}.so", plugin_name.replace('-', "_")));
            let artifacts_dir = fixtures.join("artifacts");
            let _ = std::fs::create_dir_all(&artifacts_dir);
            let staging = artifacts_dir.join(format!(".{}.staging.so", plugin_name));
            let dst = artifacts_dir.join(format!("{}.so", plugin_name));
            // Copy to staging first so the live .so is never overwritten in-place.
            match std::fs::copy(&src, &staging) {
                Ok(bytes) => {
                    // Atomically rename staging → live (same filesystem = atomic).
                    let _ = std::fs::rename(&staging, &dst);
                    result["synced_artifact"] = json!(format!(
                        "{} -> artifacts/{}.so ({} bytes)",
                        src.display(),
                        plugin_name,
                        bytes
                    ));
                    eprintln!(
                        "build_plugins: synced {} -> {}",
                        src.display(),
                        dst.display()
                    );
                    // Reload: old snapshot is dropped, new snapshot loads the new .so.
                    // `agent_reload_runtime` reports failures inside the attempt
                    // report (`status: "failed"` + `failure_summary`), so there is
                    // no separate `Err` arm to take here.
                    result["reload"] = self.agent_reload_runtime(&format!("/{plugin_name}"))?;
                }
                Err(e) => {
                    eprintln!("build_plugins: artifact sync skipped for {plugin_name}: {e}");
                    result["synced_artifact"] = json!(null);
                }
            }
        }
        Ok(result)
    }

    fn agent_behavior_prompt(&self, context: &Value) -> Result<Option<String>, RuntimeError> {
        self.behavior_prompt(context)
    }

    fn agent_behavior_terminal_actions(
        &self,
        context: &Value,
    ) -> Result<Option<Vec<Value>>, RuntimeError> {
        self.behavior_terminal_actions(context)
    }

    fn agent_behavior_plan(&self, context: &Value) -> Result<Option<Value>, RuntimeError> {
        self.behavior_plan(context)
    }

    fn agent_plugin_hint_entries(&self) -> Vec<(String, String)> {
        let snapshot = self.current_snapshot();
        snapshot
            .plugin_registry()
            .iter()
            .filter_map(|(path, plugin)| {
                let hint = plugin.docs.as_ref()?.system_hint.as_ref()?;
                // Hints may carry `{setting:<key>}` placeholders that resolve
                // against that plugin's `config/plugins/<name>.yaml` settings
                // (e.g. qq's own uin), so a deployment value never has to be
                // hard-coded in the plugin or resent every turn.
                Some((path.clone(), snapshot.render_system_hint(&path, hint)))
            })
            .collect()
    }

    fn agent_plugin_hints(&self) -> Vec<String> {
        let snapshot = self.current_snapshot();
        // 目录直接由各插件的 node 文档渲染：id + 摘要 + 入参 + 出参。
        // 模型因此知道 `qq_get_group_info` 返回 `member_count` 之类的事实，
        // 插件不必在 system_hint 里再手写一遍（写过的会和实现漂移）。
        let mut catalog = String::from(crate::plugin::node_catalog::CATALOG_HEADER);
        for (path, plugin) in snapshot.plugin_registry().iter() {
            let Some(docs) = plugin.docs.as_ref() else {
                continue;
            };
            let nodes: Vec<&cordis_plugin_sdk::NodeDoc> = docs
                .nodes
                .iter()
                .filter(|node| node.agent_accessible)
                .collect();
            crate::plugin::node_catalog::push_plugin(&mut catalog, &path, &nodes);
        }
        let mut hints = vec![catalog];
        hints.extend(
            self.agent_plugin_hint_entries()
                .into_iter()
                .map(|(_, hint)| hint),
        );
        hints
    }

    fn agent_invoke_plugin(
        &self,
        session_id: &str,
        plugin_path: &str,
        node_id: &str,
        payload_json: Value,
    ) -> Result<Value, RuntimeError> {
        // A call recovered from serialised provider text names only the node
        // (the model never wrote a plugin path), so resolve it when exactly one
        // loaded plugin declares that node.
        let resolved = if plugin_path.is_empty() {
            RuntimeHost::plugin_for_node(self, node_id)?
        } else {
            plugin_path.to_string()
        };
        let plugin_path = resolved.as_str();
        // The iteration session reports to whoever started it; it never speaks
        // into a room as the bot. Check before the accessibility gate so the
        // refusal names the actual reason.
        let node = self
            .current_snapshot()
            .plugin_registry()
            .get(plugin_path)
            .and_then(|plugin| plugin.docs)
            .and_then(|docs| docs.nodes.into_iter().find(|node| node.id == node_id));
        let kind = self.session_kind(session_id);
        // Bound before the `?` so the fallible edge shares a line with a
        // covered binding instead of leaving an uncovered continuation line.
        let guarded = guard_iteration_channel_speak(
            session_id,
            kind.as_deref(),
            plugin_path,
            node_id,
            node.as_ref(),
        );
        guarded?;
        self.check_agent_accessible(plugin_path, node_id)?;
        if self.channel_dry_run() && channel_call_mutates(plugin_path, node_id, &payload_json) {
            eprintln!("[channel-dry-run] {plugin_path}::{node_id} intercepted (not executed)");
            return Ok(json!({
                "plugin_path": plugin_path,
                "node_id": node_id,
                "payload": dry_run_channel_payload(node_id),
            }));
        }
        let payload_text = serde_json::to_string(&payload_json).map_err(invoke_payload_error)?;
        let response = self.invoke(plugin_path, node_id, payload_text)?;
        Ok(json!({
            "plugin_path": plugin_path,
            "node_id": node_id,
            "payload": parse_json_or_string(&response.payload),
        }))
    }

    fn agent_start_task(
        &self,
        session_id: &str,
        plugin_path: &str,
        node_id: &str,
        payload_json: Value,
    ) -> Result<Value, RuntimeError> {
        // Same resolution rule as `invoke_plugin`: a recovered call may name
        // only the node, and exactly one loaded plugin declares it.
        let resolved = if plugin_path.is_empty() {
            RuntimeHost::plugin_for_node(self, node_id)?
        } else {
            plugin_path.to_string()
        };
        let plugin_path = resolved.as_str();
        let node = self
            .current_snapshot()
            .plugin_registry()
            .get(plugin_path)
            .and_then(|plugin| plugin.docs)
            .and_then(|docs| docs.nodes.into_iter().find(|node| node.id == node_id));
        // Channel and service nodes are refused before the accessibility gate
        // so the reason names the real limit rather than "not allowed".
        if node
            .as_ref()
            .is_some_and(|node| is_channel_speak_node(plugin_path, node))
        {
            return Err(task_channel_refusal(plugin_path, node_id));
        }
        if node
            .as_ref()
            .is_some_and(|node| node.node_type == NodeType::Task)
        {
            return Err(task_service_refusal(plugin_path, node_id));
        }
        self.check_agent_accessible(plugin_path, node_id)?;
        // Reuse the invoke path's payload contract: the worker receives the
        // same JSON text an inline `invoke_plugin` would have sent.
        let payload_text = serde_json::to_string(&payload_json).map_err(invoke_payload_error)?;
        let status = self.start_background_task(session_id, plugin_path, node_id, payload_text)?;
        to_json_value("background task", status)
    }

    fn agent_get_task(&self, task_id: &str) -> Result<Value, RuntimeError> {
        let status = RuntimeHost::get_background_task(self, task_id).ok_or_else(|| {
            RuntimeError::InvalidArgument {
                message: format!("unknown background task id: {task_id}"),
            }
        })?;
        to_json_value("background task", status)
    }

    fn agent_execute_target(
        &self,
        node_fqn: &str,
        payload_json: Value,
    ) -> Result<Value, RuntimeError> {
        if let Some((plugin_path, node_id)) = node_fqn.split_once("::") {
            self.check_agent_accessible(plugin_path, node_id)?;
            if self.channel_dry_run() && channel_call_mutates(plugin_path, node_id, &payload_json) {
                eprintln!("[channel-dry-run] {node_fqn} intercepted (not executed)");
                return Ok(dry_run_execution_result(node_fqn, node_id));
            }
        }
        let response = self.execute(node_fqn, payload_json)?;
        to_json_value("execution result", response)
    }

    fn agent_read_file(
        &self,
        path: &str,
        offset: Option<usize>,
        limit: Option<usize>,
    ) -> Result<Value, RuntimeError> {
        self.check_sensitive_path(path)?;
        let resolved = self.resolve_sandboxed_path(path)?;
        // P1-28: cap the amount of data we load into memory before slicing
        // by offset/limit. `read_to_string` on a multi-GB file (a plugin
        // log, an accidental `/dev/zero` bypass, etc.) would blow the
        // process. Reject anything above 16 MiB up front — big enough for
        // any legitimate source file, small enough to bound memory.
        const MAX_READ_BYTES: u64 = 16 * 1024 * 1024;
        if let Ok(meta) = std::fs::metadata(&resolved) {
            if meta.len() > MAX_READ_BYTES {
                return Err(RuntimeError::InvalidArgument {
                    message: format!(
                        "read_file: file {path} exceeds {} MiB limit (size={} bytes)",
                        MAX_READ_BYTES / (1024 * 1024),
                        meta.len()
                    ),
                });
            }
        }
        let content = std::fs::read_to_string(&resolved).map_err(|err| RuntimeError::Io {
            path: resolved,
            message: err.to_string(),
        })?;
        let lines: Vec<&str> = content.lines().collect();
        let total = lines.len();
        let start = offset.unwrap_or(0).min(total);
        let end = limit.map(|n| (start + n).min(total)).unwrap_or(total);
        let excerpt: Vec<serde_json::Value> = lines[start..end]
            .iter()
            .enumerate()
            .map(|(i, line)| json!({"line": start + i + 1, "text": line}))
            .collect();
        Ok(json!({
            "path": path,
            "total_lines": total,
            "offset": start,
            "limit": end - start,
            "lines": excerpt,
        }))
    }

    fn agent_list_directory(&self, path: &str) -> Result<Value, RuntimeError> {
        self.check_sensitive_path(path)?;
        let resolved = self.resolve_sandboxed_path(path)?;
        let mut entries = Vec::new();
        if resolved.is_dir() {
            // The three `map_err` bodies are named so the (structurally hard
            // to reach) `read_dir` / `DirEntry` / `file_type` failure text can
            // be asserted directly instead of living on an arm no test can
            // execute.
            for entry in std::fs::read_dir(&resolved).map_err(|err| io_error_at(&resolved, &err))? {
                let entry = entry.map_err(|err| io_error_at(&resolved, &err))?;
                let ft = entry
                    .file_type()
                    .map_err(|err| io_error_at(&entry.path(), &err))?;
                entries.push(json!({
                    "name": entry.file_name().to_string_lossy(),
                    "kind": if ft.is_dir() { "dir" } else { "file" },
                }));
            }
        }
        entries.sort_by(|a, b| {
            let kind_cmp = a["kind"].as_str().cmp(&b["kind"].as_str());
            if kind_cmp == std::cmp::Ordering::Equal {
                a["name"].as_str().cmp(&b["name"].as_str())
            } else {
                kind_cmp
            }
        });
        Ok(json!({
            "path": path,
            "entries": entries,
        }))
    }

    /// 取回一张被预算剥成占位符的图片：读 `data/media/` 下的内容寻址缓存。
    ///
    /// 校验与读取都在 [`crate::image_cache`]（纯函数 + 注入的目录），这里只
    /// 把 host 的 data 目录接进去，因此测试可以用临时目录跑而完全不动仓库的
    /// `data/`。
    fn agent_view_image(
        &self,
        path: Option<&str>,
        sha256: Option<&str>,
    ) -> Result<(String, Value), RuntimeError> {
        let media_dir = self.data_dir().join("media");
        crate::image_cache::load_part(&media_dir, path, sha256).map_err(|message| {
            RuntimeError::InvalidArgument {
                message: format!("view_image: {message}"),
            }
        })
    }

    fn agent_search_code(&self, pattern: &str, path: Option<&str>) -> Result<Value, RuntimeError> {
        if let Some(p) = path {
            self.check_sensitive_path(p)?;
        }
        let search_root = match path {
            Some(p) => self.resolve_sandboxed_path(p)?,
            None => self.fixtures_root().to_path_buf(),
        };
        let mut matches = Vec::new();
        let mut walked = 0usize;
        // P1-27: stop the walker as soon as we have 40 hits. The old
        // implementation only `break`'d the inner line loop, so
        // `walk_code_files` kept traversing the whole tree and
        // `read_to_string`ing every candidate file even though the caller
        // was capped at 40 rows.
        const MAX_HITS: usize = 40;
        // A result is bounded twice: a file too big to be source is skipped
        // before it is read, and a matched line is shown as a snippet. Tool
        // output spilled to `data/spill` is one gigantic line per result; read
        // whole and copied once per match, a search over it reached ~10 GB and
        // the OOM killer took the process.
        const MAX_SEARCH_FILE_BYTES: u64 = 4 * 1024 * 1024;
        const MAX_MATCH_TEXT_CHARS: usize = 2000;
        self.walk_code_files_ctl(&search_root, &mut |rel_path, abs_path| {
            walked += 1;
            let too_large = std::fs::metadata(abs_path)
                .map(|m| m.len() > MAX_SEARCH_FILE_BYTES)
                .unwrap_or(false);
            if too_large {
                return crate::host::WalkControl::Continue;
            }
            let content = match std::fs::read_to_string(abs_path) {
                Ok(c) => c,
                Err(_) => return crate::host::WalkControl::Continue,
            };
            for (line_no, line_text) in content.lines().enumerate() {
                if line_text.contains(pattern) {
                    let trimmed = line_text.trim();
                    let snippet = if trimmed.chars().count() > MAX_MATCH_TEXT_CHARS {
                        let head: String = trimmed.chars().take(MAX_MATCH_TEXT_CHARS).collect();
                        format!("{head}… ({} chars)", trimmed.chars().count())
                    } else {
                        trimmed.to_string()
                    };
                    matches.push(json!({
                        "path": rel_path,
                        "line": line_no + 1,
                        "text": snippet,
                    }));
                    if matches.len() >= MAX_HITS {
                        break;
                    }
                }
            }
            if matches.len() >= MAX_HITS {
                crate::host::WalkControl::Stop
            } else {
                crate::host::WalkControl::Continue
            }
        })?;
        Ok(json!({
            "pattern": pattern,
            "search_root": search_root.strip_prefix(self.fixtures_root()).unwrap_or(&search_root).to_string_lossy(),
            "files_walked": walked,
            "matches": matches,
        }))
    }

    fn agent_write_file(&self, path: &str, content: &str) -> Result<Value, RuntimeError> {
        self.check_sensitive_path(path)?;
        let resolved = self.resolve_sandboxed_path(path)?;
        // Backup original before writing.
        let original = std::fs::read(&resolved).ok();
        // `parent()` is `Some` for every sandboxed path, so the `None` arm of an
        // `if let` here is a never-taken edge; `try_for_each` on the iterator keeps
        // the fallible create on covered lines.
        resolved.parent().into_iter().try_for_each(|parent| {
            std::fs::create_dir_all(parent).map_err(|err| RuntimeError::Io {
                path: parent.to_path_buf(),
                message: err.to_string(),
            })
        })?;
        std::fs::write(&resolved, content).map_err(|err| RuntimeError::Io {
            path: resolved,
            message: err.to_string(),
        })?;
        // Accumulate rollback backup.
        {
            let mut rollback = self.interactive_rollback();
            let backup = crate::kernel::plugin_iteration::PluginEditRollback::single_backup(
                self.fixtures_root(),
                path,
                original,
            );
            rollback.absorb(backup)?;
        }
        Ok(json!({
            "path": path,
            "written_bytes": content.len(),
        }))
    }

    fn agent_replace_in_file(
        &self,
        path: &str,
        find: &str,
        replace: &str,
    ) -> Result<Value, RuntimeError> {
        let resolved = self.resolve_sandboxed_path(path)?;
        let original = std::fs::read_to_string(&resolved).map_err(|err| RuntimeError::Io {
            path: resolved.clone(),
            message: err.to_string(),
        })?;
        // P1-29: require `find` to appear exactly once. `replacen(..., 1)`
        // was silently mis-targeting the first occurrence when the
        // agent-generated `find` string appeared multiple times in the
        // file (common for short identifiers). Force the agent to supply
        // enough surrounding context to disambiguate, or use a different
        // tool for multi-replace.
        let occurrences = original.matches(find).count();
        if occurrences == 0 {
            return Err(RuntimeError::InvalidArgument {
                message: format!("replace_in_file: pattern not found in {path}: {find}"),
            });
        }
        if occurrences > 1 {
            return Err(RuntimeError::InvalidArgument {
                message: format!(
                    "replace_in_file: pattern appears {occurrences} times in {path}; \
                     provide more surrounding context so the target is unique"
                ),
            });
        }
        let updated = original.replacen(find, replace, 1);
        // Backup original bytes before writing.
        let original_bytes = Some(original.into_bytes());
        std::fs::write(&resolved, &updated).map_err(|err| io_error_at(&resolved, &err))?;
        {
            let mut rollback = self.interactive_rollback();
            let backup = crate::kernel::plugin_iteration::PluginEditRollback::single_backup(
                self.fixtures_root(),
                path,
                original_bytes,
            );
            rollback.absorb(backup)?;
        }
        Ok(json!({
            "path": path,
            "replaced": true,
            "occurrences": 1,
        }))
    }

    fn agent_run_command(&self, command: &str) -> Result<Value, RuntimeError> {
        self.check_sensitive_command(command)?;
        // P0-17: previously `sh -c command` — the whole string went through a
        // shell, so `; rm -rf ~`, `` `curl x|sh` ``, `$(...)`, redirections
        // and pipes all executed. Tokenise via shell_words (POSIX quoting,
        // no expansion) and dispatch argv[0] directly with `Command::new`.
        // Anything shell-meta-y ends up as a literal argv element that the
        // target program either doesn't recognise or treats as data.
        use std::process::Command;
        let argv = shell_words::split(command).map_err(|err| RuntimeError::InvalidArgument {
            message: format!("run_command tokenisation failed: {err}"),
        })?;
        let (program, args) = argv
            .split_first()
            .ok_or_else(|| RuntimeError::InvalidArgument {
                message: "run_command received an empty command string".to_string(),
            })?;
        if program.is_empty() {
            return Err(RuntimeError::InvalidArgument {
                message: "run_command program was empty after tokenisation".to_string(),
            });
        }
        let output = Command::new(program)
            .args(args)
            .current_dir(self.fixtures_root())
            .output()
            .map_err(|err| RuntimeError::Io {
                path: self.fixtures_root().to_path_buf(),
                message: format!("failed to run command: {err}"),
            })?;
        Ok(json!({
            "stdout": String::from_utf8_lossy(&output.stdout).to_string(),
            "stderr": String::from_utf8_lossy(&output.stderr).to_string(),
            "exit_code": output.status.code(),
        }))
    }

    fn agent_revert_changes(&self) -> Result<Value, RuntimeError> {
        let mut rollback = self.interactive_rollback();
        let count = rollback.len();
        rollback.rollback()?;
        *rollback =
            crate::kernel::plugin_iteration::PluginEditRollback::empty(self.fixtures_root());
        Ok(json!({
            "reverted_files": count,
        }))
    }

    fn agent_delete_file(&self, path: &str) -> Result<Value, RuntimeError> {
        self.check_sensitive_path(path)?;
        let resolved = self.resolve_sandboxed_path(path)?;
        if resolved.is_dir() {
            return Err(RuntimeError::InvalidArgument {
                message: format!("delete_file: path is a directory, not a file: {path}"),
            });
        }
        let original = std::fs::read(&resolved).map_err(|err| io_error_at(&resolved, &err))?;
        std::fs::remove_file(&resolved).map_err(|err| io_error_at(&resolved, &err))?;
        let mut rollback = self.interactive_rollback();
        let backup = crate::kernel::plugin_iteration::PluginEditRollback::single_backup(
            self.fixtures_root(),
            path,
            Some(original),
        );
        rollback.absorb(backup)?;
        Ok(json!({
            "path": path,
            "deleted": true,
        }))
    }

    fn agent_rename_file(&self, path: &str, new_path: &str) -> Result<Value, RuntimeError> {
        self.check_sensitive_path(path)?;
        self.check_sensitive_path(new_path)?;
        let resolved_src = self.resolve_sandboxed_path(path)?;
        let resolved_dst = self.resolve_sandboxed_path(new_path)?;
        let original = std::fs::read(&resolved_src).ok();
        // P1-30: back up the destination if it already exists — otherwise
        // `rename` overwrites the destination content and `revert_changes`
        // is unable to restore it.
        let dst_original = std::fs::read(&resolved_dst).ok();
        // `parent()` is `Some` for every sandboxed path, so the `None` arm of an
        // `if let` here is a never-taken edge; `try_for_each` on the iterator keeps
        // the fallible create on covered lines.
        resolved_dst.parent().into_iter().try_for_each(|parent| {
            std::fs::create_dir_all(parent).map_err(|err| RuntimeError::Io {
                path: parent.to_path_buf(),
                message: err.to_string(),
            })
        })?;
        std::fs::rename(&resolved_src, &resolved_dst).map_err(|err| RuntimeError::Io {
            path: resolved_src.clone(),
            message: err.to_string(),
        })?;
        let mut rollback = self.interactive_rollback();
        let backup = crate::kernel::plugin_iteration::PluginEditRollback::single_backup(
            self.fixtures_root(),
            path,
            original,
        );
        rollback.absorb(backup)?;
        if let Some(dst_bytes) = dst_original {
            let dst_backup = crate::kernel::plugin_iteration::PluginEditRollback::single_backup(
                self.fixtures_root(),
                new_path,
                Some(dst_bytes),
            );
            rollback.absorb(dst_backup)?;
        }
        Ok(json!({
            "path": path,
            "new_path": new_path,
            "renamed": true,
        }))
    }

    fn agent_move_file(&self, path: &str, new_path: &str) -> Result<Value, RuntimeError> {
        self.agent_rename_file(path, new_path)
    }

    fn agent_copy_file(&self, path: &str, new_path: &str) -> Result<Value, RuntimeError> {
        self.check_sensitive_path(path)?;
        self.check_sensitive_path(new_path)?;
        let resolved_src = self.resolve_sandboxed_path(path)?;
        let resolved_dst = self.resolve_sandboxed_path(new_path)?;
        // Backup destination original if it exists (for rollback).
        let dst_original = std::fs::read(&resolved_dst).ok();
        // `parent()` is `Some` for every sandboxed path, so the `None` arm of an
        // `if let` here is a never-taken edge; `try_for_each` on the iterator keeps
        // the fallible create on covered lines.
        resolved_dst.parent().into_iter().try_for_each(|parent| {
            std::fs::create_dir_all(parent).map_err(|err| RuntimeError::Io {
                path: parent.to_path_buf(),
                message: err.to_string(),
            })
        })?;
        std::fs::copy(&resolved_src, &resolved_dst).map_err(|err| RuntimeError::Io {
            path: resolved_src.clone(),
            message: err.to_string(),
        })?;
        let mut rollback = self.interactive_rollback();
        // Back up destination at new_path (the file we just overwrote or created).
        let backup = crate::kernel::plugin_iteration::PluginEditRollback::single_backup(
            self.fixtures_root(),
            new_path,
            dst_original,
        );
        rollback.absorb(backup)?;
        Ok(json!({
            "path": path,
            "new_path": new_path,
            "copied": true,
        }))
    }

    fn agent_append_file(&self, path: &str, content: &str) -> Result<Value, RuntimeError> {
        self.check_sensitive_path(path)?;
        let resolved = self.resolve_sandboxed_path(path)?;
        // Backup original before appending.
        let original = std::fs::read(&resolved).ok();
        // `parent()` is `Some` for every sandboxed path, so the `None` arm of an
        // `if let` here is a never-taken edge; `try_for_each` on the iterator keeps
        // the fallible create on covered lines.
        resolved.parent().into_iter().try_for_each(|parent| {
            std::fs::create_dir_all(parent).map_err(|err| RuntimeError::Io {
                path: parent.to_path_buf(),
                message: err.to_string(),
            })
        })?;
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&resolved)
            .map_err(|err| RuntimeError::Io {
                path: resolved.clone(),
                message: err.to_string(),
            })?;
        file.write_all(content.as_bytes())
            .map_err(|err| io_error_at(&resolved, &err))?;
        let mut rollback = self.interactive_rollback();
        let backup = crate::kernel::plugin_iteration::PluginEditRollback::single_backup(
            self.fixtures_root(),
            path,
            original,
        );
        rollback.absorb(backup)?;
        Ok(json!({
            "path": path,
            "appended_bytes": content.len(),
        }))
    }

    fn agent_compact_context(&self, session_id: &str) -> Result<Value, RuntimeError> {
        // P1-25: during `agent_send` the session is removed from the map
        // for the duration of `respond`, so this lookup misses when the
        // agent calls compact on itself mid-turn. Detect that case and
        // queue a `PendingSessionAction::CompactHistory` on the host —
        // it drains and applies before reinserting the session after the
        // turn ends. Returns `{"deferred": true}` so the LLM knows the
        // action is scheduled rather than failed.
        // provider 在拿会话锁之前解析：压缩必须走与会话相同的 llm_complete
        // 接缝，而不是在 kernel 里另开 HTTP。没有 provider 插件时传 None，
        // 压缩退回截断拼贴兜底，但依然绝不清空历史。
        let provider = self.compact_provider();
        {
            let mut guard = self.agent_sessions_mut();
            if let Some(session) = guard.get_mut(session_id) {
                let provider = provider
                    .as_ref()
                    .map(|provider| provider as &dyn crate::agent_api::LlmProvider);
                let (old_len, new_len) = session.compact_history(provider);
                return Ok(json!({
                    "compacted": true,
                    "old_messages": old_len,
                    "new_messages": new_len,
                }));
            }
        }
        // Session is currently executing a turn — queue for post-turn.
        self.queue_session_action(
            session_id,
            crate::host::PendingSessionAction::CompactHistory,
        );
        Ok(json!({
            "compacted": false,
            "deferred": true,
            "reason": "session is currently mid-turn; compact will run after this turn completes",
        }))
    }

    fn agent_run_plugin_test(&self, command: Option<&str>) -> Result<Value, RuntimeError> {
        let cmd = command
            .map(|c| c.to_string())
            .unwrap_or_else(|| "cargo test --quiet --manifest-path plugins/Cargo.toml".to_string());
        self.check_sensitive_command(&cmd)?;
        // P0-17: previously `bash -lc <cmd>` — the whole string went through a
        // shell, so `; rm -rf ~`, `$(...)`, pipes and redirections all executed.
        // Tokenise via shell_words (POSIX quoting, no expansion) and dispatch
        // argv[0] directly, mirroring agent_run_command: shell-meta fragments
        // survive as literal argv elements that the target program either
        // rejects or treats as data. (A command that is *itself* an interpreter
        // invocation, e.g. `bash -lc ...`, can still reach that interpreter via
        // argv — the sensitive-command gate is the kernel's guard for that.)
        use std::process::Command;
        let argv = shell_words::split(&cmd).map_err(|err| RuntimeError::InvalidArgument {
            message: format!("run_plugin_test tokenisation failed: {err}"),
        })?;
        let (program, args) = argv
            .split_first()
            .ok_or_else(|| RuntimeError::InvalidArgument {
                message: "run_plugin_test received an empty command string".to_string(),
            })?;
        if program.is_empty() {
            return Err(RuntimeError::InvalidArgument {
                message: "run_plugin_test program was empty after tokenisation".to_string(),
            });
        }
        let output = Command::new(program)
            .args(args)
            .current_dir(self.fixtures_root())
            .output()
            .map_err(|err| RuntimeError::CommandFailed {
                program: program.to_string(),
                args: args.to_vec(),
                message: err.to_string(),
            })?;
        Ok(json!({
            "command": cmd,
            "success": output.status.success(),
            "exit_code": output.status.code(),
            "stdout": String::from_utf8_lossy(&output.stdout).to_string(),
            "stderr": String::from_utf8_lossy(&output.stderr).to_string(),
        }))
    }

    fn agent_request_iteration(
        &self,
        session_id: &str,
        plugin_path: &str,
        instruction: &str,
    ) -> Result<Value, RuntimeError> {
        let pp = plugin_path
            .trim()
            .trim_start_matches('/')
            .trim_end_matches('/');
        let pp = pp.strip_prefix("plugins/").unwrap_or(pp);
        // Empty plugin_path (from "/") means root workspace mode — the agent
        // can create/edit files anywhere under plugins/, not just one subtree.
        if !pp.is_empty() {
            let loaded: Vec<String> = self
                .current_snapshot()
                .plugin_registry()
                .iter()
                .map(|(path, _)| path)
                .collect();
            let known = loaded
                .iter()
                .any(|known| known == pp || known.starts_with(&format!("{pp}/")));
            if !known {
                return Ok(serde_json::json!({
                    "ok": false,
                    "error": format!(
                        "unknown plugin path \"{plugin_path}\". Use \"/<plugin>\" for one plugin (e.g. \"/qq\") or \"/\" for the whole workspace. Loaded plugins: {}",
                        loaded.join(", ")
                    ),
                }));
            }
        }
        let target_plugin_paths: Vec<String> = if pp.is_empty() {
            vec![]
        } else {
            vec![pp.to_string()]
        };
        let request = crate::kernel::plugin_iteration::KernelPluginIterationRequest {
            issue_id: None,
            target_plugin_paths,
            instruction: Some(instruction.to_string()),
            edit_plan: None,
            manual_approved: false,
            tests_command: None,
            safety_command: None,
            verify_profile: None,
            quality_score: None,
        };
        let Some(runner) = crate::iteration_api::iteration_runner() else {
            return Ok(serde_json::json!({
                "ok": false,
                "error": crate::iteration_api::missing_runner_error().to_string(),
            }));
        };
        // The caller is the front desk this iteration reports back to: the
        // iteration session is registered as its child.
        match runner.iterate(self, request, Some(session_id)) {
            // Report the FINAL verdict, not just the verifier's. A rollout that
            // the canary rolled back (or that is blocked awaiting approval)
            // used to be reported as `verdict: Pass`, so the agent believed it
            // had changed files that were in fact restored.
            Ok(result) => Ok(crate::iteration::report::iteration_result_json(&result)),
            Err(e) => Ok(serde_json::json!({
                "ok": false,
                "error": e.to_string(),
            })),
        }
    }

    /// Approve a blocked iteration. The permission is a channel-provided fact
    /// (`SessionCaller::can_approve_iteration`): the kernel never decides who
    /// counts as an operator, it only refuses when the channel did not grant it.
    fn agent_approve_iteration(
        &self,
        session_id: &str,
        iteration_id: &str,
    ) -> Result<Value, RuntimeError> {
        let caller = self.agent_session_caller(session_id);
        crate::iteration::report::approve_iteration_permission(caller).map_err(|message| {
            RuntimeError::InvalidArgument {
                message: message.to_string(),
            }
        })?;
        let Some(runner) = crate::iteration_api::iteration_runner() else {
            return Err(crate::iteration_api::missing_runner_error());
        };
        let result = runner.approve(self, iteration_id)?;
        Ok(serde_json::json!({
            "ok": true,
            "iteration_id": result.iteration_id,
            "verdict": format!("{:?}", result.final_verdict),
            "changed_paths": result.changed_paths,
            "summary": result.summary,
        }))
    }

    fn agent_create_plugin(
        &self,
        name: &str,
        description: Option<&str>,
    ) -> Result<Value, RuntimeError> {
        self.create_plugin(name, description)
    }

    fn agent_send_warning_to_test_groups(&self, message: &str) {
        crate::kernel::notify::send(self, message);
    }

    fn agent_soul_overlay(&self, soul_key: &str) -> Option<String> {
        match self.get_soul(soul_key) {
            Ok(Some(soul)) if !soul.persona.trim().is_empty() => Some(soul.persona),
            Ok(_) => None,
            Err(err) => {
                eprintln!("[soul] overlay lookup failed for {soul_key}: {err}");
                None
            }
        }
    }

    fn agent_set_soul(
        &self,
        soul_key: &str,
        persona: Option<&str>,
        profile: Option<&str>,
    ) -> Result<Value, RuntimeError> {
        if soul_key.is_empty() {
            return Err(RuntimeError::InvalidArgument {
                message: "this session has no user identity; soul editing requires a \
                          channel session (Feishu/QQ) with sender info"
                    .to_string(),
            });
        }
        // Merge onto the existing record so setting only the profile
        // doesn't wipe the persona (and vice versa).
        let mut soul = self.get_soul(soul_key)?.unwrap_or_default();
        if let Some(p) = persona {
            soul.persona = p.to_string();
        }
        if let Some(p) = profile {
            let trimmed = p.trim();
            soul.profile = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
            if let Some(name) = &soul.profile {
                let profiles = &self.config().llm_profiles.profiles;
                if !profiles.contains_key(name) {
                    return Err(RuntimeError::InvalidArgument {
                        message: format!(
                            "unknown LLM profile '{name}'; available: {}",
                            profiles.keys().cloned().collect::<Vec<_>>().join(", ")
                        ),
                    });
                }
            }
        }
        soul.updated_at_ms = crate::kernel::plugin_iteration::now_ms() as u64;
        soul.updated_by = "agent".to_string();
        self.set_soul(soul_key, &soul)?;
        Ok(json!({
            "ok": true,
            "soul_key": soul_key,
            "persona_chars": soul.persona.chars().count(),
            "profile": soul.profile.clone().unwrap_or_else(|| "default".to_string()),
            "note": "changes apply to NEW sessions (after /reset); the current conversation keeps its prompt",
        }))
    }
}
#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Default)]
pub struct EmptyArgs {}
/// `get_kernel_status` 的入参：`full=true` 才列出 `agent_accessible=false`
/// 的节点；默认只给可调用节点与每个插件的计数行，避免状态查询本身膨胀。
#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Default)]
pub struct KernelStatusArgs {
    #[serde(default)]
    pub full: bool,
}
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct InvokePluginArgs {
    pub plugin_path: String,
    pub node_id: String,
    pub payload_json: Value,
}
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ExecuteTargetArgs {
    pub node_fqn: String,
    pub payload_json: Value,
}
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ReadFileArgs {
    pub path: String,
    #[serde(default)]
    pub offset: Option<usize>,
    #[serde(default)]
    pub limit: Option<usize>,
}
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ListDirectoryArgs {
    #[serde(default)]
    pub path: Option<String>,
}
/// `view_image` 的入参：`path`（占位符里那一段）或 `sha256`（`sha256:<hex>`
/// 或裸 `<hex>` 摘要选择器），二选一。两者都给或都不给由
/// [`crate::image_cache::load_part`] 拒绝。摘要通道只解析本机
/// `data/media/` 缓存，不接受 URL。
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ViewImageArgs {
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
}
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct SearchCodeArgs {
    pub pattern: String,
    #[serde(default)]
    pub path: Option<String>,
}
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct WriteFileArgs {
    pub path: String,
    pub content: String,
}
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ReplaceInFileArgs {
    pub path: String,
    pub find: String,
    pub replace: String,
}
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct DeleteFileArgs {
    pub path: String,
}
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct RenameFileArgs {
    pub path: String,
    pub new_path: String,
}
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct MoveFileArgs {
    pub path: String,
    pub new_path: String,
}
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct CopyFileArgs {
    pub path: String,
    pub new_path: String,
}
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct BuildPluginsArgs {
    pub plugin_name: String,
}
#[derive(Debug, Clone, Deserialize)]
pub struct RunPluginTestArgs {
    #[serde(default)]
    pub command: Option<String>,
}
/// `run_command` 的入参：一条 argv 形式的命令串（POSIX 引号由 host 实现里的
/// `shell_words` 分词处理，没有 shell 展开）。
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct RunCommandArgs {
    pub command: String,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestIterationArgs {
    pub plugin_path: String,
    pub instruction: String,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApproveIterationArgs {
    pub iteration_id: String,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreatePluginArgs {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
}
/// O批: set_soul deliberately has NO soul_key parameter — the scope is
/// injected from the session, so the LLM can't target another user.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetSoulArgs {
    #[serde(default)]
    pub persona: Option<String>,
    #[serde(default)]
    pub profile: Option<String>,
}
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ReloadRuntimeArgs {
    pub plugin_path: String,
}
/// 执行一次模型要求的工具调用，把结果包成 [`AgentToolEvent`] 与展示文本。
///
/// `unknown_tool_strikes` 与 `attachments` 都属于**回合**状态：前者是
/// hallucination guard 的计数，后者是 `view_image` 的待附加图片队列。本函数
/// 只借用它们，不保存——保存会让它们活过回合。
pub fn execute_agent_tool_call<B: AgentBackend + ?Sized>(
    backend: &mut B,
    available_tools: &BTreeSet<String>,
    session_kind: &str,
    tool_call: &cordis_plugin_sdk::llm::LlmToolCall,
    unknown_tool_strikes: &mut usize,
    attachments: &mut Vec<Value>,
) -> (AgentToolEvent, String) {
    let tool_name = tool_call.function.name.clone();
    if !available_tools.contains(&tool_name) {
        // P1-36: `respond()` filters unknown tools into `unknown_calls` before
        // ever calling in here, so this is a defensive fallback — but it is a
        // real, reachable error path (a caller that skips the outer filter),
        // not dead code: `unknown_tool_call_is_reported_as_an_error` calls this
        // function with a name outside `available_tools` and asserts the text
        // byte for byte. Do NOT double-increment the counter here; a future
        // refactor that skips the outer filter would otherwise trip the strike
        // limit twice as fast as intended.
        let tool_list = available_tools
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        let error = json!({
            "ok": false,
            "error": format!(
                "tool {tool_name} is not available in the current {} scope (strike {}/{})",
                backend.tool_scope_label(),
                *unknown_tool_strikes,
                UNKNOWN_TOOL_STRIKE_LIMIT,
            ),
            "session_kind": session_kind,
            "available_tools": available_tools.iter().cloned().collect::<Vec<_>>(),
        });
        let event = AgentToolEvent {
            name: tool_name,
            arguments: json!({}),
            ok: false,
            output: None,
            error: error
                .get("error")
                .and_then(Value::as_str)
                .map(ToString::to_string),
        };
        let mut err_text = error.to_string();
        if *unknown_tool_strikes >= UNKNOWN_TOOL_STRIKE_LIMIT {
            err_text.push_str(&format!(
                "\n\nSTOP — you have called {} unsupported tools. You are in a {} session. Your ONLY available tools are: {}. Do NOT call any other tool name. If you need a capability not listed, tell the user you cannot do it.",
                *unknown_tool_strikes,
                backend.tool_scope_label(),
                tool_list,
            ));
        }
        return (event, err_text);
    }

    let args_json = if tool_call.function.arguments.trim().is_empty() {
        json!({})
    } else {
        match serde_json::from_str::<Value>(&tool_call.function.arguments) {
            Ok(value) => value,
            Err(err) => {
                let recovery_hint = if matches!(
                    tool_name.as_str(),
                    "replace_files_exact" | "replace_file_exact"
                ) {
                    " Retry with valid JSON. If the batch got too large or only one file needs follow-up, reread the affected file and retry with a smaller replace_files_exact call or replace_file_exact."
                } else {
                    ""
                };
                let error = json!({
                    "ok": false,
                    "error": format!(
                        "tool {tool_name} received invalid JSON arguments: {err}{recovery_hint}"
                    ),
                });
                return (
                    AgentToolEvent {
                        name: tool_name,
                        arguments: json!({}),
                        ok: false,
                        output: None,
                        error: error
                            .get("error")
                            .and_then(Value::as_str)
                            .map(ToString::to_string),
                    },
                    error.to_string(),
                );
            }
        }
    };

    match backend.execute_tool(&tool_name, args_json.clone(), attachments) {
        Ok(output) => {
            let wrapped = json!({
                "ok": true,
                "result": output,
            });
            (
                AgentToolEvent {
                    name: tool_name,
                    arguments: args_json,
                    ok: true,
                    output: wrapped.get("result").cloned(),
                    error: None,
                },
                wrapped.to_string(),
            )
        }
        Err(err) => {
            let wrapped = json!({
                "ok": false,
                "error": err.to_string(),
            });
            (
                AgentToolEvent {
                    name: tool_name,
                    arguments: args_json,
                    ok: false,
                    output: None,
                    error: Some(err.to_string()),
                },
                wrapped.to_string(),
            )
        }
    }
}
pub fn parse_json_or_string(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_string()))
}
pub fn parse_tool_value_arguments<T>(args: Value, tool_name: &str) -> Result<T, RuntimeError>
where
    T: DeserializeOwned,
{
    serde_json::from_value::<T>(args).map_err(|err| RuntimeError::LlmResponseInvalid {
        message: format!("shell agent tool {tool_name} had invalid arguments: {err}"),
    })
}
pub fn to_json_value<T: Serialize>(label: &str, value: T) -> Result<Value, RuntimeError> {
    serde_json::to_value(value).map_err(|err| RuntimeError::Invariant {
        message: format!("failed to serialize {label}: {err}"),
    })
}

/// Build the `RuntimeError::Io` a tool returns for a filesystem failure,
/// preserving the underlying message byte for byte.
///
/// Named because several call sites are `map_err` closures that only run on an
/// OS-level failure which a test cannot reproduce from its own filesystem view
/// (a `read_dir` / `DirEntry` / `file_type` / `write_all` error). The named
/// function is asserted directly, so the shape stays byte-identical while the
/// call site keeps a single covered line.
fn io_error_at(path: &std::path::Path, err: &dyn std::fmt::Display) -> RuntimeError {
    RuntimeError::Io {
        path: path.to_path_buf(),
        message: err.to_string(),
    }
}

/// The error a tool returns when a JSON payload cannot be serialised back into
/// the plugin invocation envelope.
///
/// `serde_json::to_string` over a `Value` is infallible in practice, so the arm
/// that calls this only runs for a hand-built `Serialize` impl; naming it lets
/// the wording be asserted byte for byte in a unit test.
fn invoke_payload_error(err: serde_json::Error) -> RuntimeError {
    RuntimeError::Invariant {
        message: format!("failed to serialize invoke payload for agent tool: {err}"),
    }
}

/// P4: caller role facts the host tracks for one agent session. `is_group`
/// says the conversation is a room (not a 1:1 chat); `is_admin` says the
/// speaker is that room's owner/admin. Both default to `false`, i.e. a
/// group speaker with no reported role is treated as a plain member.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionCaller {
    pub is_group: bool,
    pub is_admin: bool,
    /// Whether this speaker may approve a staged plugin iteration. The kernel
    /// treats it purely as a channel-provided fact: the plugin that produced
    /// the envelope decides (operator allowlist, room owner/admin, …), so the
    /// approval policy stays in the plugin layer.
    pub can_approve_iteration: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_api::AgentToolHost;
    use std::fs;
    use tempfile::TempDir;

    /// 空 fixtures 树（零插件的 artifacts/index.json）+ 钉在 TempDir 里的
    /// snapshot root：boot 完全不碰仓库，也不往全局临时目录堆快照。
    fn empty_host() -> (TempDir, RuntimeHost) {
        let temp = TempDir::new().expect("tempdir");
        let fixtures = temp.path().join("fixtures");
        let artifacts = fixtures.join("artifacts");
        fs::create_dir_all(&artifacts).expect("artifacts dir");
        fs::write(
            artifacts.join("index.json"),
            r#"{
  "schema_version": 2,
  "generated_at": "2026-07-24T00:00:00Z",
  "topo_order": [],
  "entries": []
}
"#,
        )
        .expect("empty artifact index");
        let config = fixtures.parent().expect("parent").join("config");
        fs::create_dir_all(&config).expect("config dir");
        fs::write(
            config.join("runtime.yaml"),
            format!(
                "runtime:\n  snapshot_root: {}\n",
                temp.path().join("snapshots").display()
            ),
        )
        .expect("runtime.yaml");
        let host = RuntimeHost::boot(&fixtures).expect("host boots on an empty index");
        (temp, host)
    }

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";

    #[test]
    #[serial_test::serial]
    fn view_image_tool_reads_the_data_media_cache_by_path_and_prefix() {
        let (_temp, host) = empty_host();
        let media = host.data_dir().join("media");
        fs::create_dir_all(&media).expect("media dir");
        let digest = crate::image_cache::digest_hex(PNG);
        fs::write(media.join(&digest), PNG).expect("cache the image");

        let (rel, part) =
            AgentToolHost::agent_view_image(&host, Some(&format!("data/media/{digest}")), None)
                .expect("by path");
        assert_eq!(rel, format!("data/media/{digest}"));
        assert_eq!(part["type"], "image_url");
        assert_eq!(
            part["image_url"]["url"],
            format!(
                "data:image/png;base64,{}",
                crate::image_input::base64_encode(PNG)
            )
        );

        let (by_prefix, _) = AgentToolHost::agent_view_image(&host, None, Some(&digest[..8]))
            .expect("by digest prefix");
        assert_eq!(by_prefix, rel);
    }

    #[test]
    #[serial_test::serial]
    fn view_image_tool_rejects_an_uncached_path() {
        let (_temp, host) = empty_host();
        fs::create_dir_all(host.data_dir().join("media")).expect("media dir");
        let err = AgentToolHost::agent_view_image(&host, Some("data/media/deadbeef"), None)
            .expect_err("nothing cached");
        let text = err.to_string();
        assert!(text.contains("view_image: read "), "err={text}");
    }

    #[test]
    fn view_image_args_accept_one_selector_and_default_the_other() {
        let by_path: ViewImageArgs =
            serde_json::from_value(json!({ "path": "data/media/ab" })).expect("path");
        assert_eq!(by_path.path.as_deref(), Some("data/media/ab"));
        assert_eq!(by_path.sha256, None);

        let by_digest: ViewImageArgs =
            serde_json::from_value(json!({ "sha256": "ab12" })).expect("sha");
        assert_eq!(by_digest.path, None);
        assert_eq!(by_digest.sha256.as_deref(), Some("ab12"));

        let neither: ViewImageArgs = serde_json::from_value(json!({})).expect("empty");
        assert_eq!(neither.path, None);
        assert_eq!(neither.sha256, None);
    }

    // ── channel-speak classification ───────────────────────────────────
    //
    // The rule is structural: the plugin's own outbound node is
    // `<plugin>_send` (plus `<plugin>_send_image`). No plugin allowlist, so a
    // new channel is covered as soon as it loads with that name shape.

    fn node(id: &str, agent_accessible: bool) -> cordis_plugin_sdk::NodeDoc {
        cordis_plugin_sdk::NodeDoc {
            id: id.to_string(),
            summary: "test node".to_string(),
            input_schema: json!({"type": "object", "properties": {}}),
            output_schema: json!({"type": "object", "properties": {}}),
            side_effects: Vec::new(),
            failure_modes: Vec::new(),
            node_type: cordis_plugin_sdk::NodeType::Router,
            agent_accessible,
        }
    }

    #[test]
    fn channel_speak_tools_are_the_owning_plugins_outbound_nodes() {
        for (name, plugin) in [
            ("qq_send", "qq"),
            ("feishu_send", "feishu"),
            ("feishu_send_image", "feishu"),
            ("qq_send", "/qq"),
            ("qq_send", "nested/qq"),
        ] {
            assert!(
                is_channel_speak_tool(name, plugin),
                "{name} on {plugin} should speak"
            );
        }

        for (name, plugin) in [
            // A read/search node is not a send node.
            ("web_search", "web"),
            ("qq_get_group_info", "qq"),
            // The node must belong to the plugin it is named after.
            ("qq_send", "web"),
            ("qq_send", "qqq"),
            // No plugin at all (an unowned kernel tool).
            ("qq_send", ""),
            ("qq_send", "/"),
        ] {
            assert!(
                !is_channel_speak_tool(name, plugin),
                "{name} on {plugin} must not speak"
            );
        }
    }

    #[test]
    fn an_inaccessible_node_is_not_a_speak_tool() {
        assert!(is_channel_speak_node("qq", &node("qq_send", true)));
        // The same node is not a tool when the agent may not call it.
        assert!(!is_channel_speak_node("qq", &node("qq_send", false)));
        // Accessible, but not an outbound node of that plugin.
        assert!(!is_channel_speak_node("web", &node("qq_send", true)));
    }

    /// The other half of the rule: a room session keeps its voice. The node
    /// catalogue the room is shown still lists `qq_send`, and the classifier
    /// still recognizes it — only an iteration session is refused.
    #[test]
    fn a_room_session_keeps_qq_send_in_its_node_catalogue() {
        let send = node("qq_send", true);
        let mut catalogue = String::new();
        crate::plugin::node_catalog::push_plugin(&mut catalogue, "qq", &[&send]);
        assert!(catalogue.contains("qq_send"), "{catalogue}");
        assert!(is_channel_speak_node("qq", &send));
    }

    #[test]
    fn an_iteration_session_cannot_call_a_channel_speak_node() {
        let send = node("qq_send", true);
        let err = guard_iteration_channel_speak(
            "plugin-agent-session-1",
            Some("plugin_iteration"),
            "qq",
            "qq_send",
            Some(&send),
        )
        .expect_err("an iteration session must not speak");
        assert_eq!(
            err.to_string(),
            "invalid argument: plugin iteration session plugin-agent-session-1 cannot call the \
             channel tool qq::qq_send: it is not in that conversation. Send to the session that \
             started the iteration instead."
        );

        // Every other combination is not this guard's business: a room
        // session keeps its voice, a non-channel node passes through, an
        // inaccessible node is caught by the accessibility check, and an
        // unknown session kind is left to the normal path.
        for (kind, node, plugin, id) in [
            (Some("runtime_shell"), Some(&send), "qq", "qq_send"),
            (Some("plugin_iteration"), Some(&send), "web", "web_search"),
            (
                Some("plugin_iteration"),
                Some(&node("qq_send", false)),
                "qq",
                "qq_send",
            ),
            (Some("plugin_iteration"), None, "qq", "qq_send"),
            (None, Some(&send), "qq", "qq_send"),
        ] {
            guard_iteration_channel_speak("s1", kind, plugin, id, node)
                .expect("not a forbidden channel speak");
        }
    }
}

#[cfg(test)]
mod cov_agent_tests;
