//! On-demand capability manifest for a conversation.
//!
//! Every turn the model gets a list of what it can call *only when it changes*.
//! The full list is appended once, a delta on the turn after the registry
//! changed, and nothing at all while the registry is stable — the same
//! scheduling model DSH's `time-context` uses for its clock reading.
//!
//! The fingerprint is sha256 over length-prefixed `plugin → callable node ids`
//! entries, sorting a copy of each node list so declaration order alone never
//! changes it. [`CapabilityMemo`] stores both the fingerprint and the map it
//! came from, so a change can be rendered as an added/removed delta instead of
//! a fresh list. It lives in the session (see
//! `AgentSessionSnapshot::capability_memo`), never in a global: two
//! conversations with different histories must not share it.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::host::Capabilities;

/// Prefix of the first manifest a session receives.
pub const CAPABILITY_PREFIX: &str = "[capabilities]";

/// Prefix of a manifest that only reports added/removed nodes.
pub const CAPABILITY_CHANGED_PREFIX: &str = "[capabilities changed]";

/// Which kind of manifest a history message is, recognized by its prefix.
///
/// The prefix is the stable provenance marker in history: the stored messages
/// are plain `{role, content}` objects (serde does not carry a `source` field),
/// so a reader identifies an injected manifest by [`capability_notice_kind`]
/// rather than by position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityNoticeKind {
    /// The complete callable list.
    Full,
    /// Only the nodes that appeared or disappeared since the last manifest.
    Changed,
}

/// What the session remembers about the last manifest it appended.
///
/// `plugins` is the canonical `agent_accessible` map the fingerprint was
/// computed from; keeping it (and not just the hash) is what makes the next
/// change renderable as a delta.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityMemo {
    pub fingerprint: String,
    pub plugins: BTreeMap<String, Vec<String>>,
}

/// The manifest to append before one request, plus the state to remember.
///
/// `text: None` means the fingerprint moved (so the memo must be refreshed) but
/// the callable set did not — the caller appends nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityNotice {
    pub memo: CapabilityMemo,
    pub text: Option<String>,
}

/// Recognize a history message injected by this module.
///
/// Only a `user` message with a string body can be a manifest; every other
/// shape is ordinary conversation.
pub fn capability_notice_kind(message: &Value) -> Option<CapabilityNoticeKind> {
    if message.get("role").and_then(Value::as_str) != Some("user") {
        return None;
    }
    let content = message.get("content")?.as_str()?;
    if content.starts_with(CAPABILITY_CHANGED_PREFIX) {
        Some(CapabilityNoticeKind::Changed)
    } else if content.starts_with(CAPABILITY_PREFIX) {
        Some(CapabilityNoticeKind::Full)
    } else {
        None
    }
}

/// Decide what this request should say about the capability registry.
///
/// * no memo yet → the full list;
/// * fingerprint unchanged → `None`;
/// * fingerprint changed → a delta when the callable set actually moved, and
///   `Some(CapabilityNotice { text: None, .. })` when only the fingerprint did.
pub fn prepare_capability_notice(
    capabilities: &Capabilities,
    previous: Option<&CapabilityMemo>,
) -> Option<CapabilityNotice> {
    let plugins = accessible_plugins(capabilities);
    let memo = CapabilityMemo {
        fingerprint: fingerprint(&plugins),
        plugins,
    };
    let Some(previous) = previous else {
        return Some(CapabilityNotice {
            text: Some(render_full(&memo.plugins)),
            memo,
        });
    };
    if previous.fingerprint == memo.fingerprint {
        return None;
    }
    let (added, removed) = diff(&previous.plugins, &memo.plugins);
    let text = (!added.is_empty() || !removed.is_empty()).then(|| render_changed(&added, &removed));
    Some(CapabilityNotice { memo, text })
}

/// The `plugin → callable node ids` map, in the plugin's declaration order.
///
/// Only `agent_accessible` nodes are listed, and a plugin with none is dropped:
/// a manifest line with no ids would only spend tokens teaching the model that
/// a path exists but has nothing to call.
///
/// The order is the one `interfaces.json` declares (`feishu_send,
/// feishu_fetch_resource`; `fs_read, fs_list, fs_search`; `ocr_image,
/// video_frames, shrink_image`), not sorted: the manifest is a reading of the
/// plugin's own surface, and [`fingerprint`] sorts a copy so order alone never
/// produces a delta.
fn accessible_plugins(capabilities: &Capabilities) -> BTreeMap<String, Vec<String>> {
    let mut plugins = BTreeMap::new();
    for plugin in &capabilities.plugins {
        let mut seen = BTreeSet::new();
        let nodes: Vec<String> = plugin
            .nodes
            .iter()
            .filter(|node| node.agent_accessible)
            .map(|node| node.id.clone())
            .filter(|id| seen.insert(id.clone()))
            .collect();
        if !nodes.is_empty() {
            plugins.insert(plugin.path.clone(), nodes);
        }
    }
    plugins
}

/// sha256 over length-prefixed path/node ids.
///
/// Length prefixes make the encoding unambiguous (a node id may contain any
/// byte a JSON string can), and sorting a copy of each node list makes the hash
/// independent of declaration order: a plugin that only reordered its docs did
/// not change what the agent can call.
fn fingerprint(plugins: &BTreeMap<String, Vec<String>>) -> String {
    let mut hasher = Sha256::new();
    for (path, nodes) in plugins {
        let mut sorted = nodes.clone();
        sorted.sort();
        hash_field(&mut hasher, path);
        hasher.update((sorted.len() as u64).to_le_bytes());
        for node in &sorted {
            hash_field(&mut hasher, node);
        }
    }
    hex::encode(hasher.finalize())
}

fn hash_field(hasher: &mut Sha256, value: &str) {
    hasher.update((value.len() as u64).to_le_bytes());
    hasher.update(value.as_bytes());
}

/// The fixed full-list format:
/// `[capabilities] N plugins / M callable nodes, ...:` then one `path: ids` line
/// per plugin. No descriptions: they are what makes a list like this expensive.
fn render_full(plugins: &BTreeMap<String, Vec<String>>) -> String {
    let node_count: usize = plugins.values().map(Vec::len).sum();
    let mut text = format!(
        "{CAPABILITY_PREFIX} {} plugins / {} callable nodes, all reachable with invoke_plugin(plugin_path, node_id):",
        plugins.len(),
        node_count
    );
    for (path, nodes) in plugins {
        text.push('\n');
        text.push_str(path);
        text.push_str(": ");
        text.push_str(&nodes.join(", "));
    }
    text
}

/// `added` / `removed`, each entry qualified as `plugin::node`.
fn diff(
    previous: &BTreeMap<String, Vec<String>>,
    current: &BTreeMap<String, Vec<String>>,
) -> (Vec<String>, Vec<String>) {
    let empty: Vec<String> = Vec::new();
    let mut added = Vec::new();
    let mut removed = Vec::new();
    let paths: BTreeSet<&String> = previous.keys().chain(current.keys()).collect();
    for path in paths {
        let old = previous.get(path).unwrap_or(&empty);
        let new = current.get(path).unwrap_or(&empty);
        for node in new {
            if !old.contains(node) {
                added.push(format!("{path}::{node}"));
            }
        }
        for node in old {
            if !new.contains(node) {
                removed.push(format!("{path}::{node}"));
            }
        }
    }
    (added, removed)
}

/// The fixed delta format. Unchanged nodes are never mentioned.
fn render_changed(added: &[String], removed: &[String]) -> String {
    let mut parts = Vec::new();
    if !added.is_empty() {
        parts.push(format!("added: {}", added.join(", ")));
    }
    if !removed.is_empty() {
        parts.push(format!("removed: {}", removed.join(", ")));
    }
    format!("{CAPABILITY_CHANGED_PREFIX} {}", parts.join("\n"))
}

impl crate::host::RuntimeSnapshot {
    /// The manifest state for one request, read from the registered metadata
    /// (`capabilities(false)` opens no dylib).
    pub fn capability_notice(&self, previous: Option<&CapabilityMemo>) -> Option<CapabilityNotice> {
        prepare_capability_notice(&self.capabilities(false), previous)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{CapabilityCounts, CapabilityNode, PluginCapabilities};

    fn node(id: &str, accessible: bool) -> CapabilityNode {
        CapabilityNode {
            id: id.to_string(),
            agent_accessible: accessible,
            summary: format!("summary for {id}"),
        }
    }

    fn plugin(path: &str, nodes: Vec<CapabilityNode>) -> PluginCapabilities {
        PluginCapabilities {
            path: path.to_string(),
            loaded: true,
            pinned: false,
            node_count: nodes.len(),
            agent_accessible_node_count: nodes.iter().filter(|node| node.agent_accessible).count(),
            nodes,
        }
    }

    /// The real `vision` shape from the fixtures, plus a private node that must
    /// never be listed.
    fn capabilities() -> Capabilities {
        Capabilities {
            plugins: vec![
                plugin(
                    "vision",
                    vec![
                        node("ocr_image", true),
                        node("video_frames", true),
                        node("shrink_image", true),
                        node("vision_private_helper", false),
                    ],
                ),
                plugin("expr", vec![node("expr_entry", true)]),
                plugin("empty", vec![node("hidden", false)]),
            ],
            counts: CapabilityCounts {
                plugins: 3,
                nodes: 5,
                agent_accessible_nodes: 4,
            },
        }
    }

    #[test]
    fn first_notice_lists_callable_nodes_in_declaration_order_without_descriptions() {
        let notice = prepare_capability_notice(&capabilities(), None).expect("first notice");
        let text = notice.text.expect("first notice carries full text");
        assert_eq!(
            text,
            "[capabilities] 2 plugins / 4 callable nodes, all reachable with invoke_plugin(plugin_path, node_id):\n\
             expr: expr_entry\n\
             vision: ocr_image, video_frames, shrink_image"
        );
        // Descriptions are deliberately absent: they are the token sink.
        assert!(!text.contains("summary for"));
        // A private node is not callable and must not be listed.
        assert!(!text.contains("vision_private_helper"));
        // A plugin with no callable node gets no empty line.
        assert!(!text.contains("empty:"));
        assert_eq!(
            capability_notice_kind(&json_notice(&text)),
            Some(CapabilityNoticeKind::Full)
        );
        assert!(!notice.memo.fingerprint.is_empty());
    }

    fn json_notice(text: &str) -> Value {
        serde_json::json!({ "role": "user", "content": text })
    }

    #[test]
    fn the_fingerprint_ignores_declaration_order() {
        let a = prepare_capability_notice(&capabilities(), None).unwrap();
        let mut shuffled = capabilities();
        shuffled.plugins.reverse();
        for plugin in &mut shuffled.plugins {
            plugin.nodes.reverse();
        }
        let b = prepare_capability_notice(&shuffled, None).unwrap();
        assert_eq!(a.memo.fingerprint, b.memo.fingerprint);
        // Declaration order differs, the callable set does not: the session
        // stores the old memo's order and appends nothing.
        assert!(prepare_capability_notice(&shuffled, Some(&a.memo)).is_none());
    }

    #[test]
    fn an_unchanged_registry_appends_nothing() {
        let first = prepare_capability_notice(&capabilities(), None).unwrap();
        assert!(prepare_capability_notice(&capabilities(), Some(&first.memo)).is_none());
    }

    #[test]
    fn a_changed_registry_reports_only_the_delta() {
        let first = prepare_capability_notice(&capabilities(), None).unwrap();
        let mut changed = capabilities();
        // vision gains a node and loses one; expr is unchanged.
        for plugin in &mut changed.plugins {
            if plugin.path == "vision" {
                plugin.nodes.retain(|node| node.id != "shrink_image");
                plugin.nodes.push(node("video_trim", true));
            }
            if plugin.path == "expr" {
                plugin.nodes.push(node("expr_extra", true));
            }
        }
        let notice =
            prepare_capability_notice(&changed, Some(&first.memo)).expect("changed notice");
        let text = notice.text.expect("delta text");
        assert_eq!(
            text,
            "[capabilities changed] added: expr::expr_extra, vision::video_trim\n\
             removed: vision::shrink_image"
        );
        // The unchanged entry is not mentioned anywhere.
        assert!(!text.contains("expr_entry"));
        assert!(!text.contains("ocr_image"));
        assert_eq!(
            capability_notice_kind(&json_notice(&text)),
            Some(CapabilityNoticeKind::Changed)
        );
    }

    #[test]
    fn a_removed_only_change_has_no_added_line() {
        let first = prepare_capability_notice(&capabilities(), None).unwrap();
        let mut changed = capabilities();
        changed.plugins.retain(|plugin| plugin.path != "expr");
        let notice = prepare_capability_notice(&changed, Some(&first.memo)).unwrap();
        assert_eq!(
            notice.text.as_deref(),
            Some("[capabilities changed] removed: expr::expr_entry")
        );
    }

    #[test]
    fn a_different_fingerprint_with_the_same_set_appends_nothing() {
        let mut memo = prepare_capability_notice(&capabilities(), None)
            .unwrap()
            .memo;
        // The set is identical; only the remembered hash is stale. This is the
        // guard that keeps a reordered/refreshed memo from re-appending.
        memo.fingerprint = "stale".to_string();
        let notice =
            prepare_capability_notice(&capabilities(), Some(&memo)).expect("memo is refreshed");
        assert!(notice.text.is_none());
        assert_eq!(
            notice.memo,
            prepare_capability_notice(&capabilities(), None)
                .unwrap()
                .memo
        );
    }

    #[test]
    fn only_user_messages_with_a_manifest_prefix_are_recognized() {
        let changed = serde_json::json!({
            "role": "user",
            "content": "[capabilities changed] added: a::b",
        });
        assert_eq!(
            capability_notice_kind(&changed),
            Some(CapabilityNoticeKind::Changed)
        );
        assert_eq!(
            capability_notice_kind(&json_notice("[capabilities] 1 plugins")),
            Some(CapabilityNoticeKind::Full)
        );
        assert_eq!(
            capability_notice_kind(&serde_json::json!({
                "role": "assistant",
                "content": "[capabilities] not a user message",
            })),
            None
        );
        assert_eq!(
            capability_notice_kind(&serde_json::json!({"role": "user", "content": 42})),
            None
        );
        assert_eq!(
            capability_notice_kind(&serde_json::json!({"role": "user", "content": "hello"})),
            None
        );
        assert_eq!(
            capability_notice_kind(&serde_json::json!({"content": "[capabilities]"})),
            None
        );
    }
}
