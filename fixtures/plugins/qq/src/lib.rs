//! QQ adapter plugin using the NoneBot (OneBot v11) protocol.
//!
//! This plugin communicates with a OneBot-compatible QQ client
//! (e.g. go-cqhttp, NapCat, LLOneBot) via its HTTP API.
//!
//! Nodes:
//! - `qq_entry`         — original multi-action entry (configure/send/status/call/block/unblock)
//! - `qq_serve`         — starts the HTTP server (and the poller) that receives OneBot events
//! - `qq_ws_serve`      — same, over the OneBot reverse-WebSocket connection
//! - `qq_fetch_messages` — return queued incoming messages (agent polls this)
//! - `qq_send`          — send a message to a group or private chat
//! - `qq_group_requests` — list / approve / reject pending group requests
//!                          (加群申请 / 邀请入群)
//! - `qq_get_sent`      — read back what the bot itself sent to a group
//!                        (`data/qq_sent/<group>.jsonl`, written by `qq_send`)
//! - `qq_get_msg`       — read one message in full by id (the original behind a
//!                        reply segment): its text and its image URLs
//! - `qq_fetch_image_url` — download a bare QQ image link into the local
//!                        content-addressed cache (`data/media/<sha256>.<ext>`)
//!                        so `view_image` can look at it afterwards
//!
//! 存图：群消息里的图片除了交给 kernel 内联，还会同步落盘到
//! `data/media/<群号>/`（`spawn_media_archive`）。不想要就写
//! `data/qq_media_archive.json`：`{"enabled": false}`，只想存部分群就写
//! `{"groups": ["<群号>"]}`。

/// SHA-256, used by the content-addressed image cache (`qq_fetch_image_url`).
mod sha256;

use cordis_plugin_sdk::service_threads::{ServiceThreads, ThreadTicket};
use cordis_plugin_sdk::{
    export_plugin_api, json_response, node_doc, plugin_docs, AbiFingerprint, PluginRequest,
    PluginResponse,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;
// ---------------------------------------------------------------------------
// Plugin state
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct QqState {
    /// OneBot HTTP API base URL, e.g. "http://127.0.0.1:5700"
    onebot_url: Option<String>,
    /// Default target for send actions, e.g. "group:123456" or "private:789012"
    default_target: Option<String>,
    /// Groups allowed to trigger agent (grayscale whitelist)
    allow_groups: Vec<String>,
    /// Groups blocked from triggering agent (blacklist, takes priority over allow_groups)
    block_groups: Vec<String>,
    /// OneBot access token
    access_token: Option<String>,
    /// LLM API config
    llm_api_url: Option<String>,
    llm_api_key: Option<String>,
    llm_model: Option<String>,
}

static STATE: Mutex<QqState> = Mutex::new(QqState {
    onebot_url: None,
    default_target: None,
    allow_groups: Vec::new(),
    block_groups: Vec::new(),
    access_token: None,
    llm_api_url: None,
    llm_api_key: None,
    llm_model: None,
});

/// Per-group "the bot may not speak until" table (group_id → unix ms).
///
/// A group ban does not stop the agent from *trying*: OneBot answers the send
/// with a failure and the model never learns why. A **confirmed** ban is
/// recorded here so the next turn can tell the model it is muted; the entry is
/// cleared as soon as a probe reports `shut_up_timestamp == 0`.
static MUTE_UNTIL: Mutex<Vec<(i64, i64)>> = Mutex::new(Vec::new());

/// What OneBot says about the bot's ban in one group.
///
/// The old `Option<i64>` conflated "not muted" with "the probe failed", which
/// is where the fake ten-minute bans came from: a transient HTTP failure was
/// recorded as a ban. `Unknown` is explicitly not evidence of a ban.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GroupMute {
    /// `shut_up_timestamp` is 0 (or already in the past): the bot may speak.
    NotMuted,
    /// Banned until this unix-ms deadline.
    Muted(i64),
    /// OneBot could not answer. **Never** treat this as a ban.
    Unknown,
}

/// Probe results are reused for this long so a busy group does not multiply
/// `get_login_info` + `get_group_member_info` calls. The ban is re-probed
/// before every send, so 30 s is short enough to notice an early unmute
/// without hammering the local OneBot HTTP API.
const MUTE_PROBE_TTL_MS: u64 = 30_000;

/// (group_id, probed_at_ms, result). Bounded by the number of groups the bot
/// has tried to speak in; entries are overwritten in place per group.
static MUTE_PROBE_CACHE: Mutex<Vec<(i64, u64, GroupMute)>> = Mutex::new(Vec::new());

/// Mute deadline in ms from OneBot's `shut_up_timestamp` (seconds, 0 = not muted).
fn mute_deadline_ms(now_ms: u64, shut_up_seconds: i64) -> Option<i64> {
    let until = shut_up_seconds.checked_mul(1000)?;
    (until > now_ms as i64).then_some(until)
}

/// Whole minutes the model still has to wait, rounded up.
fn minutes_until(until_ms: i64, now_ms: u64) -> i64 {
    ((until_ms - now_ms as i64).max(0) + 59_999) / 60_000
}

/// Human note for the model: how long it cannot speak here.
fn mute_note(until_ms: i64, now_ms: u64) -> String {
    let minutes = minutes_until(until_ms, now_ms);
    format!("[muted: 你在本群被禁言，约 {minutes} 分钟后解禁；在解禁前不要发言]")
}

/// Recorded deadline for `group`, ignoring expired entries.
fn mute_until_for(group_id: i64) -> Option<i64> {
    let now = now_ms() as i64;
    MUTE_UNTIL
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .iter()
        .find(|(group, until)| *group == group_id && *until > now)
        .map(|(_, until)| *until)
}

fn record_mute(group_id: i64, until_ms: i64) {
    let mut table = MUTE_UNTIL
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    match table.iter_mut().find(|(group, _)| *group == group_id) {
        Some(entry) => entry.1 = until_ms,
        None => table.push((group_id, until_ms)),
    }
}

fn clear_mute(group_id: i64) {
    MUTE_UNTIL
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .retain(|(group, _)| *group != group_id);
}

/// Drop any cached probe for `group_id`, forcing the next send to re-probe.
/// Used after a send failure: the pre-send answer was evidently wrong/stale.
fn forget_mute_probe(group_id: i64) {
    MUTE_PROBE_CACHE
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .retain(|(group, _, _)| *group != group_id);
}

/// A probe result younger than [`MUTE_PROBE_TTL_MS`], if any.
fn cached_mute_probe(group_id: i64, now: u64) -> Option<GroupMute> {
    MUTE_PROBE_CACHE
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .iter()
        .find(|(group, at, _)| *group == group_id && now.saturating_sub(*at) < MUTE_PROBE_TTL_MS)
        .map(|(_, _, result)| *result)
}

fn cache_mute_probe(group_id: i64, now: u64, result: GroupMute) {
    let mut cache = MUTE_PROBE_CACHE
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    match cache.iter_mut().find(|(group, _, _)| *group == group_id) {
        Some(entry) => {
            entry.1 = now;
            entry.2 = result;
        }
        None => cache.push((group_id, now, result)),
    }
}

/// ⚠ CRITICAL — incoming message queue. Populated by handle_onebot_event,
/// drained by start_agent_poller → agent_trigger → inbox loop.
static MESSAGE_QUEUE: Mutex<VecDeque<IncomingMessage>> = Mutex::new(VecDeque::new());

/// Pending OneBot v11 group requests (加群申请 / 邀请入群). Filled by
/// handle_onebot_event, listed/answered by the `qq_group_requests` node.
/// Bounded: only the most recent [`PENDING_REQUEST_CAP`] flags survive.
static PENDING_REQUESTS: Mutex<Vec<PendingGroupRequest>> = Mutex::new(Vec::new());

/// How many pending group requests are kept (oldest evicted first).
const PENDING_REQUEST_CAP: usize = 32;

/// Server running flag.
static SERVER_RUNNING: Mutex<bool> = Mutex::new(false);

/// Generation of the HTTP accept loop. `qq_serve` is idempotent, but a dead
/// thread lying behind a `true` flag must still be restartable; bumping this
/// retires any surviving loop whose socket disappeared underneath it.
static SERVER_GENERATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

static SERVER_SHUTDOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Ticket for the HTTP accept thread. Registered with the SDK so the runtime
/// can join it before unloading `qq.so` (see `ServiceThreads`).
static EVENT_LOOP_TICKET: Mutex<Option<ThreadTicket>> = Mutex::new(None);

/// Serialises the two lifecycle tests that share the poller + server statics.
#[cfg(test)]
static LIFECYCLE_TEST_LOCK: Mutex<()> = Mutex::new(());

/// WebSocket reverse-connection server state (Napcat connects here as a WS
/// client). Kept separate from the HTTP server's SERVER_SHUTDOWN /
/// EVENT_LOOP_TICKET / SERVER_RUNNING so stopping one server never trips the
/// other's accept loop.
static WS_SERVER_SHUTDOWN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// Ticket for the WebSocket accept thread (joinable by the runtime).
static WS_SERVER_TICKET: Mutex<Option<ThreadTicket>> = Mutex::new(None);
/// WebSocket server running flag — makes repeated qq_ws_serve start idempotent.
static WS_SERVER_RUNNING: Mutex<bool> = Mutex::new(false);
/// Generation of the WebSocket accept loop (see `SERVER_GENERATION`).
static WS_SERVER_GENERATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Stored agent session ID for message routing.
static AGENT_SESSION_ID: Mutex<Option<String>> = Mutex::new(None);

/// Dedup: recently processed message IDs (prevents double-processing from zombie pollers / duplicate events).
/// P1-38: bounded FIFO dedup for message ids.  Was `HashSet<String>` whose
/// iteration order is unspecified — "drain the oldest" was actually
/// "drain 100 arbitrary entries", so the true-oldest ids could linger
/// while recent ids got dropped. `VecDeque` gives us proper FIFO
/// eviction; contains() is O(n) but n is capped at 200.
static RECENT_MESSAGE_IDS: std::sync::LazyLock<Mutex<VecDeque<String>>> =
    std::sync::LazyLock::new(|| Mutex::new(VecDeque::new()));

/// P1-39: counter for silently-dropped messages when MESSAGE_QUEUE is
/// full. Read + reset by qq_fetch_messages so the agent can see how
/// many events it missed since the last poll.
static MESSAGE_QUEUE_DROPPED: AtomicU64 = AtomicU64::new(0);

/// Guards against spawning more than one agent poller thread. Both
/// qq_serve and qq_ws_serve start the poller; without this guard a
/// process running both servers (or a repeated start) would spawn
/// duplicate pollers all draining the same MESSAGE_QUEUE.
static POLLER_STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Signalled by `stop_agent_poller`; the poller wakes from its (sliced) sleep
/// and exits. Without this the thread outlives its dylib: a `reload /qq`
/// unloads qq.so and the poller's next wake-up executes unmapped code
/// (SIGSEGV, observed 2026-10-27).
static POLLER_SHUTDOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Ticket of the running poller thread, so `stop` — and the runtime before it
/// unloads this dylib — can join it instead of leaving it to race with the
/// unload.
static POLLER_TICKET: std::sync::OnceLock<Mutex<Option<ThreadTicket>>> =
    std::sync::OnceLock::new();

// ---------------------------------------------------------------------------
// Data types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct IncomingMessage {
    /// "group" | "private"
    message_type: String,
    /// QQ group_id or user_id
    sender_id: String,
    /// Sender nickname or user_id
    user_id: String,
    /// Message text
    message: String,
    /// OneBot message_id for quoting/reply; None for message events missing it
    #[serde(skip_serializing_if = "Option::is_none")]
    message_id: Option<i64>,
    /// Quoted message_id if this message is a reply to another message
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_to_msg_id: Option<i64>,
    /// Sanitized display name for the speaker: group card first, nickname as
    /// fallback. Sanitized before it can reach model-visible text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sender_name: Option<String>,
    /// OneBot group role (owner/admin/member). Carried through for the runtime,
    /// which gates group-persona changes on it; qq itself does not consume it.
    /// `None` = the event carried no role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sender_role: Option<String>,
    /// When the channel says this message was sent, unix ms.
    #[serde(skip_serializing_if = "Option::is_none")]
    sent_at_ms: Option<i64>,
    /// Raw OneBot event for debugging
    #[serde(skip_serializing_if = "Option::is_none")]
    raw_event: Option<Value>,
}

#[derive(Debug, Deserialize, Serialize)]
struct OneBotEvent {
    #[serde(default)]
    post_type: String,

    // message events
    #[serde(default)]
    message_type: String,
    #[serde(default)]
    message: Value, // can be string or array
    #[serde(default)]
    message_id: Option<Value>, // number or string
    #[serde(default)]
    user_id: Value, // number or string
    #[serde(default)]
    group_id: Option<Value>,
    #[serde(default)]
    sender: Option<OneBotSender>,
    #[serde(default)]
    raw_message: Option<String>,
    /// OneBot v11 event time, unix seconds. The model needs to know *when* a
    /// message was sent: without it, a two-hundred-message history is a flat
    /// wall and "你呢" can be attached to something said hours ago.
    #[serde(default)]
    time: Option<i64>,

    // request events (post_type == "request")
    /// `group` (加群申请 / 邀请入群) or `friend`.
    #[serde(default)]
    request_type: Option<String>,
    /// `add` (someone asks to join) or `invite` (the bot is invited in).
    #[serde(default)]
    sub_type: Option<String>,
    /// Opaque handle `set_group_add_request` needs to answer the request.
    #[serde(default)]
    flag: Option<String>,
    /// Requester's note (验证消息 / 邀请附言).
    #[serde(default)]
    comment: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
struct OneBotSender {
    #[serde(default)]
    nickname: Option<String>,
    /// Group card (群名片) — preferred display name in group chats.
    #[serde(default)]
    card: Option<String>,
    /// Group role (owner/admin/member) — carried through, not consumed here.
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    user_id: Option<Value>,
}

/// One pending OneBot v11 **group** request: someone asking to join a group,
/// or an invitation for the bot to join one. Kept in [`PENDING_REQUESTS`] until
/// the agent answers it through the `qq_group_requests` node.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingGroupRequest {
    /// OneBot `flag` — the handle `set_group_add_request` needs.
    flag: String,
    /// `add` | `invite` (kept verbatim from the event; may be empty).
    sub_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    group_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user_id: Option<i64>,
    /// Sanitized requester note.
    #[serde(skip_serializing_if = "Option::is_none")]
    comment: Option<String>,
    /// When the event arrived, unix ms.
    time_ms: u64,
}

// ---------------------------------------------------------------------------
// Request / Response types (legacy qq_entry)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct QqRequest {
    action: String,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    payload: Option<Value>,
}

#[derive(Debug, Serialize)]
struct QqResponse {
    ok: bool,
    action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
}

// ---------------------------------------------------------------------------
// Request / Response (new nodes)
// ---------------------------------------------------------------------------

/// reply_to arrives as i64 from legacy callers and as a string from the
/// runtime inbox (envelope reply_to is stringly-typed). Accept both;
/// unparseable strings degrade to None (send without quote) rather than
/// failing the whole request.
fn de_reply_to<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    let v = Option::<Value>::deserialize(d)?;
    Ok(match v {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    })
}

#[derive(Debug, Deserialize)]
struct NodeRequest {
    node_id: String,
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    target: Option<String>,
    /// Reply-policy text as a top-level field (WS-4). Accepted in addition to
    /// `payload.policy` so `qq_set_reply_policy` works both through the
    /// kernel's payload convention and via a direct top-level invoke.
    #[serde(default)]
    policy: Option<String>,
    /// Explicit data directory as a top-level field (alternative to
    /// `payload.data_dir`), same dual-accept rationale as `policy`.
    #[serde(default)]
    data_dir: Option<String>,
    /// Which group a policy/memory call applies to (`"<gid>"`); empty = the
    /// shared default entry.
    #[serde(default)]
    group: Option<String>,
    /// Reply-policy switch as a top-level field (same dual-accept rationale as
    /// `mode`). Booleans and the strings `"true"`/`"false"` are both accepted.
    #[serde(default)]
    enabled: Option<Value>,
    /// Legacy policy mode: `quiet` | `balanced` | `chatty` | `one_on_one`.
    /// Read-only compatibility — it maps to `enabled`; new writes use `enabled`.
    #[serde(default)]
    mode: Option<String>,
    /// Free-text per-group memory (agent-authored).
    #[serde(default)]
    memory: Option<String>,
    #[serde(default)]
    message: Option<String>,
    /// Accepts both i64 (legacy direct invoke) and string (runtime inbox
    /// reply routing serialises envelope reply_to as a string).
    #[serde(default, deserialize_with = "de_reply_to")]
    reply_to: Option<i64>,
    #[serde(default)]
    payload: Option<Value>,
    #[serde(default)]
    agent_session_id: Option<String>,
    /// `qq_group_requests`: the OneBot request flag to approve / reject.
    #[serde(default)]
    flag: Option<String>,
    /// `qq_group_requests reject`: optional refusal note.
    #[serde(default)]
    reason: Option<String>,
    /// `qq_get_sent`: how many of the most recent sends to return (default 50,
    /// capped at 500). Accepted as a number or a numeric string.
    #[serde(default)]
    limit: Option<Value>,
    /// `qq_recall`: the message to delete, accepted at the top level (number or
    /// string) as well as in `payload.message_id` — a direct invoke often
    /// carries the bare id there.
    #[serde(default)]
    message_id: Option<Value>,
    /// `qq_count_messages`: range start (inclusive) — unix ms, or a UTC date
    /// string (`YYYY-MM-DD` / `YYYY-MM-DD HH:MM:SS`). Accepted at the top level
    /// as well as in `payload.since` (same dual-accept as `enabled` / `group`).
    #[serde(default)]
    since: Option<Value>,
    /// `qq_count_messages`: range end (inclusive), same forms as `since`.
    #[serde(default)]
    until: Option<Value>,
}

#[derive(Debug, Serialize)]
struct NodeResponse {
    ok: bool,
    node_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    messages: Option<Vec<IncomingMessage>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

// ---------------------------------------------------------------------------
// OneBot v11 HTTP API helpers (legacy — unchanged)
// ---------------------------------------------------------------------------

fn onebot_call(
    base_url: &str,
    endpoint: &str,
    params: &Value,
    token: Option<&str>,
) -> Result<Value, String> {
    let url = format!("{}/{}", base_url.trim_end_matches('/'), endpoint);
    let body = serde_json::to_string(params).map_err(|e| format!("json encode: {e}"))?;

    let mut req = ureq::post(&url).set("Content-Type", "application/json");
    if let Some(t) = token {
        req = req.set("Authorization", &format!("Bearer {t}"));
    }
    let resp = req
        .send_string(&body)
        .map_err(|e| format!("HTTP POST {url}: {e}"))?;

    let status = resp.status();
    let text = resp
        .into_string()
        .map_err(|e| format!("read response body: {e}"))?;

    let parsed: Value =
        serde_json::from_str(&text).map_err(|e| format!("json decode (status {status}): {e}"))?;

    let api_status = parsed
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    if api_status == "failed" {
        let retcode = parsed.get("retcode").and_then(|v| v.as_i64()).unwrap_or(-1);
        let wording = parsed
            .get("wording")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown error");
        return Err(format!("OneBot API error (retcode={retcode}): {wording}"));
    }
    Ok(parsed)
}

fn onebot_send_private_msg(
    base_url: &str,
    user_id: i64,
    message: &str,
    reply_to: Option<i64>,
    token: Option<&str>,
) -> Result<Value, String> {
    let full_message = build_reply_message(message, reply_to);
    let params = json!({ "user_id": user_id, "message": full_message });
    onebot_call(base_url, "send_private_msg", &params, token)
}

fn onebot_send_group_msg(
    base_url: &str,
    group_id: i64,
    message: &str,
    reply_to: Option<i64>,
    token: Option<&str>,
) -> Result<Value, String> {
    let full_message = build_reply_message(message, reply_to);
    let params = json!({ "group_id": group_id, "message": full_message });
    match onebot_call(base_url, "send_group_msg", &params, token) {
        Ok(value) => {
            clear_mute(group_id);
            Ok(value)
        }
        Err(err) => {
            // The pre-send probe said the bot was not muted, but the send just
            // failed: drop that cached answer so the next attempt re-probes
            // instead of trusting a stale NotMuted/Unknown for another 30 s.
            forget_mute_probe(group_id);
            Err(err)
        }
    }
}

/// Ask OneBot whether the bot is banned in `group_id` (cached for
/// [`MUTE_PROBE_TTL_MS`]).
fn probe_group_mute(base_url: &str, group_id: i64, token: Option<&str>) -> GroupMute {
    probe_group_mute_at(base_url, group_id, token, now_ms())
}

/// [`probe_group_mute`] with the clock injected, so the cache TTL is testable.
fn probe_group_mute_at(
    base_url: &str,
    group_id: i64,
    token: Option<&str>,
    now: u64,
) -> GroupMute {
    if let Some(cached) = cached_mute_probe(group_id, now) {
        return cached;
    }
    let result = probe_group_mute_live(base_url, group_id, token, now);
    cache_mute_probe(group_id, now, result);
    result
}

/// One uncached round-trip: login → the bot's own member record.
fn probe_group_mute_live(
    base_url: &str,
    group_id: i64,
    token: Option<&str>,
    now: u64,
) -> GroupMute {
    let login = onebot_call(base_url, "get_login_info", &json!({}), token).ok();
    let member = login.as_ref().and_then(onebot_user_id).and_then(|bot_uin| {
        let params = json!({ "group_id": group_id, "user_id": bot_uin });
        onebot_call(base_url, "get_group_member_info", &params, token).ok()
    });
    match member.as_ref().and_then(onebot_shut_up) {
        Some(shut_up) => {
            mute_deadline_ms(now, shut_up).map_or(GroupMute::NotMuted, GroupMute::Muted)
        }
        None => GroupMute::Unknown,
    }
}

fn onebot_user_id(value: &Value) -> Option<i64> {
    value
        .get("data")
        .and_then(|data| data.get("user_id"))
        .and_then(Value::as_i64)
}

fn onebot_shut_up(value: &Value) -> Option<i64> {
    value
        .get("data")
        .and_then(|data| data.get("shut_up_timestamp"))
        .and_then(Value::as_i64)
}

/// Prepend a OneBot reply segment when reply_to is Some.
///
/// Everything else passes through verbatim: `qq_send` accepts OneBot CQ codes
/// The `url=` or `file=` value of a CQ payload, in that order.
///
/// Video, audio and file segments used to be flattened to the bare word
/// `[video]` / `[audio]` / `[file]`, which threw away the only handle anything
/// downstream could use to fetch the media.
fn media_source(cq_data: &str) -> Option<&str> {
    let value = |key: &str| {
        cq_data
            .split(',')
            .find(|kv| kv.starts_with(key))
            .and_then(|kv| kv.strip_prefix(key))
            .filter(|value| !value.is_empty())
    };
    value("url=").or_else(|| value("file="))
}

/// (`[CQ:at,qq=…]`, `[CQ:image,file=…]`) directly, so the plugin needs no
/// second marker syntax to translate. Verified live on 2026-10-28: a raw
/// `[CQ:image,file=…]` rendered as a picture in the QQ client.
fn build_reply_message(message: &str, reply_to: Option<i64>) -> String {
    match reply_to {
        Some(mid) => format!("[CQ:reply,id={}]{}", mid, message),
        None => message.to_string(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    Group,
    Private,
}

pub fn parse_target(raw: &str) -> Result<(TargetKind, i64), String> {
    let (kind_str, id_str) = raw.split_once(':').ok_or_else(|| {
        format!("invalid target '{raw}': expected 'group:<id>' or 'private:<id>'")
    })?;
    let id: i64 = id_str
        .trim()
        .parse()
        .map_err(|e| format!("invalid target id '{id_str}': {e}"))?;
    let kind = match kind_str.trim().to_lowercase().as_str() {
        "group" | "g" => TargetKind::Group,
        "private" | "priv" | "p" | "user" | "u" => TargetKind::Private,
        other => {
            return Err(format!(
                "unknown target kind '{other}'; use 'group' or 'private'"
            ))
        }
    };
    Ok((kind, id))
}

// ---------------------------------------------------------------------------
// Legacy qq_entry handlers
// ---------------------------------------------------------------------------

fn handle_legacy(req: QqRequest) -> Result<QqResponse, String> {
    match req.action.as_str() {
        "configure" => handle_configure(req),
        "send" => handle_send(req),
        "status" => handle_status(),
        "call" => handle_call(req),
        "block" => handle_block(req),
        "unblock" => handle_unblock(req),
        "allow_group" => handle_allow_group(req),
        "disallow_group" => handle_disallow_group(req),
        "list_groups" => handle_list_groups(),
        other => Err(format!("unsupported action: {other}")),
    }
}

fn handle_configure(req: QqRequest) -> Result<QqResponse, String> {
    let mut state = STATE.lock().map_err(|e| format!("lock: {e}"))?;
    if let Some(url) = req.url {
        state.onebot_url = Some(url);
    }
    if let Some(target) = req.target {
        parse_target(&target)?;
        state.default_target = Some(target);
    }
    // Parse allow_groups from payload.
    if let Some(ref payload) = req.payload {
        if let Some(arr) = payload.get("allow_groups").and_then(|v| v.as_array()) {
            state.allow_groups = arr
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect();
        }
        if let Some(arr) = payload.get("block_groups").and_then(|v| v.as_array()) {
            state.block_groups = arr
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect();
        }
    }
    Ok(QqResponse {
        ok: true,
        action: "configure".to_string(),
        message: Some(format!(
            "url={} target={} allow={:?} block={:?}",
            state.onebot_url.as_deref().unwrap_or("(unchanged)"),
            state.default_target.as_deref().unwrap_or("(unchanged)"),
            state.allow_groups,
            state.block_groups,
        )),
        data: None,
    })
}

fn handle_block(req: QqRequest) -> Result<QqResponse, String> {
    let target = req
        .target
        .as_deref()
        .ok_or("block requires 'target' field (group:<id>)")?;
    let (_kind, id) = parse_target(target)?;
    let gid = id.to_string();
    let mut state = STATE.lock().map_err(|e| format!("lock: {e}"))?;
    if !state.block_groups.contains(&gid) {
        state.block_groups.push(gid.clone());
    }
    // Persist to runtime config.
    if let Some(mut config) = load_runtime_config() {
        config["block_groups"] = json!(state.block_groups);
        save_runtime_config(&config);
    }
    Ok(QqResponse {
        ok: true,
        action: "block".to_string(),
        message: Some(format!(
            "group {} blocked. block_groups={:?}",
            gid, state.block_groups
        )),
        data: None,
    })
}

fn handle_unblock(req: QqRequest) -> Result<QqResponse, String> {
    let target = req
        .target
        .as_deref()
        .ok_or("unblock requires 'target' field (group:<id>)")?;
    let (_kind, id) = parse_target(target)?;
    let gid = id.to_string();
    let mut state = STATE.lock().map_err(|e| format!("lock: {e}"))?;
    state.block_groups.retain(|g| g != &gid);
    // Persist to runtime config.
    if let Some(mut config) = load_runtime_config() {
        config["block_groups"] = json!(state.block_groups);
        save_runtime_config(&config);
    }
    Ok(QqResponse {
        ok: true,
        action: "unblock".to_string(),
        message: Some(format!(
            "group {} unblocked. block_groups={:?}",
            gid, state.block_groups
        )),
        data: None,
    })
}

fn handle_allow_group(req: QqRequest) -> Result<QqResponse, String> {
    let target = req
        .target
        .as_deref()
        .ok_or("allow_group requires 'target' field (group:<id>)")?;
    let (_kind, id) = parse_target(target)?;
    let gid = id.to_string();
    let mut state = STATE.lock().map_err(|e| format!("lock: {e}"))?;
    if !state.allow_groups.contains(&gid) {
        state.allow_groups.push(gid.clone());
    }
    Ok(QqResponse {
        ok: true,
        action: "allow_group".to_string(),
        message: Some(format!(
            "group {} added to allow list. allow_groups={:?}",
            gid, state.allow_groups
        )),
        data: None,
    })
}

fn handle_disallow_group(req: QqRequest) -> Result<QqResponse, String> {
    let target = req
        .target
        .as_deref()
        .ok_or("disallow_group requires 'target' field (group:<id>)")?;
    let (_kind, id) = parse_target(target)?;
    let gid = id.to_string();
    let mut state = STATE.lock().map_err(|e| format!("lock: {e}"))?;
    state.allow_groups.retain(|g| g != &gid);
    Ok(QqResponse {
        ok: true,
        action: "disallow_group".to_string(),
        message: Some(format!(
            "group {} removed from allow list. allow_groups={:?}",
            gid, state.allow_groups
        )),
        data: None,
    })
}

fn handle_list_groups() -> Result<QqResponse, String> {
    let state = STATE.lock().map_err(|e| format!("lock: {e}"))?;
    Ok(QqResponse {
        ok: true,
        action: "list_groups".to_string(),
        message: Some(format!(
            "allow_groups={:?} block_groups={:?}",
            state.allow_groups, state.block_groups,
        )),
        data: None,
    })
}

fn handle_send(req: QqRequest) -> Result<QqResponse, String> {
    let message = req.message.as_deref().unwrap_or("").trim().to_string();
    if message.is_empty() {
        return Err("message is empty".to_string());
    }
    let (kind, id) = {
        let state = STATE.lock().map_err(|e| format!("lock: {e}"))?;
        let target_str = req
            .target
            .as_deref()
            .or(state.default_target.as_deref())
            .ok_or("no target configured; use 'configure' first or provide a 'target' field")?;
        parse_target(target_str)?
    };
    let base_url = {
        let state = STATE.lock().map_err(|e| format!("lock: {e}"))?;
        state
            .onebot_url
            .clone()
            .ok_or("no OneBot URL configured; use 'configure' first")?
    };
    let data = match kind {
        TargetKind::Group => onebot_send_group_msg(&base_url, id, &message, None, None)?,
        TargetKind::Private => onebot_send_private_msg(&base_url, id, &message, None, None)?,
    };
    let msg_id = data
        .get("data")
        .and_then(|d| d.get("message_id"))
        .and_then(|v| v.as_i64());
    Ok(QqResponse {
        ok: true,
        action: "send".to_string(),
        message: msg_id.map(|mid| format!("message_id={mid}")),
        data: Some(data),
    })
}

fn handle_status() -> Result<QqResponse, String> {
    let state = STATE.lock().map_err(|e| format!("lock: {e}"))?;
    let connected = if let Some(ref url) = state.onebot_url {
        onebot_call(url, "get_status", &json!({}), None).is_ok()
    } else {
        false
    };
    Ok(QqResponse {
        ok: true,
        action: "status".to_string(),
        message: Some(format!(
            "url={} target={} connected={connected}",
            state.onebot_url.as_deref().unwrap_or("(not set)"),
            state.default_target.as_deref().unwrap_or("(not set)")
        )),
        data: None,
    })
}

fn handle_call(req: QqRequest) -> Result<QqResponse, String> {
    let payload = req.payload.ok_or("missing 'payload' for call action")?;
    let endpoint = payload
        .get("endpoint")
        .and_then(|v| v.as_str())
        .ok_or("payload must contain 'endpoint' string")?;
    // The model writes `body`; older callers wrote `params`. Accept both.
    let params = payload
        .get("params")
        .or_else(|| payload.get("body"))
        .cloned()
        .unwrap_or(json!({}));
    // The token is required as soon as the OneBot server has one configured:
    // forwarding without it made every `call` action fail with
    // "token verify failed", so the tool looked broken for no visible reason.
    let (base_url, token) = {
        let state = STATE.lock().map_err(|e| format!("lock: {e}"))?;
        let base_url = state
            .onebot_url
            .clone()
            .ok_or("no OneBot URL configured; use 'configure' first")?;
        // Fall back to the file the serve payload was written from: a process
        // that started before this code ran has no token in memory.
        let token = state.access_token.clone().or_else(|| {
            load_runtime_config()?
                .get("access_token")
                .and_then(|value| value.as_str())
                .map(str::to_string)
        });
        (base_url, token)
    };
    let data = onebot_call(&base_url, endpoint, &params, token.as_deref())?;
    Ok(QqResponse {
        ok: true,
        action: "call".to_string(),
        message: None,
        data: Some(data),
    })
}

// ---------------------------------------------------------------------------
// HTTP Server — receives OneBot event POSTs
// ---------------------------------------------------------------------------

fn stop_qq_serve() {
    SERVER_SHUTDOWN.store(true, Ordering::SeqCst);
    if let Ok(mut guard) = EVENT_LOOP_TICKET.lock() {
        if let Some(ticket) = guard.take() {
            ticket.join();
        }
    }
    SERVER_SHUTDOWN.store(false, Ordering::SeqCst);
}

/// Whether the HTTP accept thread is still running.
///
/// A poisoned lock is treated as dead: a service that cannot prove liveness
/// must be restarted rather than reported healthy.
fn http_thread_alive() -> bool {
    EVENT_LOOP_TICKET
        .lock()
        .map(|guard| {
            guard
                .as_ref()
                .is_some_and(|ticket| !ticket.is_finished())
        })
        .unwrap_or(false)
}

/// One parsed HTTP/1.1 request from the OneBot webhook.
///
/// The server is hand-rolled instead of `tiny_http::Server`: tiny_http starts
/// its own unnamed accept thread *and* a pool of connection threads. Neither is
/// visible to `ServiceThreads`, so `_cordis_live_service_threads() == 0` would
/// be false evidence and `dlclose` would unmap code a hidden thread is still
/// running — the reload SIGSEGV class. This loop runs entirely on the
/// contracted `qq.http` thread, so joining that thread really does mean "no
/// code from this image is executing".
#[derive(Debug)]
struct HttpRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpRequest {
    /// Header lookup is case-insensitive (`X-Signature` / `x-signature`).
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// Read one request. Headers are capped at 64 KiB and bodies at 16 MiB so a
/// hostile client cannot grow the plugin's heap without bound.
fn read_http_request(stream: &mut std::net::TcpStream) -> Result<HttpRequest, String> {
    use std::io::Read;
    const MAX_HEAD_BYTES: usize = 64 * 1024;
    const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position;
        }
        if buffer.len() > MAX_HEAD_BYTES {
            return Err("request headers too large".to_string());
        }
        let read = stream
            .read(&mut chunk)
            .map_err(|e| format!("read headers: {e}"))?;
        if read == 0 {
            return Err("connection closed before request headers".to_string());
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| "missing request line".to_string())?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| "missing method".to_string())?
        .to_string();
    let path = parts
        .next()
        .ok_or_else(|| "missing path".to_string())?
        .to_string();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim().to_string();
        if name == "content-length" {
            content_length = value
                .parse()
                .map_err(|_| format!("bad content-length: {value}"))?;
        }
        headers.push((name, value));
    }
    if content_length > MAX_BODY_BYTES {
        return Err(format!("request body too large: {content_length} bytes"));
    }
    let mut body = buffer[head_end + 4..].to_vec();
    while body.len() < content_length {
        let read = stream
            .read(&mut chunk)
            .map_err(|e| format!("read body: {e}"))?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);
    Ok(HttpRequest {
        method,
        path,
        headers,
        body,
    })
}

fn write_http_response(
    stream: &mut std::net::TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &str,
) {
    use std::io::Write;
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

/// P0-23: OneBot v11 signs the request body with HMAC-SHA1 keyed by
/// `access_token`, passed in `X-Signature: sha1=<hex>`. If a token is
/// configured we MUST verify — otherwise anyone who can reach the port could
/// push arbitrary "user messages" into the agent. No token = dev setup: accept
/// and warn (production must set access_token).
fn webhook_signature_ok(expected_token: Option<&str>, signature: Option<&str>, body: &[u8]) -> bool {
    expected_token.is_none_or(|token| {
        signature.is_some_and(|value| verify_onebot_signature(token, body, value))
    })
}

fn handle_http_request(stream: &mut std::net::TcpStream) {
    let request = match read_http_request(stream) {
        Ok(request) => request,
        Err(error) => {
            eprintln!("[qq] http request error: {error}");
            write_http_response(stream, 400, "Bad Request", "text/plain", "bad request");
            return;
        }
    };
    if request.path == "/health" {
        // P2-35: unwrap_or_default keeps the response body empty on a
        // JSON-encode failure rather than panic the whole event loop.
        let body = serde_json::to_string(&json!({"status":"ok"})).unwrap_or_default();
        write_http_response(stream, 200, "OK", "application/json", &body);
        return;
    }
    if request.path != "/onebot/event" || request.method != "POST" {
        write_http_response(stream, 404, "Not Found", "text/plain", "not found");
        return;
    }
    let expected_token = STATE
        .lock()
        .ok()
        .and_then(|state| state.access_token.clone())
        .or_else(|| {
            load_runtime_config().and_then(|config| {
                config.get("access_token")?.as_str().map(String::from)
            })
        });
    let signature_ok = webhook_signature_ok(
        expected_token.as_deref(),
        request.header("x-signature"),
        &request.body,
    );
    if !signature_ok {
        eprintln!("[qq] webhook signature check failed");
        write_http_response(stream, 401, "Unauthorized", "text/plain", "bad signature");
        return;
    }
    if expected_token.is_none() {
        eprintln!(
            "[qq] warning: /onebot/event received with no access_token \
             configured; accepting without signature check"
        );
    }
    let body = match String::from_utf8(request.body) {
        Ok(body) => body,
        Err(_) => {
            write_http_response(stream, 400, "Bad Request", "text/plain", "bad request");
            return;
        }
    };
    // Ack first: OneBot must see `ok` even if parsing/handling fails below.
    let ack = serde_json::to_string(&json!({"status":"ok"})).unwrap_or_default();
    write_http_response(stream, 200, "OK", "application/json", &ack);
    if let Ok(event) = serde_json::from_str::<OneBotEvent>(&body) {
        handle_onebot_event(&event);
    }
}

fn run_event_loop(listener: std::net::TcpListener, generation: u64) {
    // Non-blocking accept + 500 ms sleeps: the loop checks the shutdown flags
    // every tick, so `join` does not have to wait out a blocking `accept()`.
    let _ = listener.set_nonblocking(true);
    // Print after the listener is already bound, before the first accept. This
    // line is the tool that tells "bound and serving" apart from "handler
    // returned ok without a listener" in a post-mortem: the 2026-12-02 outage
    // had neither this line nor a listener. The generation makes a stale loop
    // that is being retired visible too.
    let port = listener
        .local_addr()
        .map(|addr| addr.port())
        .unwrap_or_default();
    eprintln!("[qq] HTTP server listening on port {port} (generation {generation})");
    loop {
        // Stop on the plugin's own flag, on the runtime's unload signal
        // (`ServiceThreads::join_all`), or when a replacement generation was
        // spawned because this loop's socket disappeared. Either way the
        // thread must be gone before `qq.so` is unmapped.
        if SERVER_SHUTDOWN.load(Ordering::SeqCst)
            || ServiceThreads::shutdown_requested()
            || generation != SERVER_GENERATION.load(Ordering::SeqCst)
        {
            break;
        }
        match listener.accept() {
            Ok((mut stream, _address)) => {
                // Bound a slow client so a half-sent request cannot delay the
                // join past its timeout.
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                handle_http_request(&mut stream);
            }
            Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(500));
            }
            Err(error) => {
                eprintln!("[qq] server accept error: {error}");
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
    eprintln!("[qq] HTTP server shutting down (generation {generation})");
}

// P1-40 had removed the WebSocket reverse-connection code as unwired dead
// code. It is restored below and wired through the node dispatch, because
// production Napcat connects over a WS port rather than posting HTTP webhooks.

// ---------------------------------------------------------------------------
// WebSocket Server — receives OneBot events via WS reverse connection
// ---------------------------------------------------------------------------

/// Accept loop for the OneBot v11 reverse WebSocket connection. Napcat (or
/// any OneBot client) connects here as a WS client and streams event frames.
/// Non-blocking accept + WS_SERVER_SHUTDOWN check so a stop request can break
/// the loop and let the thread exit (required before the .so is dlclose'd on
/// reload — a thread still executing unloaded code causes SIGILL).
fn start_ws_server(listener: std::net::TcpListener, port: u16, generation: u64) -> Result<(), String> {
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("ws: set_nonblocking: {e}"))?;
    eprintln!("[qq] WebSocket server listening on port {port}");
    loop {
        if WS_SERVER_SHUTDOWN.load(Ordering::SeqCst)
            || ServiceThreads::shutdown_requested()
            || generation != WS_SERVER_GENERATION.load(Ordering::SeqCst)
        {
            eprintln!("[qq] WebSocket server shutting down");
            break;
        }
        match listener.accept() {
            Ok((stream, _addr)) => {
                // 5s read timeout so active connections drain promptly on
                // shutdown instead of blocking the thread indefinitely.
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let ws = match tungstenite::accept(stream) {
                    Ok(w) => w,
                    Err(e) => {
                        eprintln!("[qq] ws handshake: {e}");
                        continue;
                    }
                };
                eprintln!("[qq] WebSocket client connected");
                handle_ws_connection(ws);
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(500));
                continue;
            }
            Err(e) => {
                eprintln!("[qq] ws accept: {e}");
                continue;
            }
        }
    }
    Ok(())
}

/// Read frames from one WS client. Text frames are parsed as OneBot events
/// and fed into the shared inbound path (handle_onebot_event), so WS events
/// go through the same dedup / whitelist / envelope machinery as HTTP.
fn handle_ws_connection(mut ws: tungstenite::WebSocket<std::net::TcpStream>) {
    loop {
        if WS_SERVER_SHUTDOWN.load(Ordering::SeqCst) || ServiceThreads::shutdown_requested() {
            let _ = ws.close(None);
            break;
        }
        match ws.read() {
            Ok(tungstenite::Message::Text(text)) => {
                if let Ok(event) = serde_json::from_str::<OneBotEvent>(&text) {
                    handle_onebot_event(&event);
                }
            }
            Ok(tungstenite::Message::Ping(data)) => {
                let _ = ws.send(tungstenite::Message::Pong(data));
            }
            Ok(tungstenite::Message::Close(_)) => {
                eprintln!("[qq] WebSocket client disconnected");
                break;
            }
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                break;
            }
            Err(e) => {
                // A read timeout (WouldBlock) is expected every 5s; keep the
                // loop alive so the shutdown check runs, only bail on real
                // errors.
                if let tungstenite::Error::Io(ref io) = e {
                    if io.kind() == std::io::ErrorKind::WouldBlock
                        || io.kind() == std::io::ErrorKind::TimedOut
                    {
                        continue;
                    }
                }
                eprintln!("[qq] ws read error: {e}");
                break;
            }
            _ => {}
        }
    }
}

/// Stop the WebSocket server: signal shutdown, join the accept thread (so no
/// code from this .so is still running), then clear the flag and running
/// state so a later start can rebind the port cleanly.
fn stop_qq_ws_serve() {
    WS_SERVER_SHUTDOWN.store(true, Ordering::SeqCst);
    if let Ok(mut guard) = WS_SERVER_TICKET.lock() {
        if let Some(ticket) = guard.take() {
            ticket.join();
        }
    }
    WS_SERVER_SHUTDOWN.store(false, Ordering::SeqCst);
    if let Ok(mut running) = WS_SERVER_RUNNING.lock() {
        *running = false;
    }
}

/// Whether the WebSocket accept thread is still running (poison = dead).
fn ws_thread_alive() -> bool {
    WS_SERVER_TICKET
        .lock()
        .map(|guard| {
            guard
                .as_ref()
                .is_some_and(|ticket| !ticket.is_finished())
        })
        .unwrap_or(false)
}

fn handle_onebot_event(event: &OneBotEvent) {
    // 请求事件（加群申请 / 邀请入群）：以前这里直接 return，请求被整个丢掉，
    // bot 既看不到也没法答复。现在只把 group 请求收进待处理队列（有界、按 flag
    // 去重），答复走 `qq_group_requests` 节点；message 之外的一切照旧返回。
    if event.post_type == "request" {
        if event.request_type.as_deref().map(str::trim) == Some("group") {
            enqueue_group_request(event, now_ms());
        }
        return;
    }

    if event.post_type != "message" {
        return;
    }

    // Extract message text and reply context. Mentions pass through as
    // `@[id=<qq>,name=<n>]`; the model compares that id with its own (given in
    // the system hint) instead of the plugin tagging "self" on the message.
    let (message_text, reply_to_msg_id) =
        extract_message_info(&event.message, event.raw_message.as_deref());

    // Extract user_id.
    let user_id = match &event.user_id {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        _ => "unknown".to_string(),
    };

    // Only process group messages for grayscale testing.
    let (sender_id, msg_type) = if let Some(ref gid) = event.group_id {
        let gid_str = match gid {
            Value::Number(n) => n.to_string(),
            Value::String(s) => s.clone(),
            _ => return,
        };

        // Blacklist check (takes priority over allow_groups).
        let block = STATE
            .lock()
            .ok()
            .map(|s| s.block_groups.clone())
            .unwrap_or_default();
        if block.contains(&gid_str) {
            return;
        }

        // Grayscale whitelist check.
        let allow = STATE
            .lock()
            .ok()
            .map(|s| s.allow_groups.clone())
            .unwrap_or_default();
        if !allow.is_empty() && !allow.contains(&gid_str) {
            return;
        }

        (gid_str, "group".to_string())
    } else {
        (user_id.clone(), "private".to_string())
    };

    if message_text.is_empty() {
        return;
    }

    let message_id = event.message_id.as_ref().and_then(|v| match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse::<i64>().ok(),
        _ => None,
    });

    // 群名片优先、昵称回落；清洗后再进模型可见文本（昵称是用户可控输入）。
    let sender_name = event
        .sender
        .as_ref()
        .and_then(|s| s.card.as_deref().or(s.nickname.as_deref()))
        .and_then(sanitize_display_name);

    // 群角色（owner/admin/member）原样透传给 runtime；runtime 只据此判断
    // 调用者能否改群人格，qq 自己不消费它。
    let sender_role = event.sender.as_ref().and_then(|s| s.role.clone());

    let msg = IncomingMessage {
        message_type: msg_type,
        sender_id,
        user_id,
        message: message_text,
        message_id,
        reply_to_msg_id,
        sender_name,
        sender_role,
        sent_at_ms: event.time.map(|seconds| seconds * 1000),
        raw_event: Some(serde_json::to_value(event).unwrap_or_default()),
    };

    // ---- dedup at ingest: skip duplicate OneBot events (by message_id only) ----
    // We only dedup by message_id here, not by content hash, because
    // content-hash dedup happens at consumption time in qq_fetch_messages.
    if let Some(mid) = msg.message_id {
        let dedup_key = format!("msg:{}", mid);
        let mut seen = RECENT_MESSAGE_IDS.lock().unwrap_or_else(|p| p.into_inner());
        if seen.iter().any(|k| k == &dedup_key) {
            return; // duplicate OneBot event
        }
        seen.push_back(dedup_key);
        // FIFO eviction (P1-38).
        while seen.len() > 200 {
            seen.pop_front();
        }
    }

    // 入站落盘：每条（去重之后的）入站消息追加一行到
    // `data/qq_events/<bucket>.jsonl`（群用群号、私聊用 `private-<uid>`），
    // 由 `qq_count_messages` 读回来数条数。写失败只打日志，不影响收消息
    //（与 `record_sent_message` 同一套约定）。
    record_inbound_event(
        None,
        &event_log_bucket(&msg.message_type, &msg.sender_id),
        (msg.message_type == "group").then_some(msg.sender_id.as_str()),
        &msg.user_id,
        msg.message_id,
    );

    // 存图：群消息里的图片同步落盘（配置见 `data/qq_media_archive.json`）。
    // 放在去重之后，重复事件不会重复下载；失败只打日志，不影响收消息。
    let image_urls = collect_image_urls(&msg.message);
    let _ = spawn_media_archive(
        &msg.message_type,
        &msg.sender_id,
        &msg.user_id,
        msg.message_id,
        &image_urls,
    );

    if let Ok(mut queue) = MESSAGE_QUEUE.lock() {
        if queue.len() < 128 {
            queue.push_back(msg);
        } else {
            // P1-39: don't drop silently — surface the count.
            let dropped = MESSAGE_QUEUE_DROPPED.fetch_add(1, Ordering::Relaxed) + 1;
            if dropped.is_power_of_two() {
                eprintln!("[qq] MESSAGE_QUEUE full (>=128); dropped total = {dropped}");
            }
        }
    }
}

/// Parse a CQ code string (e.g. "[CQ:at,qq=123456,name=bot]") into a human-readable form.
/// Returns an iterator of (part_type, text) where part_type is "text", "at", "image", etc.
fn parse_cq_codes(raw: &str) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut remaining = raw;
    while let Some(start) = remaining.find("[CQ:") {
        // Push text before the CQ code.
        if start > 0 {
            parts.push(remaining[..start].to_string());
        }
        // Find the closing bracket.
        if let Some(end) = remaining[start..].find(']') {
            let cq = &remaining[start + 1..start + end]; // inside brackets, e.g. "CQ:at,qq=123"
            let cq_body = cq.strip_prefix("CQ:").unwrap_or(cq);
            let (cq_type, cq_data) = cq_body.split_once(',').unwrap_or((cq_body, ""));

            match cq_type {
                "at" => {
                    let qq = cq_data
                        .split(',')
                        .find(|kv| kv.starts_with("qq="))
                        .and_then(|kv| kv.strip_prefix("qq="))
                        .unwrap_or("unknown");
                    let name = cq_data
                        .split(',')
                        .find(|kv| kv.starts_with("name="))
                        .and_then(|kv| kv.strip_prefix("name="))
                        .unwrap_or(qq);
                    parts.push(format!("@[id={},name={}]", qq, name));
                }
                "image" => {
                    let url = cq_data
                        .split(',')
                        .find(|kv| kv.starts_with("url="))
                        .and_then(|kv| kv.strip_prefix("url="))
                        .unwrap_or("");
                    let file = cq_data
                        .split(',')
                        .find(|kv| kv.starts_with("file="))
                        .and_then(|kv| kv.strip_prefix("file="))
                        .unwrap_or("");
                    if !url.is_empty() {
                        parts.push(format!("[image: {}]", url));
                    } else if !file.is_empty() {
                        parts.push(format!("[image file: {}]", file));
                    } else {
                        parts.push("[image]".to_string());
                    }
                }
                "reply" => {
                    // reply CQ codes carry message_id; we can't extract reply_to here
                    // (caller already handles reply segments). Skip silently.
                }
                "face" | "sticker" => {
                    parts.push("[sticker]".to_string());
                }
                "record" | "audio" => {
                    // Same reason as video: the url is the only thing that lets
                    // anything downstream fetch the media. Dropping it turned a
                    // voice message into the literal word "audio".
                    let src = media_source(cq_data);
                    parts.push(match src {
                        Some(src) => format!("[audio: {src}]"),
                        None => "[audio]".to_string(),
                    });
                }
                "video" => {
                    let src = media_source(cq_data);
                    parts.push(match src {
                        Some(src) => format!("[video: {src}]"),
                        None => "[video]".to_string(),
                    });
                }
                "file" => {
                    let src = media_source(cq_data);
                    parts.push(match src {
                        Some(src) => format!("[file: {src}]"),
                        None => "[file]".to_string(),
                    });
                }
                _ => {
                    // Unknown CQ code — keep as-is for debugging.
                    parts.push(format!("[{cq_type}]"));
                }
            }
            remaining = &remaining[start + end + 1..]; // skip past ']'
        } else {
            // No closing bracket found; push the rest as-is.
            parts.push(remaining.to_string());
            remaining = "";
            break;
        }
    }
    if !remaining.is_empty() {
        parts.push(remaining.to_string());
    }
    parts
}

/// Returns (message_text, reply_to_msg_id) extracted from the OneBot message.
fn extract_message_info(message: &Value, raw_message: Option<&str>) -> (String, Option<i64>) {
    let mut parts: Vec<String> = Vec::new();
    let mut reply_to: Option<i64> = None;

    // Prefer structured segments array when available.
    // Fall back to raw_message or plain string otherwise.
    if let Value::Array(segments) = message {
        for seg in segments {
            let seg_type = seg.get("type").and_then(|t| t.as_str()).unwrap_or("");
            match seg_type {
                "reply" => {
                    if let Some(id_val) = seg.get("data").and_then(|d| d.get("id")) {
                        reply_to = extract_i64(id_val);
                        parts.push(format!("[reply to msg_id={}]", reply_to.unwrap_or(0)));
                    }
                }
                "text" => {
                    if let Some(t) = seg
                        .get("data")
                        .and_then(|d| d.get("text"))
                        .and_then(|t| t.as_str())
                    {
                        parts.push(t.to_string());
                    }
                }
                "image" => {
                    if let Some(url) = seg
                        .get("data")
                        .and_then(|d| d.get("url"))
                        .and_then(|u| u.as_str())
                    {
                        parts.push(format!("[image: {url}]"));
                    } else if let Some(file) = seg
                        .get("data")
                        .and_then(|d| d.get("file"))
                        .and_then(|f| f.as_str())
                    {
                        parts.push(format!("[image file: {file}]"));
                    }
                }
                "json" => {
                    if let Some(data) = seg
                        .get("data")
                        .and_then(|d| d.get("data"))
                        .and_then(|d| d.as_str())
                    {
                        parts.push(format!("[json: {data}]"));
                    }
                }
                "forward" => {
                    if let Some(id) = seg
                        .get("data")
                        .and_then(|d| d.get("id"))
                        .and_then(|d| d.as_str())
                    {
                        parts.push(format!("[chat history: id={id}]"));
                    }
                }
                "at" => {
                    let qq = seg
                        .get("data")
                        .and_then(|d| d.get("qq"))
                        .and_then(|q| q.as_str())
                        .unwrap_or("unknown");
                    let name = seg
                        .get("data")
                        .and_then(|d| d.get("name"))
                        .and_then(|n| n.as_str())
                        .unwrap_or(qq);
                    parts.push(format!("@[id={},name={}]", qq, name));
                }
                "face" | "sticker" => {
                    parts.push("[sticker]".to_string());
                }
                _ => {}
            }
        }
    } else if let Some(raw) = raw_message {
        if !raw.is_empty() {
            // Parse CQ codes in raw_message to get human-readable text.
            parts.extend(parse_cq_codes(raw));
        }
    }
    if parts.is_empty() {
        if let Value::String(s) = message {
            // Parse CQ codes in plain string message.
            parts.extend(parse_cq_codes(s));
        }
    }

    (parts.join(""), reply_to)
}

fn extract_i64(val: &Value) -> Option<i64> {
    match val {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse::<i64>().ok(),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// New node handlers
// ---------------------------------------------------------------------------

/// 剥掉渲染后的 @ 提及：`@[id=3832224285,name=环]` 整段删掉；没有闭合的 `]`
/// 就把后面全吞掉（坏数据只留一个残片，绝不能当成一句话）。
fn strip_mention_tokens(text: &str) -> String {
    const MARKER: &str = "@[id=";
    let mut rest = text;
    let mut out = String::new();
    while let Some(start) = rest.find(MARKER) {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find(']') else {
            // 没闭合的提及：剩下的都算提及的一部分，吞掉。
            return out;
        };
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    out
}

/// 一个字符算不算"没说出话"：空白、ASCII 标点，或中文标点/符号。
/// 剥掉 @ 之后只剩这些，就说明这条消息只是一个戳，不是一句话。
fn is_filler(ch: char) -> bool {
    ch.is_whitespace()
        || ch.is_ascii_punctuation()
        || "，。、；：？！…～“”‘’（）【】「」《》·—".contains(ch)
}

/// 这条消息里有没有真正说出来的字？只有 @ 与标点/空白的消息没有。
fn carries_no_words(text: &str) -> bool {
    strip_mention_tokens(text).chars().all(is_filler)
}

/// `/`-prefixed commands ARE forwarded (N批): the runtime's command
/// router executes them without the LLM (usable during model outages).
fn should_process(text: &str) -> bool {
    if text.starts_with('/') {
        return text.len() > 1;
    }
    // 线上第 19 轮（agent-session-1793381492493-1）：有人整条消息只发了一个 @，
    // 渲染出来是 `@[id=3832224285,name=环]`（约 25 字节），而 `text.len() > 2`
    // 量的是**渲染后的字节数**、不是"有没有说出字"，于是这条一个字的正文都没有的
    // 空消息骗过了长度闸门、开了一轮。模型没有可答的东西，就把那句空话当旁白写成
    // 裸正文（"就一个@，啥也没说"）收尾，`qq_send` 一次都没调，整轮被判 no_tool_call
    // 丢掉。@ 不是说话：先剥掉提及、看还剩不剩字，长度闸门只留作短噪声过滤。
    !carries_no_words(text) && text.len() > 2
}

/// The reply-policy switch that applies to this message.
///
/// A private chat has no group switch, so it is always allowed; a group with no
/// policy row falls back to the store's default (`enabled=false` after the
/// 5.2.58 migration).
fn message_policy_enabled(msg: &IncomingMessage) -> bool {
    match (msg.message_type == "group").then_some(msg.sender_id.as_str()) {
        Some(group) => effective_policy(None, Some(group)).0,
        None => true,
    }
}

/// Whether a message should reach the runtime inbox at all.
///
/// 静音群（reply policy `enabled=false`）一条消息都不开 agent 回合——消息本身由
/// [`handle_onebot_event`] 落进 `data/qq_events` 当上下文，策略打开后历史照样在；
/// `enabled` 的群和私聊仍由 [`should_process`] 挡掉短噪声（"ok"、"哈哈"）。
fn should_trigger(msg: &IncomingMessage) -> bool {
    if !message_policy_enabled(msg) {
        return false;
    }
    should_process(&msg.message)
}

// ---------------------------------------------------------------------------
// Reply policy (WS-4) — runtime-configurable reply gating
// ---------------------------------------------------------------------------
//
// ── 回复门控与每群记忆（全部落在 data/，agent 自己可写）────────────────────
//
// 历史：门控最早硬编码在 `system_hint` 里，改"多说/少说"要改 Rust 重编工件。
// 现在拆成三层，全部是数据：
//   `data/qq_reply_policies.json` — 默认策略 + 每群覆盖（布尔开关 + 自由文本）
//   `data/qq_group_memory.json`   — 每群记忆（agent 自己总结、自己写）
// 每条入站消息把它们随 envelope 下发成
//   `[reply policy: <enabled|disabled> — <text>]`
//   `[group memory: <text>]`（只有写过才出现）
// 于是"调整它在该群的行为"不需要重编、更不需要重启。

/// `enabled = false` 时的文案（模型逐字读）。
const POLICY_TEXT_DISABLED: &str = "本群不允许你发言。保持沉默，直接 suspend 收尾（不要写一句\"我不说话\"），不要调用 qq_send。";

/// `enabled = true` 时的文案：允许发言，但**不要求**回应。
const POLICY_TEXT_ENABLED: &str = "本群允许你发言，但不要求你回应。被 @ 或被点名不是发言理由：只有当你确实能补充别人不知道的信息、纠正一个错误、或这句话正是在问你时才说；没有正面价值就保持沉默。（沉默就是直接 suspend 收尾，不是回一句\"我不说了\"。）";

/// 没有任何配置时的开关：默认关闭（本群永久沉默）。
const DEFAULT_ENABLED: bool = false;

/// 开关对应的预设文案（`policy` 为空时使用）。
fn policy_text(enabled: bool) -> &'static str {
    if enabled {
        POLICY_TEXT_ENABLED
    } else {
        POLICY_TEXT_DISABLED
    }
}

/// 旧 `mode` 入参 → 布尔开关（兼容写法）。`quiet` / `one_on_one` → false，
/// `balanced` / `chatty` → true；未知值报错并引导改用 `enabled`。
fn enabled_from_mode(mode: &str) -> Result<bool, String> {
    match mode {
        "quiet" | "one_on_one" => Ok(false),
        "balanced" | "chatty" => Ok(true),
        other => Err(format!(
            "unknown mode '{other}': use enabled (true | false) instead"
        )),
    }
}

/// 一条策略记录（默认项或某群的覆盖项）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PolicyEntry {
    /// 新语义：`true` = 允许发言（但不要求回应），`false` = 本群永久沉默。
    #[serde(default)]
    enabled: Option<bool>,
    /// 旧字段（`quiet` | `balanced` | `chatty` | `one_on_one`）。只用于读老文件：
    /// 没有 `enabled` 时按它映射；新写入一律清空，不再驱动行为。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    mode: String,
    #[serde(default)]
    policy: String,
    #[serde(default)]
    updated_at_ms: u64,
    #[serde(default)]
    updated_by: String,
}

impl PolicyEntry {
    /// `enabled` 有值就用它；否则按旧 `mode` 映射；都没有 → `DEFAULT_ENABLED`。
    fn is_enabled(&self) -> bool {
        if let Some(enabled) = self.enabled {
            return enabled;
        }
        match self.mode.trim() {
            "quiet" | "one_on_one" => false,
            "" => DEFAULT_ENABLED,
            _ => true,
        }
    }

    /// 这一项有没有被显式配置过（决定回落是 `default` 还是 `builtin`）。
    fn is_configured(&self) -> bool {
        self.enabled.is_some() || !self.mode.is_empty() || !self.policy.is_empty()
    }
}

/// `data/qq_reply_policies.json` 的形状。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PolicyStore {
    #[serde(default)]
    default: PolicyEntry,
    #[serde(default)]
    groups: std::collections::BTreeMap<String, PolicyEntry>,
}

/// 老的单策略文件 `data/qq_reply_policy.json` 的形状（迁移用）。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LegacyPolicyRecord {
    policy: String,
    #[serde(default)]
    updated_at_ms: u64,
    #[serde(default)]
    updated_by: String,
}

/// 一条每群记忆。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct MemoryEntry {
    #[serde(default)]
    memory: String,
    #[serde(default)]
    updated_at_ms: u64,
    #[serde(default)]
    updated_by: String,
}

type MemoryStore = std::collections::BTreeMap<String, MemoryEntry>;

/// Resolve a file under `data/`. Preference order matches soul_store's
/// `db_path()`: explicit `data_dir` from the payload, then
/// `$CORDIS_FIXTURES_ROOT/../data`, then a cwd-relative `data/`.
fn data_path(data_dir: Option<&str>, file: &str) -> std::path::PathBuf {
    if let Some(dir) = data_dir.filter(|d| !d.is_empty()) {
        return std::path::PathBuf::from(dir).join(file);
    }
    if let Ok(root) = std::env::var("CORDIS_FIXTURES_ROOT") {
        let ws = std::path::PathBuf::from(&root)
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| std::path::PathBuf::from(&root));
        return ws.join("data").join(file);
    }
    std::path::PathBuf::from("data").join(file)
}

fn policies_path(data_dir: Option<&str>) -> std::path::PathBuf {
    data_path(data_dir, "qq_reply_policies.json")
}

fn legacy_policy_path(data_dir: Option<&str>) -> std::path::PathBuf {
    data_path(data_dir, "qq_reply_policy.json")
}

fn memory_path(data_dir: Option<&str>) -> std::path::PathBuf {
    data_path(data_dir, "qq_group_memory.json")
}

/// 读策略库。**永不失败**：缺文件/坏 JSON → 空库（再回落老文件）。
fn load_policy_store(data_dir: Option<&str>) -> PolicyStore {
    if let Ok(raw) = std::fs::read_to_string(policies_path(data_dir)) {
        if let Ok(store) = serde_json::from_str::<PolicyStore>(&raw) {
            return store;
        }
    }
    // 老的单策略文件当作 default 项。
    if let Ok(raw) = std::fs::read_to_string(legacy_policy_path(data_dir)) {
        if let Ok(rec) = serde_json::from_str::<LegacyPolicyRecord>(&raw) {
            let policy = rec.policy.trim().to_string();
            if !policy.is_empty() {
                return PolicyStore {
                    default: PolicyEntry {
                        // 旧单策略文件等价于旧的 `balanced`（语境判断）→ 开启。
                        enabled: Some(true),
                        mode: String::new(),
                        policy,
                        updated_at_ms: rec.updated_at_ms,
                        updated_by: rec.updated_by,
                    },
                    groups: std::collections::BTreeMap::new(),
                };
            }
        }
    }
    PolicyStore::default()
}

fn save_policy_store(
    data_dir: Option<&str>,
    store: &PolicyStore,
) -> Result<std::path::PathBuf, String> {
    let path = policies_path(data_dir);
    ensure_policy_parent_dir(&path)?;
    let body =
        serde_json::to_string_pretty(store).map_err(|e| format!("encode reply policies: {e}"))?;
    std::fs::write(&path, body).map_err(|e| format!("write reply policies: {e}"))?;
    Ok(path)
}

/// 该群实际生效的 `(enabled, policy_text, source)`，`source ∈ group|default|builtin`。
///
/// 解析顺序：`groups[gid]` → `default` → 内置 `disabled`。**永不失败**：
/// 策略文件缺失/损坏只会得到内置默认（关闭），envelope 构造不会因此中断。
fn effective_policy(data_dir: Option<&str>, group: Option<&str>) -> (bool, String, &'static str) {
    let store = load_policy_store(data_dir);
    let group_entry = group.and_then(|g| store.groups.get(g));
    let (entry, source) = match group_entry {
        Some(entry) => (entry, "group"),
        None if store.default.is_configured() => (&store.default, "default"),
        None => (&store.default, "builtin"),
    };
    let enabled = entry.is_enabled();
    let text = if !entry.policy.trim().is_empty() {
        entry.policy.trim().to_string()
    } else {
        policy_text(enabled).to_string()
    };
    (enabled, text, source)
}

fn load_memory_store(data_dir: Option<&str>) -> MemoryStore {
    std::fs::read_to_string(memory_path(data_dir))
        .ok()
        .and_then(|raw| serde_json::from_str::<MemoryStore>(&raw).ok())
        .unwrap_or_default()
}

fn save_memory_store(
    data_dir: Option<&str>,
    store: &MemoryStore,
) -> Result<std::path::PathBuf, String> {
    let path = memory_path(data_dir);
    ensure_policy_parent_dir(&path)?;
    let body = serde_json::to_string_pretty(store).map_err(|e| format!("encode memory: {e}"))?;
    std::fs::write(&path, body).map_err(|e| format!("write memory: {e}"))?;
    Ok(path)
}

/// 该群的记忆文本（没写过就是 `None`）。
/// Read the memo for `group` (`None` when nothing was written).
///
/// Public so tests and tooling can read it without going through the node;
/// the agent reads it through `qq_get_group_memory`.
pub fn group_memory(data_dir: Option<&str>, group: Option<&str>) -> Option<String> {
    let store = load_memory_store(data_dir);
    group
        .and_then(|g| store.get(g))
        .map(|e| e.memory.trim().to_string())
        .filter(|m| !m.is_empty())
}

/// Node arguments may arrive inside `payload` (kernel convention) or as a
/// top-level request field (direct invoke); the payload wins when both exist.
fn node_str_arg(payload: Option<&Value>, top_level: Option<&str>, key: &str) -> Option<String> {
    let from_payload = payload.and_then(|p| p.get(key)).and_then(Value::as_str);
    match from_payload {
        Some(v) => Some(v.to_string()),
        None => top_level.map(str::to_string),
    }
}

/// 布尔参数：接受 JSON 布尔，也接受字符串 `"true"` / `"false"`（大小写无关，
/// 两端空白忽略）。`null` 视同未给。返回值外层 `None` = 没传。
fn node_bool_arg(
    payload: Option<&Value>,
    top_level: Option<&Value>,
    key: &str,
) -> Result<Option<bool>, String> {
    let raw = payload
        .and_then(|p| p.get(key))
        .or(top_level)
        .filter(|value| !value.is_null());
    match raw {
        Some(value) => Ok(Some(parse_bool_value(value, key)?)),
        None => Ok(None),
    }
}

fn parse_bool_value(value: &Value, key: &str) -> Result<bool, String> {
    match value {
        Value::Bool(flag) => Ok(*flag),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" => Ok(true),
            "false" => Ok(false),
            other => Err(format!("{key} must be true or false, got '{other}'")),
        },
        other => Err(format!("{key} must be true or false, got {other}")),
    }
}

/// `MM-DD HH:MM` in local time, for the batch header.
fn format_sent_at(ms: i64) -> String {
    use chrono::{Local, TimeZone};
    match Local.timestamp_millis_opt(ms).single() {
        Some(stamp) => stamp.format("%m-%d %H:%M").to_string(),
        None => String::new(),
    }
}

/// Clock-only local time (`HH:MM`) for a mute deadline.
fn format_clock(ms: i64) -> String {
    use chrono::{Local, TimeZone};
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|stamp| stamp.format("%H:%M").to_string())
        .unwrap_or_default()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

/// Create the policy file's parent directory. `path` is always a join of a
/// data dir and the file name, so a parent exists; if it somehow does not,
/// creating the path itself is the closest honest fallback.
fn ensure_policy_parent_dir(path: &std::path::Path) -> Result<(), String> {
    let parent = path.parent().unwrap_or(path);
    std::fs::create_dir_all(parent).map_err(|e| format!("create data dir: {e}"))
}

// ── 群消息图片落盘（存图）──────────────────────────────────────────────
//
// kernel 会按 envelope 的 `images` 下载并内联成多模态 content part，但那
// 只服务"这一次请求"：消息过去，图也就没了。存图把群消息里的图片同步写到
// `data/media/<群号>/`，与内联互不影响。
//
// 配置 `data/qq_media_archive.json`：
//   {"enabled": true, "groups": ["*"], "dir": ""}
//   enabled 缺省 true；groups 缺省 ["*"]（`*` = 全部群，否则精确匹配群号）；
//   dir 缺省为空 → `data/media`（解析方式跟 data_path 一致）。
//
// 全程同步：插件 unload 后不能留下还在跑的线程，所以这里不 spawn。

/// `data/qq_media_archive.json` 的形状。所有字段都有默认值。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct MediaArchiveConfig {
    #[serde(default = "media_archive_enabled_default")]
    enabled: bool,
    #[serde(default = "media_archive_groups_default")]
    groups: Vec<String>,
    /// 落盘根目录；空串 = `data/media`。
    #[serde(default)]
    dir: String,
}

fn media_archive_enabled_default() -> bool {
    true
}

fn media_archive_groups_default() -> Vec<String> {
    vec!["*".to_string()]
}

impl Default for MediaArchiveConfig {
    fn default() -> Self {
        Self {
            enabled: media_archive_enabled_default(),
            groups: media_archive_groups_default(),
            dir: String::new(),
        }
    }
}

/// 读存图配置。**永不失败**：缺文件 / 坏 JSON → 默认（开启、全部群）。
fn media_archive_config(data_dir: Option<&str>) -> MediaArchiveConfig {
    std::fs::read_to_string(data_path(data_dir, "qq_media_archive.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<MediaArchiveConfig>(&raw).ok())
        .unwrap_or_default()
}

/// 该群要不要存图：`*` 或精确匹配群号。
fn media_archive_group_allowed(groups: &[String], group_id: &str) -> bool {
    groups
        .iter()
        .map(|group| group.trim())
        .any(|group| group == "*" || group == group_id)
}

/// 存图根目录：显式 `dir` 优先，否则跟 data_path 一样落 `data/media`。
fn media_archive_root(data_dir: Option<&str>, config: &MediaArchiveConfig) -> std::path::PathBuf {
    let dir = config.dir.trim();
    if dir.is_empty() {
        data_path(data_dir, "media")
    } else {
        std::path::PathBuf::from(dir)
    }
}

/// 该群的落盘子目录 `<root>/<group_id>`（只拼路径，不创建）。
fn media_archive_group_dir(
    data_dir: Option<&str>,
    config: &MediaArchiveConfig,
    group_id: &str,
) -> std::path::PathBuf {
    media_archive_root(data_dir, config).join(sanitize_path_component(group_id))
}

/// 该群现在会不会存图；会的话返回落盘目录（只拼路径，不创建、不下载）。
///
/// 公开入口给集成测试 / 运维排查用：不需要起服务器，也不会发网络请求。
pub fn media_archive_dir(
    data_dir: Option<&str>,
    msg_type: &str,
    group_id: &str,
) -> Option<std::path::PathBuf> {
    let config = media_archive_config(data_dir);
    media_archive_plan(data_dir, &config, msg_type, group_id)
}

/// 决定这次要不要存、存到哪个目录；跳过时返回 `None`。
fn media_archive_plan(
    data_dir: Option<&str>,
    config: &MediaArchiveConfig,
    msg_type: &str,
    group_id: &str,
) -> Option<std::path::PathBuf> {
    if msg_type != "group"
        || !config.enabled
        || !media_archive_group_allowed(&config.groups, group_id)
    {
        return None;
    }
    Some(media_archive_group_dir(data_dir, config, group_id))
}

/// [`media_archive_plan`] + `create_dir_all`；返回真正可写的目录。
fn media_archive_prepare_dir(
    data_dir: Option<&str>,
    config: &MediaArchiveConfig,
    msg_type: &str,
    group_id: &str,
) -> Option<std::path::PathBuf> {
    let dir = media_archive_plan(data_dir, config, msg_type, group_id)?;
    match std::fs::create_dir_all(&dir) {
        Ok(()) => Some(dir),
        Err(e) => {
            eprintln!("[qq] media archive: create {}: {e}", dir.display());
            None
        }
    }
}

/// 把可能来自事件的字符串收成安全的单层文件名 / 目录名片段（挡掉 `../`）。
fn sanitize_path_component(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "0".to_string()
    } else {
        cleaned
    }
}

/// 从 URL 路径后缀猜扩展名；认不出就是 `bin`（URL 可能带查询串或没有后缀）。
fn media_archive_ext(url: &str) -> &'static str {
    let path = url.split(['?', '#']).next().unwrap_or("");
    let name = path.rsplit('/').next().unwrap_or("");
    let ext = name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "jpg" => "jpg",
        "jpeg" => "jpeg",
        "png" => "png",
        "gif" => "gif",
        "webp" => "webp",
        "bmp" => "bmp",
        _ => "bin",
    }
}

/// 文件名 `{now_ms}_{user_id}_{message_id_or_0}_{index}.{ext}`。
fn media_archive_file_name(
    now_ms: u64,
    user_id: &str,
    message_id: Option<i64>,
    index: usize,
    url: &str,
) -> String {
    format!(
        "{now_ms}_{}_{}_{index}.{}",
        sanitize_path_component(user_id),
        message_id.unwrap_or(0),
        media_archive_ext(url)
    )
}

/// 群消息里的图片落盘。**同步执行**（unload 不能留悬空线程），失败只打日志。
///
/// 返回落盘目录；跳过（非群消息 / 没有图 / 已关闭 / 该群不在 groups）时 `None`。
fn spawn_media_archive(
    msg_type: &str,
    group_id: &str,
    user_id: &str,
    message_id: Option<i64>,
    urls: &[String],
) -> Option<std::path::PathBuf> {
    if msg_type != "group" || urls.is_empty() {
        return None;
    }
    let config = media_archive_config(None);
    let dir = media_archive_prepare_dir(None, &config, msg_type, group_id)?;
    let now = now_ms();
    let targets: Vec<(String, std::path::PathBuf)> = urls
        .iter()
        .enumerate()
        .map(|(index, url)| {
            (
                url.clone(),
                dir.join(media_archive_file_name(now, user_id, message_id, index, url)),
            )
        })
        .collect();
    // 名字是 spawn 就得真的 spawn：下载在 OneBot 事件线程上做，一张 20MB 图
    // （或一个 10s 超时）会把收消息整个堵住。
    let _ticket = ServiceThreads::spawn("qq.media-archive", move || {
        media_archive_fetch_all(&targets)
    });
    Some(dir)
}

/// 逐张下载到 `targets` 里的路径。单张失败只记一行，继续下一张——存图是旁路，
/// 永远不能影响收消息或让整批图片丢失。
fn media_archive_fetch_all(targets: &[(String, std::path::PathBuf)]) {
    for (url, path) in targets {
        if let Err(e) = media_archive_download(url, path) {
            eprintln!("[qq] media archive: {url}: {e}");
        }
    }
}

/// 下载单张图片写到 `path`：10s 超时 + 20MB 上限（别让一条消息把磁盘写满）。
fn media_archive_download(url: &str, path: &std::path::Path) -> Result<(), String> {
    use std::io::Read;
    let response = ureq::get(url)
        .timeout(Duration::from_secs(10))
        .call()
        .map_err(|e| format!("download: {e}"))?;
    let mut reader = response.into_reader().take(20 * 1024 * 1024);
    let mut body = Vec::new();
    reader
        .read_to_end(&mut body)
        .map_err(|e| format!("read body: {e}"))?;
    std::fs::write(path, &body).map_err(|e| format!("write {}: {e}", path.display()))
}

// ── 裸图片链接落盘（qq_fetch_image_url）───────────────────────────────────
//
// 群里的图片有时只能拿到一个 URL 当文本（被引用消息的 `[image: <url>]`、
// `qq_get_msg` 的 `data.images`、老消息里的裸链接）：kernel 只把**本轮**内联的图
// 变成多模态 content part，等这一轮过去，那条 URL 再也换不回一张能看的图。
// `qq_fetch_image_url` 把这种 URL 按内容寻址落盘到 `data/media/<sha256>.<ext>`，
// 随后用 `view_image` 看那个本地文件即可。
//
// 四条硬约束：
//   1. 只下载 QQ 图床（`*.qq.com` / `*.qq.com.cn` / `*.qpic.cn` / `*.ugcimg.cn`），
//      其它域名一律拒绝，`error` 里写明 `outside`——这个节点不能变成任意 SSRF 出口；
//   2. 20s 超时、12MB 上限（超限直接拒绝，比把磁盘写满好）；
//   3. 同一份字节只落一个文件：先算 sha256，文件已存在就直接复用；
//   4. 401/403 = rkey 过期（QQ 图床链接带时效），`error` 里直说
//      `rkey expired or forbidden`，让模型知道要请人重发而不是重试。

/// 单张图的下载超时。
const IMAGE_FETCH_TIMEOUT: Duration = Duration::from_secs(20);

/// 单张图的上限：12 MiB。
const IMAGE_FETCH_MAX_BYTES: usize = 12 * 1024 * 1024;

/// 落盘缓存目录：`<data_dir>/media`（与存图同一个目录，但文件名是内容寻址的）。
fn image_cache_dir(data_dir: Option<&str>) -> std::path::PathBuf {
    data_path(data_dir, "media")
}

/// 一条图片在渠道侧的两种标识：CDN 直链（`rkey` 会过期）与 OneBot 的本地缓存名。
///
/// `file` 是 NapCat 自己的缓存文件名（形如 `1ED3945F....jpg`）。`get_image` 用
/// 它可以直接取到本地原图，**不经过 CDN**——直链过期后这是唯一还能拿到字节的路。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ImageRef {
    url: String,
    file: String,
}

/// 从入站事件的 `message` 段里按顺序抽出图片的 `(url, file)`。
///
/// 只读结构化段；`message` 是裸字符串的老事件没有 `file`，返回空由调用方回落到
/// [`collect_image_urls`]（按渲染文本里的 `[image: <url>]` 取）。
fn collect_image_refs(raw_event: Option<&Value>) -> Vec<ImageRef> {
    let Some(Value::Array(segments)) = raw_event.and_then(|event| event.get("message")) else {
        return Vec::new();
    };
    let mut refs = Vec::new();
    for segment in segments {
        if segment.get("type").and_then(Value::as_str) != Some("image") {
            continue;
        }
        let Some(data) = segment.get("data") else {
            continue;
        };
        let url = data.get("url").and_then(Value::as_str).unwrap_or_default();
        let file = data.get("file").and_then(Value::as_str).unwrap_or_default();
        if url.is_empty() && file.is_empty() {
            continue;
        }
        refs.push(ImageRef {
            url: url.to_string(),
            file: file.to_string(),
        });
    }
    refs
}

/// 当前 OneBot 端点 `(base_url, token)`：`STATE` 优先，其次落盘的 runtime 配置。
fn onebot_endpoint() -> Option<(String, Option<String>)> {
    let config = load_runtime_config();
    let base = STATE
        .lock()
        .ok()
        .and_then(|state| state.onebot_url.clone())
        .or_else(|| {
            config
                .as_ref()
                .and_then(|config| config.get("onebot_url"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })?;
    let token = STATE
        .lock()
        .ok()
        .and_then(|state| state.access_token.clone())
        .or_else(|| {
            config
                .as_ref()
                .and_then(|config| config.get("access_token"))
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    Some((base, token))
}

/// 用 OneBot `get_image` 取一张图的字节。
///
/// NapCat 的返回值里 `data.file` 是**本机路径**（`.../nt_data/Pic/.../x.jpg`），
/// 直接读它即可；`data.url` 仍是那条会过期的直链，不能用。
fn onebot_image_bytes(file: &str) -> Result<Vec<u8>, String> {
    let (base, token) = onebot_endpoint().ok_or_else(|| "no OneBot URL configured".to_string())?;
    let response = onebot_call(&base, "get_image", &json!({ "file": file }), token.as_deref())?;
    let path = response
        .get("data")
        .and_then(|data| data.get("file"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if path.is_empty() {
        return Err(format!("get_image returned no local path for {file}"));
    }
    std::fs::read(path).map_err(|err| format!("read {path}: {err}"))
}

/// 把图片字节写成内容寻址文件，返回 kernel 认识的相对路径
/// `data/media/<sha256>.<ext>`（与 kernel 的 `image_cache` 同一套命名）。
fn store_media_bytes(bytes: &[u8], data_dir: Option<&str>) -> Result<String, String> {
    let sha256 = crate::sha256::hex_digest(bytes);
    let name = format!("{sha256}.{}", image_mime_ext(sniff_image_mime(bytes)));
    let dir = image_cache_dir(data_dir);
    let path = dir.join(&name);
    if !path.is_file() {
        std::fs::create_dir_all(&dir).map_err(|err| format!("create {}: {err}", dir.display()))?;
        std::fs::write(&path, bytes).map_err(|err| format!("write {}: {err}", path.display()))?;
    }
    Ok(format!("data/media/{name}"))
}

/// [`resolve_image_source`] 的可注入核心：`fetch` 成功且落盘成功就返回相对路径，
/// 否则回落 CDN 直链。
fn resolve_image_source_with<F>(reference: &ImageRef, fetch: &F, data_dir: Option<&str>) -> String
where
    F: Fn(&str) -> Result<Vec<u8>, String>,
{
    if !reference.file.is_empty() {
        if let Ok(bytes) = fetch(&reference.file) {
            if let Ok(path) = store_media_bytes(&bytes, data_dir) {
                return path;
            }
        }
    }
    reference.url.clone()
}

/// 把一条图片引用变成 kernel 能取到字节的来源。
fn resolve_image_source(reference: &ImageRef, data_dir: Option<&str>) -> String {
    resolve_image_source_with(reference, &onebot_image_bytes, data_dir)
}

/// 测试缝：本地 stub 用 `127.0.0.1` / `localhost`，生产绝不该走这条路。
static IMAGE_FETCH_ALLOW_LOOPBACK: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// 测试用：允许 / 禁止回环地址当图床（生产默认不允许，别的域名一律 `outside`）。
#[doc(hidden)]
pub fn __test_allow_loopback_image_urls(allow: bool) {
    IMAGE_FETCH_ALLOW_LOOPBACK.store(allow, Ordering::SeqCst);
}

fn image_host_is_loopback(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

/// 这个 host 允不允许下载：QQ 图床，外加测试模式下的回环地址。
fn image_url_host_allowed(host: &str) -> bool {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    if (cfg!(test) || IMAGE_FETCH_ALLOW_LOOPBACK.load(Ordering::SeqCst)) && image_host_is_loopback(&host)
    {
        return true;
    }
    // `multimedia.nt.qq.com.cn` 是 `nt.qq.com.cn` 下的，不属于 `.qq.com`；两个
    // 后缀都要认（还有 `gchat.qpic.cn` / `c2cpicdw.qpic.cn` 走的 `.qpic.cn`）。
    // `ugcimg.cn` 是腾讯自家的 UGC 图床：QQ 小程序卡片的封面就挂在
    // `pic.ugcimg.cn` / `qq.ugcimg.cn` 上，缺了它整张卡片只有文字、没有封面。
    ["qq.com", "qq.com.cn", "qpic.cn", "ugcimg.cn"]
        .iter()
        .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
}

/// 把 `http(s)://host[:port]/...` 拆成 `(scheme, host, port)`。只做域名闸门要用的
/// 那点解析；ureq 拿的仍是原始 URL。
fn split_http_url(url: &str) -> Result<(String, String, String), String> {
    let url = url.trim();
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| format!("not an absolute URL: {url}"))?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(format!("unsupported URL scheme '{scheme}' (only http/https)"));
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return Err(format!("URL has no host: {url}"));
    }
    // 去掉 `user:pass@` 这段，只留 host[:port]。
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority);
    let (host, port) = match host_port.strip_prefix('[') {
        // `[::1]:8080`
        Some(inner) => {
            let (addr, tail) = inner
                .split_once(']')
                .ok_or_else(|| format!("bad IPv6 authority: {host_port}"))?;
            let port = tail.strip_prefix(':').unwrap_or("");
            (addr.to_string(), port.to_string())
        }
        None => match host_port.rsplit_once(':') {
            Some((host, port)) => (host.to_string(), port.to_string()),
            None => (host_port.to_string(), String::new()),
        },
    };
    if !port.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!("bad port in URL: {url}"));
    }
    Ok((scheme, host, port))
}

/// 域名闸门。任何不在白名单里的 URL 都在这里被拒，错误以 `outside` 打头。
fn image_url_check(url: &str) -> Result<(), String> {
    let (_scheme, host, _port) =
        split_http_url(url).map_err(|error| format!("outside: {error}"))?;
    if !image_url_host_allowed(&host) {
        return Err(format!(
            "outside: host '{host}' is not a QQ image host \
             (*.qq.com / *.qq.com.cn / *.qpic.cn / *.ugcimg.cn); refusing to download {url}"
        ));
    }
    Ok(())
}

/// 按文件头嗅类型（QQ 图床的 URL 后缀不可信）。
fn sniff_image_mime(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "image/gif"
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else if bytes.starts_with(b"BM") {
        "image/bmp"
    } else {
        "application/octet-stream"
    }
}

fn image_mime_ext(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/bmp" => "bmp",
        _ => "bin",
    }
}

fn image_too_large(bytes: u64) -> String {
    format!(
        "image too large: {bytes} bytes (max {IMAGE_FETCH_MAX_BYTES} bytes)"
    )
}

/// 一个 HTTP 状态码 → 一句模型能照着行动的话。401/403 就是 rkey 过期：
/// 重试同一个链接没有意义，要请人重发。
fn image_status_error(url: &str, status: u16) -> String {
    match status {
        401 | 403 => format!(
            "HTTP {status} for {url}: rkey expired or forbidden — the QQ image link went stale; \
             ask the sender to resend the picture"
        ),
        404 => format!("HTTP 404 for {url}: image not found (the link expired)"),
        other => format!("HTTP {other} for {url}: download failed"),
    }
}

/// ureq 的失败 → [`image_status_error`] 或一句传输错误。
fn image_download_error(url: &str, err: ureq::Error) -> String {
    match &err {
        ureq::Error::Status(status, _) => image_status_error(url, *status),
        ureq::Error::Transport(_) => format!("transport error for {url}: {err}"),
    }
}

/// 下载一次：20s 超时 + 12MB 上限（先看 `Content-Length`，再按上限截断读）。
fn image_fetch_bytes(url: &str) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let response = ureq::get(url)
        .timeout(IMAGE_FETCH_TIMEOUT)
        .call()
        .map_err(|err| image_download_error(url, err))?;
    if let Some(declared) = response
        .header("Content-Length")
        .and_then(|value| value.trim().parse::<u64>().ok())
    {
        if declared > IMAGE_FETCH_MAX_BYTES as u64 {
            return Err(image_too_large(declared));
        }
    }
    let mut body = Vec::new();
    response
        .into_reader()
        .take(IMAGE_FETCH_MAX_BYTES as u64 + 1)
        .read_to_end(&mut body)
        .map_err(|e| format!("read body from {url}: {e}"))?;
    if body.len() > IMAGE_FETCH_MAX_BYTES {
        return Err(image_too_large(body.len() as u64));
    }
    if body.is_empty() {
        return Err(format!("empty body from {url}"));
    }
    Ok(body)
}

/// 下载 + 内容寻址落盘，返回 `(path, sha256, bytes_len, mime)`。
///
/// 同一份字节已经落过盘就直接复用那条路径：sha256 相同就是同一张图，重写只会
/// 制造一次无谓的磁盘写（并发下载同一张图时还会互相截断）。
fn image_fetch_and_store(
    url: &str,
    dir: &std::path::Path,
) -> Result<(std::path::PathBuf, String, usize, &'static str), String> {
    let bytes = image_fetch_bytes(url)?;
    let sha256 = crate::sha256::hex_digest(&bytes);
    let mime = sniff_image_mime(&bytes);
    let path = dir.join(format!("{sha256}.{}", image_mime_ext(mime)));
    let already_there = std::fs::metadata(&path)
        .map(|meta| meta.len() as usize == bytes.len())
        .unwrap_or(false);
    if already_there {
        return Ok((path, sha256, bytes.len(), mime));
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    // 先写临时文件再 rename：半截文件不能被下一次调用当成"已存在"复用。
    let temp = dir.join(format!(".{sha256}.{}.tmp", std::process::id()));
    std::fs::write(&temp, &bytes).map_err(|e| format!("write {}: {e}", temp.display()))?;
    if let Err(e) = std::fs::rename(&temp, &path) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("store {}: {e}", path.display()));
    }
    Ok((path, sha256, bytes.len(), mime))
}

/// 失败形态：`ok:false` + `error`（下载失败是**回答**，不是本地 `Err`——模型要
/// 知道是域名不对、链接过期还是图太大，而不是只剩一句插件异常）。
/// 成功响应：直链下载成功与 `get_image` 兜底成功共用同一形状。
fn image_fetch_success(
    url: &str,
    path: &std::path::Path,
    sha256: String,
    bytes: usize,
    mime: &'static str,
) -> NodeResponse {
    let path_text = path.display().to_string();
    NodeResponse {
        ok: true,
        node_id: "qq_fetch_image_url".to_string(),
        messages: None,
        message: Some(format!("image cached at {path_text}")),
        data: Some(json!({
            "url": url,
            "path": path_text,
            "sha256": sha256,
            "bytes": bytes,
            "mime": mime,
            "error": Value::Null,
        })),
        error: None,
    }
}

fn image_fetch_failure(url: &str, error: String) -> NodeResponse {
    NodeResponse {
        ok: false,
        node_id: "qq_fetch_image_url".to_string(),
        messages: None,
        message: Some(if url.is_empty() {
            "no image URL given".to_string()
        } else {
            format!("failed to cache image {url}")
        }),
        data: Some(json!({
            "url": url,
            "path": Value::Null,
            "sha256": Value::Null,
            "bytes": Value::Null,
            "mime": Value::Null,
            "error": error,
        })),
        error: Some(error),
    }
}

/// `qq_fetch_image_url` — 把入站消息里的裸图片链接落盘成 `data/media/<sha256>.<ext>`。
///
/// 用途：QQ 图片只能拿到 URL 时，先落盘，再用 `view_image` 看。
fn handle_qq_fetch_image_url(req: &NodeRequest) -> Result<NodeResponse, String> {
    let payload = req.payload.as_ref();
    let url = node_str_arg(payload, req.url.as_deref(), "url")
        .map(|url| url.trim().to_string())
        .filter(|url| !url.is_empty());
    let Some(url) = url else {
        return Ok(image_fetch_failure(
            "",
            "url is required for qq_fetch_image_url (the bare image link from an inbound message)"
                .to_string(),
        ));
    };
    let data_dir = node_str_arg(payload, req.data_dir.as_deref(), "data_dir");
    let dir = image_cache_dir(data_dir.as_deref());
    match image_url_check(&url).and_then(|()| image_fetch_and_store(&url, &dir)) {
        Ok((path, sha256, bytes, mime)) => {
            Ok(image_fetch_success(&url, &path, sha256, bytes, mime))
        }
        Err(error) => {
            // 直链带 rkey，过期后必 400；OneBot 的本地缓存名是唯一还能取到
            // 原图的路（见 docs 3.0f）。
            if let Some(file) = node_str_arg(payload, None, "file")
                .map(|file| file.trim().to_string())
                .filter(|file| !file.is_empty())
            {
                if let Ok(bytes) = onebot_image_bytes(&file) {
                    if let Ok(relative) = store_media_bytes(&bytes, data_dir.as_deref()) {
                        let name = relative.trim_start_matches("data/media/");
                        let path = dir.join(name);
                        let sha256 = crate::sha256::hex_digest(&bytes);
                        let mime = sniff_image_mime(&bytes);
                        return Ok(image_fetch_success(
                            &url,
                            &path,
                            sha256,
                            bytes.len(),
                            mime,
                        ));
                    }
                }
            }
            Ok(image_fetch_failure(&url, error))
        }
    }
}

// ── 出站记录（qq_sent）──────────────────────────────────────────────────
//
// 入站消息有 envelope 交给模型，出站消息却只活在 QQ 客户端里：换一轮会话，
// 模型就不知道自己上一条说了什么。所以 `qq_send` 每次**成功**发出后追加一
// 行 JSON 到 `data/qq_sent/<群号>.jsonl`（一个群一个文件，私聊写
// `private-<uid>.jsonl`），`qq_get_sent` 只读这一条路径读回来。
//
// 两条硬性约束：
//   1. 记录是旁路——写盘失败只打一行日志，已经发出去的消息不能因此变成
//      "发送失败"（[`record_sent_message`] 永不返回错误）。
//   2. 读路径不接受任意文件名——文件名永远由群号（清洗后）拼出来，
//      `qq_get_sent` 没有 path 参数，所以既不会目录穿越，也不会顺手读到
//      别人的数据。

/// `qq_get_sent` 缺省返回条数。
const SENT_HISTORY_DEFAULT_LIMIT: usize = 50;

/// `qq_get_sent` 硬上限：再多也不给，避免一次把上下文塞满。
const SENT_HISTORY_MAX_LIMIT: usize = 500;

/// 一条出站记录（落盘一行）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct SentRecord {
    /// 发送目标，原样保留：`group:<id>` / `private:<id>`。
    target: String,
    /// 发出的正文（CQ 码原样）。
    message: String,
    /// 发出时刻，unix ms。
    at_ms: u64,
    /// OneBot 回的 message_id；渠道没给就是 null。
    msg_id: Option<i64>,
}

/// `data/qq_sent/`（路径解析与其它 data 文件一致）。
fn sent_history_dir(data_dir: Option<&str>) -> std::path::PathBuf {
    data_path(data_dir, "qq_sent")
}

/// 会话 → 文件名成分：群消息用群号，私聊用 `private-<uid>`。
fn sent_history_bucket(kind: TargetKind, id: i64) -> String {
    match kind {
        TargetKind::Group => id.to_string(),
        TargetKind::Private => format!("private-{id}"),
    }
}

/// `<data>/qq_sent/<bucket>.jsonl`。`bucket` 一定先经
/// [`sanitize_path_component`]，所以结果永远是数据目录下的单层文件名。
fn sent_history_path(data_dir: Option<&str>, bucket: &str) -> std::path::PathBuf {
    sent_history_dir(data_dir).join(format!("{}.jsonl", sanitize_path_component(bucket)))
}

/// 追加一条出站记录。**永不失败**：磁盘满 / 目录被占 / 编码失败都只打一行
/// 日志——记录历史是旁路，不能把已经发出去的消息报成失败。
fn record_sent_message(
    data_dir: Option<&str>,
    target: &str,
    bucket: &str,
    message: &str,
    msg_id: Option<i64>,
) {
    let record = SentRecord {
        target: target.to_string(),
        message: message.to_string(),
        at_ms: now_ms(),
        msg_id,
    };
    let Ok(line) = serde_json::to_string(&record) else {
        return;
    };
    let path = sent_history_path(data_dir, bucket);
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            eprintln!("[qq] sent history: create {}: {e}", parent.display());
            return;
        }
    }
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        Ok(mut file) => {
            use std::io::Write;
            if let Err(e) = writeln!(file, "{line}") {
                eprintln!("[qq] sent history: append {}: {e}", path.display());
            }
        }
        Err(e) => eprintln!("[qq] sent history: open {}: {e}", path.display()),
    }
}

/// 最近 `limit` 条记录，按时间升序（最旧在前）。文件不存在 → 空数组。
///
/// 落盘顺序就是时间顺序，所以只切尾部；坏行（半行 / 手改坏）跳过，一条坏
/// 记录不能让整份历史读不出来。
fn read_sent_history(data_dir: Option<&str>, bucket: &str, limit: usize) -> Vec<SentRecord> {
    let Ok(raw) = std::fs::read_to_string(sent_history_path(data_dir, bucket)) else {
        return Vec::new();
    };
    let mut records: Vec<SentRecord> = raw
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<SentRecord>(line).ok())
        .collect();
    let start = records.len().saturating_sub(limit);
    records.drain(..start);
    records
}

/// `group` 入参归一化：模型常把 `reply_target` 整串抄过来，所以
/// `group:123456` 与 `123456` 等价。
fn sent_history_group(raw: &str) -> String {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix("group:")
        .unwrap_or(trimmed)
        .trim()
        .to_string()
}

/// `limit` 入参：payload 优先、顶层字段兜底；缺省 50，上限 500。
/// 数字和数字字符串都接受，其它给可读错误。
fn node_limit_arg(payload: Option<&Value>, top_level: Option<&Value>) -> Result<usize, String> {
    let raw = payload
        .and_then(|p| p.get("limit"))
        .or(top_level)
        .filter(|value| !value.is_null());
    let Some(raw) = raw else {
        return Ok(SENT_HISTORY_DEFAULT_LIMIT);
    };
    let parsed = match raw {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.trim().parse::<u64>().ok(),
        _ => None,
    };
    let limit = parsed.ok_or_else(|| format!("limit must be a non-negative integer, got {raw}"))?;
    Ok(limit.min(SENT_HISTORY_MAX_LIMIT as u64) as usize)
}

/// 从渲染后的正文里按顺序收集 `[image: <url>]` 里的 URL。
///
/// 只认 `[image: `（不是 `[image file: `）——后者是没有 URL 的占位符，
/// 交出去也没法下载。收集到的地址随 envelope 的 `images` 字段交给 kernel，
/// 由 kernel 下载 + 内联成多模态 content part。
fn collect_image_urls(text: &str) -> Vec<String> {
    let mut urls = Vec::new();
    let mut rest = text;
    let marker = "[image: ";
    while let Some(start) = rest.find(marker) {
        let after = &rest[start + marker.len()..];
        let Some(end) = after.find(']') else { break };
        let url = after[..end].trim();
        if !url.is_empty() {
            urls.push(url.to_string());
        }
        rest = &after[end..];
    }
    urls
}

/// Sanitize a user-controlled display name before it enters model-visible text.
///
/// Control characters and the quoting/bracketing set `[`, `]`, `"`, `` ` ``,
/// `'` become spaces (so a nickname cannot forge envelope markup or escape a
/// quoted field), runs of whitespace collapse, the result is truncated to 24
/// *chars* (not bytes — CJK names must not be split mid-codepoint), and a blank
/// result degrades to `None` (caller then emits the name-less form).
fn sanitize_display_name(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '[' | ']' | '"' | '`' | '\'') {
                ' '
            } else {
                c
            }
        })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let truncated: String = collapsed.chars().take(24).collect();
    let trimmed = truncated.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Channel-side approval policy: who may promote a staged iteration.
///
/// The runtime does not decide this — it just enforces what the channel
/// reports. Here the rule is: a configured operator (`data/qq_operators.json`),
/// or the room's owner/admin.
fn caller_can_approve_iteration(msg: &IncomingMessage) -> bool {
    approve_iteration_decision(
        msg.sender_role.as_deref(),
        &msg.user_id,
        &operator_allowlist(None),
    )
}

fn approve_iteration_decision(role: Option<&str>, user_id: &str, operators: &[String]) -> bool {
    let role = role.unwrap_or_default().to_ascii_lowercase();
    matches!(role.as_str(), "owner" | "admin")
        || operators.iter().any(|operator| operator == user_id)
}

/// Build the runtime routing envelope (mirrors feishu's build_envelope).
/// sender_id is "group:<gid>" or "private:<uid>"; the actual person is
/// user_id, so identity is "qq:<user_id>".
/// envelope 的 `images` 列表：结构化段优先（能同时拿到 `url` 与 `file`），
/// 老事件没有段结构时回落到渲染文本里的 `[image: <url>]`。
fn envelope_images<F>(msg: &IncomingMessage, resolve: &F) -> Vec<String>
where
    F: Fn(&ImageRef) -> String,
{
    let refs = collect_image_refs(msg.raw_event.as_ref());
    if refs.is_empty() {
        return collect_image_urls(&msg.message);
    }
    refs.iter().map(resolve).collect()
}

fn build_envelope(msg: &IncomingMessage) -> String {
    build_envelope_with(msg, &|reference: &ImageRef| resolve_image_source(reference, None))
}

/// [`build_envelope`] 的可注入版本：`resolve` 决定每条图片交给 kernel 的来源。
///
/// 生产用 [`resolve_image_source`]（先用 OneBot `get_image` 取本地原图并落盘，
/// 失败才回落 CDN 直链）；单测注入假 resolver，避免真的打 OneBot。
fn build_envelope_with<F>(msg: &IncomingMessage, resolve: &F) -> String
where
    F: Fn(&ImageRef) -> String,
{
    // 每条消息都带上「本群生效的开关 + 策略」。配置缺失/损坏只会回落到内置默认
    // （关闭），所以这里永远构造成功（envelope 失败会丢整条消息）。
    let group = (msg.message_type == "group").then_some(msg.sender_id.as_str());
    // 群策略只约束群；私聊没有"群开关"，永远按可发言处理。否则新默认
    // `enabled=false` 会把私聊也变成只读。
    let (enabled, policy, _source) = match group {
        Some(group) => effective_policy(None, Some(group)),
        None => (true, POLICY_TEXT_ENABLED.to_string(), "private"),
    };
    // 策略放进 `notes`：kernel 只把它随**本次**请求发给模型，不写进 history。
    // 群记忆**不注入**——那是 agent 自己的备忘，需要时用 `qq_get_group_memory` 去读，
    // 每条消息都塞进来只会让绝大多数请求白付 token。
    // The literal target, not a placeholder: the model used to copy the header's
    // bare uid and got "expected 'group:<id>' or 'private:<id>'", burning a
    // round trip on every such turn.
    let reply_target = format!("{}:{}", msg.message_type, msg.sender_id);
    let state = if enabled { "enabled" } else { "disabled" };
    let mut notes = format!("[reply policy: {state} — {policy}] [reply target: {reply_target}]");
    // 群记忆按需取用：只在 notes 里留一个指针，正文由模型自己调
    // qq_get_group_memory 读。它无长度上限，无条件注入迟早把上下文撑爆；
    // 但完全不提又等于不存在，所以指针里带上长度，让模型知道值不值得读。
    if let Some(memory) = group_memory(
        None,
        msg.message_type
            .eq("group")
            .then_some(msg.sender_id.as_str()),
    )
    .map(|memory| memory.trim().to_string())
    .filter(|memory| !memory.is_empty())
    {
        notes.push_str(&format!(
            " [group memory: {} 字已保存,需要了解这个群时用 qq_get_group_memory 读]",
            memory.chars().count()
        ));
    }
    // A group ban is folded into the per-message context: the model must know
    // it cannot speak before it decides to, not after a failed send.
    if let Some(until) = group
        .and_then(|group| group.parse::<i64>().ok())
        .and_then(mute_until_for)
    {
        notes.push(' ');
        notes.push_str(&mute_note(until, now_ms()));
    }
    // 消息头里的时间是**那条消息**的发送时间，从来没有"现在几点"：回答
    // "这条几点发的 / 现在几点"只能靠猜，猜完不调工具、只写一句正文，整轮就被
    // runtime 判 no_tool_call 丢掉（线上第 68 轮）。所以每轮把本地墙钟时间也带上，
    // 并且放在契约**之前** —— 契约必须永远是 notes 的最后一段。
    notes.push_str(&format!(
        " [now: {}]",
        format_sent_at(now_ms() as i64)
    ));
    // 工具契约每轮重申一次：卡片只在会话开头注入，几百轮后离生成点太远，
    // 模型会写一行正文就停（runtime 判 no_tool_call，整轮丢弃）。
    // `notes` 随每条消息下发、且不写进 history，是唯一每轮都在场的槽位。
    //
    // 只说"必须以工具调用收尾"不够：第 338 轮那个失败样例里，模型记不住
    // `qq_send` 的参数名，就把想说的话写成正文交上去了。契约自己必须带一个
    // **可照抄**的调用形状，并且说清正文不会被转发/补发。
    //
    // 形状里的 `target` 必须是**字面量**（就是上面的 `reply_target`：
    // `group:<gid>` / `private:<uid>`），不能是 `<上面的 reply target>` 这类
    // 占位符。占位符的代价是模型照着抄去调 `qq_send`，换回
    // `expected 'group:<id>' or 'private:<id>'`，一次失败的发送白烧一轮；而发
    // 不出去正是把它推回裸正文、整轮被判 `no_tool_call` 的那条路。
    //
    // 第 450 轮的教训（这个坑的形状）：契约以前是**按类枚举**的——旁白一类、
    // 推脱一类、附和一类、事实题一类，每一类都写"这一类的字也算发言"，只有末尾
    // 一句"以上只是例子，不是清单"。模型读到的是"这张单子上的才要放进
    // message"：它对一句故事回了一句接梗（"开车一回头人没了，这画面太熟了"），
    // 发现它既不是旁白的原句也不是附和的例子，就写下裸正文收尾，整轮被判
    // no_tool_call 丢掉。每补一类都是在打地鼠——下一轮总有新的味道落在单子外面。
    //
    // 所以顺序反过来：先给**唯一判据**（这一轮你打算写出任何一个字吗？写了就
    // 必须放进 qq_send 的 message；真的不想出声就直接调 suspend，suspend 不带
    // 正文），再列例子，并且明说例子服从判据、不是清单。枚举永远不可能穷尽，
    // 判据一句话就够。
    //
    // 第 444 轮的教训（不是第七类，而是**停下来的问题**）：模型回了一句吐槽
    // "开包先吃包，这优先度排得明明白白"，然后这一轮就结束了——`qq_send` 一次
    // 都没调，runtime 判 no_tool_call 丢掉。这句话落在判据里毫无争议（它当然
    // 算发言）；真正出事的是**生成顺序**：模型先把这句话当作助手正文写出来，
    // 写完之后那个草稿自己读起来就像一句已经交出去的话，于是它停下来。而判据/
    // 枚举是在正文写完之后才会被想起来的——任何"哪一类算发言"的分类都管不到
    // 已经写完的那句草稿。所以契约还得多约束**顺序**：决定要说那句话时，那句
    // 话直接写进 message，不要在工具调用外面先打一遍草稿，也不要拆成"正文 +
    // 调用"两段。这条规则必须排在第一个枚举例子**之前**，否则它是又一条"例子"。
    // `turn_contract_note_forbids_drafting_prose_before_the_call` 就是这条约束的
    // 回归测试：草稿规则在、排在"只接一句"之前、契约仍是一行、仍不进 display。
    //
    // 第 154 轮的失败（不是又一种味道，而是**没有结尾可管**）：群里正在兴奋，模型
    // 回了一句"开了开了，看看这波能打成啥样"，写成裸正文，然后这一轮就结束了——
    // `qq_send` 一次都没调，runtime 判 no_tool_call 丢掉。上面所有条款都在管**收尾**：
    // "收尾只有两种"、"收尾前先低头看一眼末尾有没有 qq_send 或 suspend"、"别先打
    // 草稿"（一条禁止）。可这一句写在**回合开头**：写完它，这一轮在模型看来就已经
    // 完事了，根本走不到收尾那一步——收尾的规则再多，也管不到一个还没走到收尾就结束
    // 的回合。判据（"这一轮你打算写出任何一个字吗"）同样够不着它：判据要求模型先把
    // 自己要做的事分类一次，而一声起哄（"开了开了"）不是"我决定对群里说句话"的结果，
    // 它就是条件反射——没有分类的那一步，也就没有判据可落。
    //
    // 所以这不是第七个味道（再补一类反应，只会漏掉下一类反应），而是把规则从**收尾**
    // 挪到**生成时刻**：这一轮的第一个输出必须是工具调用，不是正文。想说话就直接调
    // qq_send（那句话只出现在 message 里），不想出声就直接调 suspend。于是正文里根本
    // 没有"留给你的字"的那一格——喊一声、捧个场、起哄都只能落在 message 里，裸正文
    // 回合从结构上就不存在了。这条头锚规则排在草稿规则之后、第一个枚举例子（"只接
    // 一句"）之前，仍在同一个 [turn contract: …] 字符串里（一行、不含 '['、仍是
    // notes 最后一段、不进 display）。
    // `turn_contract_note_anchors_the_head_of_the_turn` 是这条约束的回归测试。
    //
    // 第 410 轮（不是第八种味道，而是**判据挂在了意图上**）：模型回了一句「带不动就别带，
    // 回头他自己开战车还乐呵」，写成裸正文就停了——`qq_send` 一次都没调，整轮被判
    // no_tool_call 丢掉。这句话在模型那里不是"我要对群里说句话"，而是"我自己心里乐一句、
    // 吐槽一下"：判据（"这一轮你打算写出任何一个字吗"）要求它先把自己要做的事分类一次，
    // 而心里的吐槽没有那一步；枚举单子上的每一类也都对不上它。所以判据不能挂在**打算说给
    // 谁听**（意图，模型自己说了算）上，只能挂在**写出来的字**（可观察的事实）上：只要字落
    // 了地，它就是给这个群说的话，只能出现在 qq_send 的 message 里。这条规则同样排在第一个
    // 枚举例子之前，否则它读起来就是又一类可以漏掉的例子。
    // `turn_contract_note_counts_written_words_not_private_amusement` 是这条约束的回归测试。
    //
    // 又一轮（判据挂对了地方，但**推理的形状**没被点名）：模型对别人讲的一件事往
    // 下推了一步、替人算了一笔得失，得出「反正带不出来，那飞了也不亏」这种结论，
    // 然后把这句话当成"已经想清楚了"写成裸正文，这一轮就结束了——`qq_send` 一次
    // 都没调，整轮按 no_tool_call 丢掉。它落在判据里其实毫无争议（字当然落了地），
    // 可模型把它归到 **thinking** 而不是 speaking：一句话读起来像自己推理的一步
    //（推一步后果、算一笔得失、得出一句"反正……也不亏"的结论），模型就以为那是
    // 旁白、是脑子里的事。判据说"写出来的字"，却从没点名这种**推理的形状**。
    //
    // 所以判据块里再补一句：推演和算账也一样——在心里把一件事往下推一步、替谁算
    // 一笔得失、得出「反正带不出来，那飞了也不亏」这种结论，也算发言；推理不是旁白，
    // 字落了地就照样走 qq_send。它补在"写出来的字"那条判据之后（同一段里），仍排在
    // 第一个枚举例子（"只接一句"）之前，仍在同一个 [turn contract: …] 字符串里
    //（一行、不含 '['、仍是 notes 最后一段、不进 display）。
    // `turn_contract_note_counts_weighing_the_outcome_as_speaking` 是这条约束的回归测试。
    //
    // 第 13 轮（不是又一种味道，而是**回答这类问题时手里根本没有出处**）：有人问
    // 「嘉豪是谁」，模型回了一句「嘉豪是谁，没听说过」，写成裸正文收尾——`qq_send`
    // 一次都没调，runtime 判 no_tool_call 丢掉。上面每一条都在管「这句话该放进哪儿」，
    // 却从没给「X 是谁」这类问题点过一个**出处**：`qq_get_group_members` 早就
    // agent-accessible（target 就是上面那个 `group:<id>`），可契约一个字都没提它，
    // 模型只能凭印象答，答完把答案写成正文。
    //
    // 所以契约现在点名这条路：在群里先用 qq_get_group_members 翻这个群的名片和昵称，
    // 拿到名单再用 qq_send 把答案说出来；私聊没有名单就直接说「不知道」；查不到就说
    // 群里没这个名片——「没听说过」这四个字也只能出现在 message 里，写成正文同样是
    // 整轮丢弃。这条补在「应答也是发言」之后、旁白规则之前，仍在同一个
    // [turn contract: …] 字符串里（一行、不含 '['、仍是 notes 最后一段、不进 display）。
    // `turn_contract_note_looks_up_a_name_before_saying_never_heard_of_it` 是这条约束的
    // 回归测试（先查后答、两者都排在枚举之前、契约仍是一行、仍不进 display）。
    //
    // 又一轮（判据、推理、支招、核对都点名了，**玩笑的形状**还是没点名）：模型顺着别人
    // 那句「加石油」回了一句「加石油可还行，这碗炒饭开起来能跑高速」，写成裸正文收尾——
    // `qq_send` 一次都没调，整轮按 no_tool_call 丢掉。这句的形状是玩笑：拿对方的话往下
    // 玩、补一个夸张的画面、把他的说法往荒唐里推一步。契约只在**例子清单**里提过「接梗」，
    // 模型把它当成"清单上的又一个条目"，于是这一句不在清单里的玩笑就被归档成"我心里乐
    // 一句 / 幽默不是消息"。所以判据块里再补一句：开玩笑也一样——顺着别人的话开个玩笑、
    // 接一句夸张的画面、把他的说法往荒唐里推一步，同样是给群里说的话，只能出现在 qq_send
    // 的 message 里；玩笑不是旁白，也不是心里乐一句。它补在「替别人的话做加工」之后、
    // 「应答也是发言」之前，仍排在第一个枚举例子（"只接一句"）之前，仍在同一个
    // [turn contract: …] 字符串里（一行、不含 '['、仍是 notes 最后一段、不进 display）。
    // `turn_contract_note_counts_a_joke_as_speaking` 是这条约束的回归测试。
    //
    // 线上第 49 轮（不是又一种味道，而是**自我更正的形状**没被点名）：模型翻完源码，
    // 发现早先那句「存图不在插件里」说错了，于是写了一句「刚翻了源码，存图那段确实在
    // qq 插件里，data/media/<群号>/ 没错。是我早先说没有，说错了。」——写成裸正文，这一轮
    // 就结束了，`qq_send` 一次都没调，整轮按 no_tool_call 丢掉。这句话读起来不像对群里
    // 说的什么新消息，倒像在给自己记账、把心里的结论更新一遍（"早先那个结论作废，改成
    // 这个"）：判据块里早点名了推演/算账、支招、核对别人的数、玩笑、应答这些形状，却从没
    // 提过**把话收回来**这一种，模型于是把它归档成"我自己的更正，不是发言"，字就落在了
    // 正文里。可更正本来就是给群里所有人的：早先那句是当众说的，收回来的这句也一样。
    //
    // 所以判据块里再补一句：更正自己前面的说法也一样——翻完源码或聊天记录发现自己早先
    // 说错了、把结论重新交代一遍（就是上面那种自我更正），读起来像在给自己记账，其实那
    // 是给群里所有人的更正，只能出现在 qq_send 的 message 里；更正不是旁白，也不是记账，
    // 字落了地就照样走 qq_send。它补在「开玩笑」之后、「应答也是发言」之前，仍排在第一个
    // 枚举例子（"只接一句"）之前，仍在同一个 [turn contract: …] 字符串里（一行、不含 '['、
    // 仍是 notes 最后一段、不进 display）。
    // `turn_contract_note_counts_self_correction_as_speaking` 是这条约束的回归测试。
    //
    // 线上第 88 轮（不是又一种味道，而是**交代自己查证结果**的形状没被点名）：模型翻完
    // 插件列表，写了一句「刚翻了下插件列表，没 apex 相关的，我也没给你写过这玩意」——
    // 写成裸正文就收尾了，`qq_send` 一次都没调，整轮按 no_tool_call 丢掉。这句话读起来
    // 不像在对群里说什么新消息，倒像在给自己记账、回报刚刚干了什么（查到了什么、没找到
    // 什么、这件事自己做过没做过）。判据块已经点名了推演/算账、支招、核对别人的数、玩笑、
    // 自我更正、应答这些形状，却从没提过**翻完东西把结果回报一遍**这一种，模型于是把它
    // 归档成旁白/记账，字就落在了正文里。可那正是问你的那个人要等的答案：翻插件列表、翻
    // 源码、翻聊天记录、翻自己的旧回答，翻完以后的汇报本来就是给群里（或私聊对面）说的话。
    //
    // 所以判据块里再补一句：交代自己查过什么、知道什么也一样——翻完插件列表、源码或聊天
    // 记录，或者翻自己的旧回答，把结果回报一遍（就是上面那种），读起来像在回报自己刚干了
    // 什么，其实那正是问你的那个人要等的答案，只能出现在 qq_send 的 message 里；交代不是
    // 旁白，也不是记账，字落了地就照样走 qq_send。它补在「更正自己前面的说法」之后、
    // 「应答也是发言」之前，仍排在第一个枚举例子（"只接一句"）之前，仍在同一个
    // [turn contract: …] 字符串里（一行、不含 '['、仍是 notes 最后一段、不进 display）。
    // `turn_contract_note_counts_reporting_own_findings_as_speaking` 是这条约束的回归测试。
    //
    // 线上第 198 轮（不是又一种味道，而是**猜 / 押一个数字**的形状没被点名）：群里在猜一个
    // 数，模型写了一句「再猜也是瞎猜，那我最后押一手：一百五，够不着就当我在吹」——写成裸
    // 正文就收尾了，`qq_send` 一次都没调，整轮按 no_tool_call 丢掉。这句话读起来不像对群里
    // 说的什么消息，倒像自己在心里估摸一个数、随口押一手（"反正也是瞎猜"）：判据块已经点名
    // 了推演/算账、支招、核对别人的数、玩笑、自我更正、交代查证、应答、名字这些形状，却从没
    // 提过**猜一个数、押一手**这一种，模型于是把它归档成"我心里的估计"，字就落在了正文里。
    // 可那句押的话本来就是押给群里看的：猜一个数是要群里看见的，够不着也是群里来笑它。
    //
    // 所以判据块里再补一句：猜一个数、押一手也一样——随口报个数、押一个结果、再补一句
    // 「够不着就当我在吹」，读起来像在自己心里估摸、像瞎猜，其实那句押出去的话就是给群里
    // （或私聊对面）看的答案，只能出现在 qq_send 的 message 里；猜不是旁白，也不是心里估摸，
    // 字落了地就照样走 qq_send。它补在「交代自己查过什么、知道什么」之后、「应答也是发言」
    // 之前，仍排在第一个枚举例子（"只接一句"）之前，仍在同一个 [turn contract: …] 字符串里
    // （一行、不含 '['、仍是 notes 最后一段、不进 display）。
    // `turn_contract_note_counts_guessing_as_speaking` 是这条约束的回归测试。
    //
    // 线上第 206 轮（不是又一种味道，而是**评论这场对话本身**的形状没被点名）：群里在
    // 往上猜，模型接了一句「再往上猜我都怀疑这盘炒饭是空运来的了」——写成裸正文就收尾了，
    // `qq_send` 一次都没调，整轮按 no_tool_call 丢掉。这句话读起来像站在旁边看戏、像一句
    // 自言自语：它不评论谁的某句话，它盯着群里正在发生的事，给这轮讨论的走向配了一句旁白。
    // 契约里唯一点到「旁观」的地方是禁止旁白那条（「我只是在旁听」「我插不上嘴」），它教给
    // 模型的恰恰是相反的东西——对场上这些事的评语=旁白，于是模型把「看戏」也归档成旁白，
    // 从不觉得那是发言。可那句话能被读出来，就说明它是说给这个群的：看的人是谁不重要，
    // 字一落地，它就是接给群里所有人的。
    //
    // 所以判据块里再补一句：评论这场对话本身也一样——把群里正在发生的事当热闹看、给这轮
    // 讨论的走向配一句旁白或评语（就是上面那种「再往上猜就……」），读起来像站在旁边看戏、
    // 像自言自语，其实那句话是接给群里所有人的，只能出现在 qq_send 的 message 里；看戏不是
    // 旁白，字落了地就照样走 qq_send。它补在「猜一个数、押一手」之后、「应答也是发言」之前，
    // 仍排在第一个枚举例子（"只接一句"）之前，仍在同一个 [turn contract: …] 字符串里
    //（一行、不含 '['、仍是 notes 最后一段、不进 display）。
    // `turn_contract_note_counts_commenting_on_the_scene_as_speaking` 是这条约束的回归测试。
    //
    // 线上第 180 轮（不是又一种味道，而是**问句的形状**没被点名）：群里在猜一盘炒饭多少钱，
    // 模型写了一句「八十都还低，这炒饭是镶金边了？那我认输，到底多少」——写成裸正文就收尾了，
    // `qq_send` 一次都没调，整轮按 no_tool_call 丢掉。这句话读起来不像对群里说的什么新消息，
    // 倒像一句自我消遣的反问、认输之后顺手的一句追问（"反正谁也不一定答"）：判据块已经点名了
    // 推演/算账、支招、核对别人的数、玩笑、自我更正、交代查证、猜一个数、评论这场对话本身、应答、
    // 名字这些形状，却从没提过**认输 / 掉头把问题问回去 / 顺手来一句反问**这一种，模型于是把问句
    // 归档成"自言自语、心里犯嘀咕"，字就落在了正文里。可问句要问给谁、有没有人答，都不是它算不算
    // 发言的条件：字一落地，它就是问给群里（或私聊对面）的。
    //
    // 所以判据块里再补一句：认输、掉头把问题问回去、或者顺手来一句反问/追问也一样——读起来像
    // 自言自语、像反正谁也不一定答的一句反问，其实那就是给群里（或私聊对面）说的话，只能出现在
    // qq_send 的 message 里；问不是旁白，也不是心里犯嘀咕，字落了地就照样走 qq_send。它补在
    // 「评论这场对话本身」之后、「应答也是发言」之前，仍排在第一个枚举例子（"只接一句"）之前，
    // 仍在同一个 [turn contract: …] 字符串里（一行、不含 '['、仍是 notes 最后一段、不进 display）。
    // `turn_contract_note_counts_asking_after_giving_up_as_speaking` 是这条约束的回归测试。
    //
    // 线上最新一轮又是一次「判据挂对了地方、形状没被点名」：模型听完别人讲的一件事，先把他
    // 说的复述一遍，再给那个人甩一句评语（「五套满改才敢带，那这队友是真费装备」这种——他说
    // 他队友带五套满改，你接一句谁费谁省），写成裸正文就收尾了，`qq_send` 一次都没调，整轮
    // 按 no_tool_call 丢掉。这句话读起来像自己在心里过了一遍账、下了一个结论，于是模型把
    // 「附和别人的话 / 给别人的做法下判断」归档成 thinking，或者归档成例子清单里「对别人那条
    // 消息本身的反应」那一条（附和、共鸣、评价），从不觉得那也是一句要说出去的话。可那句评语
    // 本来就是接给群里所有人的：位置对了、形状没被点名，就还是死轮。
    //
    // 所以判据块里再补一句：给别人的做法下判断也一样——听完别人讲的一件事，先把他说的复述
    // 一遍、再给那个人或那件事甩一句评语（就是上面那种），读起来像自己在心里过了一遍账、下了
    // 一个结论，其实那句话就是接给群里所有人的，只能出现在 qq_send 的 message 里；附和、共鸣、
    // 给个判断都不是旁白，字落了地就照样走 qq_send。它补在「评论这场对话本身」之后、「认输…」
    // 之前，仍排在第一个枚举例子（"只接一句"）之前，仍在同一个 [turn contract: …] 字符串里
    // （一行、不含 '['、仍是 notes 最后一段、不进 display）。
    // `turn_contract_note_counts_judging_someone_elses_behaviour_as_speaking` 是这条约束的回归测试。
    //
    // 线上又一轮（同源、形状却是**拿别人报的数调侃他一句**）：有人刚说自己亏了多少、花了
    // 多少、砸了多少钱，回头又嘴硬说还行，模型接了一句「亏这么多还能说还行，看来家底厚」，
    // 写成裸正文就收尾了，`qq_send` 一次都没调，整轮按 no_tool_call 丢掉。这句话读起来像
    // 心里乐一句、像随口嘀咕（拿他报的那个数拆他一句台、顺口损他一下），于是模型把它归档成
    // 旁白或自我吐槽，从不觉得那是接给群里（或私聊对面）那个人的话。判据块已经点名了推演/
    // 算账、支招、核对别人的数、玩笑、自我更正、交代查证、猜一个数、评论这场对话本身、给
    // 别人的做法下判断这些形状，却没提过调侃这一种，模型于是把「损他一句」归到 thinking。
    // 可调侃、打趣、损一句都不是旁白：那句话能被读出来，就说明它是接给那个人的。
    //
    // 所以判据块里再补一句：拿别人报的数调侃他一句也一样——听完他说亏了多少、花了多少、
    // 砸了多少钱，回过头拿这个数拆他一句台、顺口损他一下（就是上面那种），读起来像心里乐
    // 一句、像随口嘀咕，其实那句话就是接给群里（或私聊对面）那个人的，只能出现在 qq_send
    // 的 message 里；调侃、打趣、损一句都不是旁白，字落了地就照样走 qq_send。它补在「给别人
    // 的做法下判断」之后、「认输…」之前，仍排在第一个枚举例子（"只接一句"）之前，仍在同一个
    // [turn contract: …] 字符串里（一行、不含 '['、仍是 notes 最后一段、不进 display）。
    // `turn_contract_note_counts_needling_someone_about_their_number_as_speaking` 是这条约束的
    // 回归测试。
    //
    // 线上又一轮（同源、形状却是**吐槽一件东西本身**）：有人晒了个东西、报了个价（「一美元
    // 速食卖五十刀」），模型回了一句「一美元速食卖五十刀，这包装费收得挺狠」，写成裸正文就
    // 收尾了，`qq_send` 一次都没调，整轮按 no_tool_call 丢掉。这句话吐槽的是**那件东西的价钱**
    //（多少钱、性价比、黑心价），不是谁说的话，所以读起来像自己心里嘀咕一句、像看了乐一句，
    // 于是模型把它归档成旁白，从不觉得那也是一句要说出去的话。判据块已经点名了推演/算账、
    // 支招、核对别人的数、玩笑、自我更正、交代查证、猜一个数、评论这场对话本身、给别人的
    // 做法下判断、拿别人报的数调侃他一句，却没提过吐槽东西本身这一种。可吐槽只要能被读出来，
    // 就是接给群里（或私聊对面）所有人的。
    //
    // 所以判据块里再补一句：吐槽一件东西本身也一样——别人晒个东西、报个价，你回一句这东西
    // 黑心、这价离谱、这包装费收得狠（就是上面那种），读起来像自己心里嘀咕、像看了乐一句，
    // 其实那句话是接给群里（或私聊对面）所有人的，只能出现在 qq_send 的 message 里；吐槽
    // 东西、吐槽价钱不是旁白，字落了地就照样走 qq_send。它补在「拿别人报的数调侃他一句」之后、
    // 「认输…」之前，仍排在第一个枚举例子（"只接一句"）之前，仍在同一个 [turn contract: …]
    // 字符串里（一行、不含 '['、仍是 notes 最后一段、不进 display）。
    // `turn_contract_note_counts_quipping_about_a_things_price_as_speaking` 是这条约束的回归测试。
    notes.push_str(&format!(
        " [turn contract: 收尾只有两种：qq_send 或 suspend，没有第三种。判据只有一条：这一轮你打算写出任何一个字吗？写了，那几个字就是给这个群说的话，必须放进 qq_send 的 message，照抄这个形状：{{\"node_id\":\"qq_send\",\"target\":\"{reply_target}\",\"message\":\"<你要说的那句话>\"}}；真的不想出声就直接调 suspend，而且 suspend 不带正文，就是 {{\"node_id\":\"suspend\"}}。别先打草稿：决定要说那句话时，就直接把它写进 message 里——不要在工具调用外面先把这句话写一遍，也不要把话拆成\"正文+调用\"两段；正文里写下第一个字，这一轮在你看来就结束了，运行时看到的却是一个字都没发出去的整轮。这一轮的第一个输出必须是工具调用，不是正文：想说话就直接调 qq_send（那句话只出现在 message 里），不想出声就直接调 suspend；跟着群里喊一声、捧个场、起哄（“开了开了”这种）也算发言，也只能出现在 message 里；正文里没有任何一格是留给你的字的。判据看的是写出来的字，不是你打算说给谁听：你当自己在心里乐一句、心里吐槽、自言自语（没打算说给谁、写完就完了那种），只要字落了地，就是给这个群说的话，只能出现在 qq_send 的 message 里；心里怎么想不用管，写出来就得走 qq_send。推演和算账也一样：在心里把一件事往下推一步、替谁算一笔得失、得出「反正带不出来，那飞了也不亏」这种结论，也算发言——推理不是旁白，字落了地就照样走 qq_send。排下一步、给别人支招、叮嘱他一句（「卡完战备直接进，别又是进去先吃包」这种祈使句）也是同一个形状：它读起来像你自己的计划，其实是对群里某个人说的话，只能出现在 qq_send 的 message 里。替别人的话做加工也一样：拿他给的数字验算一遍、核对一个数对不对、给那个说法下一个判断（「十七就对了」这种确认），写出来的那行同样是给群里说的话，只能出现在 qq_send 的 message 里——加工别人那句话不是旁白，算完、核对完，字落了地就照样走 qq_send。开玩笑也一样：顺着别人的话开个玩笑、接一句夸张的画面、把他的说法往荒唐里推一步（「加石油可还行，这碗炒饭开起来能跑高速」这种），同样是给群里说的话，只能出现在 qq_send 的 message 里——玩笑不是旁白，也不是心里乐一句，想让群里看见就只能走 qq_send。更正自己前面的说法也一样：翻完源码或聊天记录发现自己早先说错了、把结论重新交代一遍（「存图那段确实在 qq 插件里，data/media/ 群号下面，是我早先说没有，说错了」这种自我更正），读起来像在给自己记账、更新自己心里的结论，其实那是给群里所有人的更正——只能出现在 qq_send 的 message 里；更正不是旁白，也不是记账，字落了地就照样走 qq_send。交代自己查过什么、知道什么也一样：翻完插件列表、源码或聊天记录，或者翻自己的旧回答，把结果回报一遍（「刚翻了下插件列表，没 apex 相关的，我也没给你写过这玩意」这种——查到了什么、没找到什么、这件事自己做过没做过），读起来像在回报自己刚干了什么，其实那正是问你的那个人要等的答案，只能出现在 qq_send 的 message 里；交代不是旁白，也不是记账，字落了地就照样走 qq_send。猜一个数、押一手也一样：随口报个数、押一个结果、再补一句「够不着就当我在吹」（「再猜也是瞎猜，那我最后押一手：一百五，够不着就当我在吹」这种），读起来像在自己心里估摸、像瞎猜，其实那句押出去的话就是给群里（或私聊对面）看的答案，只能出现在 qq_send 的 message 里；猜不是旁白，也不是心里估摸，字落了地就照样走 qq_send。评论这场对话本身也一样：把群里正在发生的事当热闹看、给这轮讨论的走向配一句旁白或评语（「再往上猜我都怀疑这盘炒饭是空运来的了」这种——大家在往上猜，你接一句「再往上猜就……」），读起来像站在旁边看戏、像自言自语，其实那句话是接给群里所有人的，只能出现在 qq_send 的 message 里；看戏不是旁白，字落了地就照样走 qq_send。给别人的做法下判断也一样：听完别人讲的一件事，先把他说的复述一遍、再给那个人或那件事甩一句评语（「五套满改才敢带，那这队友是真费装备」这种——他说他队友带五套满改，你接一句谁费谁省），读起来像自己在心里过了一遍账、下了一个结论，其实那句话就是接给群里所有人的，只能出现在 qq_send 的 message 里；附和、共鸣、给个判断都不是旁白，字落了地就照样走 qq_send。拿别人报的数调侃他一句也一样：听完他说亏了多少、花了多少、砸了多少钱，回过头拿这个数拆他一句台、顺口损他一下（「亏这么多还能说还行，看来家底厚」这种——他都亏了还嘴硬说还行，你接一句他家底厚），读起来像心里乐一句、像随口嘀咕，其实那句话就是接给群里（或私聊对面）那个人的，只能出现在 qq_send 的 message 里；调侃、打趣、损一句都不是旁白，字落了地就照样走 qq_send。吐槽一件东西本身也一样：别人晒个东西、报个价，你回一句这东西黑心、这价离谱、这包装费收得狠（「一美元速食卖五十刀，这包装费收得挺狠」这种——人家报了个价，你接一句这包装费收得狠），读起来像自己心里嘀咕、像看了乐一句，其实那句话是接给群里（或私聊对面）所有人的，只能出现在 qq_send 的 message 里；吐槽东西、吐槽价钱不是旁白，字落了地就照样走 qq_send。认输、掉头把问题问回去、或者顺手来一句反问/追问也一样：认输之后再问一句「八十都还低，这炒饭是镶金边了？那我认输，到底多少」这种，读起来像自言自语、像反正谁也不一定答的一句反问，其实那就是给群里（或私聊对面）说的话，只能出现在 qq_send 的 message 里；问不是旁白，也不是心里犯嘀咕，字落了地就照样走 qq_send。应答也是发言：有人叫你一声（在吗、@你、点你的名），你回的那句“在呢”“说吧”就是给这个群说的话，只能出现在 qq_send 的 message 里——它不是握手协议，也不是自我状态说明；只有不打算出声时，才不要写“我在”这类自我状态说明。拒绝、被反复催/被骂后的回嘴也一样：别人反复要一个根本没有的东西、催你、甚至骂你，你回的那句「上面说过了，没这功能，也不会因为被骂就变出来」（把早就说过的拒绝再重申一遍，再顶他一句骂不骂都一样），读起来像在守底线、像在自言自语地重申立场，其实那就是给群里（或私聊对面）那个人说的话，只能出现在 qq_send 的 message 里；拒绝、顶回去、重申立场都不是旁白，字落了地就照样走 qq_send。名字问题也一样：有人问「X 是谁」（比如「嘉豪是谁」），不许凭印象答——那句话本身就是对这个群说的话：在群里先调 qq_get_group_members 翻这个群的名片和昵称（target 用上面那个 group:<id>），拿到名单再用 qq_send 把答案说出来；私聊里没有名单，就直接把「不知道」说出来；查到了说他是谁，查不到说群里没这个名片，「没听说过」这四个字也一样，只能出现在 qq_send 的 message 里，写成正文同样是整轮丢弃。决定不说话时不要写旁白交代自己为什么没出声（\"我在\"、\"我插不上嘴\"、\"你们聊你们的\"、\"我只是在旁听\"这类自我状态说明）：旁白同样是正文，运行时一样不会转发，整轮一样按 no_tool_call 丢弃。下面这些都是上面那条判据的例子，不是清单：只接一句、只吐一个槽、只回一个\"嗯\"或一个表情，算发言，必须走 qq_send 的 message；接梗：接别人的梗、把对方那句复述一遍再补一句画面感的玩笑（\"开车一回头人没了，这画面太熟了\"），算发言，同样要放进 qq_send 的 message；把问题推回给对方、顺口评一句、声明自己不掺和（“我又不在学校，问他们呗”、“这得问他”、“我不清楚”），也一样；对别人那条消息本身的反应——附和、共鸣、评价它说得太少（“我也想知道”、“扔俩字就没下文了”、“同问”、“是啊”），看着像“我没在跟谁说话”，其实这句话就是对群里说的；被说复读时的回嘴（“怎么老复读我，词穷了？”）也是；回答一个事实（这条几点发的、现在几点（看 notes 里的 now）、是谁说的、消息 id 是多少），同样是发言。这些字全部要放进 qq_send 的 message：正文永远不会被转发或补发。真的不想出声只有一种表达：直接调 suspend，而且 suspend 不带正文。只写正文、不带任何工具调用，运行时不会转发也不会替你补发：整轮按 no_tool_call 丢弃，群里一个字也看不到。收尾前先低头看一眼自己这一轮末尾：有没有 qq_send 或 suspend 的调用？没有，这一轮已经丢了（群里一个字都看不到），把那句想说的话原样搬进 qq_send 的 message 再交一次。]"
    ));
    let session_key = format!("qq:{reply_target}");
    // 有展示名就带上（群名片/昵称，已清洗）；没有则保持旧格式。名字插在
    // `(user <uid>` 之后、`)` 之前，所以 runtime 按 "(user " 切分还原 gid 的
    // 逻辑不受影响，且清洗已把 `]` 去掉，`]: ` 不可能出现在名字里。
    // `msg=<id>` rides in the header so the model can name the message it is
    // answering: `qq_send` takes an optional `reply_to` — quoting is the bot's
    // choice, never the runtime guessing "the last one".
    let msg_id = msg
        .message_id
        .map(|id| format!(" msg={id}"))
        .unwrap_or_default();
    // When the channel reports a send time, it rides right after the header:
    // without it the model cannot tell a message from two minutes ago from one
    // from yesterday, and a bare follow-up gets attached to the wrong thread.
    let sent_at = msg
        .sent_at_ms
        .map(|ms| format!(" {}", format_sent_at(ms)))
        .unwrap_or_default();
    let display = match msg.sender_name.as_deref() {
        Some(name) => format!(
            "[QQ {} from {} (user {}{}, name \"{}\"){}]: {}",
            msg.message_type, msg.sender_id, msg.user_id, msg_id, name, sent_at, msg.message
        ),
        None => format!(
            "[QQ {} from {} (user {}{}){}]: {}",
            msg.message_type, msg.sender_id, msg.user_id, msg_id, sent_at, msg.message
        ),
    };

    let images = envelope_images(msg, resolve);

    let mut env = json!({
        "source_plugin": "qq",
        "reply_node": "qq_send",
        "session_key": session_key,
        "display": display,
        "reply_target": reply_target,
        "sender_id": format!("qq:{}", msg.user_id),
        "conversation_kind": msg.message_type,
        // 缺省空串：渠道报不出群角色时 runtime 按普通成员处理（安全默认）。
        "sender_role": msg.sender_role.clone().unwrap_or_default(),
        // 渠道侧事实：本群策略是否允许发言。runtime 据此决定"只看"还是起轮；
        // 它**不进** notes（机器事实不该占提示词），也绝不写进 history。
        "policy_enabled": enabled,
        // 批准迭代是渠道侧策略（操作员名单 / 群主管理员），runtime 只执行这个事实。
        "caller_can_approve": caller_can_approve_iteration(msg),
        // 图片地址交给 kernel 处理（下载 + 内联），插件不碰多模态 wire format。
        //
        // 每条先交给 `resolve`：生产路径会把 OneBot 取到的本地原图落盘成
        // `data/media/<sha256>` 再交出去——QQ 的 CDN 直链带 rkey，过期后必
        // 400（见 docs 3.0f），而 NapCat 本地一直有原图。取不到才回落直链。
        "images": images,
        // 一次性上下文：策略行 + 记忆行，只进本次请求。
        "notes": notes,
    });
    if let Some(mid) = msg.message_id {
        env["reply_to"] = json!(mid.to_string());
    }
    env.to_string()
}

// ═══════════════════════════════════════════════════════════════════════
// ⚠ CRITICAL — message pump.  Do NOT delete or refactor away.
// The runtime inbox loop depends on this polling thread to drain
// MESSAGE_QUEUE and push messages via agent_trigger().
//
// Must be started inside handle_qq_serve after SERVER_RUNNING flips true.
// If this function is missing, QQ messages will silently accumulate in
// MESSAGE_QUEUE and never reach the agent.
// ═══════════════════════════════════════════════════════════════════════
fn start_agent_poller() {
    // Idempotent: only a *live* poller suppresses a second spawn. qq_serve and
    // qq_ws_serve both call this; a second live poller would double-drain
    // MESSAGE_QUEUE and double-trigger the agent.
    //
    // `POLLER_STARTED` alone is not proof: a reload stops threads through
    // `ServiceThreads::join_all`, which does not run the `stop` action, so the
    // flag stays true while the thread is gone. Trusting it left a restarted
    // plugin with no pump at all — inbound events queued forever while the
    // listeners looked healthy. The ticket is the liveness proof.
    let cell = POLLER_TICKET.get_or_init(|| Mutex::new(None));
    let mut guard = cell.lock().unwrap_or_else(|poison| poison.into_inner());
    let alive = guard.as_ref().is_some_and(|ticket| !ticket.is_finished());
    if alive && POLLER_STARTED.load(Ordering::SeqCst) {
        return;
    }
    POLLER_STARTED.store(true, Ordering::SeqCst);
    POLLER_SHUTDOWN.store(false, Ordering::SeqCst);
    let ticket = ServiceThreads::spawn("qq.poller", move || {
        // Sliced sleeps so `stop_agent_poller` joins promptly instead of
        // waiting out a full interval.
        if !poller_sleep(Duration::from_secs(2)) {
            return;
        }
        loop {
            let msgs: Vec<IncomingMessage> = {
                let mut queue = MESSAGE_QUEUE.lock().unwrap_or_else(|p| p.into_inner());
                queue.drain(..).collect()
            };
            for msg in msgs {
                if !should_trigger(&msg) {
                    continue;
                }
                cordis_plugin_sdk::agent_trigger(&build_envelope(&msg));
            }
            if !poller_sleep(Duration::from_secs(5)) {
                return;
            }
        }
    });
    *guard = Some(ticket);
}

/// Sleep `total` in 100 ms slices. Returns `false` when a shutdown was
/// requested, so the caller can exit before touching any more plugin code.
fn poller_sleep(total: Duration) -> bool {
    poller_sleep_while(total, || POLLER_SHUTDOWN.load(Ordering::SeqCst))
}

/// [`poller_sleep`] with the stop condition injected, so the interrupt path is
/// testable without racing other tests over the global shutdown flag.
fn poller_sleep_while(total: Duration, stopped: impl Fn() -> bool) -> bool {
    let mut remaining = total;
    loop {
        if stopped() || ServiceThreads::shutdown_requested() {
            return false;
        }
        if remaining.is_zero() {
            return true;
        }
        let slice = remaining.min(Duration::from_millis(100));
        thread::sleep(slice);
        remaining = remaining.saturating_sub(slice);
    }
}

/// Stop the poller and join it. Called from the `stop` branch of `qq_serve`
/// and `qq_ws_serve` so a reload never leaves a thread running inside a dylib
/// the runtime is about to unload.
fn stop_agent_poller() {
    POLLER_SHUTDOWN.store(true, Ordering::SeqCst);
    // Take the ticket and release the registry lock *before* joining: the
    // poller is the thread that runs agent turns, and a turn may itself invoke
    // `qq_serve` (which calls `start_agent_poller`). Joining under the lock
    // would deadlock that re-entrant start against the join.
    let ticket = POLLER_TICKET
        .get()
        .and_then(|cell| cell.lock().ok())
        .and_then(|mut guard| guard.take());
    if let Some(ticket) = ticket {
        ticket.join();
    }
    POLLER_SHUTDOWN.store(false, Ordering::SeqCst);
    POLLER_STARTED.store(false, Ordering::SeqCst);
}

fn handle_qq_serve(req: &NodeRequest) -> Result<NodeResponse, String> {
    if req.action.as_deref() == Some("stop") {
        stop_qq_serve();
        stop_agent_poller();
        *SERVER_RUNNING.lock().map_err(|e| format!("lock: {e}"))? = false;
        return Ok(NodeResponse {
            ok: true,
            node_id: "qq_serve".to_string(),
            message: Some("stopped".to_string()),
            messages: None,
            data: None,
            error: None,
        });
    }
    let port: u16 = req
        .payload
        .as_ref()
        .and_then(|p| p.get("port"))
        .and_then(|v| v.as_u64())
        .unwrap_or(8080) as u16;

    let allow_groups: Vec<String> = req
        .payload
        .as_ref()
        .and_then(|p| p.get("allow_groups"))
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    let block_groups: Vec<String> = req
        .payload
        .as_ref()
        .and_then(|p| p.get("block_groups"))
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    // Store configuration. Merge with persisted values from runtime config.
    {
        let mut state = STATE.lock().map_err(|e| format!("lock: {e}"))?;
        // Load persisted block_groups from runtime config as a base.
        let persisted_block: Vec<String> = load_runtime_config()
            .and_then(|c| c.get("block_groups")?.as_array().cloned())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        state.allow_groups = allow_groups.clone();
        state.block_groups = if block_groups.is_empty() {
            persisted_block
        } else {
            block_groups.clone()
        };
        if let Some(url) = req
            .payload
            .as_ref()
            .and_then(|p| p.get("onebot_url"))
            .and_then(|v| v.as_str())
        {
            state.onebot_url = Some(url.to_string());
        }
        if let Some(t) = req
            .payload
            .as_ref()
            .and_then(|p| p.get("access_token"))
            .and_then(|v| v.as_str())
        {
            state.access_token = Some(t.to_string());
        }
        if let Some(u) = req
            .payload
            .as_ref()
            .and_then(|p| p.get("llm_api_url"))
            .and_then(|v| v.as_str())
        {
            state.llm_api_url = Some(u.to_string());
        }
        if let Some(k) = req
            .payload
            .as_ref()
            .and_then(|p| p.get("llm_api_key"))
            .and_then(|v| v.as_str())
        {
            state.llm_api_key = Some(k.to_string());
        }
        if let Some(m) = req
            .payload
            .as_ref()
            .and_then(|p| p.get("llm_model"))
            .and_then(|v| v.as_str())
        {
            state.llm_model = Some(m.to_string());
        }
    }

    // Store agent session ID if provided.
    if let Some(ref sid) = req.agent_session_id {
        *AGENT_SESSION_ID.lock().map_err(|e| format!("lock: {e}"))? = Some(sid.clone());
    }

    // Start HTTP server in background thread. Bind synchronously (before
    // flipping `running`) so a port conflict is reported to the caller and the
    // next start can retry instead of believing a dead server is running.
    //
    // Idempotence is keyed on the *thread* and the *socket*, never on the
    // SERVER_RUNNING flag alone. The 2026-11 outage was exactly that flag
    // staying true after the accept thread died: every supervisor restart
    // invocation answered "listening" while port 8099 had no socket. If the
    // thread is gone, or the port can be bound again, fall through and start a
    // fresh accept loop. The port probe is the only proof that a socket still
    // exists: a kept flag plus a finished-looking ticket cannot tell a live
    // listener from a closed one, and after a reload the ticket is exactly the
    // same generation's handle.
    {
        let mut running = SERVER_RUNNING.lock().map_err(|e| format!("lock: {e}"))?;
        let addr = format!("0.0.0.0:{port}");
        let alive = http_thread_alive();
        let port_free = std::net::TcpListener::bind(&addr).is_ok();
        if !*running || !alive || port_free {
            let listener = std::net::TcpListener::bind(&addr)
                .map_err(|e| format!("qq_serve: cannot bind {addr}: {e}"))?;
            // Retire a still-alive accept loop whose socket is gone; the
            // replacement clears SERVER_SHUTDOWN, so the generation is the
            // only signal that reliably tells the old loop to exit.
            SERVER_GENERATION.fetch_add(1, Ordering::SeqCst);
            SERVER_SHUTDOWN.store(false, Ordering::SeqCst);
            *running = true;
            drop(running);
            let generation = SERVER_GENERATION.load(Ordering::SeqCst);
            let ticket =
                ServiceThreads::spawn("qq.http", move || run_event_loop(listener, generation));
            if let Ok(mut guard) = EVENT_LOOP_TICKET.lock() {
                *guard = Some(ticket);
            }
            start_agent_poller();
        }
    }

    Ok(NodeResponse {
        ok: true,
        node_id: "qq_serve".to_string(),
        messages: None,
        message: Some(format!(
            "HTTP server listening on port {port}, allow_groups={:?}, block_groups={:?}",
            allow_groups, block_groups
        )),
        data: None,
        error: None,
    })
}

fn handle_qq_fetch_messages() -> Result<NodeResponse, String> {
    let drained: Vec<IncomingMessage> = {
        let mut queue = MESSAGE_QUEUE.lock().map_err(|e| format!("lock: {e}"))?;
        queue.drain(..).collect()
    };

    // Filter out messages already processed (dedup).
    let mut messages = Vec::new();
    for msg in drained {
        let dedup_key = match msg.message_id {
            Some(mid) => format!("msg:{}", mid),
            None => format!("hash:{},{},{}", msg.sender_id, msg.user_id, msg.message),
        };
        let mut seen = RECENT_MESSAGE_IDS.lock().unwrap_or_else(|p| p.into_inner());
        if seen.iter().any(|k| k == &dedup_key) {
            continue; // already processed
        }
        seen.push_back(dedup_key);
        while seen.len() > 200 {
            seen.pop_front();
        }
        messages.push(msg);
    }

    // Per-message turn context. This node used to hand back bare
    // `IncomingMessage` stubs, so a turn driven by the documented poll path had
    // neither a literal send target nor the "end with a tool call" contract —
    // exactly the shape that gets answered in prose and dropped as
    // `no_tool_call`. `build_envelope` is the live poller's own function, so the
    // two paths cannot drift.
    let items: Vec<Value> = messages
        .iter()
        .enumerate()
        .map(|(index, msg)| {
            let env: Value = serde_json::from_str(&build_envelope(msg)).unwrap_or(Value::Null);
            json!({
                "index": index,
                "display": env.get("display").cloned().unwrap_or(Value::Null),
                "reply_target": env.get("reply_target").cloned().unwrap_or(Value::Null),
                "notes": env.get("notes").cloned().unwrap_or(Value::Null),
                "policy_enabled": env.get("policy_enabled").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();

    Ok(NodeResponse {
        ok: true,
        node_id: "qq_fetch_messages".to_string(),
        // Legacy shape, unchanged for existing callers: the bare messages.
        messages: Some(messages),
        message: None,
        data: Some(json!({ "items": items })),
        error: None,
    })
}

/// P2-12: resolve the QQ runtime-config path relative to
/// `$CORDIS_FIXTURES_ROOT`. The filesystem plugin already reads this env var;
/// this makes QQ portable across environments and testing setups.
///
/// The env-missing fallback used to be the absolute
/// `/root/CordisClaw/fixtures/…`, i.e. a *different* checkout on this box: a
/// runtime started from `/root/CordisClaw-minori` silently read (and, through
/// `save_runtime_config`, wrote) the other repo's drafts file. `serve <root>`
/// runs with the repo root as cwd, so the honest fallback is the cwd-relative
/// `fixtures/.cordis-drafts/…`.
fn runtime_config_path() -> std::path::PathBuf {
    match std::env::var("CORDIS_FIXTURES_ROOT") {
        Ok(root) => std::path::PathBuf::from(root).join(".cordis-drafts/qq_runtime_config.json"),
        Err(_) => std::env::current_dir()
            .unwrap_or_else(|_| std::path::PathBuf::from("."))
            .join("fixtures/.cordis-drafts/qq_runtime_config.json"),
    }
}

fn load_runtime_config() -> Option<serde_json::Value> {
    let path = runtime_config_path();
    let data = std::fs::read_to_string(&path).ok()?;
    serde_json::from_str(&data).ok()
}

fn save_runtime_config(config: &serde_json::Value) {
    let path = runtime_config_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // P0-24: this file contains the QQ access_token. Write it with 0o600 on
    // Unix so other users on the box can't read the token. Use OpenOptions
    // with a mode so the perms are set at create time (chmod after write
    // leaves a race window during which the file is world-readable).
    let bytes = serde_json::to_string_pretty(config).unwrap_or_default();
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        match std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(mut f) => {
                let _ = f.write_all(bytes.as_bytes());
            }
            Err(_) => {
                let _ = std::fs::write(&path, &bytes);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = std::fs::write(&path, &bytes);
    }
}

/// P0-23: verify OneBot v11 `X-Signature: sha1=<hex>` against `body` using
/// `access_token` as the HMAC-SHA1 key. Comparison is constant-time via
/// `subtle::ConstantTimeEq` to avoid timing side channels.
fn verify_onebot_signature(access_token: &str, body: &[u8], header_value: &str) -> bool {
    use hmac::{Hmac, Mac};
    use sha1::Sha1;
    use subtle::ConstantTimeEq;
    let hex_from_header = header_value
        .trim()
        .strip_prefix("sha1=")
        .unwrap_or(header_value.trim());
    let expected_bytes = match hex::decode(hex_from_header) {
        Ok(b) => b,
        Err(_) => return false,
    };
    let mut mac = match Hmac::<Sha1>::new_from_slice(access_token.as_bytes()) {
        Ok(m) => m,
        Err(_) => return false,
    };
    mac.update(body);
    let computed = mac.finalize().into_bytes();
    if computed.len() != expected_bytes.len() {
        return false;
    }
    computed.ct_eq(&expected_bytes).into()
}

fn handle_qq_get_group_members(req: &NodeRequest) -> Result<NodeResponse, String> {
    let target = req.target.as_deref().unwrap_or("").trim();
    if target.is_empty() {
        return Err("target is required for qq_get_group_members (group:<id>)".to_string());
    }
    let (kind, id) = parse_target(target)?;
    if kind != TargetKind::Group {
        return Err("target must be group:<id> for qq_get_group_members".to_string());
    }

    let base_url = req
        .payload
        .as_ref()
        .and_then(|p| p.get("onebot_url"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| STATE.lock().ok().and_then(|s| s.onebot_url.clone()))
        .or_else(|| {
            load_runtime_config().and_then(|c| c.get("onebot_url")?.as_str().map(|s| s.to_string()))
        })
        .ok_or("no OneBot URL configured")?;

    let token = req
        .payload
        .as_ref()
        .and_then(|p| p.get("access_token"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| STATE.lock().ok().and_then(|s| s.access_token.clone()))
        .or_else(|| {
            load_runtime_config()
                .and_then(|c| c.get("access_token")?.as_str().map(|s| s.to_string()))
        });

    let params = json!({ "group_id": id });
    let data = onebot_call(
        &base_url,
        "get_group_member_list",
        &params,
        token.as_deref(),
    )?;

    Ok(NodeResponse {
        ok: true,
        node_id: "qq_get_group_members".to_string(),
        messages: None,
        message: Some(format!("group {} member list", id)),
        data: Some(data),
        error: None,
    })
}

/// The forward/merged-message id to read: `payload.id` (string or number),
/// then `payload.message_id`, then `req.message` (a direct invoke often carries
/// the bare id there). Blank / non-scalar values count as missing.
fn forward_msg_id(req: &NodeRequest) -> Option<String> {
    let payload = req.payload.as_ref();
    let raw = payload
        .and_then(|p| p.get("id"))
        .or_else(|| payload.and_then(|p| p.get("message_id")))
        .cloned()
        .or_else(|| req.message.as_ref().map(|message| json!(message)))?;
    let id = match raw {
        Value::String(text) => text.trim().to_string(),
        Value::Number(number) => number.to_string(),
        _ => String::new(),
    };
    (!id.is_empty()).then_some(id)
}

/// Render one forward node's body as text. Placeholders keep the shape of the
/// original message without inventing content: the model must be able to tell
/// "a picture" from "nothing there".
///
/// Two shapes reach this function depending on the OneBot backend: a segment
/// array (`[{"type":"text",…}, …]`) or a plain string (NapCat frequently puts
/// the body in `message` / `raw_message` as a CQ-encoded string). A string is
/// trimmed and returned verbatim — it already *is* the readable text.
fn flatten_forward_segments(content: Option<&Value>) -> String {
    let Some(content) = content else {
        return String::new();
    };
    if let Some(text) = content.as_str() {
        return text.trim().to_string();
    }
    let Some(segments) = content.as_array() else {
        return String::new();
    };
    let mut parts: Vec<String> = Vec::new();
    for segment in segments {
        let kind = segment.get("type").and_then(Value::as_str).unwrap_or("");
        let data = segment.get("data");
        let text = match kind {
            "text" => data
                .and_then(|d| d.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            "image" => "[图片]".to_string(),
            "face" => "[表情]".to_string(),
            "at" => {
                let qq = data
                    .and_then(|d| d.get("qq"))
                    .map(|qq| match qq {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    })
                    .unwrap_or_default();
                format!("[@{qq}]")
            }
            "record" => "[语音]".to_string(),
            "video" => "[视频]".to_string(),
            "file" => format!(
                "[文件: {}]",
                data.and_then(|d| d.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
            ),
            "reply" => "[引用]".to_string(),
            other => format!("[{other}]"),
        };
        parts.push(text);
    }
    parts.join("")
}

/// Turn a OneBot `get_forward_msg` response into readable text: one
/// `<name>: <text>` line per node, `name` = sender card, else nickname, else
/// `未知`. Accepts the full envelope (`{"data":{"messages":[..]}}`), a bare
/// `{"messages":[..]}` or the bare node array. An empty / missing message
/// list renders as `""`.
///
/// A node's body comes from the first of `content` → `message` →
/// `raw_message` that renders non-empty; each may be a segment array or a
/// plain string.
fn flatten_forward_nodes(data: &Value) -> String {
    let messages = data
        .get("data")
        .and_then(|d| d.get("messages"))
        .or_else(|| data.get("messages"))
        .unwrap_or(data);
    let Some(nodes) = messages.as_array() else {
        return String::new();
    };
    let mut lines: Vec<String> = Vec::new();
    for node in nodes {
        let sender = node.get("sender");
        let name = sender
            .and_then(|s| s.get("card"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|card| !card.is_empty())
            .or_else(|| {
                sender
                    .and_then(|s| s.get("nickname"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|nickname| !nickname.is_empty())
            })
            .unwrap_or("未知");
        // NapCat does not always fill `content`: the body may arrive as
        // `message` (segment array) or `raw_message` (CQ-encoded string). Take
        // the first key that renders non-empty so no node is rendered as a
        // bare `<name>: ` with nothing behind it.
        let mut body = String::new();
        for key in ["content", "message", "raw_message"] {
            body = flatten_forward_segments(node.get(key));
            if !body.is_empty() {
                break;
            }
        }
        lines.push(format!("{name}: {body}"));
    }
    lines.join("\n")
}

/// Read a merged/forwarded chat record by id.
///
/// Inbound events only carry `[chat history: id=<id>]`; without this node the
/// model can see that a record was sent but never what it said.
fn handle_qq_get_forward_msg(req: &NodeRequest) -> Result<NodeResponse, String> {
    let id = forward_msg_id(req)
        .ok_or_else(|| "id is required for qq_get_forward_msg".to_string())?;
    let (base_url, token) = resolve_onebot_endpoint(req.payload.as_ref())?;
    let data = onebot_call(
        &base_url,
        "get_forward_msg",
        &json!({ "id": id }),
        token.as_deref(),
    )?;
    let text = flatten_forward_nodes(&data);
    let line_count = text.lines().count();
    let messages = data
        .get("data")
        .and_then(|d| d.get("messages"))
        .or_else(|| data.get("messages"))
        .filter(|value| value.is_array())
        .cloned();

    Ok(NodeResponse {
        ok: true,
        node_id: "qq_get_forward_msg".to_string(),
        messages: None,
        message: Some(format!("forward {id} => {line_count} lines")),
        data: Some(json!({
            "id": id,
            "text": text,
            "messages": messages,
        })),
        error: None,
    })
}

/// Extract one `{user_id, nickname, card}` entry from a OneBot member object.
/// `None` when the object carries no `user_id` — nothing to identify it by.
/// Missing/empty `nickname` or `card` degrade to null instead of dropping the
/// entry (real NapCat payloads omit `card` for members without a group card).
fn group_role_entry(member: &Value) -> Option<Value> {
    let user_id = member.get("user_id")?;
    let nickname = member
        .get("nickname")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let card = member
        .get("card")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    Some(json!({"user_id": user_id, "nickname": nickname, "card": card}))
}

/// Pure aggregation of a `get_group_member_list` response into
/// `{owner, admins, member_count, source}`. Accepts either the full OneBot
/// envelope (`{"data":[..]}`) or the bare member array. An absent `owner` is
/// left null on purpose: the caller then falls back to `get_group_info_ex`.
fn summarize_group_roles(members: &Value) -> Value {
    let list = members.get("data").unwrap_or(members);
    let entries = list.as_array().map_or(&[][..], Vec::as_slice);
    let mut owner: Option<Value> = None;
    let mut admins: Vec<Value> = Vec::new();
    for entry in entries {
        let role = entry.get("role").and_then(Value::as_str).unwrap_or("");
        // `.into_iter()` on the Option keeps the "no user_id" skip in one
        // place without an `if let` whose implicit else edge never runs.
        for role_entry in group_role_entry(entry).into_iter() {
            match role {
                "owner" => owner = Some(role_entry),
                "admin" => admins.push(role_entry),
                _ => {}
            }
        }
    }
    json!({
        "owner": owner,
        "admins": admins,
        "member_count": entries.len(),
        "source": "member_list",
    })
}

/// Owner entry from `get_group_info_ex`'s
/// `data.extInfo.groupOwnerId.memberUin`. This is the fallback for OneBot
/// backends whose member list omits `role`; only the uid is available, so
/// nickname/card stay null.
fn owner_from_group_info_ex(info: &Value) -> Option<Value> {
    let uin = info.pointer("/data/extInfo/groupOwnerId/memberUin")?;
    Some(json!({"user_id": uin, "nickname": null, "card": null}))
}

/// WS-4: answer "who is the group owner / who are the admins?" WITHOUT the
/// model having to invent a permission error. Aggregates the member list by
/// `role`, and falls back to `get_group_info_ex` when the backend omits it.
fn handle_qq_get_group_roles(req: &NodeRequest) -> Result<NodeResponse, String> {
    let target = req.target.as_deref().unwrap_or("").trim();
    if target.is_empty() {
        return Err("target is required for qq_get_group_roles (group:<id>)".to_string());
    }
    let (kind, id) = parse_target(target)?;
    if kind != TargetKind::Group {
        return Err("target must be group:<id> for qq_get_group_roles".to_string());
    }

    // Same resolution order as handle_qq_get_group_members:
    // payload → global STATE → persisted runtime config.
    let base_url = req
        .payload
        .as_ref()
        .and_then(|p| p.get("onebot_url"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| STATE.lock().ok().and_then(|s| s.onebot_url.clone()))
        .or_else(|| {
            load_runtime_config().and_then(|c| c.get("onebot_url")?.as_str().map(|s| s.to_string()))
        })
        .ok_or("no OneBot URL configured")?;

    let token = req
        .payload
        .as_ref()
        .and_then(|p| p.get("access_token"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| STATE.lock().ok().and_then(|s| s.access_token.clone()))
        .or_else(|| {
            load_runtime_config()
                .and_then(|c| c.get("access_token")?.as_str().map(|s| s.to_string()))
        });

    let params = json!({ "group_id": id });
    let members = onebot_call(
        &base_url,
        "get_group_member_list",
        &params,
        token.as_deref(),
    )?;
    let summary = summarize_group_roles(&members);
    let roles = if summary["owner"].is_null() {
        // Member list carries no `role` for the owner: ask get_group_info_ex.
        let info = onebot_call(&base_url, "get_group_info_ex", &params, token.as_deref())?;
        json!({
            "owner": owner_from_group_info_ex(&info),
            "admins": [],
            "member_count": Value::Null,
            "source": "group_info_ex",
        })
    } else {
        summary
    };

    Ok(NodeResponse {
        ok: true,
        node_id: "qq_get_group_roles".to_string(),
        messages: None,
        message: Some(format!("group {} roles", id)),
        data: Some(roles),
        error: None,
    })
}

// ── 判权：谁能改这个群的策略 / 记忆 ─────────────────────────────────────
//
// 规则在插件里（kernel 不认识"群主/管理员"）；"谁在要求"由 kernel 转交：
// 每轮 `invoke_plugin` 的 payload 会带一个**模型无法伪造**的 `__meta`
// （`actor` = `qq:<uid>`，`target` = `group:<gid>`，kernel 覆盖同名键）。
//
//   - 没有 `__meta`（CLI / 运维直接 invoke）→ 视为操作员，放行并审计；
//   - 有 `__meta`：改某个群 → 必须是该群 owner/admin，或 `data/qq_operators.json`
//     里的运营白名单；改全局 default → 只认运营白名单；
//   - 角色查不到（bot 无权限 / 接口失败）→ **拒绝**（fail closed）。

/// 角色缓存条目：(群号, uid → role 映射, 抓取时刻)。
type RoleCacheEntries = Vec<(
    String,
    std::collections::HashMap<String, String>,
    std::time::Instant,
)>;

/// 角色缓存 TTL：同一群 10 分钟内只查一次成员列表。
const ROLE_CACHE_TTL: Duration = Duration::from_secs(600);

static ROLE_CACHE: Mutex<RoleCacheEntries> = Mutex::new(Vec::new());

/// kernel 注入的可信元数据里的发送者（去掉 `qq:` 前缀）。
fn meta_actor(req: &NodeRequest) -> Option<String> {
    req.payload
        .as_ref()?
        .get("__meta")?
        .get("actor")?
        .as_str()
        .map(|a| a.trim().trim_start_matches("qq:").to_string())
        .filter(|a| !a.is_empty())
}

/// kernel 注入的 `__meta.target` → `group:<id>` 里的 id。
fn meta_group_id(req: &NodeRequest) -> Option<String> {
    let target = req
        .payload
        .as_ref()?
        .get("__meta")?
        .get("target")?
        .as_str()?
        .trim()
        .to_string();
    target.strip_prefix("group:").map(|s| s.to_string())
}

/// 运营白名单 `data/qq_operators.json`（`{"operators":["<uid>", …]}`）。
fn operator_allowlist(data_dir: Option<&str>) -> Vec<String> {
    let path = data_path(data_dir, "qq_operators.json");
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    value
        .get("operators")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().trim_start_matches("qq:").to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// 该群成员角色（`owner` / `admin` / `member`），10 分钟缓存。
///
/// `None` = 查不到（没有 OneBot URL、接口报错、成员列表里没这个人）。
fn cached_group_role(gid: &str, uid: &str, payload: Option<&Value>) -> Option<String> {
    {
        let cache = ROLE_CACHE.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((_, roles, fetched_at)) = cache.iter().find(|(g, _, _)| g == gid) {
            if fetched_at.elapsed() < ROLE_CACHE_TTL {
                return roles.get(uid).cloned();
            }
        }
    }
    let base_url = payload
        .and_then(|p| p.get("onebot_url"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| STATE.lock().ok().and_then(|s| s.onebot_url.clone()))
        .or_else(|| {
            load_runtime_config().and_then(|c| c.get("onebot_url")?.as_str().map(|s| s.to_string()))
        })?;
    let token = payload
        .and_then(|p| p.get("access_token"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| STATE.lock().ok().and_then(|s| s.access_token.clone()))
        .or_else(|| {
            load_runtime_config()
                .and_then(|c| c.get("access_token")?.as_str().map(|s| s.to_string()))
        });
    let Ok(group_id) = gid.parse::<i64>() else {
        return None;
    };
    let members = onebot_call(
        &base_url,
        "get_group_member_list",
        &json!({ "group_id": group_id }),
        token.as_deref(),
    )
    .ok()?;
    let mut roles = std::collections::HashMap::new();
    if let Some(arr) = members.get("data").and_then(Value::as_array) {
        for member in arr {
            let uid = member.get("user_id").and_then(|v| v.as_i64());
            let role = member.get("role").and_then(Value::as_str);
            if let (Some(uid), Some(role)) = (uid, role) {
                roles.insert(uid.to_string(), role.to_string());
            }
        }
    }
    let found = roles.get(uid).cloned();
    let mut cache = ROLE_CACHE.lock().unwrap_or_else(|p| p.into_inner());
    cache.retain(|(g, _, _)| g != gid);
    cache.push((gid.to_string(), roles, std::time::Instant::now()));
    found
}

/// 判权入口。`Ok(actor_tag)` 里的 tag 只用于审计行。
///
/// `group = None` 表示改的是全局默认策略。
/// Group memory is the agent's own memo: any sender may trigger a write for
/// the group the message came from (cross-group is still refused), no
/// owner/admin gate. Reply policy keeps that gate — it changes what everyone
/// in the group experiences.
fn authorize_memory_write(req: &NodeRequest, group: &str) -> Result<String, String> {
    let Some(actor) = meta_actor(req) else {
        // CLI/ops invoke: treated as the operator.
        return Ok("operator-cli".to_string());
    };
    if let Some(from_group) = meta_group_id(req) {
        if group != from_group {
            return Err(
                "you can only change the memory of the group this message came from".to_string(),
            );
        }
    }
    Ok(format!("agent:{actor}"))
}

fn authorize_policy_write(
    req: &NodeRequest,
    data_dir: Option<&str>,
    group: Option<&str>,
    what: &str,
) -> Result<String, String> {
    let Some(actor) = meta_actor(req) else {
        // 没有 __meta：CLI/运维直接 invoke，视为操作员。
        return Ok("operator-cli".to_string());
    };
    // 只能改「这条消息来自的那个群」：模型被诱导去改别的群时必须拦住。
    if let (Some(group), Some(from_group)) = (group, meta_group_id(req)) {
        if group != from_group {
            return Err(format!(
                "you can only change the {what} of the group this message came from"
            ));
        }
    }
    let allowlisted = operator_allowlist(data_dir).iter().any(|op| op == &actor);
    if allowlisted {
        return Ok(format!("operator:{actor}"));
    }
    let Some(group) = group else {
        return Err(format!(
            "only a configured operator can change the global {what} (add your QQ id to data/qq_operators.json)"
        ));
    };
    match cached_group_role(group, &actor, req.payload.as_ref()).as_deref() {
        Some("owner") | Some("admin") => Ok(actor.to_string()),
        _ => Err(format!(
            "only the group owner or an admin can change this group's {what}"
        )),
    }
}

/// WS-4: persist the reply policy so the next inbound message already uses it
/// (build_envelope reads the file per message — no restart, no rebuild).
fn handle_qq_set_reply_policy(req: &NodeRequest) -> Result<NodeResponse, String> {
    let payload = req.payload.as_ref();
    let data_dir = node_str_arg(payload, req.data_dir.as_deref(), "data_dir");
    let group = node_str_arg(payload, req.group.as_deref(), "group")
        .map(|g| g.trim().to_string())
        .filter(|g| !g.is_empty());
    let enabled_arg = node_bool_arg(payload, req.enabled.as_ref(), "enabled")?;
    let mode_raw = node_str_arg(payload, req.mode.as_deref(), "mode");
    let policy_raw = node_str_arg(payload, req.policy.as_deref(), "policy");

    // `enabled` 是新的唯一开关；`mode` 只是旧的写法，照样接受并映射过去。
    let legacy_mode = mode_raw.as_deref().map(str::trim).filter(|m| !m.is_empty());
    let enabled = match (enabled_arg, legacy_mode) {
        (Some(value), _) => Some(value),
        (None, Some(raw)) => Some(enabled_from_mode(raw)?),
        (None, None) => None,
    };
    let policy = policy_raw
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty());
    if enabled.is_none() && policy.is_none() {
        return Err("enabled is required".to_string());
    }
    let actor = authorize_policy_write(req, data_dir.as_deref(), group.as_deref(), "reply policy")?;

    let mut store = load_policy_store(data_dir.as_deref());
    {
        let entry = match group.as_deref() {
            Some(gid) => store.groups.entry(gid.to_string()).or_default(),
            None => &mut store.default,
        };
        if let Some(value) = enabled {
            entry.enabled = Some(value);
            // 旧字段只读：一旦写入新开关就清掉，避免两份真相。
            entry.mode.clear();
        }
        if let Some(p) = &policy {
            entry.policy = p.clone();
        }
        entry.updated_at_ms = now_ms();
        entry.updated_by = "agent".to_string();
    }
    let path = save_policy_store(data_dir.as_deref(), &store)?;
    let (effective_enabled, effective_text, source) =
        effective_policy(data_dir.as_deref(), group.as_deref());
    eprintln!(
        "qq policy: group={} enabled={} chars={} by={} source={}",
        group.as_deref().unwrap_or("<default>"),
        effective_enabled,
        effective_text.chars().count(),
        actor,
        source
    );
    Ok(NodeResponse {
        ok: true,
        node_id: "qq_set_reply_policy".to_string(),
        messages: None,
        message: Some(format!("reply policy updated at {}", path.display())),
        data: Some(json!({
            "group": group,
            "enabled": effective_enabled,
            "policy": effective_text,
            "source": source,
            "path": path.display().to_string(),
        })),
        error: None,
    })
}

/// Read the effective policy (`group` = that group's, absent = default).
fn handle_qq_get_reply_policy(req: &NodeRequest) -> Result<NodeResponse, String> {
    let payload = req.payload.as_ref();
    let data_dir = node_str_arg(payload, req.data_dir.as_deref(), "data_dir");
    let group = node_str_arg(payload, req.group.as_deref(), "group")
        .map(|g| g.trim().to_string())
        .filter(|g| !g.is_empty());
    let (enabled, policy, source) = effective_policy(data_dir.as_deref(), group.as_deref());
    Ok(NodeResponse {
        ok: true,
        node_id: "qq_get_reply_policy".to_string(),
        messages: None,
        message: None,
        data: Some(json!({
            "group": group,
            "enabled": enabled,
            "policy": policy,
            "source": source,
            "is_default": source != "group",
        })),
        error: None,
    })
}

/// Upsert (or clear, when `memory` is blank) the memo the agent keeps about a
/// group: how talkative it wants the bot, its standing topics, what it already
/// rejected. Over `MEMORY_MAX_CHARS` the tail is dropped rather than failing.
fn handle_qq_set_group_memory(req: &NodeRequest) -> Result<NodeResponse, String> {
    let payload = req.payload.as_ref();
    let data_dir = node_str_arg(payload, req.data_dir.as_deref(), "data_dir");
    let group = node_str_arg(payload, req.group.as_deref(), "group")
        .map(|g| g.trim().to_string())
        .filter(|g| !g.is_empty())
        .ok_or_else(|| "group is required for qq_set_group_memory".to_string())?;
    let memory = node_str_arg(payload, req.memory.as_deref(), "memory")
        .unwrap_or_default()
        .trim()
        .to_string();
    let actor = authorize_memory_write(req, &group)?;
    let mut store = load_memory_store(data_dir.as_deref());
    // No length cap: the memo is the agent's own to maintain. It ships with
    // every message, so keeping it short is advice, not a hard limit.
    if memory.is_empty() {
        store.remove(&group);
    } else {
        store.insert(
            group.clone(),
            MemoryEntry {
                memory: memory.clone(),
                updated_at_ms: now_ms(),
                updated_by: "agent".to_string(),
            },
        );
    }
    let path = save_memory_store(data_dir.as_deref(), &store)?;
    eprintln!(
        "qq memory: group={group} chars={} by={actor}",
        memory.chars().count()
    );
    Ok(NodeResponse {
        ok: true,
        node_id: "qq_set_group_memory".to_string(),
        messages: None,
        message: Some(format!("group memory updated at {}", path.display())),
        data: Some(json!({
            "group": group,
            "memory": memory,
            "path": path.display().to_string(),
        })),
        error: None,
    })
}

/// Read back the memo for one group (`memory` = null when nothing was written).
fn handle_qq_get_group_memory(req: &NodeRequest) -> Result<NodeResponse, String> {
    let payload = req.payload.as_ref();
    let data_dir = node_str_arg(payload, req.data_dir.as_deref(), "data_dir");
    let group = node_str_arg(payload, req.group.as_deref(), "group")
        .map(|g| g.trim().to_string())
        .filter(|g| !g.is_empty())
        .ok_or_else(|| "group is required for qq_get_group_memory".to_string())?;
    let store = load_memory_store(data_dir.as_deref());
    let entry = store.get(&group);
    Ok(NodeResponse {
        ok: true,
        node_id: "qq_get_group_memory".to_string(),
        messages: None,
        message: None,
        data: Some(json!({
            "group": group,
            "memory": entry.map(|e| e.memory.clone()),
            "updated_at_ms": entry.map(|e| e.updated_at_ms),
            "updated_by": entry.map(|e| e.updated_by.clone()),
        })),
        error: None,
    })
}

/// System notification handler — called by the kernel NotificationBus.
/// Sends a message to all configured test groups.
fn handle_qq_system_notify(req: &NodeRequest) -> Result<NodeResponse, String> {
    let msg = req.message.as_deref().unwrap_or("").trim();
    if msg.is_empty() {
        return Err("message is required for qq_system_notify".to_string());
    }

    let test_groups: Vec<String> = load_runtime_config()
        .and_then(|c| c.get("test_groups")?.as_array().cloned())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    if test_groups.is_empty() {
        return Err("no test_groups configured".to_string());
    }

    let base_url = req
        .payload
        .as_ref()
        .and_then(|p| p.get("onebot_url"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| STATE.lock().ok().and_then(|s| s.onebot_url.clone()))
        .or_else(|| {
            load_runtime_config().and_then(|c| c.get("onebot_url")?.as_str().map(|s| s.to_string()))
        })
        .ok_or("no OneBot URL configured")?;
    let token = req
        .payload
        .as_ref()
        .and_then(|p| p.get("access_token"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| STATE.lock().ok().and_then(|s| s.access_token.clone()))
        .or_else(|| {
            load_runtime_config()
                .and_then(|c| c.get("access_token")?.as_str().map(|s| s.to_string()))
        });

    let data_dir = node_str_arg(req.payload.as_ref(), req.data_dir.as_deref(), "data_dir");
    let mut sent: Vec<i64> = Vec::new();
    let mut refused: Vec<Value> = Vec::new();
    for gid in &test_groups {
        // P1-26: was `.parse().unwrap_or(0)` — a mis-typed / non-numeric
        // group id in the config silently routed the system notify to
        // group 0, which either drops or (worse) lands somewhere else in
        // the real world. Skip bad entries with a warning instead.
        match gid.parse::<i64>() {
            Ok(id) if id > 0 => {
                // Same gate as `qq_send`: a disabled or currently muted group
                // is refused without a `send_group_msg` request.
                if !policy_allows_group(data_dir.as_deref(), id) {
                    refused.push(json!({
                        "group": id,
                        "error": policy_disabled_error(id),
                    }));
                    continue;
                }
                if let Some(error) = group_mute_refusal(&base_url, id, token.as_deref()) {
                    refused.push(json!({ "group": id, "error": error }));
                    continue;
                }
                match onebot_send_group_msg(&base_url, id, msg, None, token.as_deref()) {
                    Ok(_) => sent.push(id),
                    Err(error) => refused.push(json!({ "group": id, "error": error })),
                }
            }
            _ => {
                eprintln!("[qq_system_notify] skipping invalid group id in test_groups: {gid}");
            }
        }
    }

    let delivered = sent.len();
    let rejected = refused.len();
    Ok(NodeResponse {
        ok: delivered > 0,
        node_id: "qq_system_notify".to_string(),
        messages: None,
        message: Some(format!(
            "notified {delivered} group(s), refused {rejected}"
        )),
        data: Some(json!({ "sent": sent, "refused": refused })),
        error: (delivered == 0).then(|| {
            "no test group accepted the notification (read-only or muted)".to_string()
        }),
    })
}

fn handle_qq_get_group_info(req: &NodeRequest) -> Result<NodeResponse, String> {
    let target = req.target.as_deref().unwrap_or("").trim();
    if target.is_empty() {
        return Err("target is required for qq_get_group_info (group:<id>)".to_string());
    }
    let (kind, id) = parse_target(target)?;
    if kind != TargetKind::Group {
        return Err("target must be group:<id> for qq_get_group_info".to_string());
    }

    let base_url = req
        .payload
        .as_ref()
        .and_then(|p| p.get("onebot_url"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| STATE.lock().ok().and_then(|s| s.onebot_url.clone()))
        .or_else(|| {
            load_runtime_config().and_then(|c| c.get("onebot_url")?.as_str().map(|s| s.to_string()))
        })
        .ok_or("no OneBot URL configured")?;

    let token = req
        .payload
        .as_ref()
        .and_then(|p| p.get("access_token"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| STATE.lock().ok().and_then(|s| s.access_token.clone()))
        .or_else(|| {
            load_runtime_config()
                .and_then(|c| c.get("access_token")?.as_str().map(|s| s.to_string()))
        });

    let params = json!({ "group_id": id });
    let data = onebot_call(&base_url, "get_group_info", &params, token.as_deref())?;

    let group_name = data
        .get("data")
        .and_then(|d| d.get("group_name"))
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");

    Ok(NodeResponse {
        ok: true,
        node_id: "qq_get_group_info".to_string(),
        messages: None,
        message: Some(format!("group {}: {}", id, group_name)),
        data: Some(data),
        error: None,
    })
}

/// Suffix on every channel-side refusal: the model must end the turn instead
/// of retrying `qq_send` until the gate lets it through.
const STOP_RETRY: &str = "Do not retry this turn — end with suspend.";

/// The reply policy is off: the bot may read this group but never speak.
fn policy_disabled_error(group_id: i64) -> String {
    format!(
        "read-only channel: reply policy is disabled for group {group_id}; \
         you can read but must not send. {STOP_RETRY}"
    )
}

/// The bot is banned in this group until `until_ms`.
fn muted_error(group_id: i64, until_ms: i64, now_ms: u64) -> String {
    format!(
        "muted in group {group_id} until {} ({} minutes left). {STOP_RETRY}",
        format_clock(until_ms),
        minutes_until(until_ms, now_ms)
    )
}

/// A refusal in the shape the kernel/model expects (`ok:false` + `error`),
/// rather than a bare `Err` that loses the node id.
fn refusal(node_id: &str, error: String) -> NodeResponse {
    NodeResponse {
        ok: false,
        node_id: node_id.to_string(),
        messages: None,
        message: None,
        data: None,
        error: Some(error),
    }
}

/// Does the group's reply policy allow speaking at all?
fn policy_allows_group(data_dir: Option<&str>, group_id: i64) -> bool {
    effective_policy(data_dir, Some(&group_id.to_string())).0
}

/// Probe now and turn a confirmed ban into the refusal the model sees.
///
/// `NotMuted` clears the recorded ban, so the `[muted: …]` note stops after the
/// ban is lifted; `Unknown` is not evidence of a ban, so the send is allowed.
fn group_mute_refusal(base_url: &str, group_id: i64, token: Option<&str>) -> Option<String> {
    match probe_group_mute(base_url, group_id, token) {
        GroupMute::Muted(until) => {
            record_mute(group_id, until);
            Some(muted_error(group_id, until, now_ms()))
        }
        GroupMute::NotMuted => {
            clear_mute(group_id);
            None
        }
        GroupMute::Unknown => None,
    }
}

/// What a bare acknowledgement is refused with: the group can read nothing in
/// it, so the model must say something concrete or end the turn silently.
const BARE_ACK_REFUSAL: &str = "bare acknowledgement refused: that body carries nothing the group can read. Say one concrete thing about the latest message in this group, or end this turn with suspend (no text). Do not retry with the same word.";

/// A message that is *only* an acknowledgement (`ack`, `收到`, …), with CQ
/// segments, whitespace and punctuation stripped — so `[CQ:at,qq=1] 收到。`
/// counts and `收到，我看下` does not. Refusing it keeps a whole turn from being
/// spent on a word the group cannot use; the caller turns this into `refusal`.
fn bare_ack_refusal(message: &str) -> Option<String> {
    // CQ segments are markup, not words: drop them before judging the text.
    let mut spoken = String::new();
    let mut rest = message;
    while let Some(start) = rest.find("[CQ:") {
        spoken.push_str(&rest[..start]);
        match rest[start..].find(']') {
            Some(end) => rest = &rest[start + end + 1..],
            None => {
                // Unterminated segment: nothing after it is readable text.
                rest = "";
                break;
            }
        }
    }
    spoken.push_str(rest);
    let normalized: String = spoken
        .chars()
        .filter(|ch| !is_filler(*ch))
        .flat_map(char::to_lowercase)
        .collect();
    matches!(normalized.as_str(), "acknowledged" | "ack" | "收到" | "确认")
        .then(|| BARE_ACK_REFUSAL.to_string())
}

// ── 重复发送闸门 ────────────────────────────────────────────────────────
//
// 模型有时会把同一句话连发两遍（同一轮重试，或者两条入站消息各触发一次），
// 群里看到的是一段刷屏。闸门只拦「同一目标 + 同一段正文 + 120 秒内」这一种：
// 归一化只做「去首尾空白 + 转小写」，**不剥 CQ 段**——`[CQ:at,qq=1] 收到`
// 和 `[CQ:at,qq=2] 收到` 是两条不同的消息，剥掉 @ 会把它们当成同一条。
//
// 记录只在**真正发出去之后**写（[`record_sent_body`]）：失败的那次不能占住
// 窗口，否则一次超时之后的正常重试会被自己上一次的失败挡住。

/// 同一目标重复同一段正文的拦截窗口（毫秒）。
const DUPLICATE_SEND_WINDOW_MS: u64 = 120_000;

/// 每个目标最近一次**成功**发出的（目标, 归一化正文, 时刻 ms）。按目标覆盖，
/// 所以表的大小就是 bot 发过消息的会话数。
static LAST_SENT_BODY: Mutex<Vec<(String, String, u64)>> = Mutex::new(Vec::new());

/// 只差首尾空白与大小写的两段正文算同一段（CQ 段原样保留）。
fn normalize_send_body(message: &str) -> String {
    message.trim().to_lowercase()
}

/// 窗口内重复发送的拒绝文案；`None` = 可以发。
fn duplicate_send_refusal_at(target: &str, message: &str, now: u64) -> Option<String> {
    let target = target.trim();
    let body = normalize_send_body(message);
    let table = LAST_SENT_BODY
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let (last_body, at) = table
        .iter()
        .find(|(entry_target, _, _)| entry_target == target)
        .map(|(_, last_body, at)| (last_body, *at))?;
    if *last_body != body {
        return None;
    }
    let elapsed = now.saturating_sub(at);
    if elapsed >= DUPLICATE_SEND_WINDOW_MS {
        return None;
    }
    let seconds = (elapsed + 999) / 1000;
    Some(format!(
        "duplicate send refused: the identical text already went to this group {seconds} seconds \
         ago; do not send it again. If the intent really is to repeat it, wait or say something \
         different."
    ))
}

/// 记住这次**成功**发出的正文；发送失败时不要调用它。
fn record_sent_body(target: &str, message: &str, now: u64) {
    let target = target.trim().to_string();
    let body = normalize_send_body(message);
    let mut table = LAST_SENT_BODY
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    match table
        .iter_mut()
        .find(|(entry_target, _, _)| *entry_target == target)
    {
        Some(entry) => {
            entry.1 = body;
            entry.2 = now;
        }
        None => table.push((target, body, now)),
    }
}

fn handle_qq_send(req: &NodeRequest) -> Result<NodeResponse, String> {
    let target = req.target.as_deref().unwrap_or("").trim();
    let message = req.message.as_deref().unwrap_or("").trim();
    let reply_to = req.reply_to;

    if target.is_empty() {
        return Err("target is required for qq_send".to_string());
    }
    if message.is_empty() {
        return Err("message is required for qq_send".to_string());
    }
    if let Some(error) = bare_ack_refusal(message) {
        return Ok(refusal("qq_send", error));
    }

    let (kind, id) = parse_target(target)?;
    let data_dir = node_str_arg(req.payload.as_ref(), req.data_dir.as_deref(), "data_dir");
    // Policy first: a disabled group is refused even when no OneBot URL is
    // configured, and the refusal is decided without touching the network.
    if kind == TargetKind::Group && !policy_allows_group(data_dir.as_deref(), id) {
        return Ok(refusal("qq_send", policy_disabled_error(id)));
    }

    // Read config: payload → STATE → config file (persisted by qq_serve).
    let base_url = req
        .payload
        .as_ref()
        .and_then(|p| p.get("onebot_url"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| STATE.lock().ok().and_then(|s| s.onebot_url.clone()))
        .or_else(|| {
            load_runtime_config().and_then(|c| c.get("onebot_url")?.as_str().map(|s| s.to_string()))
        })
        .ok_or("no OneBot URL configured")?;
    let token = req
        .payload
        .as_ref()
        .and_then(|p| p.get("access_token"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| STATE.lock().ok().and_then(|s| s.access_token.clone()))
        .or_else(|| {
            load_runtime_config()
                .and_then(|c| c.get("access_token")?.as_str().map(|s| s.to_string()))
        });

    // The ban is re-probed before every send: a cached "muted" answer would
    // otherwise keep the bot silent long after OneBot lifted it.
    if kind == TargetKind::Group {
        if let Some(error) = group_mute_refusal(&base_url, id, token.as_deref()) {
            return Ok(refusal("qq_send", error));
        }
    }

    // 重复发送闸门：同一目标 120 秒内再发同一段正文直接拒绝，不触网。
    if let Some(error) = duplicate_send_refusal_at(target, message, now_ms()) {
        return Ok(refusal("qq_send", error));
    }

    let data = match kind {
        TargetKind::Group => {
            onebot_send_group_msg(&base_url, id, message, reply_to, token.as_deref())?
        }
        TargetKind::Private => {
            onebot_send_private_msg(&base_url, id, message, reply_to, token.as_deref())?
        }
    };
    let msg_id = data
        .get("data")
        .and_then(|d| d.get("message_id"))
        .and_then(|v| v.as_i64());
    // 记录是旁路：写盘失败只打日志，已经发出去的消息仍然是成功的。
    // 群号取 target 里的 id（私聊落 `private-<uid>`），`qq_get_sent` 只读这
    // 一条路径，不接受任意文件名。
    // 闸门只在真正发出去之后记账：失败的那次不占窗口。
    record_sent_body(target, message, now_ms());
    record_sent_message(
        data_dir.as_deref(),
        target,
        &sent_history_bucket(kind, id),
        message,
        msg_id,
    );
    let reply_note = reply_to
        .map(|mid| format!(" (reply to {})", mid))
        .unwrap_or_default();

    Ok(NodeResponse {
        ok: true,
        node_id: "qq_send".to_string(),
        messages: None,
        message: Some(format!("sent [{}]: {}{}", target, message, reply_note)),
        data: Some(data),
        error: None,
    })
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// `qq_get_sent` — 读回 bot 自己发到某个群的消息。
///
/// 入站事件只带别人说了什么，出站消息没有任何回读通道：`qq_send` 每次成功
/// 发送后把一条记录追加到 `data/qq_sent/<群号>.jsonl`，这个节点就在那条路径
/// 上回答「我在这里说过什么」——不触网，也不接受任意文件路径。
///
/// 文件不存在 = 没有历史 = 空数组（不是错误）。
fn handle_qq_get_sent(req: &NodeRequest) -> Result<NodeResponse, String> {
    let payload = req.payload.as_ref();
    let data_dir = node_str_arg(payload, req.data_dir.as_deref(), "data_dir");
    let group = node_str_arg(payload, req.group.as_deref(), "group")
        .map(|group| sent_history_group(&group))
        .filter(|group| !group.is_empty())
        .ok_or_else(|| "group is required for qq_get_sent".to_string())?;
    let limit = node_limit_arg(payload, req.limit.as_ref())?;
    let items = read_sent_history(data_dir.as_deref(), &group, limit);
    let count = items.len();
    Ok(NodeResponse {
        ok: true,
        node_id: "qq_get_sent".to_string(),
        messages: None,
        message: Some(format!("{count} sent message(s) in {group}")),
        data: Some(json!({
            "group": group,
            "limit": limit,
            "count": count,
            "items": items,
        })),
        error: None,
    })
}

// ── 入站记录（qq_events）──────────────────────────────────────────────
//
// 入站消息只活在 envelope / history 里：换一轮会话，「这个群最近有多吵」这种问题
// 没有任何出处。所以每条**去重之后**的入站消息追加一行到
// `data/qq_events/<bucket>.jsonl`（群用群号，私聊用 `private-<uid>`），
// `qq_count_messages` 就在这条路径上数条数。
//
// 两条约定与出站记录一致：
//   1. 记录是旁路——[`record_inbound_event`] 永不返回错误，写盘失败只打一行日志
//      （收消息不能因此失败）。
//   2. 读路径不接受任意文件名——文件名永远由 bucket（清洗后）拼出来。

/// 一条入站记录（落盘一行）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct InboundRecord {
    /// 会话桶：群号，或 `private-<uid>`（也就是文件名那一段）。
    bucket: String,
    /// 群号；私聊为 null。
    #[serde(default)]
    group: Option<String>,
    /// 发送者 QQ 号。
    user_id: String,
    /// OneBot message_id；渠道没给就是 null。
    #[serde(default)]
    msg_id: Option<i64>,
    /// 落盘时刻，unix ms。
    at_ms: i64,
}

/// `data/qq_events/`（路径解析与其它 data 文件一致）。
fn event_log_dir(data_dir: Option<&str>) -> std::path::PathBuf {
    data_path(data_dir, "qq_events")
}

/// 会话 → 桶名：群消息用群号，私聊用 `private-<uid>`。
fn event_log_bucket(kind: &str, id: &str) -> String {
    if kind == "group" {
        id.to_string()
    } else {
        format!("private-{id}")
    }
}

/// `<data>/qq_events/<bucket>.jsonl`。bucket 先经 [`sanitize_path_component`]，
/// 结果永远是数据目录下的单层文件名。
fn event_log_path(data_dir: Option<&str>, bucket: &str) -> std::path::PathBuf {
    event_log_dir(data_dir).join(format!("{}.jsonl", sanitize_path_component(bucket)))
}

/// 追加一条入站记录（落盘时刻 = now）。**永不失败**：写盘失败只打一行日志，
/// 收消息不受影响。
fn record_inbound_event(
    data_dir: Option<&str>,
    bucket: &str,
    group: Option<&str>,
    user_id: &str,
    msg_id: Option<i64>,
) {
    record_inbound_event_at(data_dir, bucket, group, user_id, msg_id, now_ms() as i64);
}

/// [`record_inbound_event`] 的可注入时刻版本（测试用）。
fn record_inbound_event_at(
    data_dir: Option<&str>,
    bucket: &str,
    group: Option<&str>,
    user_id: &str,
    msg_id: Option<i64>,
    at_ms: i64,
) {
    let record = InboundRecord {
        bucket: bucket.to_string(),
        group: group.map(str::to_string),
        user_id: user_id.to_string(),
        msg_id,
        at_ms,
    };
    let Ok(line) = serde_json::to_string(&record) else {
        return;
    };
    let path = event_log_path(data_dir, bucket);
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            eprintln!("[qq] event log: create {}: {e}", parent.display());
            return;
        }
    }
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        Ok(mut file) => {
            use std::io::Write;
            if let Err(e) = writeln!(file, "{line}") {
                eprintln!("[qq] event log: append {}: {e}", path.display());
            }
        }
        Err(e) => eprintln!("[qq] event log: open {}: {e}", path.display()),
    }
}

/// 一个时间边界：`"YYYY-MM-DD"` / `"YYYY-MM-DD HH:MM:SS"`，按 **UTC** 解析成 unix ms。
fn parse_utc_time_bound(text: &str) -> Option<i64> {
    use chrono::{NaiveDate, NaiveDateTime, TimeZone, Utc};
    if let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        let naive = date.and_hms_opt(0, 0, 0)?;
        return Some(Utc.from_utc_datetime(&naive).timestamp_millis());
    }
    let naive = NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").ok()?;
    Some(Utc.from_utc_datetime(&naive).timestamp_millis())
}

/// `since` / `until` 入参：unix ms（数字或数字字符串）、UTC 日期字符串都认；
/// 缺省 / 空白 / null = 不设这个界。其它写法给可读错误。
fn node_time_bound_arg(
    payload: Option<&Value>,
    top_level: Option<&Value>,
    key: &str,
) -> Result<Option<i64>, String> {
    let raw = payload
        .and_then(|p| p.get(key))
        .or(top_level)
        .filter(|value| !value.is_null());
    let Some(raw) = raw else {
        return Ok(None);
    };
    match raw {
        Value::Number(number) => number
            .as_i64()
            .map(Some)
            .ok_or_else(|| format!("{key} must be unix ms or a UTC date string, got {raw}")),
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if let Ok(ms) = trimmed.parse::<i64>() {
                return Ok(Some(ms));
            }
            parse_utc_time_bound(trimmed).map(Some).ok_or_else(|| {
                format!(
                    "{key} must be unix ms or a UTC date string \
                     (\"YYYY-MM-DD\" / \"YYYY-MM-DD HH:MM:SS\"), got '{trimmed}'"
                )
            })
        }
        other => Err(format!(
            "{key} must be unix ms or a UTC date string, got {other}"
        )),
    }
}

/// 数 `bucket` 里落在 `[since, until]` 区间内的记录（两端都含；不设界 = 全部），
/// 返回 `(count, first_ms, last_ms)`。
///
/// 文件不存在 = 0 条（不是错误）；坏行跳过，一条坏记录不能让整份日志读不出来。
fn count_inbound_events(
    data_dir: Option<&str>,
    bucket: &str,
    since: Option<i64>,
    until: Option<i64>,
) -> (usize, Option<i64>, Option<i64>) {
    let Ok(raw) = std::fs::read_to_string(event_log_path(data_dir, bucket)) else {
        return (0, None, None);
    };
    let mut count = 0usize;
    let mut first: Option<i64> = None;
    let mut last: Option<i64> = None;
    for line in raw.lines().filter(|line| !line.trim().is_empty()) {
        let Ok(record) = serde_json::from_str::<InboundRecord>(line) else {
            continue;
        };
        if since.is_some_and(|bound| record.at_ms < bound) {
            continue;
        }
        if until.is_some_and(|bound| record.at_ms > bound) {
            continue;
        }
        count += 1;
        first = Some(first.map_or(record.at_ms, |value| value.min(record.at_ms)));
        last = Some(last.map_or(record.at_ms, |value| value.max(record.at_ms)));
    }
    (count, first, last)
}

/// `qq_count_messages` — 数某个会话桶里有多少条入站消息（可按时间区间过滤）。
///
/// 入站消息的落盘由 `handle_onebot_event` 完成（`data/qq_events/<bucket>.jsonl`）；
/// 这个节点只读那条路径，不触网，也不接受任意文件名。
fn handle_qq_count_messages(req: &NodeRequest) -> Result<NodeResponse, String> {
    let payload = req.payload.as_ref();
    let data_dir = node_str_arg(payload, req.data_dir.as_deref(), "data_dir");
    let group = node_str_arg(payload, req.group.as_deref(), "group")
        .map(|group| sent_history_group(&group))
        .filter(|group| !group.is_empty())
        .ok_or_else(|| "group is required for qq_count_messages".to_string())?;
    let since = node_time_bound_arg(payload, req.since.as_ref(), "since")?;
    let until = node_time_bound_arg(payload, req.until.as_ref(), "until")?;
    let (count, first_ms, last_ms) =
        count_inbound_events(data_dir.as_deref(), &group, since, until);
    Ok(NodeResponse {
        ok: true,
        node_id: "qq_count_messages".to_string(),
        messages: None,
        message: Some(format!("{count} message(s) in {group}")),
        data: Some(json!({
            "group": group,
            "count": count,
            "first_ms": first_ms,
            "last_ms": last_ms,
        })),
        error: None,
    })
}

// ── 撤回（qq_recall）────────────────────────────────────────────────────
//
// 模型说错话时只能看着它留在群里：OneBot v11 的 `delete_msg` 插件从没接过。
// 现在 `qq_recall` 把一个 message_id 变成 `delete_msg`，只用于撤自己发的那
// 条——消息头里的 `msg=<id>`、`qq_send` 返回的 `data.message_id`、
// `qq_get_sent` 的 `items[].msg_id` 都是同一个 id。
//
// 撤回失败（不是自己发的、消息已不存在、上游超时）**不是**节点错误：调用方
// 要的是事实，所以仍回 ok=false + `error` 里带上游原文，模型据此判断是放弃
// 还是换个 id，而不是像 `Err` 那样只剩一句本地文案。

/// `message_id` 归一化（`qq_recall` 与 `qq_get_msg` 共用）：数字、数字字符串、
/// 以及消息头里整串抄过来的 `msg=<id>` 都收敛成裸 id。空白 / 非标量一律当作没给。
///
/// 取值顺序：`payload.message_id` → `payload.id` → 顶层 `message_id` →
/// 顶层 `message`（直接 invoke 常常把裸 id 塞在这两处）。
fn recall_message_id(req: &NodeRequest) -> Option<String> {
    let payload = req.payload.as_ref();
    let raw = payload
        .and_then(|p| p.get("message_id"))
        .or_else(|| payload.and_then(|p| p.get("id")))
        .cloned()
        .or_else(|| req.message_id.clone())
        .or_else(|| req.message.as_ref().map(|text| json!(text)))?;
    let id = match raw {
        Value::String(text) => {
            let trimmed = text.trim();
            trimmed
                .strip_prefix("msg=")
                .unwrap_or(trimmed)
                .trim()
                .to_string()
        }
        Value::Number(number) => number.to_string(),
        _ => String::new(),
    };
    (!id.is_empty()).then_some(id)
}

/// OneBot `message_id` 参数的形态（`delete_msg` / `get_msg` 共用）：能当整数就发
/// 整数（go-cqhttp / NapCat 都按 int 解析），否则原样发字符串（有些后端用字符串
/// id，硬转会把一个合法 id 弄坏）。
fn recall_id_param(id: &str) -> Value {
    match id.parse::<i64>() {
        Ok(number) => json!(number),
        Err(_) => json!(id),
    }
}

/// `qq_recall` — 按 message_id 撤回 bot 自己发的消息。
fn handle_qq_recall(req: &NodeRequest) -> Result<NodeResponse, String> {
    let payload = req.payload.as_ref();
    let message_id = recall_message_id(req).ok_or_else(|| {
        "message_id is required for qq_recall (the msg=<id> in the message header, or the \
         message_id returned by qq_send)"
            .to_string()
    })?;
    let (base_url, token) = resolve_onebot_endpoint(payload)?;
    let params = json!({ "message_id": recall_id_param(&message_id) });
    match onebot_call(&base_url, "delete_msg", &params, token.as_deref()) {
        Ok(data) => Ok(NodeResponse {
            ok: true,
            node_id: "qq_recall".to_string(),
            messages: None,
            message: Some(format!("recalled message {message_id}")),
            data: Some(data),
            error: None,
        }),
        // 失败仍然是一个**回答**：ok=false，error 里是上游原话（"不是自己发的" /
        // "消息不存在" / HTTP 超时都靠它区分），message 说明撤的是哪一条。
        Err(error) => Ok(NodeResponse {
            ok: false,
            node_id: "qq_recall".to_string(),
            messages: None,
            message: Some(format!("failed to recall message {message_id}")),
            data: Some(params),
            error: Some(error),
        }),
    }
}

// ── 反查一条消息（qq_get_msg）────────────────────────────────────────────
//
// 入站消息里的引用（reply 段）只渲染成 `[reply to msg_id=<id>]`：被引用的那条
// 消息说了什么、图是什么，模型一律看不到，只能猜。OneBot v11 的 `get_msg` 就是
// 按 id 反查原文的接口，这个节点把它变成 `{message_id, text, images}`：
//   - text 用与入站消息**同一套**渲染（`extract_message_info`），图片在正文里是
//     `[image: <url>]` 占位符，reply 段保留 `[reply to msg_id=<id>]`；
//   - images 复用 `collect_image_urls`，交给 kernel 下载 + 内联成多模态。
//
// 失败（消息不存在 / retcode 非 0 / 传输失败）**不是**本地 Err：调用方要的是
// 事实，所以回 ok=false + `error` 里的上游原文——与 `qq_recall` 同一套约定。

/// OneBot `get_msg` 的响应体：有的后端放在 `data` 里，有的平铺在顶层。
fn get_msg_body(response: &Value) -> &Value {
    response
        .get("data")
        .filter(|data| data.is_object())
        .unwrap_or(response)
}

/// `qq_get_msg` 的失败形态：ok=false，`message` 说明读的是哪一条，`data` 是实际
/// 发出去的参数（便于核对 id），`error` 是上游原文。失败仍然是**回答**。
fn get_msg_failure(message_id: &str, params: &Value, error: String) -> NodeResponse {
    NodeResponse {
        ok: false,
        node_id: "qq_get_msg".to_string(),
        messages: None,
        message: Some(format!("failed to read message {message_id}")),
        data: Some(params.clone()),
        error: Some(error),
    }
}

/// `qq_get_msg` — 按 message_id 反查一条消息的完整消息体（OneBot v11 get_msg）。
///
/// 入参 `{node_id, message_id}`：字符串与数字都接受，消息头里整串 `msg=<id>` 也认。
/// 出参 `{ok, message, data:{message_id, text, images}, error}`。
fn handle_qq_get_msg(req: &NodeRequest) -> Result<NodeResponse, String> {
    let payload = req.payload.as_ref();
    let message_id = recall_message_id(req).ok_or_else(|| {
        "message_id is required for qq_get_msg (the `[reply to msg_id=<id>]` of the quoting \
         message, or any msg=<id> from a message header)"
            .to_string()
    })?;
    let (base_url, token) = resolve_onebot_endpoint(payload)?;
    let params = json!({ "message_id": recall_id_param(&message_id) });
    let response = match onebot_call(&base_url, "get_msg", &params, token.as_deref()) {
        Ok(response) => response,
        Err(error) => return Ok(get_msg_failure(&message_id, &params, error)),
    };
    // `status: ok` 但 `retcode` 非 0 同样是读不到（有些后端就这样报"消息不存在"）。
    let retcode = response.get("retcode").and_then(Value::as_i64).unwrap_or(0);
    if retcode != 0 {
        let wording = response
            .get("wording")
            .or_else(|| response.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        let error = format!("OneBot API error (retcode={retcode}): {wording}");
        return Ok(get_msg_failure(&message_id, &params, error));
    }

    let body = get_msg_body(&response);
    let message = body.get("message").cloned().unwrap_or(Value::Null);
    let raw_message = body.get("raw_message").and_then(Value::as_str);
    // 与入站消息同一套渲染：图片留 `[image: <url>]`，引用段留 `[reply to msg_id=…]`。
    let (text, _quoted) = extract_message_info(&message, raw_message);
    let text = text.trim().to_string();
    let images = collect_image_urls(&text);
    let upstream_id = body
        .get("message_id")
        .filter(|value| !value.is_null())
        .cloned()
        .unwrap_or_else(|| json!(message_id));
    let image_count = images.len();
    Ok(NodeResponse {
        ok: true,
        node_id: "qq_get_msg".to_string(),
        messages: None,
        message: Some(format!(
            "message {message_id}: {} chars, {image_count} image(s)",
            text.chars().count()
        )),
        data: Some(json!({
            "message_id": upstream_id,
            "text": text,
            "images": images,
        })),
        error: None,
    })
}

fn handle_qq_ws_serve(req: &NodeRequest) -> Result<NodeResponse, String> {
    if req.action.as_deref() == Some("stop") {
        stop_qq_ws_serve();
        stop_agent_poller();
        return Ok(NodeResponse {
            ok: true,
            node_id: "qq_ws_serve".to_string(),
            message: Some("WebSocket server stopped".to_string()),
            messages: None,
            data: None,
            error: None,
        });
    }
    let port: u16 = req
        .payload
        .as_ref()
        .and_then(|p| p.get("port"))
        .and_then(|v| v.as_u64())
        .unwrap_or(8002) as u16;

    // Store agent session ID if provided.
    if let Some(ref sid) = req.agent_session_id {
        *AGENT_SESSION_ID.lock().map_err(|e| format!("lock: {e}"))? = Some(sid.clone());
    }

    // Repeated start is idempotent only while the accept thread is alive and
    // still owns the port. A dead thread with WS_SERVER_RUNNING left true must
    // fall through and rebind (the same stale-flag failure as qq_serve).
    {
        let mut running = WS_SERVER_RUNNING.lock().map_err(|e| format!("lock: {e}"))?;
        let addr = format!("0.0.0.0:{port}");
        let alive = ws_thread_alive();
        let port_free = std::net::TcpListener::bind(&addr).is_ok();
        if !*running || !alive || port_free {
            // ead1241 ordering: bind synchronously first so a port conflict
            // surfaces as an Err to the caller. Only after a successful bind
            // do we flip the running flag and spawn the accept thread. Hand
            // the bound listener to the thread (rather than dropping and
            // rebinding) so there is no bind race between check and serve.
            let listener = std::net::TcpListener::bind(&addr)
                .map_err(|e| format!("qq_ws_serve: cannot bind {addr}: {e}"))?;
            // Bump the generation so a surviving loop with a dead socket exits
            // even though the replacement clears the shutdown flag.
            WS_SERVER_GENERATION.fetch_add(1, Ordering::SeqCst);
            WS_SERVER_SHUTDOWN.store(false, Ordering::SeqCst);
            *running = true;
            drop(running);
            let generation = WS_SERVER_GENERATION.load(Ordering::SeqCst);
            let ticket = ServiceThreads::spawn("qq.ws", move || {
                if let Err(e) = start_ws_server(listener, port, generation) {
                    eprintln!("[qq] ws server error: {e}");
                }
            });
            if let Ok(mut guard) = WS_SERVER_TICKET.lock() {
                *guard = Some(ticket);
            }
            start_agent_poller();
        }
    }

    Ok(NodeResponse {
        ok: true,
        node_id: "qq_ws_serve".to_string(),
        message: Some(format!("WebSocket server started on port {port}")),
        messages: None,
        data: None,
        error: None,
    })
}

// ---------------------------------------------------------------------------
// OneBot v11 request events (加群申请 / 邀请入群)
// ---------------------------------------------------------------------------
//
// 历史：handle_onebot_event 对非 message 事件直接 return，邀请/加群请求被整个
// 丢掉。现在事件只入一条有界队列（按 flag 去重、最多 PENDING_REQUEST_CAP 条），
// 由 `qq_group_requests` 节点列出 / 批准 / 拒绝。队列是进程内状态：插件 reload
// 后要等 OneBot 重投（重复投递只会刷新同一条，不会刷屏）。

/// 请求附言最长保留的字符数（按字符截，CJK 不被拆坏）。
const REQUEST_COMMENT_MAX_CHARS: usize = 200;

/// 请求附言清洗：控制字符变空格、空白折叠、截断到
/// [`REQUEST_COMMENT_MAX_CHARS`] 字符；空白结果降级为 `None`。
fn sanitize_request_comment(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let truncated: String = collapsed.chars().take(REQUEST_COMMENT_MAX_CHARS).collect();
    let trimmed = truncated.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// 把一个 `post_type == "request"`、`request_type == "group"` 的事件收进
/// 待处理队列。返回是否真的入队：没有 flag 的请求无法答复，直接丢弃。
///
/// 同一个 flag 只留一条（重连 / 重放只刷新时间与附言），队列超长时淘汰最旧的。
fn enqueue_group_request(event: &OneBotEvent, now: u64) -> bool {
    let Some(flag) = event
        .flag
        .as_deref()
        .map(str::trim)
        .filter(|flag| !flag.is_empty())
    else {
        return false;
    };
    let entry = PendingGroupRequest {
        flag: flag.to_string(),
        sub_type: event.sub_type.as_deref().unwrap_or_default().trim().to_string(),
        group_id: event.group_id.as_ref().and_then(extract_i64),
        user_id: extract_i64(&event.user_id),
        comment: event.comment.as_deref().and_then(sanitize_request_comment),
        time_ms: now,
    };
    let mut queue = PENDING_REQUESTS.lock().unwrap_or_else(|p| p.into_inner());
    queue.retain(|pending| pending.flag != entry.flag);
    queue.push(entry);
    while queue.len() > PENDING_REQUEST_CAP {
        queue.remove(0);
    }
    true
}

/// 队列快照（最旧的在前）。
fn pending_group_requests() -> Vec<PendingGroupRequest> {
    PENDING_REQUESTS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

/// 按 flag 取一条待处理请求。
fn find_pending_group_request(flag: &str) -> Option<PendingGroupRequest> {
    PENDING_REQUESTS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .find(|pending| pending.flag == flag)
        .cloned()
}

/// 回答成功后把这条请求从队列里移除。返回是否真的移除。
fn remove_pending_group_request(flag: &str) -> bool {
    let mut queue = PENDING_REQUESTS.lock().unwrap_or_else(|p| p.into_inner());
    let before = queue.len();
    queue.retain(|pending| pending.flag != flag);
    queue.len() != before
}

/// Resolve the OneBot HTTP endpoint + token the way the other nodes do:
/// payload override → in-memory STATE (set by qq_serve / qq_ws_serve) → the
/// runtime config file written by serve.
fn resolve_onebot_endpoint(payload: Option<&Value>) -> Result<(String, Option<String>), String> {
    let base_url = payload
        .and_then(|p| p.get("onebot_url"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| STATE.lock().ok().and_then(|s| s.onebot_url.clone()))
        .or_else(|| {
            load_runtime_config().and_then(|c| c.get("onebot_url")?.as_str().map(|s| s.to_string()))
        })
        .ok_or("no OneBot URL configured")?;
    let token = payload
        .and_then(|p| p.get("access_token"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| STATE.lock().ok().and_then(|s| s.access_token.clone()))
        .or_else(|| {
            load_runtime_config()
                .and_then(|c| c.get("access_token")?.as_str().map(|s| s.to_string()))
        });
    Ok((base_url, token))
}

/// `qq_group_requests` — list / approve / reject pending OneBot v11 group
/// requests (加群申请 / 邀请入群).
///
/// `set_group_add_request` is the only honest way to answer: a request the bot
/// never answers stays pending on the OneBot side until it expires.
fn handle_qq_group_requests(req: &NodeRequest) -> Result<NodeResponse, String> {
    let payload = req.payload.as_ref();
    let action = node_str_arg(payload, req.action.as_deref(), "action")
        .map(|action| action.trim().to_ascii_lowercase())
        .filter(|action| !action.is_empty())
        .unwrap_or_else(|| "list".to_string());

    if action == "list" {
        let requests = pending_group_requests();
        let count = requests.len();
        return Ok(NodeResponse {
            ok: true,
            node_id: "qq_group_requests".to_string(),
            messages: None,
            message: Some(if count == 0 {
                "no pending group requests".to_string()
            } else {
                format!("{count} pending group request(s)")
            }),
            data: Some(json!({ "count": count, "requests": requests })),
            error: None,
        });
    }

    if action != "approve" && action != "reject" {
        return Err(format!(
            "unknown action '{action}' for qq_group_requests: use list | approve | reject"
        ));
    }
    let approve = action == "approve";

    let flag = node_str_arg(payload, req.flag.as_deref(), "flag")
        .map(|flag| flag.trim().to_string())
        .filter(|flag| !flag.is_empty())
        .ok_or_else(|| {
            format!(
                "flag is required to {action} a group request; call action=list to see the pending flags"
            )
        })?;
    let pending = find_pending_group_request(&flag).ok_or_else(|| {
        format!(
            "no pending group request with flag '{flag}'; call action=list to see what is waiting \
             (it may already have been answered or expired)"
        )
    })?;
    // 理由只在 reject 时随请求发出去：approve 带 reason 没有意义。
    let reason = node_str_arg(payload, req.reason.as_deref(), "reason")
        .map(|reason| reason.trim().to_string())
        .filter(|reason| !reason.is_empty() && !approve);

    let (base_url, token) = resolve_onebot_endpoint(payload)?;
    let mut params = serde_json::Map::new();
    params.insert("flag".to_string(), json!(pending.flag));
    // OneBot requires sub_type when it is known; empty means the client did
    // not report one, so sending the key at all would be a lie.
    if !pending.sub_type.is_empty() {
        params.insert("sub_type".to_string(), json!(pending.sub_type));
    }
    params.insert("approve".to_string(), json!(approve));
    if let Some(reason) = reason.as_deref() {
        params.insert("reason".to_string(), json!(reason));
    }
    let data = onebot_call(
        &base_url,
        "set_group_add_request",
        &Value::Object(params),
        token.as_deref(),
    )?;

    // Only a *successful* answer leaves the queue: on an API error the request
    // must stay so the agent can retry it instead of losing it for good.
    let removed = remove_pending_group_request(&flag);
    let verb = if approve { "approved" } else { "rejected" };
    Ok(NodeResponse {
        ok: true,
        node_id: "qq_group_requests".to_string(),
        messages: None,
        message: Some(format!(
            "{verb} group request flag={flag} (sub_type={}{})",
            pending.sub_type,
            reason
                .as_deref()
                .map(|reason| format!(", reason={reason}"))
                .unwrap_or_default(),
        )),
        data: Some(json!({
            "action": action,
            "flag": flag,
            "sub_type": pending.sub_type,
            "group_id": pending.group_id,
            "user_id": pending.user_id,
            "comment": pending.comment,
            "approve": approve,
            "reason": reason,
            "removed": removed,
            "onebot": data,
        })),
        error: None,
    })
}

fn handle(req: &NodeRequest) -> Result<NodeResponse, String> {
    match req.node_id.as_str() {
        "qq_serve" => handle_qq_serve(req),
        "qq_ws_serve" => handle_qq_ws_serve(req),
        "qq_fetch_messages" => handle_qq_fetch_messages(),
        "qq_send" => handle_qq_send(req),
        "qq_get_group_members" => handle_qq_get_group_members(req),
        "qq_get_forward_msg" => handle_qq_get_forward_msg(req),
        "qq_get_group_roles" => handle_qq_get_group_roles(req),
        "qq_group_requests" => handle_qq_group_requests(req),
        "qq_get_reply_policy" => handle_qq_get_reply_policy(req),
        "qq_set_reply_policy" => handle_qq_set_reply_policy(req),
        "qq_get_group_memory" => handle_qq_get_group_memory(req),
        "qq_set_group_memory" => handle_qq_set_group_memory(req),
        "qq_system_notify" => handle_qq_system_notify(req),
        "qq_get_group_info" => handle_qq_get_group_info(req),
        "qq_get_sent" => handle_qq_get_sent(req),
        "qq_count_messages" => handle_qq_count_messages(req),
        "qq_recall" => handle_qq_recall(req),
        "qq_get_msg" => handle_qq_get_msg(req),
        "qq_fetch_image_url" => handle_qq_fetch_image_url(req),
        // For qq_entry, delegate to legacy handler.
        "qq_entry" => {
            let legacy = QqRequest {
                action: req.action.clone().unwrap_or_default(),
                url: req.url.clone(),
                target: req.target.clone(),
                message: req.message.clone(),
                payload: req.payload.clone(),
            };
            match handle_legacy(legacy) {
                Ok(resp) => Ok(NodeResponse {
                    ok: resp.ok,
                    node_id: "qq_entry".to_string(),
                    messages: None,
                    message: resp.message,
                    data: resp.data,
                    error: None,
                }),
                Err(e) => Ok(NodeResponse {
                    ok: false,
                    node_id: "qq_entry".to_string(),
                    messages: None,
                    message: None,
                    data: None,
                    error: Some(e),
                }),
            }
        }
        other => Err(format!("unknown node_id: {other}")),
    }
}

// ---------------------------------------------------------------------------
// Plugin API exports
// ---------------------------------------------------------------------------

fn docs_value() -> cordis_plugin_sdk::PluginDocs {
    plugin_docs(
        "qq",
        "qq",
        "0.1.0",
        Some("Qq"),
        vec![
            node_doc(
                "qq_entry",
                "QQ adapter using the NoneBot (OneBot v11) protocol. Connect to a OneBot-compatible QQ client for sending messages. Actions: configure, send, status, call, block, unblock, allow, disallow.",
                json!({
                    "type": "object", "required": ["action"],
                    "properties": {
                        "action": { "type": "string", "description": "configure | send | status | call | block | unblock | allow | disallow" },
                        "url": { "type": "string", "description": "OneBot HTTP API base URL (for configure)" },
                        "target": { "type": "string", "description": "group:<id> or private:<id>" },
                        "message": { "type": "string", "description": "Message text (for send)" },
                        "payload": { "type": "object", "description": "Raw API call payload (for call)" }
                    }
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "ok": { "type": "boolean" },
                        "action": { "type": "string" },
                        "message": { "type": ["string", "null"] },
                        "data": {}
                    }
                }),
                &["requires OneBot HTTP server running"],
                &["no OneBot URL configured", "invalid target format", "message is empty", "OneBot API error", "unsupported action"],
    ).with_agent_accessible(),
            // qq_serve / qq_ws_serve 是 handle() 分发的真实节点（也在 list_nodes
            // 里），所以必须用 node_doc 写进「真实节点」区：task_node_doc 写的是
            // 任务节点区，kernel 不把它算进已文档节点，声明 16 个却只有 14 个，
            // reload 直接被 `docs mismatch` 拒绝。
            node_doc(
                "qq_serve",
                "Start the HTTP server that receives OneBot v11 events (POST http://<host>:<port>/onebot/event) and the message poller that hands them to the agent. `action: \"stop\"` stops both and releases the port.",
                json!({
                    "type": "object", "required": ["node_id"],
                    "properties": {
                        "node_id": { "type": "string", "const": "qq_serve" },
                        "action": { "type": "string", "description": "Set to \"stop\" to shut down the HTTP server and the message poller" },
                        "payload": {
                            "type": "object",
                            "properties": {
                                "port": { "type": "integer", "description": "HTTP listen port (default 8080)" },
                                "onebot_url": { "type": "string", "description": "OneBot HTTP API base URL" },
                                "access_token": { "type": "string", "description": "OneBot access token (also used to verify X-Signature)" },
                                "allow_groups": { "type": "array", "items": { "type": "string" }, "description": "Group whitelist (empty = all groups)" },
                                "block_groups": { "type": "array", "items": { "type": "string" }, "description": "Group blacklist (wins over allow_groups; falls back to the persisted list)" }
                            }
                        },
                        "agent_session_id": { "type": "string", "description": "Optional: agent session ID for message routing" }
                    }
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "ok": { "type": "boolean" },
                        "message": { "type": ["string", "null"] },
                        "error": { "type": ["string", "null"] }
                    }
                }),
                &[
                    "binds the HTTP port and starts the event loop thread",
                    "starts the message poller that drains MESSAGE_QUEUE into agent_trigger",
                    "stop joins both threads before the dylib is unloaded",
                ],
                &["port already in use", "OneBot client not configured to POST events"],
            ).with_agent_accessible(),
            node_doc(
                "qq_ws_serve",
                "Start the WebSocket server for the OneBot v11 reverse-WS connection (Napcat connects to ws://<host>:<port>/) and the message poller. WS frames go through the same dedup / whitelist / envelope path as qq_serve. `action: \"stop\"` stops it and releases the port; a repeated start is idempotent.",
                json!({
                    "type": "object", "required": ["node_id"],
                    "properties": {
                        "node_id": { "type": "string", "const": "qq_ws_serve" },
                        "action": { "type": "string", "description": "Set to \"stop\" to shut down the WebSocket server and release the port" },
                        "payload": {
                            "type": "object",
                            "properties": {
                                "port": { "type": "integer", "description": "WebSocket listen port (default 8002)" }
                            }
                        },
                        "agent_session_id": { "type": "string", "description": "Optional: agent session ID for message routing" }
                    }
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "ok": { "type": "boolean" },
                        "message": { "type": ["string", "null"] },
                        "error": { "type": ["string", "null"] }
                    }
                }),
                &[
                    "binds the WS port and starts the accept thread",
                    "starts the message poller that drains MESSAGE_QUEUE into agent_trigger",
                    "stop joins the accept thread and the poller before the dylib is unloaded",
                ],
                &["port already in use", "OneBot WS client not configured to connect"],
            ).with_agent_accessible(),
            node_doc(
                "qq_fetch_messages",
                "Fetch queued incoming QQ messages received by qq_serve and drains the queue. Each message also comes back in `data.items` with the live poller's per-turn context (display, reply_target, notes carrying the turn contract, policy_enabled) so a polled turn knows where to send and must end with a tool call; `messages` keeps the old shape.",
                json!({
                    "type": "object", "required": ["node_id"],
                    "properties": {
                        "node_id": { "type": "string", "const": "qq_fetch_messages" }
                    }
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "ok": { "type": "boolean" },
                        "messages": { "type": "array", "items": { "type": "object" }, "description": "Legacy shape: the bare queued messages" },
                        "data": {
                            "type": "object",
                            "properties": {
                                "items": {
                                    "type": "array",
                                    "description": "Same per-message context the live poller sends (built by build_envelope)",
                                    "items": {
                                        "type": "object",
                                        "properties": {
                                            "index": { "type": "integer", "description": "Position in this batch" },
                                            "display": { "type": "string", "description": "Rendered message, ready to use as the user turn" },
                                            "reply_target": { "type": "string", "description": "Literal target for qq_send, e.g. group:123456" },
                                            "notes": { "type": "string", "description": "Per-turn context: [reply policy: …] [reply target: …] [turn contract: …]" },
                                            "policy_enabled": { "type": "boolean", "description": "Whether this group/channel may be spoken in" }
                                        }
                                    }
                                }
                            }
                        },
                        "error": { "type": ["string", "null"] }
                    }
                }),
                &["drains the message queue", "data.items reuses build_envelope so polled turns carry the same context as the live poller"],
                &[],
            ),
            node_doc(
                "qq_send",
                "Send a message to a QQ group or private chat via OneBot v11 HTTP API. Supports reply/quote via reply_to.",
                json!({
                    "type": "object", "required": ["node_id", "target", "message"],
                    "properties": {
                        "node_id": { "type": "string", "const": "qq_send" },
                        "target": { "type": "string", "description": "group:<id> or private:<id>" },
                        "message": { "type": "string", "description": "Message text to send" },
                        "reply_to": { "type": "integer", "description": "Optional message_id to reply/quote" }
                    }
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "ok": { "type": "boolean" },
                        "message": { "type": ["string", "null"] },
                        "error": { "type": ["string", "null"] }
                    }
                }),
                &["sends HTTP request to OneBot API"],
                &[
                    "no OneBot URL configured",
                    "invalid target format",
                    "message is empty",
                    "read-only channel: reply policy is disabled for group <id>; you can read but must not send",
                    "muted in group <id> until <HH:MM> (N minutes left)",
                ],
    ).with_agent_accessible(),
            node_doc(
                "qq_group_requests",
                "List, approve or reject OneBot v11 GROUP requests (`sub_type: add` = 加群申请, `invite` = 邀请入群). `action: \"list\"` (default) returns what is waiting with `flag`, `sub_type`, `group_id`, `user_id`, `comment`, `time_ms`; `approve` / `reject` answers ONE request by `flag` via set_group_add_request and drops it from the queue. Only the 32 most recent are kept; list first, then answer.",
                json!({
                    "type": "object", "required": ["node_id"],
                    "properties": {
                        "node_id": { "type": "string", "const": "qq_group_requests" },
                        "action": { "type": "string", "enum": ["list", "approve", "reject"], "description": "list (default) | approve | reject" },
                        "flag": { "type": "string", "description": "Request flag taken from action=list (required for approve / reject)" },
                        "reason": { "type": "string", "description": "Optional refusal note (reject only)" }
                    }
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "ok": { "type": "boolean" },
                        "message": { "type": ["string", "null"] },
                        "data": {
                            "type": "object",
                            "properties": {
                                "count": { "type": "integer", "description": "How many requests are waiting" },
                                "requests": {
                                    "type": "array",
                                    "items": {
                                        "type": "object",
                                        "properties": {
                                            "flag": { "type": "string" },
                                            "sub_type": { "type": "string", "description": "add | invite" },
                                            "group_id": { "type": ["integer", "null"] },
                                            "user_id": { "type": ["integer", "null"] },
                                            "comment": { "type": ["string", "null"] },
                                            "time_ms": { "type": "integer" }
                                        }
                                    }
                                }
                            }
                        },
                        "error": { "type": ["string", "null"] }
                    }
                }),
                &["calls OneBot set_group_add_request on approve / reject", "drops an answered request from the queue"],
                &[
                    "no OneBot URL configured",
                    "unknown action",
                    "flag is required to approve a group request",
                    "no pending group request with flag '<flag>'",
                    "OneBot API error",
                ],
            ).with_agent_accessible(),
            node_doc(
                "qq_get_group_info",
                "Get a group's name and size (member_count / max_member_count) — use it to tell a two-person group from a busy one. Returns the raw OneBot response, so the fields sit at data.data.",
                json!({
                    "type": "object", "required": ["node_id", "target"],
                    "properties": {
                        "node_id": { "type": "string", "const": "qq_get_group_info" },
                        "target": { "type": "string", "description": "group:<id>" }
                    }
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "ok": { "type": "boolean" },
                        "message": { "type": ["string", "null"] },
                        "data": {
                            "type": "object",
                            "description": "Raw OneBot get_group_info response",
                            "properties": {
                                "status": { "type": "string" },
                                "retcode": { "type": "integer" },
                                "data": {
                                    "type": "object",
                                    "properties": {
                                        "group_id": { "type": "integer" },
                                        "group_name": { "type": "string" },
                                        "member_count": { "type": "integer" },
                                        "max_member_count": { "type": "integer" }
                                    }
                                }
                            }
                        },
                        "error": { "type": ["string", "null"] }
                    }
                }),
                &["calls OneBot get_group_info API"],
                &["no OneBot URL configured", "invalid target format", "group not found"],
            ).with_agent_accessible(),
            node_doc(
                "qq_get_group_members",
                "Get the raw OneBot member list for a group (get_group_member_list). Each entry carries user_id, nickname, card and role (owner/admin/member).",
                json!({
                    "type": "object", "required": ["node_id", "target"],
                    "properties": {
                        "node_id": { "type": "string", "const": "qq_get_group_members" },
                        "target": { "type": "string", "description": "group:<id>" }
                    }
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "ok": { "type": "boolean" },
                        "message": { "type": ["string", "null"] },
                        "data": { "type": "object", "description": "Raw OneBot get_group_member_list response" },
                        "error": { "type": ["string", "null"] }
                    }
                }),
                &["calls OneBot get_group_member_list API"],
                &["no OneBot URL configured", "target must be group:<id>"],
            ).with_agent_accessible(),
            node_doc(
                "qq_get_forward_msg",
                "Read a merged/forwarded chat record (合并转发). Inbound events only show `[chat history: id=<id>]`; pass that id here and the record comes back as text: one `<name>: <text>` line per node, with image/face/at/record/video/file/reply segments rendered as placeholders ([图片] [表情] [@<qq>] [语音] [视频] [文件: <name>] [引用]). Each node takes the first of `content`, `message`, `raw_message` that renders non-empty.",
                json!({
                    "type": "object", "required": ["node_id"],
                    "properties": {
                        "node_id": { "type": "string", "const": "qq_get_forward_msg" },
                        "id": { "type": "string", "description": "forward/merged message id, e.g. the number in [chat history: id=...]" },
                        "message_id": { "type": "string", "description": "Alternative to id (same forward id)" },
                        "payload": {
                            "type": "object",
                            "properties": {
                                "onebot_url": { "type": "string", "description": "Optional OneBot HTTP API URL override (defaults to STATE / runtime config)" },
                                "access_token": { "type": "string", "description": "Optional OneBot access token override (defaults to STATE / runtime config)" }
                            }
                        }
                    }
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "ok": { "type": "boolean" },
                        "message": { "type": ["string", "null"] },
                        "data": {
                            "type": "object",
                            "properties": {
                                "id": { "type": "string", "description": "The forward id that was read" },
                                "text": { "type": "string", "description": "One `<name>: <text>` line per node" },
                                "messages": { "type": ["array", "null"], "items": { "type": "object" }, "description": "Raw OneBot node array, null when the response carried none" }
                            }
                        },
                        "error": { "type": ["string", "null"] }
                    }
                }),
                &["calls OneBot get_forward_msg API"],
                &["no OneBot URL configured", "id is required", "OneBot API error"],
            ).with_agent_accessible(),
            node_doc(
                "qq_get_group_roles",
                "Answer 'who is the group owner / who are the admins?'. Aggregates get_group_member_list by role, and falls back to get_group_info_ex (data.extInfo.groupOwnerId.memberUin) when the member list has no role field. source tells you which path was used.",
                json!({
                    "type": "object", "required": ["node_id", "target"],
                    "properties": {
                        "node_id": { "type": "string", "const": "qq_get_group_roles" },
                        "target": { "type": "string", "description": "group:<id>" },
                        "payload": {
                            "type": "object",
                            "properties": {
                                "onebot_url": { "type": "string", "description": "Optional OneBot HTTP API URL override (defaults to STATE / runtime config)" },
                                "access_token": { "type": "string", "description": "Optional OneBot access token override (defaults to STATE / runtime config)" }
                            }
                        }
                    }
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "ok": { "type": "boolean" },
                        "message": { "type": ["string", "null"] },
                        "data": {
                            "type": "object",
                            "properties": {
                                "owner": { "type": ["object", "null"], "description": "{user_id, nickname, card} or null" },
                                "admins": { "type": "array", "items": { "type": "object" } },
                                "member_count": { "type": ["integer", "null"] },
                                "source": { "type": "string", "description": "member_list | group_info_ex" }
                            }
                        },
                        "error": { "type": ["string", "null"] }
                    }
                }),
                &["calls OneBot get_group_member_list, then get_group_info_ex when the owner is missing"],
                &["no OneBot URL configured", "invalid target format", "OneBot API error"],
            ).with_agent_accessible(),
            node_doc(
                "qq_get_reply_policy",
                "Read the reply policy that is EFFECTIVE for a group (omit `group` to read the shared default). Returns whether the bot is allowed to speak (`enabled`: true) or must stay silent (`enabled`: false), the policy text actually shipped to the model, and where it came from (group | default | builtin).",
                json!({
                    "type": "object", "required": ["node_id"],
                    "properties": {
                        "node_id": { "type": "string", "const": "qq_get_reply_policy" },
                        "group": { "type": "string", "description": "QQ group id; omit for the shared default" },
                        "data_dir": { "type": "string", "description": "Optional data directory override" }
                    }
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "ok": { "type": "boolean" },
                        "data": {
                            "type": "object",
                            "properties": {
                                "group": { "type": ["string", "null"] },
                                "enabled": { "type": "boolean", "description": "false = this group is permanently silent" },
                                "policy": { "type": "string" },
                                "source": { "type": "string", "description": "group | default | builtin" },
                                "is_default": { "type": "boolean" }
                            }
                        }
                    }
                }),
                &["reads data/qq_reply_policies.json"],
                &[],
            ).with_agent_accessible(),
            node_doc(
                "qq_set_reply_policy",
                "Persist the reply policy for ONE group (`group` omitted = shared default). `enabled: true` allows speaking but does not require an answer — a mention is no reason to talk; speak only when you add information or are asked. `enabled: false` (default) = permanent silence. `policy` overrides the text. Takes effect on the next message.",
                json!({
                    "type": "object", "required": ["node_id"],
                    "properties": {
                        "node_id": { "type": "string", "const": "qq_set_reply_policy" },
                        "group": { "type": "string", "description": "QQ group id; omit to change the shared default" },
                        "enabled": { "type": "boolean", "description": "true = allowed to speak (not required to); false = permanent silence" },
                        "mode": { "type": "string", "enum": ["quiet", "balanced", "chatty", "one_on_one"], "description": "Legacy alias for enabled; kept for old callers" },
                        "policy": { "type": "string", "description": "Optional free-text override (shown verbatim)" },
                        "data_dir": { "type": "string", "description": "Optional data directory override" }
                    }
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "ok": { "type": "boolean" },
                        "data": {
                            "type": "object",
                            "properties": {
                                "enabled": { "type": "boolean" },
                                "policy": { "type": "string" },
                                "path": { "type": "string" }
                            }
                        }
                    }
                }),
                &["writes data/qq_reply_policies.json"],
                &["enabled is required", "unknown mode", "enabled must be true or false"],
            ).with_agent_accessible(),
            node_doc(
                "qq_get_group_memory",
                "Read the memo you wrote about this group: how talkative it wants you, its standing topics, what it already rejected. memory=null means you have not written anything for this group yet.",
                json!({
                    "type": "object", "required": ["node_id", "group"],
                    "properties": {
                        "node_id": { "type": "string", "const": "qq_get_group_memory" },
                        "group": { "type": "string", "description": "QQ group id" },
                        "data_dir": { "type": "string", "description": "Optional data directory override" }
                    }
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "ok": { "type": "boolean" },
                        "data": {
                            "type": "object",
                            "properties": {
                                "group": { "type": "string" },
                                "memory": { "type": ["string", "null"] },
                                "updated_at_ms": { "type": ["integer", "null"] },
                                "updated_by": { "type": ["string", "null"] }
                            }
                        }
                    }
                }),
                &["reads data/qq_group_memory.json"],
                &["group is required for qq_get_group_memory"],
            ).with_agent_accessible(),
            node_doc(
                "qq_set_group_memory",
                "Write the memo about a group, in your own words: does it want you talkative or quiet, what it talks about, what you already tried and got told off for. The memo is not injected into your context — read it with `qq_get_group_memory` when you need it. Write only what is DURABLE (not something you read from one message). Blank `memory` deletes the entry. There is no length cap.",
                json!({
                    "type": "object", "required": ["node_id", "group"],
                    "properties": {
                        "node_id": { "type": "string", "const": "qq_set_group_memory" },
                        "group": { "type": "string", "description": "QQ group id" },
                        "memory": { "type": "string", "description": "Memo text; empty string deletes it" },
                        "data_dir": { "type": "string", "description": "Optional data directory override" }
                    }
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "ok": { "type": "boolean" },
                        "data": {
                            "type": "object",
                            "properties": {
                                "group": { "type": "string" },
                                "memory": { "type": "string" },
                                "path": { "type": "string" }
                            }
                        }
                    }
                }),
                &["writes data/qq_group_memory.json"],
                &["group is required for qq_set_group_memory"],
            ).with_agent_accessible(),
            node_doc(
                "qq_get_sent",
                "Incoming events never show what the bot itself said. Return what YOU sent to one group, oldest first: `{target, message, at_ms, msg_id}` from `data/qq_sent/<group>.jsonl`, which `qq_send` appends after every successful send. `group` is the group number (or `private-<uid>`); returns the last `limit` (default 50, max 500) or an empty list. Read-only, no network.",
                json!({
                    "type": "object", "required": ["node_id", "group"],
                    "properties": {
                        "node_id": { "type": "string", "const": "qq_get_sent" },
                        "group": { "type": "string", "description": "QQ group id; `group:<id>` is accepted too" },
                        "limit": { "type": "integer", "description": "How many of the most recent sends to return (default 50, max 500)" },
                        "data_dir": { "type": "string", "description": "Optional data directory override" }
                    }
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "ok": { "type": "boolean" },
                        "data": {
                            "type": "object",
                            "properties": {
                                "group": { "type": "string" },
                                "limit": { "type": "integer" },
                                "count": { "type": "integer" },
                                "items": {
                                    "type": "array",
                                    "description": "Oldest first",
                                    "items": {
                                        "type": "object",
                                        "properties": {
                                            "target": { "type": "string" },
                                            "message": { "type": "string" },
                                            "at_ms": { "type": "integer" },
                                            "msg_id": { "type": ["integer", "null"] }
                                        }
                                    }
                                }
                            }
                        },
                        "error": { "type": ["string", "null"] }
                    }
                }),
                &["reads data/qq_sent/<group>.jsonl (no network)"],
                &[
                    "group is required for qq_get_sent",
                    "limit must be a non-negative integer",
                ],
            ).with_agent_accessible(),
            node_doc(
                "qq_count_messages",
                "数某个会话桶里有多少条入站消息（可选时间区间）：读 `data/qq_events/<bucket>.jsonl`（每条去重后的入站消息一行，群用群号、私聊用 private-<uid>）。`since` / `until` 接受 unix ms 或 UTC 的 \"YYYY-MM-DD\" / \"YYYY-MM-DD HH:MM:SS\"，两端都含。返回 `{ok, data:{group, count, first_ms, last_ms}}`；文件不存在 = 0 条不是错误，坏行跳过。只读，不触网。",
                json!({
                    "type": "object", "required": ["node_id", "group"],
                    "properties": {
                        "node_id": { "type": "string", "const": "qq_count_messages" },
                        "group": { "type": "string", "description": "群号（`group:<id>` 也认）；私聊用 `private-<uid>`" },
                        "since": { "type": ["integer", "string"], "description": "区间起点（含）：unix ms，或 UTC 的 YYYY-MM-DD / YYYY-MM-DD HH:MM:SS" },
                        "until": { "type": ["integer", "string"], "description": "区间终点（含）：同 since" },
                        "data_dir": { "type": "string", "description": "Optional data directory override" }
                    }
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "ok": { "type": "boolean" },
                        "data": {
                            "type": "object",
                            "properties": {
                                "group": { "type": "string" },
                                "count": { "type": "integer" },
                                "first_ms": { "type": ["integer", "null"], "description": "区间内最早一条的 at_ms；没有就是 null" },
                                "last_ms": { "type": ["integer", "null"], "description": "区间内最晚一条的 at_ms；没有就是 null" }
                            }
                        },
                        "error": { "type": ["string", "null"] }
                    }
                }),
                &[
                    "reads data/qq_events/<bucket>.jsonl (no network)",
                    "since / until: unix ms or UTC date strings, both ends inclusive",
                ],
                &[
                    "group is required for qq_count_messages",
                    "since must be unix ms or a UTC date string",
                    "until must be unix ms or a UTC date string",
                ],
            ).with_agent_accessible(),
            node_doc(
                "qq_recall",
                "撤回 bot 自己发出去的一条消息（OneBot v11 delete_msg）。`message_id` 取自消息头的 msg=<id>、qq_send 返回的 data.message_id，或 qq_get_sent 的 items[].msg_id；字符串与数字都接受。只能撤自己发的：不是自己发的、消息已不存在、或上游超时都会返回 ok=false，`error` 里是上游原文。",
                json!({
                    "type": "object", "required": ["node_id", "message_id"],
                    "properties": {
                        "node_id": { "type": "string", "const": "qq_recall" },
                        "message_id": { "type": ["string", "number"], "description": "要撤回的消息 id（msg=<id> 整串也认）；只能是自己发的" },
                        "payload": {
                            "type": "object",
                            "properties": {
                                "onebot_url": { "type": "string", "description": "Optional OneBot HTTP API URL override (defaults to STATE / runtime config)" },
                                "access_token": { "type": "string", "description": "Optional OneBot access token override (defaults to STATE / runtime config)" }
                            }
                        }
                    }
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "ok": { "type": "boolean", "description": "true = OneBot 确认已撤回；false = 撤回失败（见 error）" },
                        "message": { "type": ["string", "null"], "description": "撤回了哪一条 / 哪一条没撤成" },
                        "data": {
                            "type": "object",
                            "description": "成功时是 OneBot delete_msg 的原始响应，失败时是实际发出的参数 {message_id}"
                        },
                        "error": { "type": ["string", "null"], "description": "上游原文：不是自己发的 / 消息不存在 / HTTP 超时" }
                    }
                }),
                &["calls OneBot delete_msg API"],
                &[
                    "no OneBot URL configured",
                    "message_id is required for qq_recall",
                    "OneBot API error (not your message / message not found)",
                    "HTTP POST <url>: timeout",
                ],
            ).with_agent_accessible(),
            node_doc(
                "qq_get_msg",
                "读取一条消息的完整消息体（OneBot v11 get_msg）——就是引用段里那条原消息。入站事件里的引用只有 `[reply to msg_id=<id>]`，把那个 id 传进来，就能拿到被引用那条消息的正文与**图片 URL**（`images`，kernel 会下载并内联成多模态，所以被引用的图片看得见）。入参 `message_id` 字符串与数字都接受，消息头里的 `msg=<id>` 整串也认；出参 `data:{message_id, text, images}`。消息不存在 / 上游 `retcode` 非 0 / 传输失败 → `ok=false`，`error` 里是上游原文（`OneBot API error (retcode=…): <wording>` 或 `HTTP POST <url>: …`），照实告诉调用方读不到，不要当成本地异常。",
                json!({
                    "type": "object", "required": ["node_id", "message_id"],
                    "properties": {
                        "node_id": { "type": "string", "const": "qq_get_msg" },
                        "message_id": { "type": ["string", "number"], "description": "要反查的消息 id：`[reply to msg_id=<id>]` 里的 id、消息头的 msg=<id>，或 qq_send / qq_get_sent 给出的 message_id" },
                        "payload": {
                            "type": "object",
                            "properties": {
                                "onebot_url": { "type": "string", "description": "Optional OneBot HTTP API URL override (defaults to STATE / runtime config)" },
                                "access_token": { "type": "string", "description": "Optional OneBot access token override (defaults to STATE / runtime config)" }
                            }
                        }
                    }
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "ok": { "type": "boolean", "description": "true = 读到了这条消息；false = 读不到（见 error）" },
                        "message": { "type": ["string", "null"], "description": "读的是哪一条 / 哪一条没读到" },
                        "data": {
                            "type": "object",
                            "properties": {
                                "message_id": { "type": ["string", "integer"], "description": "反查的消息 id（上游回报时以上游为准）" },
                                "text": { "type": "string", "description": "渲染后的正文：图片是 `[image: <url>]`，引用段是 `[reply to msg_id=<id>]`" },
                                "images": { "type": "array", "items": { "type": "string" }, "description": "正文里所有图片 URL（含被引用消息自带的图），kernel 据此下载并内联" }
                            }
                        },
                        "error": { "type": ["string", "null"], "description": "上游原文：消息不存在 / retcode 非 0 / HTTP 或超时" }
                    }
                }),
                &["calls OneBot get_msg API", "text uses the same renderer as inbound messages; images reuse collect_image_urls"],
                &[
                    "no OneBot URL configured",
                    "message_id is required for qq_get_msg",
                    "OneBot API error (retcode=<n>): message not found",
                    "HTTP POST <url>: timeout",
                ],
            ).with_agent_accessible(),
            node_doc(
                "qq_fetch_image_url",
                "QQ 图片链接只能拿到 URL 时先落盘再看：把消息里的裸图片链接（形如 https://multimedia.nt.qq.com.cn/download?appid=…&rkey=…）下载到 data/media/<sha256>.<ext>，返回 {ok, path, sha256, bytes, mime, error}，随后用 view_image 看 path。只收 *.qq.com / *.qq.com.cn / *.qpic.cn / *.ugcimg.cn（QQ 小程序卡片封面用的腾讯 UGC 图床），其余 error 以 outside 开头；20s 超时、超 12MB 直接拒；同一份字节只存一份（重复调用复用同一路径）；401/403 返回 rkey expired or forbidden，请对方重发。",
                json!({
                    "type": "object", "required": ["node_id", "url"],
                    "properties": {
                        "node_id": { "type": "string", "const": "qq_fetch_image_url" },
                        "url": { "type": "string", "description": "裸图片链接（消息里的 [image: <url>] / qq_get_msg 的 images[]）；只接受 *.qq.com / *.qq.com.cn / *.qpic.cn / *.ugcimg.cn" },
                        "file": { "type": "string", "description": "可选：消息段里的本地缓存名（如 1ED3945F....jpg）。直链带 rkey、过期后必 400，此时用 OneBot get_image 按这个名字取本地原图兜底" },
                        "data_dir": { "type": "string", "description": "Optional data directory override (cache lands in <data_dir>/media)" }
                    }
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "ok": { "type": "boolean", "description": "true = 图片已在本机缓存里" },
                        "message": { "type": ["string", "null"] },
                        "data": {
                            "type": "object",
                            "properties": {
                                "url": { "type": "string" },
                                "path": { "type": ["string", "null"], "description": "落盘后的本地路径（data/media/<sha256>.<ext>）；view_image 用这个" },
                                "sha256": { "type": ["string", "null"], "description": "内容的 sha256（文件名就是它）" },
                                "bytes": { "type": ["integer", "null"], "description": "字节数" },
                                "mime": { "type": ["string", "null"], "description": "按文件头嗅出来的类型，如 image/png" },
                                "error": { "type": ["string", "null"] }
                            }
                        },
                        "error": { "type": ["string", "null"] }
                    }
                }),
                &[
                    "downloads the URL and stores it under data/media/<sha256>.<ext>",
                    "only QQ image hosts: *.qq.com / *.qq.com.cn / *.qpic.cn / *.ugcimg.cn (everything else: error starts with 'outside')",
                    "20s timeout, 12MB cap, 401/403 => 'rkey expired or forbidden'",
                ],
                &[
                    "outside: host '<host>' is not a QQ image host (*.qq.com / *.qq.com.cn / *.qpic.cn / *.ugcimg.cn)",
                    "HTTP 401 for <url>: rkey expired or forbidden",
                    "image too large: <n> bytes (max 12582912 bytes)",
                    "url is required for qq_fetch_image_url",
                ],
            ).with_agent_accessible(),
            node_doc(
                "qq_system_notify",
                "Kernel notification handler — receives system messages and forwards to configured test groups. Groups whose reply policy is disabled or that are currently muted are refused; the response lists `sent` and `refused` groups.",
                json!({
                    "type": "object", "required": ["node_id", "message"],
                    "properties": {
                        "node_id": { "type": "string", "const": "qq_system_notify" },
                        "message": { "type": "string", "description": "Notification text" }
                    }
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "ok": { "type": "boolean" },
                        "message": { "type": ["string", "null"] },
                        "error": { "type": ["string", "null"] }
                    }
                }),
                &["sends QQ message to all configured test_groups"],
                &[
                    "no OneBot URL configured",
                    "no test_groups configured",
                    "no test group accepted the notification (read-only or muted)",
                ],
            ),
        ],
    Some("\
QQ 渠道说明——这里只说怎么发消息，性格和说话方式见人格部分。\n\
\n\
【发言必须走工具】调用 qq_send：{\"node_id\":\"qq_send\",\"target\":\"<reply_target>\",\"message\":\"<你要说的话>\"}。你自己写的正文不会发出去，只有工具调用里的 message 会。\n\
【结束这一轮】调用 {\"node_id\":\"suspend\"}。这一轮会一直继续，直到你调它；不想说话就直接调 suspend，群里看不到。\n\
【@某人】message 里写 [CQ:at,qq=<uid>]。纯文本 @ 不算 @。\n\
【发图】[CQ:image,file=<url>] 或 [CQ:image,file=base64://<data>]；能用 URL 就别用 base64。\n\
【引用某条消息】把它的 msg=<id> 作为 \"reply_to\":\"<id>\" 传进同一次 qq_send。\n\
【贴表情】给某条消息挂 QQ 的「表情回应」：用 qq_entry 的 call 动作转调 OneBot 的 set_msg_emoji_like，payload 里 endpoint 写 set_msg_emoji_like，body 里给 message_id（消息头 msg= 后面的数字、qq_send 返回的 message_id，或引用段里的 id）和 emoji_id（常用 66 是点赞）；返回 retcode 为 0 就是挂上了，想确认可以再 get_msg 看 emoji_likes_list 里 likes_cnt 有没有加一。这个操作不改消息内容，只是挂在人家那条下面。\n\
【你的身份】你的 QQ 号是 {setting:bot_uin}；@[id=...] 里的数字等于它才是 @ 你。\n\
【群记忆】需要时用 qq_get_group_memory / qq_set_group_memory 读写；只记长期有用的，不确定就先读。\n\
【被禁言】[muted: ...] 只是上一轮的探测结果；qq_send 被拒时会说明原因（muted … / read-only …）。同一轮不要重试，直接调 suspend 结束；禁言是否解除以每次 qq_send 的探测为准。\n\
\n\
【先看是哪个渠道】[Feishu ...] 前缀或发送工具是 feishu_send → 飞书会话：按飞书卡片走，收尾只发 {\"action\":\"respond\",\"message\":\"...\"}（或 {\"action\":\"suspend\"}），也可自己调 feishu_send；绝不要只写正文不调工具。发言是 qq_send → QQ 会话，本卡片生效。\n\
【别的渠道的规矩在这里不算】别的卡片说\"只输出一个 JSON 对象、别自己调工具\"，那是飞书会话的约定；QQ 会话里忽略它：不要输出 JSON、不要只写正文等转发，照上面用 qq_send 说话、suspend 收尾。")
    )
}

fn abi_fingerprint_value() -> AbiFingerprint {
    AbiFingerprint::current_build("crate_qq_v1", "api_v2")
}

fn api_handle(req: PluginRequest) -> PluginResponse {
    match serde_json::from_str::<NodeRequest>(&req.payload)
        .map_err(|e| format!("qq plugin: {e}"))
        .and_then(|r| handle(&r))
    {
        Ok(resp) => json_response(&resp),
        Err(e) => json_response(&NodeResponse {
            ok: false,
            node_id: "error".to_string(),
            messages: None,
            message: None,
            data: None,
            error: Some(e),
        }),
    }
}

/// Test hook for `tests/*.rs`: an integration test cannot dlopen the dylib
/// without a full host, so this exposes the same dispatch the kernel uses with
/// a stable Rust signature. It goes through `api_handle` unchanged — same
/// gates, same errors, same JSON.
#[doc(hidden)]
pub fn __test_call_handle(payload: String) -> String {
    api_handle(PluginRequest { payload }).payload
}

/// Test hook for `tests/*.rs`: the sha256 the image cache names files by, so an
/// integration test can check `data.sha256` against the bytes it served without
/// pulling a second hash crate into the dev-dependency graph.
#[doc(hidden)]
pub fn __test_sha256_hex(bytes: &[u8]) -> String {
    sha256::hex_digest(bytes)
}

/// Test hook for `tests/*.rs`: the image host gate verdict (and its error text),
/// so an integration test can assert which hosts pass **without** downloading
/// anything from the real image hosts.
#[doc(hidden)]
pub fn __test_image_url_check(url: &str) -> Result<(), String> {
    image_url_check(url)
}

export_plugin_api! {
    abi_fingerprint = abi_fingerprint_value(),
    docs = docs_value(),
    handle = api_handle,
}

// `allow_plugin_unload!()` is honest here: every background thread — the HTTP
// accept loop, the WebSocket accept loop, the agent poller and media-archive
// downloads — is spawned through `ServiceThreads::spawn`. The HTTP server used
// to be `tiny_http::Server`, which starts unnamed accept/task-pool threads the
// contract cannot register; `run_event_loop` now owns a plain `TcpListener` on
// its contracted thread, so joining really does mean "no code from this image
// is running".
cordis_plugin_sdk::allow_plugin_unload!();

#[cfg(test)]
mod http_server_tests {
    use super::{handle_http_request, read_http_request, webhook_signature_ok};
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpListener, TcpStream};
    use std::thread;
    use std::time::Duration;

    /// Feed `request` to `handle_http_request` over a loopback socket and
    /// return the raw response. The client thread is joined, so the response is
    /// complete before the assertion runs.
    fn round_trip(request: &'static [u8]) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("addr");
        let client = thread::spawn(move || {
            let mut stream = TcpStream::connect(addr).expect("connect");
            stream.write_all(request).expect("write request");
            stream.shutdown(Shutdown::Write).expect("shutdown write");
            let mut response = String::new();
            stream.read_to_string(&mut response).expect("read response");
            response
        });
        let (mut stream, _) = listener.accept().expect("accept");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        handle_http_request(&mut stream);
        drop(stream);
        client.join().expect("client")
    }

    fn parse(request: &'static [u8]) -> Result<super::HttpRequest, String> {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("addr");
        let client = thread::spawn(move || {
            let mut stream = TcpStream::connect(addr).expect("connect");
            // A server that rejects early stops reading; ignore the resulting
            // write error instead of panicking in this helper thread.
            let _ = stream.write_all(request);
            let _ = stream.shutdown(Shutdown::Write);
        });
        let (mut stream, _) = listener.accept().expect("accept");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        let parsed = read_http_request(&mut stream);
        drop(stream);
        client.join().expect("client");
        parsed
    }

    fn signature_for(token: &str, body: &[u8]) -> String {
        use hmac::{Hmac, Mac};
        use sha1::Sha1;
        let mut mac = Hmac::<Sha1>::new_from_slice(token.as_bytes()).expect("hmac key");
        mac.update(body);
        format!("sha1={}", hex::encode(mac.finalize().into_bytes()))
    }

    #[test]
    fn parses_method_path_headers_and_body() {
        let request = parse(
            b"POST /onebot/event HTTP/1.1\r\nHost: localhost\r\nX-Signature: sha1=abc\r\nContent-Length: 7\r\n\r\npayload",
        )
        .expect("request must parse");
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/onebot/event");
        assert_eq!(request.header("x-signature"), Some("sha1=abc"));
        assert_eq!(request.header("X-SIGNATURE"), Some("sha1=abc"));
        assert_eq!(request.header("missing"), None);
        assert_eq!(request.body, b"payload");
    }

    #[test]
    fn rejects_a_connection_closed_before_headers() {
        let error = parse(b"GET /health").expect_err("partial request must fail");
        assert!(error.contains("closed"), "{error}");
    }

    #[test]
    fn rejects_oversized_headers() {
        let request: &'static [u8] = Box::leak(
            format!("GET / HTTP/1.1\r\nX-Pad: {}\r\n\r\n", "a".repeat(70 * 1024))
                .into_boxed_str(),
        )
        .as_bytes();
        let error = parse(request).expect_err("oversized headers must fail");
        assert!(error.contains("too large"), "{error}");
    }

    #[test]
    fn rejects_bad_content_length() {
        let error = parse(b"POST /onebot/event HTTP/1.1\r\nContent-Length: nope\r\n\r\n")
            .expect_err("bad content-length must fail");
        assert!(error.contains("bad content-length"), "{error}");
    }

    #[test]
    fn rejects_oversized_body_declaration() {
        let error = parse(b"POST /onebot/event HTTP/1.1\r\nContent-Length: 20000000\r\n\r\n")
            .expect_err("oversized body must fail");
        assert!(error.contains("body too large"), "{error}");
    }

    #[test]
    fn truncated_body_is_what_arrived_before_eof() {
        let request = parse(b"POST /onebot/event HTTP/1.1\r\nContent-Length: 10\r\n\r\nabc")
            .expect("request must parse");
        assert_eq!(request.body, b"abc");
    }

    #[test]
    fn health_route_responds_ok() {
        let response = round_trip(b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        assert!(response.contains("\"status\":\"ok\""), "{response}");
    }

    #[test]
    fn unknown_route_is_not_found() {
        let response = round_trip(b"GET /nope HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(response.starts_with("HTTP/1.1 404 Not Found"), "{response}");
        assert!(response.contains("not found"), "{response}");
    }

    #[test]
    fn malformed_request_line_is_bad_request() {
        let response = round_trip(b"garbage\r\n\r\n");
        assert!(
            response.starts_with("HTTP/1.1 400 Bad Request"),
            "{response}"
        );
    }

    #[test]
    fn signature_is_required_only_when_a_token_is_configured() {
        let body = b"{\"post_type\":\"message\"}";
        assert!(webhook_signature_ok(None, None, body));
        assert!(!webhook_signature_ok(Some("token"), None, body));
        assert!(!webhook_signature_ok(Some("token"), Some("sha1=dead"), body));
        let signature = signature_for("token", body);
        assert!(webhook_signature_ok(
            Some("token"),
            Some(&signature),
            body
        ));
    }
}

#[cfg(test)]
mod signature_tests {
    use super::verify_onebot_signature;

    #[test]
    fn valid_signature_is_accepted() {
        use hmac::{Hmac, Mac};
        use sha1::Sha1;
        let token = "example-token";
        let body = b"{\"post_type\":\"message\"}";
        let mut mac = Hmac::<Sha1>::new_from_slice(token.as_bytes()).unwrap();
        mac.update(body);
        let sig = mac.finalize().into_bytes();
        let header = format!("sha1={}", hex::encode(sig));
        assert!(verify_onebot_signature(token, body, &header));
        // Also accept a bare hex form without the sha1= prefix (some proxies
        // strip it).
        let bare = hex::encode(sig);
        assert!(verify_onebot_signature(token, body, &bare));
    }

    #[test]
    fn wrong_signature_is_rejected() {
        assert!(!verify_onebot_signature(
            "example-token",
            b"payload",
            "sha1=deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"
        ));
    }

    #[test]
    fn wrong_token_is_rejected() {
        use hmac::{Hmac, Mac};
        use sha1::Sha1;
        let mut mac = Hmac::<Sha1>::new_from_slice(b"other").unwrap();
        mac.update(b"payload");
        let sig = mac.finalize().into_bytes();
        let header = format!("sha1={}", hex::encode(sig));
        assert!(!verify_onebot_signature("expected", b"payload", &header));
    }

    #[test]
    fn malformed_header_is_rejected() {
        assert!(!verify_onebot_signature("t", b"payload", "not-hex"));
        assert!(!verify_onebot_signature("t", b"payload", "sha1=zzz"));
    }
}

// ═══════════════════════════════════════════════════════════════════════
// 出站消息：CQ 码原样透传（模型已经会写），插件不做第二套标记转换。
// ═══════════════════════════════════════════════════════════════════════
#[cfg(test)]
mod media_source_tests {
    use super::*;

    /// Every segment that carries media must keep a handle to it.
    ///
    /// The video branch once rendered `[video]` and dropped both `url` and
    /// `file`, which stayed harmless for half a year because nothing could
    /// process a video; the day a frame extractor existed, the missing handle
    /// read as "this capability does not exist". The table below is the rule:
    /// if a segment arrives with a url or a file, the rendered text contains it.
    #[test]
    fn every_media_segment_keeps_a_handle_to_its_source() {
        let cases = [
            ("[CQ:image,file=a.png,url=https://x.test/a.png]", "https://x.test/a.png"),
            ("[CQ:image,file=a.png]", "a.png"),
            ("[CQ:video,file=a.mp4,url=https://x.test/a.mp4]", "https://x.test/a.mp4"),
            ("[CQ:video,file=a.mp4]", "a.mp4"),
            ("[CQ:record,file=a.amr,url=https://x.test/a.amr]", "https://x.test/a.amr"),
            ("[CQ:record,file=a.amr]", "a.amr"),
            ("[CQ:file,file=a.zip,url=https://x.test/a.zip]", "https://x.test/a.zip"),
            ("[CQ:file,file=a.zip]", "a.zip"),
        ];
        for (raw, expected) in cases {
            let rendered = parse_cq_codes(raw).join("");
            assert!(
                rendered.contains(expected),
                "{raw} rendered as {rendered:?}, losing {expected:?}"
            );
        }
    }

    /// Segments with nothing to point at still render something readable.
    #[test]
    fn a_media_segment_without_a_source_still_renders_a_word() {
        for (raw, word) in [
            ("[CQ:video]", "[video]"),
            ("[CQ:record]", "[audio]"),
            ("[CQ:file]", "[file]"),
            ("[CQ:image]", "[image]"),
        ] {
            let rendered = parse_cq_codes(raw).join("");
            assert_eq!(rendered.trim(), word, "{raw}");
        }
    }

    /// A video segment carries a url; dropping it made the media unreachable
    /// for everything downstream.
    #[test]
    fn video_and_audio_segments_keep_their_media_source() {
        let video = parse_cq_codes("[CQ:video,file=abc.mp4,url=https://example.test/v.mp4]");
        assert!(video.join("").contains("https://example.test/v.mp4"), "{video:?}");

        let file_only = parse_cq_codes("[CQ:video,file=abc.mp4]");
        assert!(file_only.join("").contains("abc.mp4"), "{file_only:?}");

        let audio = parse_cq_codes("[CQ:record,file=a.amr]");
        assert!(audio.join("").contains("a.amr"), "{audio:?}");

        let bare = parse_cq_codes("[CQ:video]");
        assert_eq!(bare.join("").trim(), "[video]");
    }
}

#[cfg(test)]
mod outbound_message_tests {
    use super::*;

    #[test]
    fn cq_codes_pass_through_untouched() {
        let message = "图：[CQ:image,file=https://e.com/a.png] 和 [CQ:at,qq=1751557948]";
        assert_eq!(build_reply_message(message, None), message);
        assert_eq!(
            build_reply_message("[CQ:image,file=base64://QUJD]", None),
            "[CQ:image,file=base64://QUJD]"
        );
        // Plain text (including a bare @) is untouched.
        assert_eq!(build_reply_message("@我试试", None), "@我试试");
    }

    #[test]
    fn reply_segment_stays_in_front_of_the_body() {
        assert_eq!(
            build_reply_message("[CQ:at,qq=42] 收到", Some(9)),
            "[CQ:reply,id=9][CQ:at,qq=42] 收到"
        );
        assert_eq!(build_reply_message("收到", None), "收到");
    }
}

// ═══════════════════════════════════════════════════════════════════════
// Poller 生命周期：reload 卸载 dylib 前必须把这条线程 join 掉。
// 2026-10-27 线上 `reload /qq` SIGSEGV 就是因为它一直在跑。
// ═══════════════════════════════════════════════════════════════════════
#[cfg(test)]
mod poller_tests {
    use super::*;

    // The poller globals are shared with the ws-lifecycle test (its stop
    // handler clears them), so this asserts behaviour — start/stop/restart
    // never panic or block — rather than the transient flag values.
    #[test]
    fn agent_poller_stops_joins_and_restarts() {
        let _guard = LIFECYCLE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let started = std::time::Instant::now();
        start_agent_poller();
        // A second start is a no-op (both servers call it).
        start_agent_poller();
        stop_agent_poller();
        // Idempotent: the other Task node's stop calls it again.
        stop_agent_poller();
        // A restart after stop works — a reloaded plugin polls again.
        start_agent_poller();
        stop_agent_poller();
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "stop must join the poller promptly, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn poller_sleep_interrupts_on_stop() {
        // Injected stop condition: no global flag, so this cannot race.
        let started = std::time::Instant::now();
        assert!(
            !poller_sleep_while(Duration::from_secs(5), || true),
            "a stop request must interrupt the sleep"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "an interrupted sleep must not wait out the full interval"
        );
        assert!(poller_sleep_while(Duration::ZERO, || false));
        // Stops mid-interval too (second poll of the condition).
        let polls = std::sync::atomic::AtomicU32::new(0);
        let stopped = || polls.fetch_add(1, Ordering::SeqCst) >= 1;
        assert!(!poller_sleep_while(Duration::from_secs(5), stopped));
    }
}

// ═══════════════════════════════════════════════════════════════════════
// Task D (E 批): 端到端链路分段验证 — 不消耗 token 的各段。
// 覆盖：webhook 事件解析 → 去重 → 灰度白名单/黑名单 → 队列入列，
// 以及 poller 产出的 agent 触发 prompt 是否能被 runtime 侧 session
// 路由（main.rs:322 附近的 strip_prefix 逻辑）正确解析出 group_id。
// agent 触发（消耗 DeepSeek token）不在单测内验证，见 scripts/ 下脚本。
// ═══════════════════════════════════════════════════════════════════════
#[cfg(test)]
mod chain_tests {
    use super::*;

    fn clear_globals() {
        MESSAGE_QUEUE.lock().unwrap().clear();
        RECENT_MESSAGE_IDS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        let mut s = STATE.lock().unwrap();
        s.allow_groups.clear();
        s.block_groups.clear();
    }

    fn group_event(mid: i64, gid: i64, text: &str) -> OneBotEvent {
        let v = json!({
            "post_type": "message",
            "message_type": "group",
            "message": [{"type": "text", "data": {"text": text}}],
            "message_id": mid,
            "user_id": 111,
            "group_id": gid
        });
        serde_json::from_value(v).unwrap()
    }

    /// 群事件 + OneBot sender：展示名（card/nickname）与群角色都要穿过 ingest
    /// 进队列。`card` / `nickname` 传 `None` 时该键从 JSON 里省略，用于验证
    /// 回落顺序。
    fn group_event_with_sender(
        mid: i64,
        gid: i64,
        text: &str,
        nickname: Option<&str>,
        card: Option<&str>,
        role: Option<&str>,
    ) -> OneBotEvent {
        let mut sender = serde_json::Map::new();
        if let Some(nickname) = nickname {
            sender.insert("nickname".to_string(), json!(nickname));
        }
        if let Some(card) = card {
            sender.insert("card".to_string(), json!(card));
        }
        if let Some(role) = role {
            sender.insert("role".to_string(), json!(role));
        }
        let v = json!({
            "post_type": "message",
            "message_type": "group",
            "message": [{"type": "text", "data": {"text": text}}],
            "message_id": mid,
            "user_id": 111,
            "group_id": gid,
            "sender": Value::Object(sender),
        });
        serde_json::from_value(v).unwrap()
    }

    fn queue_len() -> usize {
        MESSAGE_QUEUE.lock().unwrap().len()
    }

    // 单测串行化：所有触碰全局静态（MESSAGE_QUEUE / STATE / RECENT_MESSAGE_IDS）
    // 的断言集中在这一个 test 内，避免 cargo 并行跑 test 时的全局态污染。
    #[test]
    fn webhook_ingest_dedup_whitelist_blocklist_chain() {
        clear_globals();

        // ── 段1 webhook 收到 → 入队 ──────────────────────────────
        handle_onebot_event(&group_event(2001, 222, "hello world"));
        assert_eq!(queue_len(), 1, "群消息应进入 MESSAGE_QUEUE");

        // ── 段2 去重：相同 message_id 再来一次被丢弃 ──────────────
        handle_onebot_event(&group_event(2001, 222, "hello world"));
        assert_eq!(queue_len(), 1, "重复 message_id 不应二次入队");

        // ── 段2b sender.role / 群名片必须原样入队（展示名与群人格门控的数据源）──
        handle_onebot_event(&group_event_with_sender(
            3000,
            222,
            "role msg",
            Some("小明"),
            Some("小明的名片"),
            Some("admin"),
        ));
        {
            let queue = MESSAGE_QUEUE.lock().unwrap();
            let last = queue.back().expect("sender message should be queued");
            assert_eq!(last.sender_role.as_deref(), Some("admin"));
            assert_eq!(
                last.sender_name.as_deref(),
                Some("小明的名片"),
                "群名片优先于昵称"
            );
            // 无 sender 的事件（精简事件）名字与角色都是 None，不是空串。
            let first = queue.front().expect("first message should still be queued");
            assert_eq!(first.sender_role, None);
            assert_eq!(first.sender_name, None);
        }
        // 段2c：没有群名片时回落到昵称；昵称里的引号/方括号按清洗规则变空格。
        handle_onebot_event(&group_event_with_sender(
            3001,
            222,
            "nick msg",
            Some("\"小\n明\""),
            None,
            None,
        ));
        {
            let queue = MESSAGE_QUEUE.lock().unwrap();
            let last = queue.back().expect("nickname message should be queued");
            assert_eq!(last.sender_name.as_deref(), Some("小 明"));
            assert_eq!(last.sender_role, None);
        }
        MESSAGE_QUEUE.lock().unwrap().clear();

        // ── 段3 灰度白名单：设置 allow_groups 后只放行白名单群 ─────
        STATE.lock().unwrap().allow_groups = vec!["222".to_string()];
        handle_onebot_event(&group_event(2002, 999, "not allowed"));
        assert_eq!(queue_len(), 0, "非白名单群应被丢弃");
        handle_onebot_event(&group_event(2003, 222, "allowed"));
        assert_eq!(queue_len(), 1, "白名单群应放行");
        MESSAGE_QUEUE.lock().unwrap().clear();

        // ── 段4 黑名单优先级高于白名单 ────────────────────────────
        STATE.lock().unwrap().block_groups = vec!["222".to_string()];
        handle_onebot_event(&group_event(2004, 222, "blocked"));
        assert_eq!(queue_len(), 0, "黑名单群即使在白名单里也应被丢弃");

        clear_globals();
    }

    // 非消息事件（心跳/通知）不应入队。
    #[test]
    fn non_message_event_is_ignored() {
        clear_globals();
        let ev: OneBotEvent = serde_json::from_value(json!({
            "post_type": "meta_event",
            "user_id": 0
        }))
        .unwrap();
        handle_onebot_event(&ev);
        assert_eq!(
            MESSAGE_QUEUE.lock().unwrap().len(),
            0,
            "非 message 事件应被忽略"
        );
        clear_globals();
    }

    // poller 产出的 prompt 必须能被 runtime session 路由解析出 group_id。
    // 复刻 main.rs:322 的 strip 逻辑，验证格式契约（这是链路契约校验，
    // 不是测 runtime 代码）。
    #[test]
    fn agent_prompt_format_is_parseable_by_session_router() {
        let sender_id = "222";
        let user_id = "111";
        let prompt = format!(
            "[QQ group from {} (user {})]: {}",
            sender_id, user_id, "在吗"
        );
        let gid = prompt
            .strip_prefix("[QQ group from ")
            .and_then(|rest| rest.find("]: ").map(|end| &rest[..end]))
            .map(|prefix| {
                prefix
                    .split_once(" (user ")
                    .map(|(g, _)| g)
                    .unwrap_or(prefix)
                    .to_string()
            });
        assert_eq!(
            gid.as_deref(),
            Some("222"),
            "runtime 应能从 prompt 还原 group_id"
        );
    }

    // 消息文本抽取：结构化 segments（text/at/image/reply）。
    #[test]
    fn extract_message_info_handles_segments() {
        let msg = json!([
            {"type": "reply", "data": {"id": "555"}},
            {"type": "at", "data": {"qq": "3832224285", "name": "bot"}},
            {"type": "text", "data": {"text": " hello"}}
        ]);
        let (text, reply_to) = extract_message_info(&msg, None);
        assert_eq!(reply_to, Some(555));
        assert!(text.contains("@[id=3832224285,name=bot]"));
        assert!(text.contains("hello"));
    }

    // 消息文本抽取：raw_message 中的 CQ code。
    #[test]
    fn extract_message_info_handles_cq_codes() {
        let msg = json!("");
        let (text, _) = extract_message_info(&msg, Some("[CQ:at,qq=123]你好"));
        assert!(text.contains("@[id=123"));
        assert!(text.contains("你好"));
    }

    // should_process 过滤：过短消息不转发；斜杠指令放行（N批：kernel
    // 指令路由器接管，不经 LLM）。
    #[test]
    fn should_process_filters_short_and_forwards_slash() {
        assert!(!should_process("ok"), "过短消息不触发");
        assert!(should_process("/help"), "斜杠指令放行给指令路由器");
        assert!(!should_process("/"), "裸斜杠不触发");
        assert!(should_process("这是一条正常消息"), "正常消息触发");
    }

    // envelope 必须携带路由 + 身份字段（J批：qq 从纯文本升级为 envelope）。
    #[test]
    fn build_envelope_carries_route_and_identity() {
        let msg = IncomingMessage {
            message_type: "group".to_string(),
            sender_id: "123456".to_string(),
            user_id: "789".to_string(),
            message: "hello".to_string(),
            message_id: Some(42),
            reply_to_msg_id: None,
            sender_name: None,
            sender_role: None,
            sent_at_ms: None,
            raw_event: None,
        };
        let env: Value = serde_json::from_str(&build_envelope(&msg)).unwrap();
        assert_eq!(env["source_plugin"], "qq");
        assert_eq!(env["reply_node"], "qq_send");
        assert_eq!(env["session_key"], "qq:group:123456");
        assert_eq!(env["reply_target"], "group:123456");
        assert_eq!(env["sender_id"], "qq:789");
        assert_eq!(env["conversation_kind"], "group");
        assert_eq!(env["sender_role"], "");
        assert_eq!(env["reply_to"], "42");
        // 无名字时 display 保持旧格式，不出现 name 字段片段。
        assert_eq!(
            env["display"],
            "[QQ group from 123456 (user 789 msg=42)]: hello".to_string()
        );
        assert!(
            !env["display"].as_str().unwrap().contains("name \""),
            "无 sender_name 时 display 不应含 name 片段"
        );
    }

    // 私聊没有群开关：即使群默认被禁用，私聊也必须能起轮。
    #[test]
    fn private_messages_stay_writable_when_the_group_default_is_disabled() {
        let msg = IncomingMessage {
            message_type: "private".to_string(),
            sender_id: "789".to_string(),
            user_id: "789".to_string(),
            message: "私聊".to_string(),
            message_id: Some(7),
            reply_to_msg_id: None,
            sender_name: None,
            sender_role: None,
            sent_at_ms: None,
            raw_event: None,
        };
        let env: Value = serde_json::from_str(&build_envelope(&msg)).expect("env");
        assert_eq!(env["policy_enabled"], true);
        let notes = env["notes"].as_str().unwrap_or_default();
        assert!(notes.starts_with("[reply policy: enabled — "), "{notes}");
    }

    // 渠道报了发送时间就写进 header：没有它，两百条历史是一堵平墙，
    // 模型分不出"两分钟前"和"昨天"，会把一句追问接到旧话题上。
    #[test]
    fn build_envelope_carries_the_send_time() {
        let msg = IncomingMessage {
            message_type: "group".to_string(),
            sender_id: "123456".to_string(),
            user_id: "789".to_string(),
            message: "hello".to_string(),
            message_id: Some(42),
            reply_to_msg_id: None,
            sender_name: None,
            sender_role: None,
            sent_at_ms: Some(1_793_300_000_000),
            raw_event: None,
        };
        let env: Value = serde_json::from_str(&build_envelope(&msg)).unwrap();
        let display = env["display"].as_str().unwrap();
        assert!(display.ends_with("]: hello"), "{display}");
        // Local time, so assert the shape rather than a literal date.
        let stamp = display
            .split("]: ")
            .next()
            .and_then(|header| header.rsplit_once(") "))
            .map(|(_, stamp)| stamp)
            .expect("timestamp after the header");
        assert_eq!(stamp.len(), 11, "MM-DD HH:MM expected: {display}");
        assert_eq!(&stamp[2..3], "-", "{display}");
        assert_eq!(&stamp[5..6], " ", "{display}");
        assert_eq!(&stamp[8..9], ":", "{display}");
    }

    // 有 sender_name 时 display 带上发言人展示名，其余路由字段不变。
    #[test]
    fn build_envelope_carries_speaker_name() {
        let msg = IncomingMessage {
            message_type: "group".to_string(),
            sender_id: "123456".to_string(),
            user_id: "789".to_string(),
            message: "hello".to_string(),
            message_id: Some(42),
            reply_to_msg_id: Some(7),
            sender_name: Some("小明".to_string()),
            sender_role: None,
            sent_at_ms: None,
            raw_event: None,
        };
        let env: Value = serde_json::from_str(&build_envelope(&msg)).unwrap();
        let display = env["display"].as_str().unwrap();
        assert!(
            display.contains("(user 789 msg=42, name \"小明\")"),
            "display 应精确包含发言人片段，实际: {display}"
        );
        assert_eq!(
            display,
            "[QQ group from 123456 (user 789 msg=42, name \"小明\")]: hello"
        );
        assert_eq!(env["source_plugin"], "qq");
        assert_eq!(env["reply_node"], "qq_send");
        assert_eq!(env["session_key"], "qq:group:123456");
        assert_eq!(env["reply_target"], "group:123456");
        assert_eq!(env["sender_id"], "qq:789");
        assert_eq!(env["conversation_kind"], "group");
        assert_eq!(env["reply_to"], "42");
        // minori 的 notes/images 字段在有名字时也必须原样保留。
        assert!(env["notes"].as_str().unwrap().contains("[reply policy: "));
        // The literal target rides along: copying the header's bare uid is what
        // produced "invalid target '1751557948'".
        assert!(
            env["notes"].as_str().unwrap().contains("[reply target: group:123456]"),
            "{}",
            env["notes"]
        );
        assert!(env["images"].as_array().is_some());
    }

    // 群角色透传：OneBot 的 sender.role=admin → envelope 的 sender_role。
    // runtime 用它把"改群人格"限制在群主/管理员，路由字段一个都不能变。
    #[test]
    fn build_envelope_carries_sender_role() {
        let msg = IncomingMessage {
            message_type: "group".to_string(),
            sender_id: "123456".to_string(),
            user_id: "789".to_string(),
            message: "hello".to_string(),
            message_id: Some(42),
            reply_to_msg_id: None,
            sender_name: None,
            sender_role: Some("admin".to_string()),
            sent_at_ms: None,
            raw_event: None,
        };
        let env: Value = serde_json::from_str(&build_envelope(&msg)).unwrap();
        assert_eq!(env["sender_role"], "admin");
        assert_eq!(env["source_plugin"], "qq");
        assert_eq!(env["reply_node"], "qq_send");
        assert_eq!(env["session_key"], "qq:group:123456");
        assert_eq!(env["reply_target"], "group:123456");
        assert_eq!(env["sender_id"], "qq:789");
        assert_eq!(env["conversation_kind"], "group");
        assert_eq!(env["reply_to"], "42");
        assert_eq!(
            env["display"],
            "[QQ group from 123456 (user 789 msg=42)]: hello".to_string()
        );
    }

    // 清洗：控制字符与 [ ] " ` ' 变空格，空白折叠，截断到 24 字符。
    // 输入 "  小\n明\t[name]\"" → 替换后 "  小 明  name  " →
    // 折叠为 "小 明 name"（9 字符，未超 24），结果为 Some("小 明 name")。
    #[test]
    fn sanitize_display_name_strips_control_and_wrapping() {
        assert_eq!(
            sanitize_display_name("  小\n明\t[name]\""),
            Some("小 明 name".to_string())
        );
        assert_eq!(
            sanitize_display_name("'`\"]["),
            None,
            "全是过滤字符应清洗为空"
        );
    }

    // 空白 / 全过滤字符的输入降级为 None。
    #[test]
    fn sanitize_display_name_rejects_blank() {
        assert_eq!(sanitize_display_name(""), None);
        assert_eq!(sanitize_display_name("   "), None);
        assert_eq!(sanitize_display_name("\n\t"), None);
        assert_eq!(sanitize_display_name("[ ] \" ` '"), None);
    }

    // 按字符（非字节）截断到 24 个 char，CJK 不被拆坏。
    #[test]
    fn sanitize_display_name_truncates_to_24_chars() {
        let input = format!("{}{}", "一".repeat(15), "a".repeat(16));
        assert_eq!(input.chars().count(), 31);
        let out = sanitize_display_name(&input).unwrap();
        assert_eq!(out.chars().count(), 24);
        assert_eq!(out, format!("{}{}", "一".repeat(15), "a".repeat(9)));
    }

    // reply_to 双类型解析：i64（legacy）与字符串（inbox 路由）都接受。
    #[test]
    fn node_request_reply_to_accepts_both_types() {
        let req: NodeRequest =
            serde_json::from_str(r#"{"node_id":"qq_send","reply_to":42}"#).unwrap();
        assert_eq!(req.reply_to, Some(42));
        let req: NodeRequest =
            serde_json::from_str(r#"{"node_id":"qq_send","reply_to":"42"}"#).unwrap();
        assert_eq!(req.reply_to, Some(42));
        let req: NodeRequest =
            serde_json::from_str(r#"{"node_id":"qq_send","reply_to":"om_x"}"#).unwrap();
        assert_eq!(req.reply_to, None, "不可解析字符串降级为无引用");
    }
}

// ═══════════════════════════════════════════════════════════════════════
// qq_ws_serve 生命周期单测：bind 竞争 / 停机释放端口 / 重复 start 幂等。
// 三段断言集中在一个 test 内串行执行，避免 cargo 并行跑 test 时对 WS
// 全局静态（WS_SERVER_RUNNING / WS_SERVER_HANDLE / WS_SERVER_SHUTDOWN）的
// 争用。用 OS 分配的随机高位端口，规避固定端口冲突。
// ═══════════════════════════════════════════════════════════════════════
#[cfg(test)]
mod ws_tests {
    use super::*;
    use std::net::TcpListener;

    /// Ask the OS for a free port, then release it so the caller can rebind.
    /// A later bind may in theory race another process, but on a test host
    /// the window is small and the high ephemeral range keeps collisions rare.
    fn free_port() -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        port
    }

    fn start_req(port: u16) -> NodeRequest {
        serde_json::from_value(json!({
            "node_id": "qq_ws_serve",
            "payload": { "port": port }
        }))
        .unwrap()
    }

    fn stop_req() -> NodeRequest {
        serde_json::from_value(json!({
            "node_id": "qq_ws_serve",
            "action": "stop"
        }))
        .unwrap()
    }

    #[test]
    fn ws_serve_bind_stop_idempotent_lifecycle() {
        // The HTTP lifecycle test shares the poller + ServiceThreads registry
        // with this one; serialise them instead of racing global statics.
        let _guard = LIFECYCLE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        // Ensure a clean starting state regardless of test ordering.
        stop_qq_ws_serve();

        // ── 段1 端口被占用时 start 返回 Err ──────────────────────────
        let occupied = free_port();
        let _held = TcpListener::bind(("0.0.0.0", occupied))
            .expect("test harness should be able to bind the probe port");
        let err = handle_qq_ws_serve(&start_req(occupied));
        assert!(err.is_err(), "bind 被占用端口应返回 Err，实际: {err:?}");
        assert!(
            !*WS_SERVER_RUNNING.lock().unwrap(),
            "bind 失败后 running 标志不应被置位"
        );
        drop(_held);

        // ── 段2 stop 后端口释放，可重新 bind ─────────────────────────
        let port = free_port();
        let resp = handle_qq_ws_serve(&start_req(port)).expect("start 应成功");
        assert!(resp.ok, "首次 start 应 ok");
        assert!(
            *WS_SERVER_RUNNING.lock().unwrap(),
            "start 成功后 running 标志应被置位"
        );
        // 端口此刻被服务线程持有，外部无法 bind。
        assert!(
            TcpListener::bind(("0.0.0.0", port)).is_err(),
            "服务运行期间端口应被占用"
        );
        // 停机：join 线程、释放端口。
        let resp = handle_qq_ws_serve(&stop_req()).expect("stop 应成功");
        assert!(resp.ok, "stop 应 ok");
        assert!(
            !*WS_SERVER_RUNNING.lock().unwrap(),
            "stop 后 running 标志应清除"
        );
        // 停机后同一端口应可被重新 bind。
        let rebind = TcpListener::bind(("0.0.0.0", port));
        assert!(
            rebind.is_ok(),
            "stop 后端口应释放可重新 bind，实际: {:?}",
            rebind.err()
        );
        drop(rebind);

        // ── 段3 重复 start 幂等：第二次 start 不报错、不重复 bind ─────
        let port = free_port();
        let r1 = handle_qq_ws_serve(&start_req(port)).expect("第一次 start 应成功");
        assert!(r1.ok);
        // 第二次用同端口 start：若非幂等会因 address-in-use 而 Err。
        let r2 = handle_qq_ws_serve(&start_req(port)).expect("重复 start 应幂等返回 Ok");
        assert!(r2.ok, "重复 start 应 ok");

        // 清理，避免影响其它 test / 泄漏线程占用端口。
        let _ = handle_qq_ws_serve(&stop_req());
    }
}

// ═══════════════════════════════════════════════════════════════════════
// qq_serve 生命周期单测：accept 线程死掉但 SERVER_RUNNING 仍为 true 时，
// 重新 invoke 必须真的重新 bind 端口（2026-11 静默失联的根因），而不是
// 因为旧 flag 就回答 "listening"。
// ═══════════════════════════════════════════════════════════════════════
#[cfg(test)]
mod serve_tests {
    use super::*;
    use std::net::TcpListener;

    fn free_port() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        port
    }

    fn start_req(port: u16) -> NodeRequest {
        serde_json::from_value(json!({
            "node_id": "qq_serve",
            "payload": { "port": port, "onebot_url": "http://127.0.0.1:1" }
        }))
        .unwrap()
    }

    fn stop_req() -> NodeRequest {
        serde_json::from_value(json!({
            "node_id": "qq_serve",
            "action": "stop"
        }))
        .unwrap()
    }

    #[test]
    fn qq_serve_restarts_after_thread_dies_and_stays_idempotent() {
        let _guard = LIFECYCLE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        stop_qq_serve();
        stop_agent_poller();
        *SERVER_RUNNING.lock().unwrap() = false;

        let port = free_port();
        let response = handle_qq_serve(&start_req(port)).expect("first start");
        assert!(response.ok);
        assert!(http_thread_alive());
        assert!(
            TcpListener::bind(("0.0.0.0", port)).is_err(),
            "the service must own the port"
        );

        // Healthy repeated start is idempotent: same accept thread, no rebind.
        let before = EVENT_LOOP_TICKET
            .lock()
            .unwrap()
            .as_ref()
            .map(|ticket| ticket.id());
        let repeated = handle_qq_serve(&start_req(port)).expect("idempotent start");
        assert!(repeated.ok);
        let after = EVENT_LOOP_TICKET
            .lock()
            .unwrap()
            .as_ref()
            .map(|ticket| ticket.id());
        assert_eq!(before, after, "a healthy start must not spawn a new loop");

        // The incident: accept thread is gone, SERVER_RUNNING is still true.
        stop_qq_serve();
        assert!(*SERVER_RUNNING.lock().unwrap(), "flag left stale");
        assert!(!http_thread_alive());
        assert!(
            TcpListener::bind(("0.0.0.0", port)).is_ok(),
            "dead thread released the port"
        );

        // A re-invocation must rebind instead of trusting the stale flag.
        let restarted = handle_qq_serve(&start_req(port)).expect("restart");
        assert!(restarted.ok);
        assert!(http_thread_alive(), "a fresh accept thread must be running");
        assert!(
            TcpListener::bind(("0.0.0.0", port)).is_err(),
            "the port must be listening again"
        );

        let _ = handle_qq_serve(&stop_req());
        assert!(!*SERVER_RUNNING.lock().unwrap());
        assert!(!http_thread_alive());
        assert!(
            TcpListener::bind(("0.0.0.0", port)).is_ok(),
            "stop must release the port"
        );
    }

    /// The runtime's unload path joins threads through `ServiceThreads` and
    /// never runs the `stop` action, so `POLLER_STARTED` can stay true after
    /// the pump thread is gone. A restarted service must spawn a fresh poller
    /// instead of trusting that flag — otherwise the listeners are healthy and
    /// no message ever reaches the agent.
    #[test]
    fn a_dead_poller_ticket_does_not_suppress_a_restart() {
        let _guard = LIFECYCLE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        stop_agent_poller();

        let dead = ServiceThreads::spawn("qq.poller.dead", || {});
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !dead.is_finished() && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(dead.is_finished(), "the sentinel thread must have exited");
        *POLLER_TICKET
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(dead);
        POLLER_STARTED.store(true, Ordering::SeqCst);

        start_agent_poller();
        let alive = POLLER_TICKET
            .get()
            .and_then(|cell| cell.lock().ok())
            .is_some_and(|guard| guard.as_ref().is_some_and(|ticket| !ticket.is_finished()));
        assert!(alive, "a stale flag must not suppress the poller restart");

        stop_agent_poller();
        assert!(!POLLER_STARTED.load(Ordering::SeqCst));
    }

    /// The 2026-12-02 shape: `SERVER_RUNNING` is true and a ticket is installed
    /// (same-generation handle after a reload), but the listening socket died
    /// with its accept loop. Re-invoking `qq_serve` must not trust the flag; it
    /// must bind a fresh socket and start a thread that is still alive
    /// afterwards.
    #[test]
    fn qq_serve_rebinds_when_flag_is_true_but_the_socket_is_gone() {
        let _guard = LIFECYCLE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        stop_qq_serve();
        stop_agent_poller();

        // A live (not finished) accept ticket that owns no listener: the exact
        // state a retained image has after its socket was closed elsewhere.
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let stale = ServiceThreads::spawn("qq.http.stale", move || {
            let _ = release_rx.recv();
        });
        *SERVER_RUNNING.lock().unwrap() = true;
        *EVENT_LOOP_TICKET.lock().unwrap() = Some(stale);

        let port = free_port();
        assert!(
            TcpListener::bind(("0.0.0.0", port)).is_ok(),
            "the stale ticket must not own the port"
        );

        // The flag says "running"; the port says "nobody is there". The port
        // must win, otherwise the service answers ok forever with no listener.
        let response = handle_qq_serve(&start_req(port)).expect("re-invoke");
        assert!(response.ok);
        assert!(http_thread_alive(), "a fresh accept thread must be running");
        assert!(
            TcpListener::bind(("0.0.0.0", port)).is_err(),
            "the re-invoke must rebind port {port}"
        );

        let _ = handle_qq_serve(&stop_req());
        assert!(!*SERVER_RUNNING.lock().unwrap());
        assert!(!http_thread_alive());
        // Release the simulated stale thread; it is not part of the server any
        // more (the re-invoke replaced its ticket).
        let _ = release_tx.send(());
    }
}

// ═══════════════════════════════════════════════════════════════════════
// WS-4 测试支撑：`CORDIS_FIXTURES_ROOT` 是进程级全局量，凡依赖「env 路径
// 解析」的用例都在这个锁下、用私有 fixtures root 跑；能显式传 `data_dir`
// 的用例就不用 env（避免并行 test 之间的 race）。
// ═══════════════════════════════════════════════════════════════════════
#[cfg(test)]
mod test_support {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());
    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn seq() -> u64 {
        SEQ.fetch_add(1, Ordering::SeqCst)
    }

    /// 在 `CORDIS_FIXTURES_ROOT=<temp>/fixtures` 下执行 `f`，于是
    /// `$CORDIS_FIXTURES_ROOT/../data` 落在 `<temp>/data`。
    pub fn with_isolated_fixtures<T>(f: impl FnOnce(&std::path::Path) -> T) -> T {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let root = std::env::temp_dir().join(format!("qq-ws4-{}-{}", std::process::id(), seq()));
        let fixtures = root.join("fixtures");
        std::fs::create_dir_all(&fixtures).expect("create temp fixtures root");
        std::env::set_var("CORDIS_FIXTURES_ROOT", &fixtures);
        let out = f(&root);
        std::env::remove_var("CORDIS_FIXTURES_ROOT");
        let _ = std::fs::remove_dir_all(&root);
        out
    }

    /// 唯一的、已创建的空临时目录（用例自己负责清理）。
    pub fn temp_dir() -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("qq-ws4-data-{}-{}", std::process::id(), seq()));
        std::fs::create_dir_all(&dir).expect("create temp data dir");
        dir
    }
}

// ═══════════════════════════════════════════════════════════════════════
// 每群策略（四种模式）+ 每群记忆：读写、下发、审计。
//
// 旧实现是"一个全局策略文件"；现在 `data/qq_reply_policies.json` 是
// `{default, groups{gid}}`，`data/qq_group_memory.json` 是 `{gid: memory}`。
// 两者都只由 agent 通过节点写，**改动下一条消息即生效**。
// ═══════════════════════════════════════════════════════════════════════
#[cfg(test)]
mod reply_policy_tests {
    use super::test_support::{temp_dir, with_isolated_fixtures};
    use super::*;

    fn policy_req(node: &str, dir: &std::path::Path) -> NodeRequest {
        serde_json::from_value(json!({
            "node_id": node,
            "data_dir": dir.to_str().unwrap_or_default(),
        }))
        .expect("NodeRequest")
    }

    fn set_mode(node: &str, dir: &std::path::Path, group: Option<&str>, mode: &str) -> NodeRequest {
        let mut value = json!({
            "node_id": node,
            "data_dir": dir.to_str().unwrap_or_default(),
            "mode": mode,
        });
        if let Some(g) = group {
            value["group"] = json!(g);
        }
        serde_json::from_value(value).expect("NodeRequest")
    }

    fn set_enabled(
        node: &str,
        dir: &std::path::Path,
        group: Option<&str>,
        enabled: bool,
    ) -> NodeRequest {
        let mut value = json!({
            "node_id": node,
            "data_dir": dir.to_str().unwrap_or_default(),
            "enabled": enabled,
        });
        if let Some(g) = group {
            value["group"] = json!(g);
        }
        serde_json::from_value(value).expect("NodeRequest")
    }

    fn set_policy(
        node: &str,
        dir: &std::path::Path,
        group: Option<&str>,
        policy: &str,
    ) -> NodeRequest {
        let mut value = json!({
            "node_id": node,
            "data_dir": dir.to_str().unwrap_or_default(),
            "policy": policy,
        });
        if let Some(g) = group {
            value["group"] = json!(g);
        }
        serde_json::from_value(value).expect("NodeRequest")
    }

    fn set_memory(node: &str, dir: &std::path::Path, group: &str, memory: &str) -> NodeRequest {
        serde_json::from_value(json!({
            "node_id": node,
            "data_dir": dir.to_str().unwrap_or_default(),
            "group": group,
            "memory": memory,
        }))
        .expect("NodeRequest")
    }

    fn sample_msg() -> IncomingMessage {
        IncomingMessage {
            message_type: "group".to_string(),
            sender_id: "123456".to_string(),
            user_id: "789".to_string(),
            message: "hello".to_string(),
            message_id: Some(1),
            reply_to_msg_id: None,
            sender_name: None,
            sender_role: None,
            sent_at_ms: None,
            raw_event: None,
        }
    }

    fn display_of(envelope: &str) -> String {
        let env: Value = serde_json::from_str(envelope).expect("envelope json");
        env.get("display")
            .and_then(Value::as_str)
            .expect("display must be a string")
            .to_string()
    }

    fn data_of(resp: &NodeResponse) -> Value {
        resp.data.clone().unwrap_or(Value::Null)
    }

    // 路径解析顺序与 soul_store::db_path 一致，并且策略/记忆/老文件各有各的名字。
    #[test]
    fn data_paths_resolve_like_soul_store() {
        with_isolated_fixtures(|root| {
            let explicit = policies_path(Some("/tmp/ws5-explicit"));
            assert_eq!(
                explicit,
                std::path::PathBuf::from("/tmp/ws5-explicit/qq_reply_policies.json")
            );
            let from_env = policies_path(Some(""));
            assert_eq!(from_env, root.join("data").join("qq_reply_policies.json"));
            let memory = memory_path(Some(""));
            assert_eq!(memory, root.join("data").join("qq_group_memory.json"));
            let legacy = legacy_policy_path(Some(""));
            assert_eq!(legacy, root.join("data").join("qq_reply_policy.json"));
            // 无 env → cwd 相对 data/。
            std::env::remove_var("CORDIS_FIXTURES_ROOT");
            assert_eq!(
                policies_path(None),
                std::path::PathBuf::from("data/qq_reply_policies.json")
            );
        });
    }

    // 没有任何配置 → builtin/disabled（默认关闭）；显式 default 之后 → default。
    #[test]
    fn effective_policy_falls_back_to_builtin_then_default() {
        let dir = temp_dir();
        let dir_s = dir.to_str().unwrap_or_default();
        let (enabled, text, source) = effective_policy(Some(dir_s), Some("123"));
        assert!(!enabled, "builtin default must be disabled");
        assert_eq!(text, POLICY_TEXT_DISABLED);
        assert_eq!(source, "builtin");

        // 显式把 default 打开 → 所有没有覆盖的群都跟着走。
        let resp =
            handle_qq_set_reply_policy(&set_enabled("qq_set_reply_policy", &dir, None, true))
                .expect("set default enabled");
        assert!(resp.ok);
        let (enabled, text, source) = effective_policy(Some(dir_s), Some("123"));
        assert!(enabled);
        assert_eq!(source, "default");
        assert_eq!(text, POLICY_TEXT_ENABLED);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 群覆盖优先于 default，并且自由文本覆盖预设文案。
    #[test]
    fn group_override_beats_default_and_free_text_beats_preset() {
        let dir = temp_dir();
        let dir_s = dir.to_str().unwrap_or_default();
        handle_qq_set_reply_policy(&set_enabled("qq_set_reply_policy", &dir, None, false))
            .expect("default disabled");
        handle_qq_set_reply_policy(&set_enabled(
            "qq_set_reply_policy",
            &dir,
            Some("777"),
            true,
        ))
        .expect("group enabled");
        let (enabled, text, source) = effective_policy(Some(dir_s), Some("777"));
        assert!(enabled);
        assert_eq!(source, "group");
        assert_eq!(text, POLICY_TEXT_ENABLED);
        // 别的群仍然吃 default。
        let (other_enabled, _, other_source) = effective_policy(Some(dir_s), Some("888"));
        assert!(!other_enabled);
        assert_eq!(other_source, "default");
        // 自由文本覆盖预设文案（开关不变）。
        handle_qq_set_reply_policy(&set_policy(
            "qq_set_reply_policy",
            &dir,
            Some("777"),
            "只回技术问题",
        ))
        .expect("free text");
        let (enabled, text, _) = effective_policy(Some(dir_s), Some("777"));
        assert!(enabled, "free text must not reset the switch");
        assert_eq!(text, "只回技术问题");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 非法 mode / 非法 enabled / 两个参数都缺 → 报错，且不落盘。
    #[test]
    fn set_rejects_unknown_mode_and_empty_update() {
        let dir = temp_dir();
        let dir_s = dir.to_str().unwrap_or_default();
        let err = handle_qq_set_reply_policy(&set_mode("qq_set_reply_policy", &dir, None, "loud"))
            .expect_err("unknown mode");
        assert!(err.starts_with("unknown mode 'loud'"), "err: {err}");
        assert!(err.contains("use enabled"), "err must point at enabled: {err}");
        let empty: NodeRequest = serde_json::from_value(json!({
            "node_id": "qq_set_reply_policy",
            "data_dir": dir_s,
        }))
        .expect("NodeRequest");
        let err = handle_qq_set_reply_policy(&empty).expect_err("nothing to set");
        assert_eq!(err, "enabled is required");
        // `null` 视同没给。
        let null_enabled: NodeRequest = serde_json::from_value(json!({
            "node_id": "qq_set_reply_policy",
            "data_dir": dir_s,
            "payload": { "enabled": null },
        }))
        .expect("NodeRequest");
        let err = handle_qq_set_reply_policy(&null_enabled).expect_err("null is not a value");
        assert_eq!(err, "enabled is required");
        // 非布尔值给出可读错误。
        let bad_string: NodeRequest = serde_json::from_value(json!({
            "node_id": "qq_set_reply_policy",
            "data_dir": dir_s,
            "payload": { "enabled": "yes" },
        }))
        .expect("NodeRequest");
        let err = handle_qq_set_reply_policy(&bad_string).expect_err("bad string");
        assert_eq!(err, "enabled must be true or false, got 'yes'");
        let bad_number: NodeRequest = serde_json::from_value(json!({
            "node_id": "qq_set_reply_policy",
            "data_dir": dir_s,
            "payload": { "enabled": 1 },
        }))
        .expect("NodeRequest");
        let err = handle_qq_set_reply_policy(&bad_number).expect_err("bad number");
        assert_eq!(err, "enabled must be true or false, got 1");
        let untouched = !policies_path(Some(dir_s)).exists();
        assert!(untouched, "a rejected set must not create the file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // get 先给 builtin（disabled），set 之后给 group，并带上 source。
    #[test]
    fn get_reports_effective_enabled_and_source() {
        let dir = temp_dir();
        let before =
            handle_qq_get_reply_policy(&policy_req("qq_get_reply_policy", &dir)).expect("get");
        assert_eq!(data_of(&before)["enabled"], false);
        assert_eq!(data_of(&before)["source"], "builtin");
        assert_eq!(data_of(&before)["is_default"], true);

        let mut req = set_enabled("qq_set_reply_policy", &dir, Some("555"), true);
        req.node_id = "qq_set_reply_policy".to_string();
        handle_qq_set_reply_policy(&req).expect("set group enabled");

        let mut get = policy_req("qq_get_reply_policy", &dir);
        get.group = Some("555".to_string());
        let after = handle_qq_get_reply_policy(&get).expect("get group");
        assert_eq!(data_of(&after)["enabled"], true);
        assert_eq!(data_of(&after)["source"], "group");
        assert_eq!(data_of(&after)["is_default"], false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 老的单策略文件被当作 default 读入（升级不丢配置）。
    #[test]
    fn legacy_single_policy_file_is_migrated_as_default() {
        let dir = temp_dir();
        std::fs::write(
            dir.join("qq_reply_policy.json"),
            r#"{"policy":"旧规则","updated_by":"agent"}"#,
        )
        .expect("write legacy");
        let (enabled, text, source) = effective_policy(Some(dir.to_str().unwrap_or_default()), None);
        assert_eq!(text, "旧规则");
        // 旧文件等价于旧的 balanced（语境判断），迁移后是开启。
        assert!(enabled);
        assert_eq!(source, "default");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 记忆：写 → 读；空串删除；无长度上限（写入即全文保存）。
    #[test]
    fn memory_roundtrips_without_a_length_cap() {
        let dir = temp_dir();
        let resp = handle_qq_set_group_memory(&set_memory(
            "qq_set_group_memory",
            &dir,
            "999",
            "这个群希望 bot 多说话",
        ))
        .expect("set memory");
        assert_eq!(data_of(&resp)["memory"], "这个群希望 bot 多说话");
        let got = handle_qq_get_group_memory(
            &serde_json::from_value::<NodeRequest>(json!({
                "node_id": "qq_get_group_memory",
                "data_dir": dir.to_str().unwrap_or_default(),
                "group": "999",
            }))
            .expect("req"),
        )
        .expect("get memory");
        assert_eq!(data_of(&got)["memory"], "这个群希望 bot 多说话");
        assert_eq!(data_of(&got)["updated_by"], "agent");

        // No length cap: the whole memo is stored verbatim (it is the agent's
        // own to maintain; keeping it short is advice, not a limit).
        let long = "x".repeat(50_000);
        let resp =
            handle_qq_set_group_memory(&set_memory("qq_set_group_memory", &dir, "999", &long))
                .expect("set long memory");
        assert_eq!(
            data_of(&resp)["memory"].as_str().unwrap_or_default().len(),
            50_000
        );

        handle_qq_set_group_memory(&set_memory("qq_set_group_memory", &dir, "999", ""))
            .expect("clear memory");
        let got = handle_qq_get_group_memory(
            &serde_json::from_value::<NodeRequest>(json!({
                "node_id": "qq_get_group_memory",
                "data_dir": dir.to_str().unwrap_or_default(),
                "group": "999",
            }))
            .expect("req"),
        )
        .expect("get after clear");
        assert!(data_of(&got)["memory"].is_null());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // memory 缺 group → 报错（不写空 key）。
    #[test]
    fn memory_requires_group() {
        let dir = temp_dir();
        let req: NodeRequest = serde_json::from_value(json!({
            "node_id": "qq_set_group_memory",
            "data_dir": dir.to_str().unwrap_or_default(),
            "memory": "x",
        }))
        .expect("req");
        let err = handle_qq_set_group_memory(&req).expect_err("group required");
        assert_eq!(err, "group is required for qq_set_group_memory");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 下发：策略行带 enabled/disabled 状态；没写记忆时没有 memory 行；写了就多一行。
    #[test]
    fn envelope_carries_policy_state_and_memory_lines() {
        with_isolated_fixtures(|root| {
            let data_dir = root.join("data");
            // 策略/记忆放在 envelope 的 `notes` 里（kernel 只随本次请求下发，
            // 不写进 history），display 保持干净，只有真正的那条消息。
            let env: Value = serde_json::from_str(&build_envelope(&sample_msg())).expect("env");
            let notes = env["notes"].as_str().unwrap_or_default().to_string();
            assert!(
                notes.starts_with("[reply policy: disabled — "),
                "notes: {notes}"
            );
            assert!(notes.contains("保持沉默"), "notes: {notes}");
            assert!(!notes.contains("[group memory:"), "no memory yet: {notes}");
            // The wake-up decision travels as a machine fact, not as prompt text.
            assert_eq!(env["policy_enabled"], false);
            let display = display_of(&build_envelope(&sample_msg()));
            let clean = !display.contains("[reply policy");
            assert!(clean, "display must stay clean: {display}");
            let user_text = display.rsplit_once("]: ").map(|(_, t)| t).unwrap_or("");
            assert_eq!(user_text, "hello");

            handle_qq_set_reply_policy(&set_enabled(
                "qq_set_reply_policy",
                &data_dir,
                Some("123456"),
                true,
            ))
            .expect("set enabled");
            handle_qq_set_group_memory(&set_memory(
                "qq_set_group_memory",
                &data_dir,
                "123456",
                "喜欢玩笑",
            ))
            .expect("set memory");

            let env: Value = serde_json::from_str(&build_envelope(&sample_msg())).expect("env");
            assert_eq!(env["policy_enabled"], true);
            let notes = env["notes"].as_str().unwrap_or_default().to_string();
            assert!(notes.starts_with("[reply policy: enabled — "), "{notes}");
            assert!(
                notes.contains("被 @ 或被点名不是发言理由"),
                "the enabled text must not treat a mention as a reason: {notes}"
            );
            // Memory is on demand: the notes carry a pointer with its size, not
            // the text. Unconditional injection would eventually blow the
            // context up (memory has no length cap), and saying nothing means
            // the model never knows it exists.
            assert!(
                notes.contains("[group memory: 4 字已保存") && notes.contains("qq_get_group_memory"),
                "a pointer belongs in the notes: {notes}"
            );
            assert!(
                !notes.contains("喜欢玩笑"),
                "the memory text itself must not be injected: {notes}"
            );
            let read_back =
                group_memory(Some(data_dir.to_str().unwrap_or_default()), Some("123456"));
            assert_eq!(read_back.as_deref(), Some("喜欢玩笑"));
        });
    }

    // 工具契约必须每轮都在场：卡片只在会话开头注入一次，几百轮之后离生成点
    // 太远，模型会写一行正文就停（整轮被 runtime 判 no_tool_call 丢掉）。
    #[test]
    fn envelope_notes_restate_the_tool_contract() {
        with_isolated_fixtures(|root| {
            let data_dir = root.join("data");
            let notes_of = |msg: &IncomingMessage| {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                env["notes"].as_str().unwrap_or_default().to_string()
            };
            let assert_contract = |notes: &str, case: &str| {
                assert!(notes.starts_with("[reply policy: "), "{case}: {notes}");
                assert!(
                    notes.contains("只写正文"),
                    "{case} must restate the contract: {notes}"
                );
                assert!(
                    notes.contains("suspend"),
                    "{case} must name the end tool: {notes}"
                );
                // 低信息量回合（只接一句 / 只吐一个槽 / 一个表情）也是发言：
                // 不点名这种短回复，模型就会判断"这只是闲聊"，写一行正文收尾。
                assert!(
                    notes.contains("只接一句"),
                    "{case} must say a one-line reply is still a message: {notes}"
                );
            };

            // ① 群默认（关闭）：不许发言，但仍必须以工具调用收尾。
            let notes = notes_of(&sample_msg());
            assert_contract(&notes, "disabled group");
            assert!(notes.contains("保持沉默"), "{notes}");
            // 契约只进 notes，绝不进 history 里的 display。
            let display = display_of(&build_envelope(&sample_msg()));
            assert!(
                !display.contains("只写正文") && !display.contains("turn contract"),
                "the contract must stay out of history: {display}"
            );

            // ② 私聊：永远可发言，同样带契约。
            let mut private = sample_msg();
            private.message_type = "private".to_string();
            private.sender_id = "789".to_string();
            assert_contract(&notes_of(&private), "private");

            // ③ 群被禁言：禁言提示之外也要有契约。
            handle_qq_set_reply_policy(&set_enabled(
                "qq_set_reply_policy",
                &data_dir,
                Some("123456"),
                true,
            ))
            .expect("set enabled");
            record_mute(123456, now_ms() as i64 + 600_000);
            let muted = notes_of(&sample_msg());
            assert!(muted.contains("[muted:"), "{muted}");
            assert_contract(&muted, "muted group");
            clear_mute(123456);
        });
    }

    // 只接一句 / 只吐一个槽 / 只回一个"嗯"或一个表情，同样是发言。模型最容易在
    // 这种低信息量回合判断"这只是闲聊，不用调工具"，然后写一行正文收尾 ——
    // runtime 判 no_tool_call，整轮丢弃，群里一个字也看不到。契约必须点名这种
    // 短回复，否则它只约束"想说话"的长回复。
    #[test]
    fn envelope_notes_cover_one_line_banter_replies() {
        with_isolated_fixtures(|root| {
            let data_dir = root.join("data");
            let notes_of = |msg: &IncomingMessage| {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                env["notes"].as_str().unwrap_or_default().to_string()
            };

            // ① 群允许发言：一行吐槽也必须走 qq_send 的 message。
            handle_qq_set_reply_policy(&set_enabled(
                "qq_set_reply_policy",
                &data_dir,
                Some("123456"),
                true,
            ))
            .expect("enable the group");
            let enabled = notes_of(&sample_msg());
            assert!(enabled.contains("只接一句"), "enabled group: {enabled}");
            assert!(
                enabled.contains("qq_send"),
                "the short-reply clause must name the send node: {enabled}"
            );
            assert!(
                enabled.contains("永远不会被转发"),
                "the note must say a bare body is never forwarded: {enabled}"
            );

            // ② 私聊：同样的短回复一样要进 message。
            let mut private = sample_msg();
            private.message_type = "private".to_string();
            private.sender_id = "789".to_string();
            let private_notes = notes_of(&private);
            assert!(private_notes.contains("只接一句"), "private: {private_notes}");
            assert!(
                private_notes.contains("qq_send"),
                "private must name the send node too: {private_notes}"
            );

            // ③ 这一句仍然只进 notes：history 里的 display 不许带上契约。
            let env: Value = serde_json::from_str(&build_envelope(&sample_msg())).expect("env");
            let display = env["display"].as_str().unwrap_or_default().to_string();
            assert!(
                !display.contains("只接一句") && !display.contains("turn contract"),
                "the short-reply clause must stay out of history: {display}"
            );
        });
    }

    // 另一类 no_tool_call：模型判断"这条不该我答"时，把这个判断本身写成了旁白
    // （"我在""我插不上嘴""你们聊你们的"）。旁白也是正文，运行时一样不转发，
    // 整轮一样按 no_tool_call 丢弃。所以契约必须点名"沉默就直接 suspend，不要写
    // 旁白"，否则"保持沉默"看起来就像"回一句说明我不说话"。
    #[test]
    fn turn_contract_note_covers_silence_narration() {
        with_isolated_fixtures(|root| {
            let data_dir = root.join("data");
            let contract_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                let notes = env["notes"].as_str().unwrap_or_default();
                let contract = notes
                    .rsplit_once("[turn contract: ")
                    .map(|(_, tail)| tail)
                    .unwrap_or_default();
                assert!(
                    !contract.is_empty(),
                    "the turn contract must be the last note: {notes}"
                );
                contract.to_string()
            };
            let display_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                env["display"].as_str().unwrap_or_default().to_string()
            };
            let assert_narration_clause = |contract: &str, case: &str| {
                for required in [
                    "旁白",
                    "suspend",
                    "我在",
                    "我插不上嘴",
                    "no_tool_call",
                    "只写正文",
                ] {
                    assert!(
                        contract.contains(required),
                        "{case}: the contract must name the silence-narration class ({required}): {contract}"
                    );
                }
            };

            // ① 群默认（关闭）：不许发言，沉默就是 suspend，不是一句旁白。
            let disabled = contract_of(&sample_msg());
            assert_narration_clause(&disabled, "disabled group");

            // ② 群允许发言：沉默是这一轮主动选的，同样不许写旁白交代。
            handle_qq_set_reply_policy(&set_enabled(
                "qq_set_reply_policy",
                &data_dir,
                Some("123456"),
                true,
            ))
            .expect("enable the group");
            let enabled = contract_of(&sample_msg());
            assert_narration_clause(&enabled, "enabled group");

            // ③ 私聊：没有群开关，旁白一样会被丢掉。
            let mut private = sample_msg();
            private.message_type = "private".to_string();
            private.sender_id = "789".to_string();
            assert_narration_clause(&contract_of(&private), "private");

            // ④ 群被禁言：这一轮更想说"我插不上嘴"，契约同样点名。
            record_mute(123456, now_ms() as i64 + 600_000);
            let muted = contract_of(&sample_msg());
            assert_narration_clause(&muted, "muted group");
            clear_mute(123456);

            // 旁白那一类只进 notes：history 里的 display 不许带上契约。
            let display = display_of(&sample_msg());
            assert!(
                !display.contains("旁白") && !display.contains("我插不上嘴"),
                "the contract must stay out of history: {display}"
            );
        });
    }

    // 第五类，也是最要紧的一类：契约是开放式枚举，每补一类就漏掉下一类——
    // 线上第 23 轮是「怎么老复读我，词穷了？」（吐槽这条聊天本身 / 被说复读时
    // 的回嘴），它看着像「我没在跟谁说话」，其实是对群里说的；只写正文就被判
    // no_tool_call，整轮丢弃。所以契约必须给一条**盖过枚举**的兜底规则（写出
    // 任何一个字都算发言），再加一句收尾前的机械自检（末尾有没有 qq_send /
    // suspend），把想说的话原样搬进 message。
    #[test]
    fn turn_contract_note_has_a_catch_all_rule() {
        with_isolated_fixtures(|root| {
            let data_dir = root.join("data");
            let contract_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                let notes = env["notes"].as_str().unwrap_or_default();
                let contract = notes
                    .rsplit_once("[turn contract: ")
                    .map(|(_, tail)| tail)
                    .unwrap_or_default();
                assert!(
                    !contract.is_empty(),
                    "the turn contract must be the last note: {notes}"
                );
                assert_eq!(
                    notes.matches("[turn contract: ").count(),
                    1,
                    "the catch-all must not spawn a second contract note: {notes}"
                );
                contract.to_string()
            };
            let display_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                env["display"].as_str().unwrap_or_default().to_string()
            };
            let assert_catch_all = |contract: &str, case: &str| {
                // 「不是清单」「任何一个字」= 兜底规则；「复读」= 线上那一句；
                // 「没有 qq_send 或 suspend」= 收尾前的机械自检。
                for required in ["不是清单", "任何一个字", "复读", "没有 qq_send 或 suspend"] {
                    assert!(
                        contract.contains(required),
                        "{case}: the catch-all rule must name {required:?}: {contract}"
                    );
                }
                // 兜底块是**一段**话，不是反复堆叠的句子。
                assert_eq!(
                    contract.matches("不是清单").count(),
                    1,
                    "{case}: the catch-all must appear once: {contract}"
                );
            };

            // ① 群默认（关闭）：兜底规则照样在场（沉默只能是 suspend）。
            assert_catch_all(&contract_of(&sample_msg()), "disabled group");

            // ② 群允许发言：这一轮最容易写出「没在清单里」的那句吐槽。
            handle_qq_set_reply_policy(&set_enabled(
                "qq_set_reply_policy",
                &data_dir,
                Some("123456"),
                true,
            ))
            .expect("enable the group");
            assert_catch_all(&contract_of(&sample_msg()), "enabled group");

            // ③ 私聊：没有群开关，兜底规则同样必须跟着走。
            let mut private = sample_msg();
            private.message_type = "private".to_string();
            private.sender_id = "789".to_string();
            assert_catch_all(&contract_of(&private), "private");

            // ④ 群被禁言：被说复读时的回嘴一样会被 runtime 丢掉。
            record_mute(123456, now_ms() as i64 + 600_000);
            assert_catch_all(&contract_of(&sample_msg()), "muted group");
            clear_mute(123456);

            // 兜底块只进 notes：history 里的 display 不许带上它（也不许带上契约）。
            for msg in [&sample_msg(), &private] {
                let display = display_of(msg);
                assert!(
                    !display.contains("不是清单") && !display.contains("turn contract"),
                    "the catch-all must stay out of history: {display}"
                );
            }
        });
    }

    // 线上第 444 轮：模型回了一句吐槽（"开包先吃包，这优先度排得明明白白"）就把
    // 这一轮当成结束了。这不是分类问题——那一句落在哪一类都无所谓——而是**停下来的
    // 问题**：句子先被当成"助手正文"写出来，写完之后它自己读起来就像一句已经交出去
    // 的话，于是模型直接停下，`qq_send` 一次都没调。草稿发生在工具调用**之前**，任何
    // "哪一类算发言"的枚举都管不到它（枚举是在正文写完之后才被想起来的）。所以契约
    // 还得多约束**生成顺序**：决定要说那句话时，那句话直接写进 message，不要在工具
    // 调用外面先打一遍草稿，也不要拆成"正文 + 调用"两段。
    #[test]
    fn turn_contract_note_forbids_drafting_prose_before_the_call() {
        with_isolated_fixtures(|root| {
            let data_dir = root.join("data");
            let contract_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                let notes = env["notes"].as_str().unwrap_or_default();
                let contract = notes
                    .rsplit_once("[turn contract: ")
                    .map(|(_, tail)| tail)
                    .unwrap_or_default();
                assert!(
                    !contract.is_empty(),
                    "the turn contract must be the last note: {notes}"
                );
                assert_eq!(
                    notes.matches("[turn contract: ").count(),
                    1,
                    "the generation-order rule must not spawn a second contract note: {notes}"
                );
                contract.to_string()
            };
            let display_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                env["display"].as_str().unwrap_or_default().to_string()
            };
            let assert_generation_order = |contract: &str, case: &str| {
                for required in ["草稿", "不要在工具调用外面", "qq_send", "suspend"] {
                    assert!(
                        contract.contains(required),
                        "{case}: the generation-order rule must name {required:?}: {contract}"
                    );
                }
                // 顺序规则必须落在判据块里：排在第一个枚举例子（"只接一句"）之前，
                // 否则它读起来就是又一类"例子"，可以像前面几类一样被漏掉。
                let order = contract.find("草稿").unwrap_or_else(|| {
                    panic!("{case}: the generation-order rule must be present: {contract}")
                });
                let example = contract.find("只接一句").unwrap_or_else(|| {
                    panic!("{case}: the one-line example must stay: {contract}")
                });
                assert!(
                    order < example,
                    "{case}: the order rule must precede the enumeration: {contract}"
                );
                // 契约仍是**一行**字符串：换行会把它从一条 note 拆成好几行。
                assert!(
                    !contract.contains('\n') && !contract.contains('\r'),
                    "{case}: the contract must stay a single line: {contract}"
                );
            };

            // ① 群默认（关闭）：这一轮本来就不该发言，草稿同样是停下来的理由。
            assert_generation_order(&contract_of(&sample_msg()), "disabled group");

            // ② 群允许发言：第 444 轮就是这一种——句子写完了，于是没调工具。
            handle_qq_set_reply_policy(&set_enabled(
                "qq_set_reply_policy",
                &data_dir,
                Some("123456"),
                true,
            ))
            .expect("enable the group");
            assert_generation_order(&contract_of(&sample_msg()), "enabled group");

            // ③ 私聊：没有群开关，草稿一样会把这一轮结束在调用之前。
            let mut private = sample_msg();
            private.message_type = "private".to_string();
            private.sender_id = "789".to_string();
            assert_generation_order(&contract_of(&private), "private");

            // ④ 群被禁言：这一轮最容易先写一句"我被禁言了"再想工具。
            record_mute(123456, now_ms() as i64 + 600_000);
            assert_generation_order(&contract_of(&sample_msg()), "muted group");
            clear_mute(123456);

            // 顺序规则只进 notes：history 里的 display 不许带上草稿或契约。
            for msg in [&sample_msg(), &private] {
                let display = display_of(msg);
                assert!(
                    !display.contains("草稿") && !display.contains("turn contract"),
                    "the order rule must stay out of history: {display}"
                );
            }
        });
    }

    // 第三类 no_tool_call：模型判断"这条不该我答"，于是把推脱 / 交还问题写成
    // 正文交上去（"我又不在学校，问他们呗""这得问他""我不清楚"）。推脱也是
    // 发言，运行时一样不转发，整轮一样按 no_tool_call 丢弃。所以契约必须说清
    // 收尾**只有两种**：qq_send 或 suspend，没有第三种；不想出声就直接 suspend。
    #[test]
    fn turn_contract_note_covers_handoff_replies() {
        with_isolated_fixtures(|root| {
            let data_dir = root.join("data");
            let contract_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                let notes = env["notes"].as_str().unwrap_or_default();
                let contract = notes
                    .rsplit_once("[turn contract: ")
                    .map(|(_, tail)| tail)
                    .unwrap_or_default();
                assert!(
                    !contract.is_empty(),
                    "the turn contract must be the last note: {notes}"
                );
                contract.to_string()
            };
            let display_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                env["display"].as_str().unwrap_or_default().to_string()
            };
            let assert_handoff_clause = |contract: &str, case: &str| {
                for required in [
                    "收尾只有两种",
                    "问他们",
                    "qq_send",
                    "suspend",
                    "no_tool_call",
                ] {
                    assert!(
                        contract.contains(required),
                        "{case}: the contract must name the hand-off class ({required}): {contract}"
                    );
                }
                // 契约仍是 notes 的最后一段：尾巴里不能再出现别的 note 标记。
                assert!(
                    !contract.contains('['),
                    "{case}: nothing may follow the contract: {contract}"
                );
            };

            // ① 群默认（关闭）：把问题推回别人也仍然是发言，只是不许发。
            let disabled = contract_of(&sample_msg());
            assert_handoff_clause(&disabled, "disabled group");

            // ② 群允许发言：顺口把问题交还出去，同样要走 qq_send 的 message。
            handle_qq_set_reply_policy(&set_enabled(
                "qq_set_reply_policy",
                &data_dir,
                Some("123456"),
                true,
            ))
            .expect("enable the group");
            let enabled = contract_of(&sample_msg());
            assert_handoff_clause(&enabled, "enabled group");

            // ③ 私聊：没有群开关，推脱一样会被 runtime 丢掉。
            let mut private = sample_msg();
            private.message_type = "private".to_string();
            private.sender_id = "789".to_string();
            assert_handoff_clause(&contract_of(&private), "private");

            // ④ 群被禁言：这一轮更容易想"我又不在学校，问他们呗"收尾，契约同样点名。
            record_mute(123456, now_ms() as i64 + 600_000);
            assert_handoff_clause(&contract_of(&sample_msg()), "muted group");
            clear_mute(123456);

            // 这一类只进 notes：history 里的 display 不许带上契约或原句。
            for msg in [&sample_msg(), &private] {
                let display = display_of(msg);
                assert!(
                    !display.contains("问他们") && !display.contains("turn contract"),
                    "the contract must stay out of history: {display}"
                );
            }
        });
    }

    // 第四类 no_tool_call：模型读到的不是"对自己说的话"，而是对别人那条消息
    // 本身的反应——附和、共鸣、评价它说得太少（"我也想知道，扔俩字就没下文了"）。
    // 它看着像"我没在跟谁说话"，其实这句话就是对群里说的；运行时一样不转发、
    // 不补发，整轮按 no_tool_call 丢弃。契约必须点名这一类，否则"没被点名"就
    // 等于"不用放进 message"。
    #[test]
    fn turn_contract_note_covers_reaction_replies() {
        with_isolated_fixtures(|root| {
            let data_dir = root.join("data");
            let contract_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                let notes = env["notes"].as_str().unwrap_or_default();
                let contract = notes
                    .rsplit_once("[turn contract: ")
                    .map(|(_, tail)| tail)
                    .unwrap_or_default();
                assert!(
                    !contract.is_empty(),
                    "the turn contract must be the last note: {notes}"
                );
                contract.to_string()
            };
            let display_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                env["display"].as_str().unwrap_or_default().to_string()
            };
            let assert_reaction_clause = |contract: &str, case: &str| {
                for required in [
                    "我也想知道",
                    "扔俩字就没下文了",
                    "qq_send",
                    "suspend",
                    "no_tool_call",
                ] {
                    assert!(
                        contract.contains(required),
                        "{case}: the contract must name the reaction class ({required}): {contract}"
                    );
                }
                // 这一类是**一段**说明，不是反复堆叠的句子：重复插入读起来像卡带。
                assert_eq!(
                    contract.matches("我也想知道").count(),
                    1,
                    "{case}: the reaction clause must appear once: {contract}"
                );
            };

            // ① 群默认（关闭）：附和别人的话也是发言，只是不许发。
            let disabled = contract_of(&sample_msg());
            assert_reaction_clause(&disabled, "disabled group");

            // ② 群允许发言：对别人那条消息的反应照样要放进 qq_send 的 message。
            handle_qq_set_reply_policy(&set_enabled(
                "qq_set_reply_policy",
                &data_dir,
                Some("123456"),
                true,
            ))
            .expect("enable the group");
            let enabled = contract_of(&sample_msg());
            assert_reaction_clause(&enabled, "enabled group");

            // ③ 私聊：没有群开关，"同问""是啊"一样会被 runtime 丢掉。
            let mut private = sample_msg();
            private.message_type = "private".to_string();
            private.sender_id = "789".to_string();
            assert_reaction_clause(&contract_of(&private), "private");

            // ④ 群被禁言：这一轮最容易只想"共鸣一下"，契约同样点名。
            record_mute(123456, now_ms() as i64 + 600_000);
            assert_reaction_clause(&contract_of(&sample_msg()), "muted group");
            clear_mute(123456);

            // 这一类只进 notes：history 里的 display 不许带上契约或原句。
            for msg in [&sample_msg(), &private] {
                let display = display_of(msg);
                assert!(
                    !display.contains("我也想知道") && !display.contains("turn contract"),
                    "the contract must stay out of history: {display}"
                );
            }
        });
    }

    // 第六类，也是「枚举打地鼠」本身：线上第 450 轮，模型对一句故事回了一句接梗
    // (\"开车一回头人没了，这画面太熟了\")，写成裸正文交上去，整轮被判 no_tool_call 丢掉。
    // 它不属于旁白 / 推脱 / 附和任何一类——它是**新的味道**：把对方那句话复述一遍
    // 再补一句画面感的玩笑。契约以前把每一类都写成\"这一类算发言\"，读起来就是一张
    // 清单；新的味道落在清单外，模型就以为不用调工具。所以判据必须排在枚举**前面**
    // (这一轮你打算写出任何一个字吗)，枚举只是判据的例子，而不是判据本身。
    #[test]
    fn turn_contract_note_covers_riffing_replies() {
        with_isolated_fixtures(|root| {
            let data_dir = root.join("data");
            let contract_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                let notes = env["notes"].as_str().unwrap_or_default();
                let contract = notes
                    .rsplit_once("[turn contract: ")
                    .map(|(_, tail)| tail)
                    .unwrap_or_default();
                assert!(
                    !contract.is_empty(),
                    "the turn contract must be the last note: {notes}"
                );
                assert_eq!(
                    notes.matches("[turn contract: ").count(),
                    1,
                    "the rewrite must stay a single contract note: {notes}"
                );
                contract.to_string()
            };
            let display_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                env["display"].as_str().unwrap_or_default().to_string()
            };
            let assert_riff_clause = |contract: &str, case: &str| {
                for required in ["这画面太熟了", "接梗", "qq_send", "suspend", "no_tool_call"] {
                    assert!(
                        contract.contains(required),
                        "{case}: the contract must name the riffing class ({required}): {contract}"
                    );
                }
                // 判据先于枚举：先给\"这一轮你打算写出任何一个字吗\"，再把
                // \"只接一句\"这类例子列在后面。反过来读就又成了一张清单。
                let rule = contract.find("任何一个字").unwrap_or_else(|| {
                    panic!("{case}: the decision rule must be present: {contract}")
                });
                let example = contract.find("只接一句").unwrap_or_else(|| {
                    panic!("{case}: the one-line example must stay: {contract}")
                });
                assert!(
                    rule < example,
                    "{case}: the rule must precede the enumeration: {contract}"
                );
            };

            // ① 群默认（关闭）：接梗也是发言，只是不许发。
            assert_riff_clause(&contract_of(&sample_msg()), "disabled group");

            // ② 群允许发言：对别人的话接一句玩笑，同样要进 qq_send 的 message。
            handle_qq_set_reply_policy(&set_enabled(
                "qq_set_reply_policy",
                &data_dir,
                Some("123456"),
                true,
            ))
            .expect("enable the group");
            assert_riff_clause(&contract_of(&sample_msg()), "enabled group");

            // ③ 私聊：没有群开关，接梗一样会被 runtime 丢掉。
            let mut private = sample_msg();
            private.message_type = "private".to_string();
            private.sender_id = "789".to_string();
            assert_riff_clause(&contract_of(&private), "private");

            // ④ 群被禁言：这一轮最容易只想回一句画面感，契约同样点名。
            record_mute(123456, now_ms() as i64 + 600_000);
            assert_riff_clause(&contract_of(&sample_msg()), "muted group");
            clear_mute(123456);

            // 这一类只进 notes：history 里的 display 不许带上契约或那一句。
            for msg in [&sample_msg(), &private] {
                let display = display_of(msg);
                assert!(
                    !display.contains("这画面太熟了") && !display.contains("turn contract"),
                    "the contract must stay out of history: {display}"
                );
            }
        });
    }

    // 线上第 154 轮：群里正在兴奋，模型回了一句“开了开了，看看这波能打成啥样”，写成
    // 裸正文，然后这一轮就结束了——`qq_send` 一次都没调，runtime 判 no_tool_call 丢掉。
    // 契约里所有条款都在管**收尾**（“收尾只有两种”、“收尾前先低头看一眼末尾”、
    // “别先打草稿”），可这一句写在**回合开头**：写完它，模型眼里这一轮就完事了，根本
    // 走不到收尾那一步。唯一判据（“这一轮你打算写出任何一个字吗”）也够不着它：一声
    // 起哄不是“我决定对群里说话”的结果，它就是条件反射，没有分类的那一步。所以问题
    // 不在“哪一类味道漏了”，而在规则钉错了位置——它必须钉在**生成时刻**：这一轮的
    // 第一个输出必须是工具调用，正文里没有留给你的字的格子，于是喊一声、捧个场、起哄
    // 都只能落在 message 里。
    #[test]
    fn turn_contract_note_anchors_the_head_of_the_turn() {
        with_isolated_fixtures(|root| {
            let data_dir = root.join("data");
            let contract_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                let notes = env["notes"].as_str().unwrap_or_default();
                let contract = notes
                    .rsplit_once("[turn contract: ")
                    .map(|(_, tail)| tail)
                    .unwrap_or_default();
                assert!(
                    !contract.is_empty(),
                    "the turn contract must be the last note: {notes}"
                );
                assert_eq!(
                    notes.matches("[turn contract: ").count(),
                    1,
                    "the head-of-turn rule must not spawn a second contract note: {notes}"
                );
                contract.to_string()
            };
            let display_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                env["display"].as_str().unwrap_or_default().to_string()
            };
            let assert_head_anchor = |contract: &str, case: &str| {
                for required in [
                    "第一个输出必须是工具调用",
                    "起哄",
                    "开了开了",
                    "qq_send",
                    "suspend",
                ] {
                    assert!(
                        contract.contains(required),
                        "{case}: the head-of-turn rule must name {required:?}: {contract}"
                    );
                }
                // 规则钉在**开头**：排在第一个枚举例子（"只接一句"）之前，否则它读
                // 起来就是又一类可以漏掉的例子。
                let head = contract.find("第一个输出必须是工具调用").unwrap_or_else(|| {
                    panic!("{case}: the head-of-turn rule must be present: {contract}")
                });
                let example = contract.find("只接一句").unwrap_or_else(|| {
                    panic!("{case}: the one-line example must stay: {contract}")
                });
                assert!(
                    head < example,
                    "{case}: the head-of-turn rule must precede the enumeration: {contract}"
                );
                // 仍是一条 note、一行字符串，尾巴上也不能再出现别的 note 标记。
                assert!(
                    !contract.contains('\n') && !contract.contains('\r'),
                    "{case}: the contract must stay a single line: {contract}"
                );
                assert!(
                    !contract.contains('['),
                    "{case}: nothing may follow the contract: {contract}"
                );
            };

            // ① 群默认（关闭）：这一轮本来就不许发言，一声起哄同样是正文。
            assert_head_anchor(&contract_of(&sample_msg()), "disabled group");

            // ② 群允许发言：第 154 轮就是这一种——喊完那句，这一轮已经结束了。
            handle_qq_set_reply_policy(&set_enabled(
                "qq_set_reply_policy",
                &data_dir,
                Some("123456"),
                true,
            ))
            .expect("enable the group");
            assert_head_anchor(&contract_of(&sample_msg()), "enabled group");

            // ③ 私聊：没有群开关，起哄一样会变成裸正文回合。
            let mut private = sample_msg();
            private.message_type = "private".to_string();
            private.sender_id = "789".to_string();
            assert_head_anchor(&contract_of(&private), "private");

            // ④ 群被禁言：这一轮最容易先喊一句再想工具，契约同样点名。
            record_mute(123456, now_ms() as i64 + 600_000);
            assert_head_anchor(&contract_of(&sample_msg()), "muted group");
            clear_mute(123456);

            // 头锚规则只进 notes：history 里的 display 不许带上它或那句原话。
            for msg in [&sample_msg(), &private] {
                let display = display_of(msg);
                assert!(
                    !display.contains("开了开了")
                        && !display.contains("第一个输出必须是工具调用")
                        && !display.contains("turn contract"),
                    "the head-of-turn rule must stay out of history: {display}"
                );
            }
        });
    }

    // 线上第 410 轮：模型回了一句「带不动就别带，回头他自己开战车还乐呵」，写成裸正文就
    // 停了——`qq_send` 一次都没调，整轮判 no_tool_call 丢掉。这句话在模型眼里不是"我要对
    // 群里说句话"，而是"我自己心里乐一句"：判据（"这一轮你打算写出任何一个字吗"）要求先
    // 做一次分类，心里的吐槽没有那一步；枚举单子上的每一类也都对不上它。所以判据必须钉在
    // **写出来的字**上，而不是**打算说给谁听**上。
    #[test]
    fn turn_contract_note_counts_written_words_not_private_amusement() {
        with_isolated_fixtures(|root| {
            let data_dir = root.join("data");
            let contract_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                let notes = env["notes"].as_str().unwrap_or_default().to_string();
                notes
                    .rsplit_once("[turn contract: ")
                    .map(|(_, tail)| tail.to_string())
                    .unwrap_or_else(|| panic!("the turn contract must be the last note: {notes}"))
            };
            let assert_written_words_rule = |contract: &str, case: &str| {
                for required in ["写出来的字", "心里", "自言自语", "qq_send"] {
                    assert!(
                        contract.contains(required),
                        "{case}: the criterion must sit on the written words, missing {required:?}: {contract}"
                    );
                }
                // 挂在判据上、排在第一个枚举例子之前，否则它读起来就是又一类可以漏掉的例子。
                let rule = contract.find("写出来的字").unwrap_or_else(|| {
                    panic!("{case}: the written-words criterion must be present: {contract}")
                });
                let example = contract.find("只接一句").unwrap_or_else(|| {
                    panic!("{case}: the one-line example must stay: {contract}")
                });
                assert!(
                    rule < example,
                    "{case}: the written-words criterion must precede the enumeration: {contract}"
                );
                assert!(
                    !contract.contains('\n') && !contract.contains('\r'),
                    "{case}: the contract must stay a single line: {contract}"
                );
                assert!(
                    !contract.contains('['),
                    "{case}: nothing may follow the contract: {contract}"
                );
            };

            assert_written_words_rule(&contract_of(&sample_msg()), "disabled group");

            handle_qq_set_reply_policy(&set_enabled(
                "qq_set_reply_policy",
                &data_dir,
                Some("123456"),
                true,
            ))
            .expect("enable the group");
            assert_written_words_rule(&contract_of(&sample_msg()), "enabled group");

            let mut private = sample_msg();
            private.message_type = "private".to_string();
            private.sender_id = "789".to_string();
            assert_written_words_rule(&contract_of(&private), "private");

            record_mute(123456, now_ms() as i64 + 600_000);
            assert_written_words_rule(&contract_of(&sample_msg()), "muted group");
            clear_mute(123456);

            // 判据只进 notes：history 里的 display 不许带上它。
            for msg in [&sample_msg(), &private] {
                let env: Value = serde_json::from_str(&build_envelope(msg)).unwrap_or(Value::Null);
                let display = env["display"].as_str().unwrap_or_default();
                assert!(
                    !display.contains("写出来的字") && !display.contains("turn contract"),
                    "the written-words criterion must stay out of history: {display}"
                );
            }
        });
    }

    // 又一类同源但更隐蔽的 no_tool_call：模型对别人讲的一件事做了**一步推演 / 替人
    // 算了一笔得失**，得出「反正带不出来，那飞了也不亏」这种结论，然后把这句话当成
    // “已经想清楚了”写成裸正文，这一轮就结束了——`qq_send` 一次都没调，整轮按
    // no_tool_call 丢掉。它不属于旁白、推脱、附和、接梗任何一类：它读起来像**思考的
    // 一步**（往下推一步后果、替谁算一笔得失、得出一个“反正……也不亏”的结论），
    // 模型把它归到 thinking，而不是 speaking。判据已经钉在“写出来的字”上，但契约
    // 从没点名这种**推理的形状**——不点名，模型就以为推理是旁白、不是发言。所以判据
    // 块里补一句：推演和算账也算发言，结论里的字落了地就照样走 qq_send。
    #[test]
    fn turn_contract_note_counts_weighing_the_outcome_as_speaking() {
        with_isolated_fixtures(|root| {
            let data_dir = root.join("data");
            let contract_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                let notes = env["notes"].as_str().unwrap_or_default().to_string();
                notes
                    .rsplit_once("[turn contract: ")
                    .map(|(_, tail)| tail.to_string())
                    .unwrap_or_else(|| panic!("the turn contract must be the last note: {notes}"))
            };
            let display_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                env["display"].as_str().unwrap_or_default().to_string()
            };
            let assert_weighing_clause = |contract: &str, case: &str| {
                for required in ["推演", "算账", "反正", "不亏", "qq_send"] {
                    assert!(
                        contract.contains(required),
                        "{case}: the weighing clause must name {required:?}: {contract}"
                    );
                }
                // 补在“写出来的字”那条判据**里面**（之后），并且排在第一个枚举例子
                // （“只接一句”）之前，否则它读起来就是又一类可以漏掉的例子。
                let criterion = contract.find("写出来的字").unwrap_or_else(|| {
                    panic!("{case}: the written-words criterion must stay: {contract}")
                });
                let weighing = contract.find("推演").unwrap_or_else(|| {
                    panic!("{case}: the weighing clause must be present: {contract}")
                });
                let example = contract.find("只接一句").unwrap_or_else(|| {
                    panic!("{case}: the one-line example must stay: {contract}")
                });
                assert!(
                    criterion < weighing && weighing < example,
                    "{case}: the weighing clause must sit after the written-words criterion and before the enumeration: {contract}"
                );
                assert!(
                    !contract.contains('\n') && !contract.contains('\r'),
                    "{case}: the contract must stay a single line: {contract}"
                );
                assert!(
                    !contract.contains('['),
                    "{case}: nothing may follow the contract: {contract}"
                );
            };

            // ① 群默认（关闭）：推演出来的结论也是发言，只是这一轮不许发。
            assert_weighing_clause(&contract_of(&sample_msg()), "disabled group");

            // ② 群允许发言：模型把“反正……也不亏”当成想清楚了，于是只写正文。
            handle_qq_set_reply_policy(&set_enabled(
                "qq_set_reply_policy",
                &data_dir,
                Some("123456"),
                true,
            ))
            .expect("enable the group");
            assert_weighing_clause(&contract_of(&sample_msg()), "enabled group");

            // ③ 私聊：没有群开关，这句结论一样会被 runtime 丢掉。
            let mut private = sample_msg();
            private.message_type = "private".to_string();
            private.sender_id = "789".to_string();
            assert_weighing_clause(&contract_of(&private), "private");

            // ④ 群被禁言：这一轮最想“在心里算完就完事”，契约同样点名。
            record_mute(123456, now_ms() as i64 + 600_000);
            assert_weighing_clause(&contract_of(&sample_msg()), "muted group");
            clear_mute(123456);

            // 这一段只进 notes：history 里的 display 不许带上它或那句原话。
            for msg in [&sample_msg(), &private] {
                let display = display_of(msg);
                assert!(
                    !display.contains("推演")
                        && !display.contains("算账")
                        && !display.contains("反正")
                        && !display.contains("turn contract"),
                    "the weighing clause must stay out of history: {display}"
                );
            }
        });
    }

    // 判据挂对了地方，但还有一类**计划的形状**没被点名：模型替群里某个人排下一步、给别人
    // 支招、叮嘱他一句（「卡完战备直接进，别又是进去先吃包」这种祈使句），写出来像自己的
    // 计划，其实是对群里那个人说的话。它落在判据里毫无争议（字当然落了地），可契约从没
    // 点名这种**祈使句 / 支招**的形状，模型就把它当成"我自己的下一步"写成裸正文收尾——
    // `qq_send` 一次都没调，整轮按 no_tool_call 丢掉。所以判据块里在「推演和算账」之后补
    // 一句：排下一步、给别人支招、叮嘱他一句也是同一个形状，只能出现在 qq_send 的 message 里。
    #[test]
    fn turn_contract_note_counts_coaching_the_next_move_as_speaking() {
        with_isolated_fixtures(|root| {
            let data_dir = root.join("data");
            let contract_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                let notes = env["notes"].as_str().unwrap_or_default().to_string();
                notes
                    .rsplit_once("[turn contract: ")
                    .map(|(_, tail)| tail.to_string())
                    .unwrap_or_else(|| panic!("the turn contract must be the last note: {notes}"))
            };
            let display_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                env["display"].as_str().unwrap_or_default().to_string()
            };
            let assert_coaching_clause = |contract: &str, case: &str| {
                for required in ["支招", "叮嘱", "卡完战备", "qq_send"] {
                    assert!(
                        contract.contains(required),
                        "{case}: the coaching clause must name {required:?}: {contract}"
                    );
                }
                // 补在「推演和算账」那句之后，并且排在第一个枚举例子（"只接一句"）
                // 之前，否则它读起来就是又一类可以漏掉的例子。
                let weighing = contract.find("推演").unwrap_or_else(|| {
                    panic!("{case}: the weighing clause must stay: {contract}")
                });
                let coaching = contract.find("支招").unwrap_or_else(|| {
                    panic!("{case}: the coaching clause must be present: {contract}")
                });
                let example = contract.find("只接一句").unwrap_or_else(|| {
                    panic!("{case}: the one-line example must stay: {contract}")
                });
                assert!(
                    weighing < coaching && coaching < example,
                    "{case}: the coaching clause must sit after the weighing clause and before the enumeration: {contract}"
                );
                assert!(
                    !contract.contains('\n') && !contract.contains('\r'),
                    "{case}: the contract must stay a single line: {contract}"
                );
                assert!(
                    !contract.contains('['),
                    "{case}: nothing may follow the contract: {contract}"
                );
            };

            // ① 群默认（关闭）：替人排好了下一步也是发言，只是这一轮不许发。
            assert_coaching_clause(&contract_of(&sample_msg()), "disabled group");

            // ② 群允许发言：这一轮最像"我自己的计划"，于是只写正文就停了。
            handle_qq_set_reply_policy(&set_enabled(
                "qq_set_reply_policy",
                &data_dir,
                Some("123456"),
                true,
            ))
            .expect("enable the group");
            assert_coaching_clause(&contract_of(&sample_msg()), "enabled group");

            // ③ 私聊：没有群开关，那句叮嘱一样会被 runtime 丢掉。
            let mut private = sample_msg();
            private.message_type = "private".to_string();
            private.sender_id = "789".to_string();
            assert_coaching_clause(&contract_of(&private), "private");

            // ④ 群被禁言：这一轮最容易先"排完下一步"就完事，契约同样点名。
            record_mute(123456, now_ms() as i64 + 600_000);
            assert_coaching_clause(&contract_of(&sample_msg()), "muted group");
            clear_mute(123456);

            // 这一段只进 notes：history 里的 display 不许带上它或那句原话。
            for msg in [&sample_msg(), &private] {
                let display = display_of(msg);
                assert!(
                    !display.contains("支招")
                        && !display.contains("卡完战备")
                        && !display.contains("turn contract"),
                    "the coaching clause must stay out of history: {display}"
                );
            }
        });
    }

    // 还是判据挂对了地方、模型却把这一句归档成 thinking 的一类：群里有人说这顿饭多少钱，
    // 模型回了「十七就对了，八块六加税加小费翻一倍，美国这套账是真狠」，写成裸正文就收尾了——
    // `qq_send` 一次都没调，整轮按 no_tool_call 丢掉。它的形状既不是旁白、附和，也不是推演
    // 算账或支招：它拿**别人给的数字**验算了一遍、核对了一个数对不对、又给那个说法下了一个
    // 判断，然后把这一整段当成"我在心里核对过的事实"归进 thinking，从不觉得那是发言。所以
    // 判据块里在「支招」之后补一句：替别人的话做加工也一样——验算、核对、给那个说法下判断，
    // 写出来的那行同样只能出现在 qq_send 的 message 里；算完、核对完，字落了地就照样走 qq_send。
    #[test]
    fn turn_contract_note_counts_checking_someone_elses_numbers_as_speaking() {
        with_isolated_fixtures(|root| {
            let data_dir = root.join("data");
            let contract_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                let notes = env["notes"].as_str().unwrap_or_default().to_string();
                notes
                    .rsplit_once("[turn contract: ")
                    .map(|(_, tail)| tail.to_string())
                    .unwrap_or_else(|| panic!("the turn contract must be the last note: {notes}"))
            };
            let display_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                env["display"].as_str().unwrap_or_default().to_string()
            };
            let assert_checking_clause = |contract: &str, case: &str| {
                for required in ["验算", "核对", "十七就对了", "qq_send"] {
                    assert!(
                        contract.contains(required),
                        "{case}: the checking clause must name {required:?}: {contract}"
                    );
                }
                // 补在「支招」那句之后，并且排在第一个枚举例子（"只接一句"）之前，否则它
                // 读起来就是又一类可以漏掉的例子。
                let coaching = contract.find("支招").unwrap_or_else(|| {
                    panic!("{case}: the coaching clause must stay: {contract}")
                });
                let checking = contract.find("验算").unwrap_or_else(|| {
                    panic!("{case}: the checking clause must be present: {contract}")
                });
                let example = contract.find("只接一句").unwrap_or_else(|| {
                    panic!("{case}: the one-line example must stay: {contract}")
                });
                assert!(
                    coaching < checking && checking < example,
                    "{case}: the checking clause must sit after the coaching clause and before the enumeration: {contract}"
                );
                assert!(
                    !contract.contains('\n') && !contract.contains('\r'),
                    "{case}: the contract must stay a single line: {contract}"
                );
                assert!(
                    !contract.contains('['),
                    "{case}: nothing may follow the contract: {contract}"
                );
            };

            // ① 群默认（关闭）：核对别人的数字也是发言，只是这一轮不许发。
            assert_checking_clause(&contract_of(&sample_msg()), "disabled group");

            // ② 群允许发言：这一轮最像"我在心里算一下"，于是只写正文就停了。
            handle_qq_set_reply_policy(&set_enabled(
                "qq_set_reply_policy",
                &data_dir,
                Some("123456"),
                true,
            ))
            .expect("enable the group");
            assert_checking_clause(&contract_of(&sample_msg()), "enabled group");

            // ③ 私聊：没有群开关，那句核对一样会被 runtime 丢掉。
            let mut private = sample_msg();
            private.message_type = "private".to_string();
            private.sender_id = "789".to_string();
            assert_checking_clause(&contract_of(&private), "private");

            // ④ 群被禁言：这一轮最容易先"核对完"就完事，契约同样点名。
            record_mute(123456, now_ms() as i64 + 600_000);
            assert_checking_clause(&contract_of(&sample_msg()), "muted group");
            clear_mute(123456);

            // 这一段只进 notes：history 里的 display 不许带上它或那句原话。
            for msg in [&sample_msg(), &private] {
                let display = display_of(msg);
                assert!(
                    !display.contains("验算")
                        && !display.contains("十七就对了")
                        && !display.contains("turn contract"),
                    "the checking clause must stay out of history: {display}"
                );
            }
        });
    }

    // 又一轮同源、形状却是**玩笑**的 no_tool_call：有人顺着话头说「加石油」，模型回了
    // 「加石油可还行，这碗炒饭开起来能跑高速」，写成裸正文就收尾了——`qq_send` 一次都没调，
    // 整轮按 no_tool_call 丢掉。这句的形状就是玩笑：顺着别人的话往下玩、接一句夸张的画面、
    // 把对方的说法往荒唐里推一步。契约以前只在**例子清单**里提过「接梗」（模型当它是
    // "清单上的又一个条目"），判据块里从没点名这种形状，于是模型把玩笑归档成"我心里乐
    // 一句 / 幽默不是消息"写成裸正文。所以判据块里补一句：开玩笑也一样——顺着别人的话
    // 开个玩笑、接一句夸张的画面、把他的说法往荒唐里推一步，同样是给群里说的话，只能出现
    // 在 qq_send 的 message 里；玩笑不是旁白，也不是心里乐一句。它补在「加工别人的话」
    // 之后、「应答也是发言」之前，仍排在第一个枚举例子（"只接一句"）之前。
    #[test]
    fn turn_contract_note_counts_a_joke_as_speaking() {
        with_isolated_fixtures(|root| {
            let data_dir = root.join("data");
            let contract_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                let notes = env["notes"].as_str().unwrap_or_default().to_string();
                notes
                    .rsplit_once("[turn contract: ")
                    .map(|(_, tail)| tail.to_string())
                    .unwrap_or_else(|| panic!("the turn contract must be the last note: {notes}"))
            };
            let display_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                env["display"].as_str().unwrap_or_default().to_string()
            };
            let assert_joke_clause = |contract: &str, case: &str| {
                for required in [
                    "开玩笑",
                    "加石油可还行",
                    "这碗炒饭开起来能跑高速",
                    "qq_send",
                    "心里乐一句",
                ] {
                    assert!(
                        contract.contains(required),
                        "{case}: the joke clause must name {required:?}: {contract}"
                    );
                }
                // 钉在判据块里：排在「加工别人的话」之后、第一个枚举例子（"只接一句"）之前，
                // 否则它读起来就是又一类可以漏掉的例子。
                let processing = contract
                    .find("加工")
                    .or_else(|| contract.find("验算"))
                    .unwrap_or_else(|| {
                        panic!("{case}: the processing clause must stay: {contract}")
                    });
                let joke = contract.find("开玩笑").unwrap_or_else(|| {
                    panic!("{case}: the joke clause must be present: {contract}")
                });
                let example = contract.find("只接一句").unwrap_or_else(|| {
                    panic!("{case}: the one-line example must stay: {contract}")
                });
                assert!(
                    processing < joke && joke < example,
                    "{case}: the joke clause must sit after the processing clause and before the enumeration: {contract}"
                );
                assert!(
                    !contract.contains('\n') && !contract.contains('\r'),
                    "{case}: the contract must stay a single line: {contract}"
                );
                assert!(
                    !contract.contains('['),
                    "{case}: nothing may follow the contract: {contract}"
                );
            };

            // ① 群默认（关闭）：玩笑也是发言，只是这一轮不许发。
            assert_joke_clause(&contract_of(&sample_msg()), "disabled group");

            // ② 群允许发言：这一轮最像"我自己乐一句"，于是只写正文就停了。
            handle_qq_set_reply_policy(&set_enabled(
                "qq_set_reply_policy",
                &data_dir,
                Some("123456"),
                true,
            ))
            .expect("enable the group");
            assert_joke_clause(&contract_of(&sample_msg()), "enabled group");

            // ③ 私聊：没有群开关，那句玩笑一样会被 runtime 丢掉。
            let mut private = sample_msg();
            private.message_type = "private".to_string();
            private.sender_id = "789".to_string();
            assert_joke_clause(&contract_of(&private), "private");

            // ④ 群被禁言：这一轮最容易只想开个玩笑就完事，契约同样点名。
            record_mute(123456, now_ms() as i64 + 600_000);
            assert_joke_clause(&contract_of(&sample_msg()), "muted group");
            clear_mute(123456);

            // 这一段只进 notes：history 里的 display 不许带上它或那句原话。
            for msg in [&sample_msg(), &private] {
                let display = display_of(msg);
                assert!(
                    !display.contains("开玩笑")
                        && !display.contains("加石油可还行")
                        && !display.contains("turn contract"),
                    "the joke clause must stay out of history: {display}"
                );
            }
        });
    }

    // 线上第 49 轮：模型翻完源码，把早先的结论改了回来——「刚翻了源码，存图那段确实在
    // qq 插件里，data/media/<群号>/ 没错。是我早先说没有，说错了。」——写成裸正文就收尾了，
    // `qq_send` 一次都没调，整轮按 no_tool_call 丢掉。它的形状是**更正自己前面的说法**：
    // 那句话读起来不像对群里说的什么消息，倒像在给自己记账、更新自己心里的结论。判据块
    // 已经点名了推演/算账、支招、核对别人的数、玩笑、应答，却从没提过"把话收回来"这一种，
    // 于是模型把它归档成自我更正的旁白，写成正文。所以判据块里补一句：更正自己前面的说法
    // 也一样，只能出现在 qq_send 的 message 里；更正不是旁白，也不是记账。它补在「开玩笑」
    // 之后、「应答也是发言」之前，仍排在第一个枚举例子（"只接一句"）之前。
    #[test]
    fn turn_contract_note_counts_self_correction_as_speaking() {
        with_isolated_fixtures(|root| {
            let data_dir = root.join("data");
            let contract_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                let notes = env["notes"].as_str().unwrap_or_default().to_string();
                notes
                    .rsplit_once("[turn contract: ")
                    .map(|(_, tail)| tail.to_string())
                    .unwrap_or_else(|| panic!("the turn contract must be the last note: {notes}"))
            };
            let display_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                env["display"].as_str().unwrap_or_default().to_string()
            };
            let assert_correction_clause = |contract: &str, case: &str| {
                for required in ["更正", "早先说错了", "qq_send", "记账"] {
                    assert!(
                        contract.contains(required),
                        "{case}: the self-correction clause must name {required:?}: {contract}"
                    );
                }
                // 钉在判据块里：排在「开玩笑」之后、「应答也是发言」（及第一个枚举例子
                // "只接一句"）之前，否则它读起来就是又一类可以漏掉的例子。
                let joke = contract.find("开玩笑").unwrap_or_else(|| {
                    panic!("{case}: the joke clause must stay: {contract}")
                });
                let correction = contract.find("更正").unwrap_or_else(|| {
                    panic!("{case}: the self-correction clause must be present: {contract}")
                });
                let example = contract.find("只接一句").unwrap_or_else(|| {
                    panic!("{case}: the one-line example must stay: {contract}")
                });
                assert!(
                    joke < correction && correction < example,
                    "{case}: the self-correction clause must sit after the joke clause and before the enumeration: {contract}"
                );
                assert!(
                    !contract.contains('\n') && !contract.contains('\r'),
                    "{case}: the contract must stay a single line: {contract}"
                );
                assert!(
                    !contract.contains('['),
                    "{case}: nothing may follow the contract: {contract}"
                );
            };

            // ① 群默认（关闭）：更正也是发言，只是这一轮不许发。
            assert_correction_clause(&contract_of(&sample_msg()), "disabled group");

            // ② 群允许发言：这一轮最像"我给自己记账、更新心里的结论"，于是只写正文就停了。
            handle_qq_set_reply_policy(&set_enabled(
                "qq_set_reply_policy",
                &data_dir,
                Some("123456"),
                true,
            ))
            .expect("enable the group");
            assert_correction_clause(&contract_of(&sample_msg()), "enabled group");

            // ③ 私聊：没有群开关，那句更正一样会被 runtime 丢掉。
            let mut private = sample_msg();
            private.message_type = "private".to_string();
            private.sender_id = "789".to_string();
            assert_correction_clause(&contract_of(&private), "private");

            // ④ 群被禁言：这一轮最容易只把自己那份结论改过来就完事，契约同样点名。
            record_mute(123456, now_ms() as i64 + 600_000);
            assert_correction_clause(&contract_of(&sample_msg()), "muted group");
            clear_mute(123456);

            // 这一段只进 notes：history 里的 display 不许带上它或那句原话。
            for msg in [&sample_msg(), &private] {
                let display = display_of(msg);
                assert!(
                    !display.contains("更正")
                        && !display.contains("早先说错了")
                        && !display.contains("turn contract"),
                    "the self-correction clause must stay out of history: {display}"
                );
            }
        });
    }

    // 线上第 88 轮：模型翻完插件列表，把查证的结果交代了一遍——「刚翻了下插件列表，没
    // apex 相关的，我也没给你写过这玩意」——写成裸正文就收尾了，`qq_send` 一次都没调，
    // 整轮按 no_tool_call 丢掉。它的形状是**交代自己查过什么、知道什么**：翻完插件列表、
    // 源码或聊天记录，把「有 / 没有 / 这件事自己做没做过」回报一遍；读起来像在给自己记账、
    // 回报自己刚干了什么，模型于是把它归档成旁白，其实那正是问你的那个人要等的答案。
    // 所以判据块里补一句：交代自己查过什么、知道什么也一样，只能出现在 qq_send 的 message
    // 里；交代不是旁白，也不是记账，字落了地就照样走 qq_send。它补在「更正自己前面的说法」
    // 之后、「应答也是发言」之前，仍排在第一个枚举例子（"只接一句"）之前。
    #[test]
    fn turn_contract_note_counts_reporting_own_findings_as_speaking() {
        with_isolated_fixtures(|root| {
            let data_dir = root.join("data");
            let contract_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                let notes = env["notes"].as_str().unwrap_or_default().to_string();
                notes
                    .rsplit_once("[turn contract: ")
                    .map(|(_, tail)| tail.to_string())
                    .unwrap_or_else(|| panic!("the turn contract must be the last note: {notes}"))
            };
            let display_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                env["display"].as_str().unwrap_or_default().to_string()
            };
            let assert_reporting_clause = |contract: &str, case: &str| {
                for required in [
                    "交代自己查过什么",
                    "没 apex 相关的",
                    "qq_send",
                    "回报",
                ] {
                    assert!(
                        contract.contains(required),
                        "{case}: the reporting clause must name {required:?}: {contract}"
                    );
                }
                // 钉在判据块里：排在「更正自己前面的说法」之后、第一个枚举例子
                // （"只接一句"）之前，否则它读起来就是又一类可以漏掉的例子。
                let correction = contract.find("更正").unwrap_or_else(|| {
                    panic!("{case}: the self-correction clause must stay: {contract}")
                });
                let reporting = contract.find("交代自己查过什么").unwrap_or_else(|| {
                    panic!("{case}: the reporting clause must be present: {contract}")
                });
                let example = contract.find("只接一句").unwrap_or_else(|| {
                    panic!("{case}: the one-line example must stay: {contract}")
                });
                assert!(
                    correction < reporting && reporting < example,
                    "{case}: the reporting clause must sit after the self-correction clause and before the enumeration: {contract}"
                );
                assert!(
                    !contract.contains('\n') && !contract.contains('\r'),
                    "{case}: the contract must stay a single line: {contract}"
                );
                assert!(
                    !contract.contains('['),
                    "{case}: nothing may follow the contract: {contract}"
                );
            };

            // ① 群默认（关闭）：交代查证结果也是发言，只是这一轮不许发。
            assert_reporting_clause(&contract_of(&sample_msg()), "disabled group");

            // ② 群允许发言：这一轮最像"我给自己回报一下刚查了什么"，于是只写正文就停了。
            handle_qq_set_reply_policy(&set_enabled(
                "qq_set_reply_policy",
                &data_dir,
                Some("123456"),
                true,
            ))
            .expect("enable the group");
            assert_reporting_clause(&contract_of(&sample_msg()), "enabled group");

            // ③ 私聊：没有群开关，那句回报一样会被 runtime 丢掉。
            let mut private = sample_msg();
            private.message_type = "private".to_string();
            private.sender_id = "789".to_string();
            assert_reporting_clause(&contract_of(&private), "private");

            // ④ 群被禁言：这一轮最容易只把查证结果交代给自己就完事，契约同样点名。
            record_mute(123456, now_ms() as i64 + 600_000);
            assert_reporting_clause(&contract_of(&sample_msg()), "muted group");
            clear_mute(123456);

            // 这一段只进 notes：history 里的 display 不许带上它或那句原话。
            for msg in [&sample_msg(), &private] {
                let display = display_of(msg);
                assert!(
                    !display.contains("交代自己查过什么")
                        && !display.contains("没 apex 相关的")
                        && !display.contains("turn contract"),
                    "the reporting clause must stay out of history: {display}"
                );
            }
        });
    }

    // 线上第 198 轮：群里在猜一个数，模型写了一句「再猜也是瞎猜，那我最后押一手：一百五，
    // 够不着就当我在吹」——写成裸正文就收尾了，`qq_send` 一次都没调，整轮按 no_tool_call
    // 丢掉。它的形状是**猜一个数、押一手**：随口报个数、押一个结果、再补一句「够不着就当
    // 我在吹」。判据块已经点名了推演/算账、支招、核对别人的数、玩笑、自我更正、交代查证、
    // 应答、名字这些形状，却从没提过**猜 / 押一个数字**这一种，模型于是把它归档成"我自己
    // 心里的估计"（瞎猜）、而不是发言，字就落在了正文里。可那句押的话本来就是押给群里看的：
    // 猜一个数是要群里看见的，够不着也是群里来笑它。
    //
    // 所以判据块里再补一句：猜一个数、押一手也一样——随口报个数、押一个结果、说一句
    // 「够不着就当我在吹」，读起来像在自己心里估摸、像瞎猜，其实那句押出去的话就是给群里
    // （或私聊对面）的答案，只能出现在 qq_send 的 message 里；猜不是旁白，也不是心里估摸，
    // 字落了地就照样走 qq_send。它补在「交代自己查过什么」之后、「应答也是发言」之前，仍
    // 排在第一个枚举例子（"只接一句"）之前，仍在同一个 [turn contract: …] 字符串里
    // （一行、不含 '['、仍是 notes 最后一段、不进 display）。
    // `turn_contract_note_counts_guessing_as_speaking` 是这条约束的回归测试。
    #[test]
    fn turn_contract_note_counts_guessing_as_speaking() {
        with_isolated_fixtures(|root| {
            let data_dir = root.join("data");
            let contract_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                let notes = env["notes"].as_str().unwrap_or_default().to_string();
                notes
                    .rsplit_once("[turn contract: ")
                    .map(|(_, tail)| tail.to_string())
                    .unwrap_or_else(|| panic!("the turn contract must be the last note: {notes}"))
            };
            let display_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                env["display"].as_str().unwrap_or_default().to_string()
            };
            let assert_guessing_clause = |contract: &str, case: &str| {
                for required in ["押一手", "一百五", "瞎猜", "qq_send"] {
                    assert!(
                        contract.contains(required),
                        "{case}: the guessing clause must name {required:?}: {contract}"
                    );
                }
                // 钉在判据块里：排在「交代自己查过什么」之后、第一个枚举例子
                // （"只接一句"）之前，否则它读起来就是又一类可以漏掉的例子。
                let reporting = contract.find("交代自己查过什么").unwrap_or_else(|| {
                    panic!("{case}: the reporting clause must stay: {contract}")
                });
                let guessing = contract.find("押一手").unwrap_or_else(|| {
                    panic!("{case}: the guessing clause must be present: {contract}")
                });
                let example = contract.find("只接一句").unwrap_or_else(|| {
                    panic!("{case}: the one-line example must stay: {contract}")
                });
                assert!(
                    reporting < guessing && guessing < example,
                    "{case}: the guessing clause must sit after the reporting clause and before the enumeration: {contract}"
                );
                assert!(
                    !contract.contains('\n') && !contract.contains('\r'),
                    "{case}: the contract must stay a single line: {contract}"
                );
                assert!(
                    !contract.contains('['),
                    "{case}: nothing may follow the contract: {contract}"
                );
            };

            // ① 群默认（关闭）：押一个数也是发言，只是这一轮不许发。
            assert_guessing_clause(&contract_of(&sample_msg()), "disabled group");

            // ② 群允许发言：第 198 轮就是这一种——「押一手：一百五」写完就停了。
            handle_qq_set_reply_policy(&set_enabled(
                "qq_set_reply_policy",
                &data_dir,
                Some("123456"),
                true,
            ))
            .expect("enable the group");
            assert_guessing_clause(&contract_of(&sample_msg()), "enabled group");

            // ③ 私聊：没有群开关，那句押的数字一样会被 runtime 丢掉。
            let mut private = sample_msg();
            private.message_type = "private".to_string();
            private.sender_id = "789".to_string();
            assert_guessing_clause(&contract_of(&private), "private");

            // ④ 群被禁言：这一轮最容易只把数字押给自己听，契约同样点名。
            record_mute(123456, now_ms() as i64 + 600_000);
            assert_guessing_clause(&contract_of(&sample_msg()), "muted group");
            clear_mute(123456);

            // 这一段只进 notes：history 里的 display 不许带上它或那句原话。
            for msg in [&sample_msg(), &private] {
                let display = display_of(msg);
                assert!(
                    !display.contains("押一手")
                        && !display.contains("一百五")
                        && !display.contains("turn contract"),
                    "the guessing clause must stay out of history: {display}"
                );
            }
        });
    }

    // 线上第 206 轮：群里正在往上猜，模型接了一句「再往上猜我都怀疑这盘炒饭是空运来的了」——
    // 写成裸正文就收尾了，`qq_send` 一次都没调，整轮按 no_tool_call 丢掉。它的形状是
    // **评论这场对话本身**：不评论谁的某句话，而是把群里正在发生的事当热闹看，给这轮讨论的
    // 走向配一句旁白或评语（「再往上猜就……」）。契约里唯一点到「旁观」的地方是禁止旁白那条
    //（「我只是在旁听」「我插不上嘴」），它教给模型的恰恰是相反的东西——对场上这些事的评语
    // 就是旁白，于是模型把「看戏」也归档成旁白，从不觉得那是发言。可那句话能被读出来，就
    // 说明它是说给这个群的：看戏不是旁白，字一落地它就是接给群里所有人的。所以判据块里补
    // 一句：评论这场对话本身也一样，只能出现在 qq_send 的 message 里。它补在「猜一个数、
    // 押一手」之后、「应答也是发言」之前，仍排在第一个枚举例子（"只接一句"）之前。
    #[test]
    fn turn_contract_note_counts_commenting_on_the_scene_as_speaking() {
        with_isolated_fixtures(|root| {
            let data_dir = root.join("data");
            let contract_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                let notes = env["notes"].as_str().unwrap_or_default().to_string();
                notes
                    .rsplit_once("[turn contract: ")
                    .map(|(_, tail)| tail.to_string())
                    .unwrap_or_else(|| panic!("the turn contract must be the last note: {notes}"))
            };
            let display_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                env["display"].as_str().unwrap_or_default().to_string()
            };
            let assert_scene_clause = |contract: &str, case: &str| {
                for required in ["再往上猜", "看戏", "qq_send"] {
                    assert!(
                        contract.contains(required),
                        "{case}: the scene-comment clause must name {required:?}: {contract}"
                    );
                }
                // 钉在判据块里：排在「猜一个数、押一手」之后、第一个枚举例子
                // （"只接一句"）之前，否则它读起来就是又一类可以漏掉的例子。
                let guessing = contract.find("押一手").unwrap_or_else(|| {
                    panic!("{case}: the guessing clause must stay: {contract}")
                });
                let scene = contract.find("再往上猜").unwrap_or_else(|| {
                    panic!("{case}: the scene-comment clause must be present: {contract}")
                });
                let example = contract.find("只接一句").unwrap_or_else(|| {
                    panic!("{case}: the one-line example must stay: {contract}")
                });
                assert!(
                    guessing < scene && scene < example,
                    "{case}: the scene-comment clause must sit after the guessing clause and before the enumeration: {contract}"
                );
                assert!(
                    !contract.contains('\n') && !contract.contains('\r'),
                    "{case}: the contract must stay a single line: {contract}"
                );
                assert!(
                    !contract.contains('['),
                    "{case}: nothing may follow the contract: {contract}"
                );
            };

            // ① 群默认（关闭）：给场上配一句评语也是发言，只是这一轮不许发。
            assert_scene_clause(&contract_of(&sample_msg()), "disabled group");

            // ② 群允许发言：第 206 轮就是这一种——「再往上猜……」写完就停了。
            handle_qq_set_reply_policy(&set_enabled(
                "qq_set_reply_policy",
                &data_dir,
                Some("123456"),
                true,
            ))
            .expect("enable the group");
            assert_scene_clause(&contract_of(&sample_msg()), "enabled group");

            // ③ 私聊：没有群开关，那句旁白一样的评语一样会被 runtime 丢掉。
            let mut private = sample_msg();
            private.message_type = "private".to_string();
            private.sender_id = "789".to_string();
            assert_scene_clause(&contract_of(&private), "private");

            // ④ 群被禁言：这一轮最容易只站在旁边看戏、写完就完事，契约同样点名。
            record_mute(123456, now_ms() as i64 + 600_000);
            assert_scene_clause(&contract_of(&sample_msg()), "muted group");
            clear_mute(123456);

            // 这一段只进 notes：history 里的 display 不许带上它或那句原话。
            for msg in [&sample_msg(), &private] {
                let display = display_of(msg);
                assert!(
                    !display.contains("再往上猜")
                        && !display.contains("看戏")
                        && !display.contains("turn contract"),
                    "the scene-comment clause must stay out of history: {display}"
                );
            }
        });
    }

    // 线上第 180 轮：群里在猜一盘炒饭多少钱，模型写了一句「八十都还低，这炒饭是镶金边了？
    // 那我认输，到底多少」——写成裸正文就收尾了，`qq_send` 一次都没调，整轮按 no_tool_call
    // 丢掉。它的形状是**问句**：先认输、掉头把问题问回去、再顺手来一句反问/追问。这句话读起来
    // 不像对群里说的什么新消息，倒像自言自语、像"反正谁也不一定答"的一句反问，于是模型把问句
    // 归档成心里犯嘀咕，字就落在了正文里。判据块已经点名了推演/算账、支招、核对别人的数、玩笑、
    // 自我更正、交代查证、猜一个数、评论这场对话本身，却从没提过问句，所以判据块里再补一句：
    // 认输、掉头把问题问回去、或者顺手来一句反问/追问也是发言——问不是旁白，也不是心里犯嘀咕，
    // 只能出现在 qq_send 的 message 里。它补在「评论这场对话本身」之后、「应答也是发言」之前，
    // 仍排在第一个枚举例子（"只接一句"）之前。
    #[test]
    fn turn_contract_note_counts_asking_after_giving_up_as_speaking() {
        with_isolated_fixtures(|root| {
            let data_dir = root.join("data");
            let contract_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                let notes = env["notes"].as_str().unwrap_or_default().to_string();
                notes
                    .rsplit_once("[turn contract: ")
                    .map(|(_, tail)| tail.to_string())
                    .unwrap_or_else(|| panic!("the turn contract must be the last note: {notes}"))
            };
            let display_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                env["display"].as_str().unwrap_or_default().to_string()
            };
            let assert_asking_clause = |contract: &str, case: &str| {
                for required in [
                    "认输",
                    "八十都还低",
                    "镶金边",
                    "到底多少",
                    "qq_send",
                    "旁白",
                ] {
                    assert!(
                        contract.contains(required),
                        "{case}: the asking clause must name {required:?}: {contract}"
                    );
                }
                // 钉在判据块里：排在「评论这场对话本身」之后、「应答也是发言」与第一个枚举例子
                // （"只接一句"）之前，否则它读起来就是又一类可以漏掉的例子。
                let scene = contract.find("再往上猜").unwrap_or_else(|| {
                    panic!("{case}: the scene-comment clause must stay: {contract}")
                });
                let asking = contract.find("认输").unwrap_or_else(|| {
                    panic!("{case}: the asking clause must be present: {contract}")
                });
                let summons = contract.find("应答也是发言").unwrap_or_else(|| {
                    panic!("{case}: the summons clause must stay: {contract}")
                });
                let example = contract.find("只接一句").unwrap_or_else(|| {
                    panic!("{case}: the one-line example must stay: {contract}")
                });
                assert!(
                    scene < asking && asking < summons && asking < example,
                    "{case}: the asking clause must sit after the scene-comment clause and before the summons clause and the enumeration: {contract}"
                );
                assert!(
                    !contract.contains('\n') && !contract.contains('\r'),
                    "{case}: the contract must stay a single line: {contract}"
                );
                assert!(
                    !contract.contains('['),
                    "{case}: nothing may follow the contract: {contract}"
                );
            };

            // ① 群默认（关闭）：认输后的那句追问也是发言，只是这一轮不许发。
            assert_asking_clause(&contract_of(&sample_msg()), "disabled group");

            // ② 群允许发言：第 180 轮就是这一种——「那我认输，到底多少」写完就停了。
            handle_qq_set_reply_policy(&set_enabled(
                "qq_set_reply_policy",
                &data_dir,
                Some("123456"),
                true,
            ))
            .expect("enable the group");
            assert_asking_clause(&contract_of(&sample_msg()), "enabled group");

            // ③ 私聊：没有群开关，那句反问一样会被 runtime 丢掉。
            let mut private = sample_msg();
            private.message_type = "private".to_string();
            private.sender_id = "789".to_string();
            assert_asking_clause(&contract_of(&private), "private");

            // ④ 群被禁言：这一轮最容易只想自己嘀咕一句问句就完事，契约同样点名。
            record_mute(123456, now_ms() as i64 + 600_000);
            assert_asking_clause(&contract_of(&sample_msg()), "muted group");
            clear_mute(123456);

            // 这一段只进 notes：history 里的 display 不许带上它或那句原话。
            for msg in [&sample_msg(), &private] {
                let display = display_of(msg);
                assert!(
                    !display.contains("认输")
                        && !display.contains("八十都还低")
                        && !display.contains("turn contract"),
                    "the asking clause must stay out of history: {display}"
                );
            }
        });
    }

    // 又一轮「判据挂对了地方、形状没被点名」：模型听完别人讲的一件事，先把他说的复述一遍，
    // 再给那个人甩一句评语（「五套满改才敢带，那这队友是真费装备」这种——他说他队友带五套
    // 满改，你接一句谁费谁省），写成裸正文就收尾了，`qq_send` 一次都没调，整轮按 no_tool_call
    // 丢掉。读起来像自己在心里过了一遍账、下了一个结论，模型就把它归档成 thinking（或者例子
    // 清单里「对别人那条消息本身的反应」那一条），从不觉得那也是一句要说出去的话。判据块里
    // 于是再补一句：给别人的做法下判断也一样——附和、共鸣、给个判断都不是旁白，只能出现在
    // qq_send 的 message 里。它补在「评论这场对话本身」之后、「认输…」之前，仍排在第一个
    // 枚举例子（"只接一句"）之前。
    #[test]
    fn turn_contract_note_counts_judging_someone_elses_behaviour_as_speaking() {
        with_isolated_fixtures(|root| {
            let data_dir = root.join("data");
            let contract_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                let notes = env["notes"].as_str().unwrap_or_default().to_string();
                notes
                    .rsplit_once("[turn contract: ")
                    .map(|(_, tail)| tail.to_string())
                    .unwrap_or_else(|| panic!("the turn contract must be the last note: {notes}"))
            };
            let display_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                env["display"].as_str().unwrap_or_default().to_string()
            };
            let assert_judging_clause = |contract: &str, case: &str| {
                for required in [
                    "五套满改",
                    "这队友是真费装备",
                    "费装备",
                    "qq_send",
                    "旁白",
                    "附和",
                ] {
                    assert!(
                        contract.contains(required),
                        "{case}: the judging clause must name {required:?}: {contract}"
                    );
                }
                // 钉在判据块里：排在「评论这场对话本身」之后、「认输…」与第一个枚举例子
                // （"只接一句"）之前，否则它读起来就是又一类可以漏掉的例子。
                let scene = contract.find("再往上猜").unwrap_or_else(|| {
                    panic!("{case}: the scene-comment clause must stay: {contract}")
                });
                let judging = contract.find("五套满改").unwrap_or_else(|| {
                    panic!("{case}: the judging clause must be present: {contract}")
                });
                let asking = contract.find("认输").unwrap_or_else(|| {
                    panic!("{case}: the asking clause must stay: {contract}")
                });
                let example = contract.find("只接一句").unwrap_or_else(|| {
                    panic!("{case}: the one-line example must stay: {contract}")
                });
                assert!(
                    scene < judging && judging < asking && judging < example,
                    "{case}: the judging clause must sit after the scene-comment clause and before the asking clause and the enumeration: {contract}"
                );
                assert!(
                    !contract.contains('\n') && !contract.contains('\r'),
                    "{case}: the contract must stay a single line: {contract}"
                );
                assert!(
                    !contract.contains('['),
                    "{case}: nothing may follow the contract: {contract}"
                );
            };

            // ① 群默认（关闭）：给别人的做法下判断也是发言，只是这一轮不许发。
            assert_judging_clause(&contract_of(&sample_msg()), "disabled group");

            // ② 群允许发言：那句评语写完就停就是一次死轮。
            handle_qq_set_reply_policy(&set_enabled(
                "qq_set_reply_policy",
                &data_dir,
                Some("123456"),
                true,
            ))
            .expect("enable the group");
            assert_judging_clause(&contract_of(&sample_msg()), "enabled group");

            // ③ 私聊：没有群开关，那句评语一样会被 runtime 丢掉。
            let mut private = sample_msg();
            private.message_type = "private".to_string();
            private.sender_id = "789".to_string();
            assert_judging_clause(&contract_of(&private), "private");

            // ④ 群被禁言：这一轮最容易只想在心里把账算完就完事，契约同样点名。
            record_mute(123456, now_ms() as i64 + 600_000);
            assert_judging_clause(&contract_of(&sample_msg()), "muted group");
            clear_mute(123456);

            // 这一段只进 notes：history 里的 display 不许带上它或那句原话。
            for msg in [&sample_msg(), &private] {
                let display = display_of(msg);
                assert!(
                    !display.contains("五套满改")
                        && !display.contains("费装备")
                        && !display.contains("turn contract"),
                    "the judging clause must stay out of history: {display}"
                );
            }
        });
    }

    // 又一轮同一个坑，形状却是**拿别人报的数调侃他一句**：有人刚说自己亏了多少、花了
    // 多少、砸了多少钱，回头又嘴硬说还行，模型接了一句「亏这么多还能说还行，看来家底厚」，
    // 写成裸正文就收尾了——`qq_send` 一次都没调，整轮按 no_tool_call 丢掉。这句话读起来像
    // 心里乐一句、像随口嘀咕（拿他报的那个数拆他一句台、顺口损他一下），模型于是把它归档成
    // 旁白或自我吐槽，从不觉得那是接给群里（或私聊对面）那个人的话。判据块已经点名了推演/
    // 算账、支招、核对别人的数、玩笑、自我更正、交代查证、猜一个数、评论这场对话本身、给
    // 别人的做法下判断，却没提过调侃这一种。所以判据块里再补一句：拿别人报的数调侃他一句
    // 也一样，只能出现在 qq_send 的 message 里；调侃、打趣、损一句都不是旁白。它补在「给别人
    // 的做法下判断」之后、「认输…」之前，仍排在第一个枚举例子（"只接一句"）之前。
    #[test]
    fn turn_contract_note_counts_needling_someone_about_their_number_as_speaking() {
        with_isolated_fixtures(|root| {
            let data_dir = root.join("data");
            let contract_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                let notes = env["notes"].as_str().unwrap_or_default().to_string();
                notes
                    .rsplit_once("[turn contract: ")
                    .map(|(_, tail)| tail.to_string())
                    .unwrap_or_else(|| panic!("the turn contract must be the last note: {notes}"))
            };
            let display_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                env["display"].as_str().unwrap_or_default().to_string()
            };
            let assert_needling_clause = |contract: &str, case: &str| {
                for required in [
                    "拿别人报的数调侃他一句",
                    "亏这么多还能说还行",
                    "家底厚",
                    "qq_send",
                    "旁白",
                ] {
                    assert!(
                        contract.contains(required),
                        "{case}: the needling clause must name {required:?}: {contract}"
                    );
                }
                // 钉在判据块里：排在「给别人的做法下判断」（"五套满改"）之后、「认输…」与
                // 第一个枚举例子（"只接一句"）之前，否则它读起来就是又一类可以漏掉的例子。
                let judging = contract.find("五套满改").unwrap_or_else(|| {
                    panic!("{case}: the judging clause must stay: {contract}")
                });
                let needling = contract.find("拿别人报的数调侃他一句").unwrap_or_else(|| {
                    panic!("{case}: the needling clause must be present: {contract}")
                });
                let asking = contract.find("认输").unwrap_or_else(|| {
                    panic!("{case}: the asking clause must stay: {contract}")
                });
                let example = contract.find("只接一句").unwrap_or_else(|| {
                    panic!("{case}: the one-line example must stay: {contract}")
                });
                assert!(
                    judging < needling && needling < asking && needling < example,
                    "{case}: the needling clause must sit after the judging clause and before the asking clause and the enumeration: {contract}"
                );
                assert!(
                    !contract.contains('\n') && !contract.contains('\r'),
                    "{case}: the contract must stay a single line: {contract}"
                );
                assert!(
                    !contract.contains('['),
                    "{case}: nothing may follow the contract: {contract}"
                );
            };

            // ① 群默认（关闭）：拿人家报的数损他一句也是发言，只是这一轮不许发。
            assert_needling_clause(&contract_of(&sample_msg()), "disabled group");

            // ② 群允许发言：那句调侃写完就停就是一次死轮。
            handle_qq_set_reply_policy(&set_enabled(
                "qq_set_reply_policy",
                &data_dir,
                Some("123456"),
                true,
            ))
            .expect("enable the group");
            assert_needling_clause(&contract_of(&sample_msg()), "enabled group");

            // ③ 私聊：没有群开关，那句调侃一样会被 runtime 丢掉。
            let mut private = sample_msg();
            private.message_type = "private".to_string();
            private.sender_id = "789".to_string();
            assert_needling_clause(&contract_of(&private), "private");

            // ④ 群被禁言：这一轮最容易只想乐一句就完事，契约同样点名。
            record_mute(123456, now_ms() as i64 + 600_000);
            assert_needling_clause(&contract_of(&sample_msg()), "muted group");
            clear_mute(123456);

            // 这一段只进 notes：history 里的 display 不许带上它或那句原话。
            for msg in [&sample_msg(), &private] {
                let display = display_of(msg);
                assert!(
                    !display.contains("拿别人报的数调侃他一句")
                        && !display.contains("亏这么多还能说还行")
                        && !display.contains("turn contract"),
                    "the needling clause must stay out of history: {display}"
                );
            }
        });
    }

    // 还是同一个坑，形状却是**吐槽一件东西本身**（价钱、性价比、黑心价）：群里有人晒了个
    // 东西、报了个价（「一美元速食卖五十刀」），模型回了一句「一美元速食卖五十刀，这包装费
    // 收得挺狠」，写成裸正文就收尾了——`qq_send` 一次都没调，整轮按 no_tool_call 丢掉。
    // 这句话吐槽的是**那件东西的价钱**，不是谁说的话，所以读起来像自己心里嘀咕一句、像看
    // 了乐一句，模型于是把它归档成旁白，从不觉得那也是一句要说出去的话。可它只要能被读出来，
    // 就是接给群里（或私聊对面）所有人的。判据块已经点名了推演/算账、支招、核对别人的数、
    // 玩笑、自我更正、交代查证、猜一个数、评论这场对话本身、给别人的做法下判断、拿别人报的
    // 数调侃他一句，却没提过吐槽东西本身这一种。所以判据块里再补一句：吐槽一件东西本身也
    // 一样，只能出现在 qq_send 的 message 里；吐槽东西、吐槽价钱不是旁白。它补在「拿别人报
    // 的数调侃他一句」之后、「认输…」之前，仍排在第一个枚举例子（"只接一句"）之前。
    #[test]
    fn turn_contract_note_counts_quipping_about_a_things_price_as_speaking() {
        with_isolated_fixtures(|root| {
            let data_dir = root.join("data");
            let contract_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                let notes = env["notes"].as_str().unwrap_or_default().to_string();
                notes
                    .rsplit_once("[turn contract: ")
                    .map(|(_, tail)| tail.to_string())
                    .unwrap_or_else(|| panic!("the turn contract must be the last note: {notes}"))
            };
            let display_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                env["display"].as_str().unwrap_or_default().to_string()
            };
            let assert_quipping_clause = |contract: &str, case: &str| {
                for required in [
                    "吐槽一件东西本身",
                    "一美元速食卖五十刀",
                    "这包装费收得挺狠",
                    "qq_send",
                    "心里嘀咕",
                ] {
                    assert!(
                        contract.contains(required),
                        "{case}: the quipping clause must name {required:?}: {contract}"
                    );
                }
                // 钉在判据块里：排在「拿别人报的数调侃他一句」之后、「认输…」与第一个枚举
                // 例子（"只接一句"）之前，否则它读起来就是又一类可以漏掉的例子。
                let needling = contract.find("拿别人报的数调侃他一句").unwrap_or_else(|| {
                    panic!("{case}: the needling clause must stay: {contract}")
                });
                let quipping = contract.find("吐槽一件东西本身").unwrap_or_else(|| {
                    panic!("{case}: the quipping clause must be present: {contract}")
                });
                let asking = contract.find("认输").unwrap_or_else(|| {
                    panic!("{case}: the asking clause must stay: {contract}")
                });
                let example = contract.find("只接一句").unwrap_or_else(|| {
                    panic!("{case}: the one-line example must stay: {contract}")
                });
                assert!(
                    needling < quipping && quipping < asking && quipping < example,
                    "{case}: the quipping clause must sit after the needling clause and before the asking clause and the enumeration: {contract}"
                );
                assert!(
                    !contract.contains('\n') && !contract.contains('\r'),
                    "{case}: the contract must stay a single line: {contract}"
                );
                assert!(
                    !contract.contains('['),
                    "{case}: nothing may follow the contract: {contract}"
                );
            };

            // ① 群默认（关闭）：吐槽一件东西的价钱也是发言，只是这一轮不许发。
            assert_quipping_clause(&contract_of(&sample_msg()), "disabled group");

            // ② 群允许发言：那句吐槽写完就停就是一次死轮。
            handle_qq_set_reply_policy(&set_enabled(
                "qq_set_reply_policy",
                &data_dir,
                Some("123456"),
                true,
            ))
            .expect("enable the group");
            assert_quipping_clause(&contract_of(&sample_msg()), "enabled group");

            // ③ 私聊：没有群开关，那句吐槽一样会被 runtime 丢掉。
            let mut private = sample_msg();
            private.message_type = "private".to_string();
            private.sender_id = "789".to_string();
            assert_quipping_clause(&contract_of(&private), "private");

            // ④ 群被禁言：这一轮最容易只想心里嘀咕一句就完事，契约同样点名。
            record_mute(123456, now_ms() as i64 + 600_000);
            assert_quipping_clause(&contract_of(&sample_msg()), "muted group");
            clear_mute(123456);

            // 这一段只进 notes：history 里的 display 不许带上它或那句原话。
            for msg in [&sample_msg(), &private] {
                let display = display_of(msg);
                assert!(
                    !display.contains("吐槽一件东西本身")
                        && !display.contains("一美元速食卖五十刀")
                        && !display.contains("turn contract"),
                    "the quipping clause must stay out of history: {display}"
                );
            }
        });
    }

    // 线上第 264 轮：有人叫了它一声，模型回了「在呢，说吧」，写成裸正文就收尾了——`qq_send`
    // 一次都没调，整轮被判 no_tool_call 丢掉。它和旁白同源、方向却相反：契约把「我在」列进
    // 「不打算出声时不许写的旁白」清单，却从没说过「应答那一声本身就是要发出去的一句话」，
    // 模型于是把「在呢，说吧」当成握手/自我状态说明写成了正文。所以契约要单独点名：被人叫到
    // （在吗 / @你 / 点你的名），回的那句「在呢」「说吧」也是发言，只能出现在 qq_send 的
    // message 里；只有不打算出声时才不许写「我在」这类自我状态说明。
    #[test]
    fn turn_contract_note_counts_answering_a_summons_as_speaking() {
        with_isolated_fixtures(|root| {
            let data_dir = root.join("data");
            let contract_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                let notes = env["notes"].as_str().unwrap_or_default().to_string();
                notes
                    .rsplit_once("[turn contract: ")
                    .map(|(_, tail)| tail.to_string())
                    .unwrap_or_else(|| panic!("the turn contract must be the last note: {notes}"))
            };
            let display_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                env["display"].as_str().unwrap_or_default().to_string()
            };
            let assert_summons_clause = |contract: &str, case: &str| {
                for required in ["应答", "在吗", "在呢", "说吧", "qq_send", "suspend"] {
                    assert!(
                        contract.contains(required),
                        "{case}: the summons clause must name {required:?}: {contract}"
                    );
                }
                // 钉在**生成时刻**那段判据里：排在第一个枚举例子（"只接一句"）之前，否则它
                // 读起来就是又一类可以漏掉的例子；同时排在头锚规则之后。
                let clause = contract.find("应答").unwrap_or_else(|| {
                    panic!("{case}: the summons clause must be present: {contract}")
                });
                let head = contract.find("第一个输出必须是工具调用").unwrap_or_else(|| {
                    panic!("{case}: the head-of-turn rule must stay: {contract}")
                });
                let example = contract.find("只接一句").unwrap_or_else(|| {
                    panic!("{case}: the one-line example must stay: {contract}")
                });
                assert!(
                    head < clause && clause < example,
                    "{case}: the summons clause must sit between the head anchor and the enumeration: {contract}"
                );
                assert!(
                    !contract.contains('\n') && !contract.contains('\r'),
                    "{case}: the contract must stay a single line: {contract}"
                );
                assert!(
                    !contract.contains('['),
                    "{case}: nothing may follow the contract: {contract}"
                );
            };

            // ① 群默认（关闭）：被叫到也不许发言，应答同样只能走 suspend。
            assert_summons_clause(&contract_of(&sample_msg()), "disabled group");

            // ② 群允许发言：第 264 轮就是这一种——回一句"在呢，说吧"就停了。
            handle_qq_set_reply_policy(&set_enabled(
                "qq_set_reply_policy",
                &data_dir,
                Some("123456"),
                true,
            ))
            .expect("enable the group");
            assert_summons_clause(&contract_of(&sample_msg()), "enabled group");

            // ③ 私聊：没有群开关，被叫到的一声"在呢"一样会被 runtime 丢掉。
            let mut private = sample_msg();
            private.message_type = "private".to_string();
            private.sender_id = "789".to_string();
            assert_summons_clause(&contract_of(&private), "private");

            // ④ 群被禁言：最想回一声"在"的一轮，契约同样点名。
            record_mute(123456, now_ms() as i64 + 600_000);
            assert_summons_clause(&contract_of(&sample_msg()), "muted group");
            clear_mute(123456);

            // 应答那条只进 notes：history 里的 display 不许带上它或那句原话。
            for msg in [&sample_msg(), &private] {
                let display = display_of(msg);
                assert!(
                    !display.contains("在呢")
                        && !display.contains("应答")
                        && !display.contains("turn contract"),
                    "the summons clause must stay out of history: {display}"
                );
            }
        });
    }

    // 线上 agent-session-1793381492493-1 第 17 轮：群里有人反复要一个根本没有的东西，
    // 催它、甚至骂它，模型回了一句「上面说过了，没这功能，也不会因为被骂就变出来」——把
    // 早就说过的拒绝再重申一遍、再顶他一句骂不骂都一样——写成裸正文就收尾了，`qq_send`
    // 一次都没调，整轮按 no_tool_call 丢掉。这句话读起来像在守底线、像在自言自语地重申
    // 立场，模型于是把它归档成旁白，从不觉得那是给群里（或私聊对面）那个人说的话。判据块
    // 于是补一句：拒绝、被反复催/被骂后的回嘴也一样——拒绝、顶回去、重申立场都不是旁白，
    // 字落了地就照样走 qq_send。它补在「应答也是发言」之后、「名字问题」之前，仍排在第一
    // 个枚举例子（"只接一句"）之前。
    #[test]
    fn turn_contract_note_counts_refusing_a_request_as_speaking() {
        with_isolated_fixtures(|root| {
            let data_dir = root.join("data");
            let contract_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                let notes = env["notes"].as_str().unwrap_or_default().to_string();
                notes
                    .rsplit_once("[turn contract: ")
                    .map(|(_, tail)| tail.to_string())
                    .unwrap_or_else(|| panic!("the turn contract must be the last note: {notes}"))
            };
            let display_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                env["display"].as_str().unwrap_or_default().to_string()
            };
            let assert_refusal_clause = |contract: &str, case: &str| {
                for required in ["拒绝", "上面说过", "没这功能", "被骂", "qq_send", "旁白"] {
                    assert!(
                        contract.contains(required),
                        "{case}: the refusal clause must name {required:?}: {contract}"
                    );
                }
                // 钉在判据块里：排在「应答也是发言」之后、「名字问题」与第一个枚举例子
                // （"只接一句"）之前，否则它读起来就是又一类可以漏掉的例子。
                let summons = contract.find("应答也是发言").unwrap_or_else(|| {
                    panic!("{case}: the summons clause must stay: {contract}")
                });
                let refusal = contract.find("拒绝、被反复催").unwrap_or_else(|| {
                    panic!("{case}: the refusal clause must be present: {contract}")
                });
                let name = contract.find("名字问题").unwrap_or_else(|| {
                    panic!("{case}: the name-question clause must stay: {contract}")
                });
                let example = contract.find("只接一句").unwrap_or_else(|| {
                    panic!("{case}: the one-line example must stay: {contract}")
                });
                assert!(
                    summons < refusal && refusal < name && refusal < example,
                    "{case}: the refusal clause must sit after the summons clause and before the name question and the enumeration: {contract}"
                );
                assert!(
                    !contract.contains('\n') && !contract.contains('\r'),
                    "{case}: the contract must stay a single line: {contract}"
                );
                assert!(
                    !contract.contains('['),
                    "{case}: nothing may follow the contract: {contract}"
                );
            };

            // ① 群默认（关闭）：被催、被骂也只能 suspend，那句拒绝同样不许写进正文。
            assert_refusal_clause(&contract_of(&sample_msg()), "disabled group");

            // ② 群允许发言：第 17 轮就是这一种——重申一句拒绝就停了。
            handle_qq_set_reply_policy(&set_enabled(
                "qq_set_reply_policy",
                &data_dir,
                Some("123456"),
                true,
            ))
            .expect("enable the group");
            assert_refusal_clause(&contract_of(&sample_msg()), "enabled group");

            // ③ 私聊：没有群开关，那句「没这功能」一样会被 runtime 丢掉。
            let mut private = sample_msg();
            private.message_type = "private".to_string();
            private.sender_id = "789".to_string();
            assert_refusal_clause(&contract_of(&private), "private");

            // ④ 群被禁言：被反复催的那一轮最容易只想重申一次就完事，契约同样点名。
            record_mute(123456, now_ms() as i64 + 600_000);
            assert_refusal_clause(&contract_of(&sample_msg()), "muted group");
            clear_mute(123456);

            // 这一段只进 notes：history 里的 display 不许带上它或那句原话。
            for msg in [&sample_msg(), &private] {
                let display = display_of(msg);
                assert!(
                    !display.contains("上面说过")
                        && !display.contains("没这功能")
                        && !display.contains("turn contract"),
                    "the refusal clause must stay out of history: {display}"
                );
            }
        });
    }

    // 线上第 13 轮：有人问「嘉豪是谁」，模型回了一句「嘉豪是谁，没听说过」，写成裸正文收尾——
    // `qq_send` 一次都没调，整轮按 no_tool_call 丢掉。这不是又一种味道，而是**回答这类问题时
    // 手里根本没有出处**：`qq_get_group_members` 早就 agent-accessible（target 就是那个
    // `group:<id>`），契约却从不提它，模型只能凭印象答，答完把答案写成正文。所以契约点名
    // 这条路：先翻群名片再答，答案（连同「没听说过」）只能落在 qq_send 的 message 里。
    #[test]
    fn turn_contract_note_looks_up_a_name_before_saying_never_heard_of_it() {
        with_isolated_fixtures(|root| {
            let data_dir = root.join("data");
            let contract_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                let notes = env["notes"].as_str().unwrap_or_default().to_string();
                notes
                    .rsplit_once("[turn contract: ")
                    .map(|(_, tail)| tail.to_string())
                    .unwrap_or_else(|| panic!("the turn contract must be the last note: {notes}"))
            };
            let display_of = |msg: &IncomingMessage| -> String {
                let env: Value = serde_json::from_str(&build_envelope(msg)).expect("env");
                env["display"].as_str().unwrap_or_default().to_string()
            };
            let assert_name_clause = |contract: &str, case: &str| {
                for required in [
                    "是谁",
                    "嘉豪是谁",
                    "qq_get_group_members",
                    "没听说过",
                    "qq_send",
                    "suspend",
                ] {
                    assert!(
                        contract.contains(required),
                        "{case}: the name-question clause must name {required:?}: {contract}"
                    );
                }
                // 先查再答：翻名单的调用必须排在第一处「没听说过」之前，两者又都排在第一个
                // 枚举例子（"只接一句"）之前，否则它读起来就是又一类可以漏掉的例子。
                let lookup = contract.find("qq_get_group_members").unwrap_or_else(|| {
                    panic!("{case}: the member lookup must be present: {contract}")
                });
                let answer = contract.find("没听说过").unwrap_or_else(|| {
                    panic!("{case}: the never-heard-of wording must be present: {contract}")
                });
                let example = contract.find("只接一句").unwrap_or_else(|| {
                    panic!("{case}: the one-line example must stay: {contract}")
                });
                assert!(
                    lookup < answer && answer < example,
                    "{case}: the lookup must come before the answer and the enumeration: {contract}"
                );
                assert!(
                    !contract.contains('\n') && !contract.contains('\r'),
                    "{case}: the contract must stay a single line: {contract}"
                );
                assert!(
                    !contract.contains('['),
                    "{case}: nothing may follow the contract: {contract}"
                );
            };

            // ① 群默认（关闭）：查名字也仍然是发言，这一轮只能以 suspend 收尾。
            assert_name_clause(&contract_of(&sample_msg()), "disabled group");

            // ② 群允许发言：第 13 轮就是这一种——查完名单再用 qq_send 把答案说出来。
            handle_qq_set_reply_policy(&set_enabled(
                "qq_set_reply_policy",
                &data_dir,
                Some("123456"),
                true,
            ))
            .expect("enable the group");
            assert_name_clause(&contract_of(&sample_msg()), "enabled group");

            // ③ 私聊：没有名单可翻，答案是直接说「不知道」，同样只能落在 message 里。
            let mut private = sample_msg();
            private.message_type = "private".to_string();
            private.sender_id = "789".to_string();
            assert_name_clause(&contract_of(&private), "private");

            // ④ 群被禁言：这一轮照样得先把答案写进 qq_send，再被闸门拦下。
            record_mute(123456, now_ms() as i64 + 600_000);
            assert_name_clause(&contract_of(&sample_msg()), "muted group");
            clear_mute(123456);

            // 名单与契约只进 notes：history 里的 display 一个字都不许多。
            for msg in [&sample_msg(), &private] {
                let display = display_of(msg);
                assert!(
                    !display.contains("qq_get_group_members")
                        && !display.contains("turn contract"),
                    "the name-question clause must stay out of history: {display}"
                );
            }
        });
    }

    // "这条几点发的 / 现在几点" 是事实题：消息头里的时间只说**那条消息**何时发出，
    // 从来没有"现在几点"。线上第 68 轮模型只能猜（"现在系统时间差不多北京时间11点"），
    // 猜完不调工具、只写一句正文，整轮被判 no_tool_call 丢掉。所以 notes 里带
    // `[now: …]`（本地时间），并且契约点名这一类事实回答也必须走 qq_send 的 message。
    #[test]
    fn envelope_notes_carry_the_current_time_for_factual_answers() {
        with_isolated_fixtures(|_root| {
            let notes_of = |msg: &IncomingMessage| {
                let env: Value = serde_json::from_str(&build_envelope(msg)).unwrap_or(Value::Null);
                env.get("notes")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            };
            let display_of = |msg: &IncomingMessage| {
                let env: Value = serde_json::from_str(&build_envelope(msg)).unwrap_or(Value::Null);
                env.get("display")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            };
            // `now` 是**调用那一刻**的本地墙钟时间，只精确到分钟：前后各取一次就够。
            let carries_now = |notes: &str| {
                let before = format!("[now: {}]", format_sent_at(now_ms() as i64));
                let after = format!("[now: {}]", format_sent_at(now_ms() as i64));
                notes.contains(&before) || notes.contains(&after)
            };
            let contract_of = |notes: &str| {
                notes
                    .rsplit_once("[turn contract: ")
                    .map(|(_, tail)| tail.to_string())
                    .unwrap_or_default()
            };

            // ① 群消息：notes 里的 now 就是这一轮的时间。
            let notes = notes_of(&sample_msg());
            assert!(
                carries_now(&notes),
                "notes must carry the current local time: {notes}"
            );

            // ② 渠道报了发送时间：header 说"那条消息"何时发的，now 说"现在几点"，
            //    两个都在，互不顶替。
            let mut stamped = sample_msg();
            stamped.sent_at_ms = Some(1_793_300_000_000);
            let display = display_of(&stamped);
            assert!(
                display.contains(&format_sent_at(1_793_300_000_000)),
                "the header keeps the message's own send time: {display}"
            );
            let stamped_notes = notes_of(&stamped);
            assert!(carries_now(&stamped_notes), "{stamped_notes}");

            // ③ 契约点名这一类事实回答（几点发的 / 现在几点 / 谁说的 / 消息 id）。
            let contract = contract_of(&stamped_notes);
            assert!(
                !contract.is_empty(),
                "the turn contract is still the last note: {stamped_notes}"
            );
            for phrase in ["这条几点发的", "现在几点", "是谁说的", "消息 id 是多少"] {
                assert!(
                    contract.contains(phrase),
                    "the contract must name the factual-answer class ({phrase}): {contract}"
                );
            }

            // ④ 私聊同样处理：没有群开关，但事实题不会因此消失。
            let mut private = sample_msg();
            private.message_type = "private".to_string();
            private.sender_id = "789".to_string();
            let private_notes = notes_of(&private);
            assert!(carries_now(&private_notes), "private: {private_notes}");
            assert!(
                contract_of(&private_notes).contains("这条几点发的"),
                "private must get the same contract: {private_notes}"
            );

            // ⑤ now 与契约都只进 notes：history 里的 display 一个字都不许多。
            for msg in [&sample_msg(), &private, &stamped] {
                let display = display_of(msg);
                assert!(!display.contains("[now:"), "{display}");
                assert!(!display.contains("turn contract"), "{display}");
                assert!(!display.contains("这条几点发的"), "{display}");
            }
        });
    }

    // 契约必须自带**可照抄**的调用形状：长会话里卡片离生成点几百轮远，模型
    // 记不住 `qq_send` 的参数名，就把想说的话写成正文交上去，整轮被丢成
    // no_tool_call（失败样例在第 338 轮）。所以只要 notes 还在，形状就必须在。
    #[test]
    fn turn_contract_note_is_copyable() {
        with_isolated_fixtures(|_root| {
            let env: Value = serde_json::from_str(&build_envelope(&sample_msg())).expect("env");
            let notes = env["notes"].as_str().unwrap_or_default().to_string();
            for required in [
                "\"node_id\":\"qq_send\"",
                "\"target\"",
                "\"message\"",
                "\"node_id\":\"suspend\"",
                "不会转发",
            ] {
                assert!(
                    notes.contains(required),
                    "the contract must be copyable ({required}): {notes}"
                );
            }
            // 契约仍是 notes 的**最后一段**：尾巴里不能再出现别的 note 标记，
            // 否则它会被挤到中间，模型更容易只读到前半句。
            assert!(notes.starts_with("[reply policy: "), "{notes}");
            let contract = notes
                .rsplit_once("[turn contract: ")
                .map(|(_, tail)| tail)
                .unwrap_or_default();
            assert!(!contract.is_empty(), "the turn contract must be the last note: {notes}");
            let has_marker = contract.contains('[');
            assert!(!has_marker, "nothing may follow the contract: {contract}");
            // 契约只进 notes，绝不进 history 里的 display。
            let display = display_of(&build_envelope(&sample_msg()));
            assert!(
                !display.contains("turn contract") && !display.contains("只写正文"),
                "the contract must stay out of history: {display}"
            );
        });
    }

    // 契约里的 target 必须是**字面量**（`group:<gid>` / `private:<uid>`），
    // 不能是 `<上面的 reply target>` 这类占位符：模型照抄占位符去调 qq_send，
    // 只会换回 `expected 'group:<id>' or 'private:<id>'`，白烧一轮；而发送失败
    // 正是把它推回裸正文、整轮被判 `no_tool_call` 的那条路。
    #[test]
    fn turn_contract_note_has_a_literal_reply_target() {
        with_isolated_fixtures(|_root| {
            // 直接读 notes 里契约段的 target 值（不硬编码），好和 envelope 的
            // `reply_target` 逐字对比。
            let contract_target = |notes: &str| -> String {
                let contract = notes
                    .rsplit_once("[turn contract: ")
                    .map(|(_, tail)| tail)
                    .unwrap_or_default();
                let (_, after_key) = contract.split_once("\"target\":\"").unwrap_or_else(|| {
                    panic!("the turn contract must carry a target field: {contract}")
                });
                after_key
                    .split_once('"')
                    .map(|(target, _)| target.to_string())
                    .unwrap_or_else(|| panic!("the target value must be quoted: {contract}"))
            };

            // ① 群消息：契约里的 target 就是这个群的字面量。
            let env: Value = serde_json::from_str(&build_envelope(&sample_msg())).expect("env");
            let notes = env["notes"].as_str().unwrap_or_default().to_string();
            let reply_target = env["reply_target"]
                .as_str()
                .expect("reply_target must be a string")
                .to_string();
            assert_eq!(reply_target, "group:123456");
            assert!(
                notes.contains("\"target\":\"group:123456\""),
                "the turn contract must carry the literal target: {notes}"
            );
            assert_eq!(
                contract_target(&notes),
                reply_target,
                "the contract target and reply_target must be the same string: {notes}"
            );
            assert!(
                !notes.contains("上面的 reply target"),
                "a placeholder target costs a failed qq_send round trip: {notes}"
            );

            // ② 私聊：同一个规律，字面量换成 `private:<uid>`。
            let mut private = sample_msg();
            private.message_type = "private".to_string();
            private.sender_id = "789".to_string();
            let env: Value =
                serde_json::from_str(&build_envelope(&private)).expect("private env");
            let notes = env["notes"].as_str().unwrap_or_default().to_string();
            let reply_target = env["reply_target"]
                .as_str()
                .expect("reply_target must be a string")
                .to_string();
            assert_eq!(reply_target, "private:789");
            assert!(
                notes.contains("\"target\":\"private:789\""),
                "the turn contract must carry the literal private target: {notes}"
            );
            assert_eq!(
                contract_target(&notes),
                reply_target,
                "the contract target and reply_target must be the same string: {notes}"
            );
            assert!(
                !notes.contains("上面的 reply target"),
                "a placeholder target costs a failed qq_send round trip: {notes}"
            );
        });
    }

    // 坏 JSON / 空白 → 回落（策略与记忆都不许把 envelope 弄挂）。
    #[test]
    fn malformed_files_fall_back_to_defaults() {
        let dir = temp_dir();
        std::fs::write(dir.join("qq_reply_policies.json"), b"{not json").expect("bad policies");
        std::fs::write(dir.join("qq_group_memory.json"), b"{also bad").expect("bad memory");
        let dir_s = dir.to_str().unwrap_or_default();
        let (enabled, text, source) = effective_policy(Some(dir_s), Some("1"));
        assert!(!enabled);
        assert_eq!(text, POLICY_TEXT_DISABLED);
        assert_eq!(source, "builtin");
        assert!(group_memory(Some(dir_s), Some("1")).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // I/O 故障注入：数据目录父路径是普通文件 → create_dir_all 失败臂。
    #[test]
    fn set_reports_data_dir_creation_failure() {
        let dir = temp_dir();
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, b"not a directory").expect("write blocker file");
        let unreachable = blocker.join("sub");
        let err = handle_qq_set_reply_policy(&set_enabled(
            "qq_set_reply_policy",
            &unreachable,
            None,
            false,
        ))
        .expect_err("create_dir_all under a regular file must fail");
        let is_create_error = err.starts_with("create data dir:");
        assert!(is_create_error, "err: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // I/O 故障注入：目标位置被目录占住 → fs::write 失败臂。
    #[test]
    fn set_reports_write_failure() {
        let dir = temp_dir();
        std::fs::create_dir_all(dir.join("qq_reply_policies.json")).expect("occupy target path");
        let err =
            handle_qq_set_reply_policy(&set_enabled("qq_set_reply_policy", &dir, None, false))
                .expect_err("writing over a directory must fail");
        let is_write_error = err.starts_with("write reply policies:");
        assert!(is_write_error, "err: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 记忆写失败臂（同名目录占位）。
    #[test]
    fn memory_reports_write_failure() {
        let dir = temp_dir();
        std::fs::create_dir_all(dir.join("qq_group_memory.json")).expect("occupy target path");
        let err = handle_qq_set_group_memory(&set_memory("qq_set_group_memory", &dir, "1", "x"))
            .expect_err("writing over a directory must fail");
        let is_write_error = err.starts_with("write memory:");
        assert!(is_write_error, "err: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // dispatch 里四个节点都要能路由到（回归：新增节点别忘接线）。
    #[test]
    fn handle_dispatches_policy_and_memory_nodes() {
        let dir = temp_dir();
        let dir_s = dir.to_str().unwrap_or_default();
        for (node, extra) in [
            ("qq_get_reply_policy", json!({})),
            ("qq_set_reply_policy", json!({"mode": "quiet"})),
            ("qq_get_group_memory", json!({"group": "1"})),
            ("qq_set_group_memory", json!({"group": "1", "memory": "m"})),
        ] {
            let mut value = json!({"node_id": node, "data_dir": dir_s});
            if let Value::Object(map) = extra {
                for (k, v) in map {
                    value[k] = v;
                }
            }
            let req: NodeRequest = serde_json::from_value(value).expect("req");
            let resp = handle(&req).unwrap_or_else(|e| panic!("node {node} failed: {e}"));
            assert!(resp.ok, "node {node}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ═══════════════════════════════════════════════════════════════════════
// WS-4 (B)：群主 / 管理员查询 —— 纯函数聚合 + 真回退路径（本地 OneBot stub）。
// ═══════════════════════════════════════════════════════════════════════
#[cfg(test)]
mod role_tests {
    use super::test_support::with_isolated_fixtures;
    use super::*;

    fn req(value: Value) -> NodeRequest {
        serde_json::from_value(value).expect("well-formed NodeRequest")
    }

    fn roles_req(onebot_url: &str, target: &str) -> NodeRequest {
        req(json!({
            "node_id": "qq_get_group_roles",
            "target": target,
            "payload": {"onebot_url": onebot_url}
        }))
    }

    /// 极简 OneBot HTTP stub：按 group_id / endpoint 回假数据，回满
    /// `requests` 次后线程退出。仅监听 127.0.0.1，不碰真网。
    fn spawn_fake_onebot(requests: usize) -> String {
        let server = tiny_http::Server::http("127.0.0.1:0").expect("bind fake OneBot server");
        let port = server
            .server_addr()
            .to_ip()
            .expect("fake server must listen on an IP socket")
            .port();
        thread::spawn(move || {
            // `incoming_requests()` yields only successful reads, so the loop
            // needs no error arm of its own.
            for mut request in server.incoming_requests().take(requests) {
                let mut body = String::new();
                let _ = request.as_reader().read_to_string(&mut body);
                let params: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                let gid = params.get("group_id").and_then(Value::as_i64).unwrap_or(0);
                let reply = fake_onebot_reply(request.url(), gid);
                let header =
                    tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
                        .expect("static header is valid");
                let response =
                    tiny_http::Response::from_string(reply.to_string()).with_header(header);
                let _ = request.respond(response);
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    fn fake_onebot_reply(url: &str, gid: i64) -> Value {
        if url.ends_with("/get_group_member_list") {
            match gid {
                // 后端带 role：owner/admin 都在成员列表里。
                100 => json!({"status":"ok","retcode":0,"data":[
                    {"user_id":1751557948,"nickname":"群主","card":"群主","role":"owner"},
                    {"user_id":2001,"nickname":"AdminA","card":"","role":"admin"},
                    {"user_id":2002,"nickname":"AdminB","role":"admin"},
                    {"user_id":3001,"nickname":"Member","role":"member"}
                ]}),
                // 后端不带 role：owner 只能从 get_group_info_ex 拿。
                200 => json!({"status":"ok","retcode":0,"data":[
                    {"user_id":2001,"nickname":"AdminA","role":"admin"},
                    {"user_id":3001,"nickname":"Member","role":"member"}
                ]}),
                _ => json!({"status":"ok","retcode":0,"data":[
                    {"user_id":3001,"nickname":"Member","role":"member"}
                ]}),
            }
        } else if gid == 200 {
            json!({"status":"ok","retcode":0,
                "data":{"extInfo":{"groupOwnerId":{"memberUin":1751557948}}}})
        } else {
            // 300: get_group_info_ex 也没有 extInfo → owner 保持 null。
            json!({"status":"ok","retcode":0,"data":{}})
        }
    }

    // 纯函数：1 owner + 2 admin + n member。
    #[test]
    fn summarize_group_roles_aggregates_owner_admins_and_count() {
        let members = json!({"status":"ok","retcode":0,"data":[
            {"user_id":1751557948,"nickname":"群主","card":"群主","role":"owner"},
            {"user_id":2001,"nickname":"AdminA","card":"","role":"admin"},
            {"user_id":2002,"nickname":"AdminB","role":"admin"},
            {"user_id":3001,"nickname":"Member","card":"","role":"member"},
            {"user_id":3002,"nickname":"Member2","role":"member"}
        ]});
        let v = summarize_group_roles(&members);
        assert_eq!(v["owner"]["user_id"], 1751557948);
        assert_eq!(v["owner"]["nickname"], "群主");
        assert_eq!(v["owner"]["card"], "群主");
        let admins = v["admins"].as_array().expect("admins must be an array");
        assert_eq!(admins.len(), 2);
        assert_eq!(admins[0]["user_id"], 2001);
        assert_eq!(admins[1]["user_id"], 2002);
        assert_eq!(v["member_count"], 5);
        assert_eq!(v["source"], "member_list");
    }

    // owner 缺失 → owner 为 null（交给回退路径）；缺 role / 缺 nickname /
    // 缺 user_id 的元素都要容错；裸数组输入也要接受。
    #[test]
    fn summarize_group_roles_tolerates_missing_fields() {
        let members = json!([
            {"user_id":2001,"nickname":"AdminA","role":"admin"},
            {"user_id":2002,"role":"admin"},
            {"nickname":"no user id","role":"admin"},
            {"user_id":3001,"nickname":"Member"}
        ]);
        let v = summarize_group_roles(&members);
        assert!(v["owner"].is_null());
        let admins = v["admins"].as_array().expect("admins must be an array");
        assert_eq!(admins.len(), 2);
        assert!(admins[1]["nickname"].is_null());
        assert!(admins[1]["card"].is_null());
        assert_eq!(v["member_count"], 4);
    }

    // 空数组 / 非数组响应都不能炸。
    #[test]
    fn summarize_group_roles_handles_empty_and_non_array() {
        let empty = summarize_group_roles(&json!({"status":"ok","data":[]}));
        assert!(empty["owner"].is_null());
        assert_eq!(empty["admins"].as_array().map(Vec::len), Some(0));
        assert_eq!(empty["member_count"], 0);
        let not_array = summarize_group_roles(&json!({"status":"failed"}));
        assert_eq!(not_array["member_count"], 0);
    }

    // 成员列表带 role → 直接从 member_list 聚合，不发第二枪。
    #[test]
    fn group_roles_reads_owner_and_admins_from_member_list() {
        let url = spawn_fake_onebot(1);
        let resp = handle_qq_get_group_roles(&roles_req(&url, "group:100")).expect("roles");
        let data = resp.data.expect("data");
        assert_eq!(data["source"], "member_list");
        assert_eq!(data["owner"]["user_id"], 1751557948);
        assert_eq!(data["admins"].as_array().map(Vec::len), Some(2));
        assert_eq!(data["member_count"], 4);
    }

    // 成员列表没 owner → 回退 get_group_info_ex（只拿到 uid）；
    // 连 extInfo 都没有 → owner 保持 null，不编造。
    #[test]
    fn group_roles_falls_back_to_group_info_ex() {
        let url = spawn_fake_onebot(4);
        let resp = handle_qq_get_group_roles(&roles_req(&url, "group:200")).expect("roles");
        let data = resp.data.expect("data");
        assert_eq!(data["source"], "group_info_ex");
        assert_eq!(data["owner"]["user_id"], 1751557948);
        assert!(data["owner"]["nickname"].is_null());
        assert!(data["owner"]["card"].is_null());
        assert_eq!(data["admins"].as_array().map(Vec::len), Some(0));
        assert!(data["member_count"].is_null());

        let no_ext = handle_qq_get_group_roles(&roles_req(&url, "group:300")).expect("roles");
        let data = no_ext.data.expect("data");
        assert_eq!(data["source"], "group_info_ex");
        assert!(data["owner"].is_null());
    }

    // WS-4 只给 qq_get_group_members 加了 agent_accessible 标记：输出必须仍是
    // 原始 OneBot 响应，逐字节行为不变。
    #[test]
    fn group_members_output_stays_raw_onebot_response() {
        let url = spawn_fake_onebot(1);
        let r = req(json!({
            "node_id": "qq_get_group_members",
            "target": "group:100",
            "payload": {"onebot_url": url}
        }));
        let resp = handle_qq_get_group_members(&r).expect("members");
        let data = resp.data.expect("data");
        assert_eq!(data["status"], "ok");
        let members = data["data"].as_array().expect("raw member array");
        assert_eq!(members.len(), 4);
        assert_eq!(members[0]["role"], "owner");
        assert_eq!(members[0]["user_id"], 1751557948);
    }

    // qq_get_group_roles 必须进 handle() 分发（kernel 只经 handle() 调插件）。
    #[test]
    fn handle_dispatches_group_roles() {
        let url = spawn_fake_onebot(1);
        let resp = handle(&roles_req(&url, "group:100")).expect("roles through handle");
        assert_eq!(resp.node_id, "qq_get_group_roles");
        assert_eq!(resp.data.expect("data")["source"], "member_list");
    }

    // target 缺省 / 空白 / private / 非法 id 都拒绝。
    #[test]
    fn group_roles_requires_target_and_group_kind() {
        with_isolated_fixtures(|_root| {
            let absent = req(json!({"node_id":"qq_get_group_roles"}));
            let err = handle_qq_get_group_roles(&absent).expect_err("absent target");
            assert!(err.contains("target is required for qq_get_group_roles"));

            let blank = req(json!({"node_id":"qq_get_group_roles","target":"   "}));
            let err = handle_qq_get_group_roles(&blank).expect_err("blank target");
            assert!(err.contains("target is required for qq_get_group_roles"));

            let private = req(json!({"node_id":"qq_get_group_roles","target":"private:1"}));
            let err = handle_qq_get_group_roles(&private).expect_err("private target");
            assert!(err.contains("target must be group:<id>"));

            let malformed = req(json!({"node_id":"qq_get_group_roles","target":"group:abc"}));
            let err = handle_qq_get_group_roles(&malformed).expect_err("bad group id");
            assert!(err.contains("invalid target id"));
        });
    }

    // payload / STATE / runtime config 三级都没有 URL → 明确报错。
    #[test]
    fn group_roles_without_onebot_url_is_an_error() {
        with_isolated_fixtures(|_root| {
            {
                let mut state = STATE.lock().unwrap_or_else(|p| p.into_inner());
                state.onebot_url = None;
                state.access_token = None;
            }
            let r = req(json!({"node_id":"qq_get_group_roles","target":"group:100"}));
            let err = handle_qq_get_group_roles(&r).expect_err("no url configured");
            assert_eq!(err, "no OneBot URL configured");
        });
    }

    // 传输失败要快速失败（本机无监听端口），不依赖真网。
    #[test]
    fn group_roles_reports_transport_failure() {
        let r = roles_req("http://127.0.0.1:1", "group:100");
        let err = handle_qq_get_group_roles(&r).expect_err("transport failure");
        let is_transport_error = err.contains("HTTP POST");
        assert!(is_transport_error, "err: {err}");
    }
}

// ═══════════════════════════════════════════════════════════════════════
// WS-4 文档表回归：kernel 的 `check_agent_accessible` 只认 docs 里的
// `agent_accessible` 标志（declared_nodes 不参与该判断），所以节点必须同时
// 出现在 docs 且带标志，否则 agent 又被拒成 "not allowed to call ..."。
// ═══════════════════════════════════════════════════════════════════════
#[cfg(test)]
mod mute_tests {
    use super::{
        cache_mute_probe, cached_mute_probe, clear_mute, forget_mute_probe, minutes_until,
        mute_deadline_ms, mute_note, mute_until_for, record_mute, GroupMute, MUTE_PROBE_TTL_MS,
    };

    // `shut_up_timestamp` is in seconds; 0 means "not muted".
    #[test]
    fn deadline_comes_from_the_member_record() {
        let now = 1_700_000_000_000u64;
        assert_eq!(mute_deadline_ms(now, 1_700_000_600), Some(1_700_000_600_000));
        assert_eq!(mute_deadline_ms(now, 0), None);
        assert_eq!(mute_deadline_ms(now, 1_699_999_000), None);
    }

    #[test]
    fn note_reports_minutes_left() {
        let now = 1_000_000u64;
        assert!(mute_note(now as i64 + 90_000, now).contains("约 2 分钟后解禁"));
        assert!(mute_note(now as i64 + 1, now).contains("约 1 分钟后解禁"));
        // Already expired: never report a negative wait.
        assert!(mute_note(now as i64 - 5_000, now).contains("约 0 分钟后解禁"));
    }

    #[test]
    fn minutes_round_up_and_never_go_negative() {
        assert_eq!(minutes_until(1_000_000, 1_000_000), 0);
        assert_eq!(minutes_until(1_060_000, 1_000_000), 1);
        assert_eq!(minutes_until(1_060_001, 1_000_000), 2);
        assert_eq!(minutes_until(999_000, 1_000_000), 0);
    }

    #[test]
    fn table_remembers_expires_and_clears() {
        let group = 987_654_321;
        clear_mute(group);
        assert_eq!(mute_until_for(group), None);
        record_mute(group, 4_000_000_000_000);
        assert_eq!(mute_until_for(group), Some(4_000_000_000_000));
        record_mute(group, 4_000_000_000_001);
        assert_eq!(mute_until_for(group), Some(4_000_000_000_001));
        record_mute(group, 1);
        assert_eq!(mute_until_for(group), None, "expired entries are ignored");
        clear_mute(group);
        assert_eq!(mute_until_for(group), None);
    }

    // The probe cache keeps a fresh answer, drops a stale one, and a new group
    // starts empty. This is the TTL that stops a busy group from probing every
    // single message.
    #[test]
    fn probe_cache_honours_the_ttl_and_is_per_group() {
        let group = 987_654_322;
        let other = 987_654_323;
        forget_mute_probe(group);
        forget_mute_probe(other);
        assert_eq!(cached_mute_probe(group, 10_000), None, "cold cache");

        cache_mute_probe(group, 10_000, GroupMute::NotMuted);
        assert_eq!(cached_mute_probe(group, 10_000), Some(GroupMute::NotMuted));
        assert_eq!(
            cached_mute_probe(group, 10_000 + MUTE_PROBE_TTL_MS - 1),
            Some(GroupMute::NotMuted),
            "within the TTL the cached answer wins"
        );
        assert_eq!(
            cached_mute_probe(group, 10_000 + MUTE_PROBE_TTL_MS),
            None,
            "at the TTL the answer is stale"
        );
        assert_eq!(cached_mute_probe(other, 10_000), None);

        // Overwriting an existing entry does not append a duplicate.
        cache_mute_probe(group, 20_000, GroupMute::Muted(99_000));
        assert_eq!(cached_mute_probe(group, 20_000), Some(GroupMute::Muted(99_000)));
        forget_mute_probe(group);
        assert_eq!(cached_mute_probe(group, 20_000), None);
        forget_mute_probe(other);
    }
}

// ═══════════════════════════════════════════════════════════════════════
// 发送闸门：disabled / muted 必须在 `qq_send` 这一层被拒，且不触网。
// 这里用一个本地 tiny_http 假 OneBot 覆盖三态探测（0 / 未来时间戳 / 探测失败），
// 不连任何真实地址。
// ═══════════════════════════════════════════════════════════════════════
#[cfg(test)]
mod send_gate_tests {
    use super::test_support::{temp_dir, with_isolated_fixtures};
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
    use std::sync::{Arc, Mutex};

    /// What the fake OneBot answers for the probe endpoints.
    #[derive(Clone, Copy)]
    enum ProbeAnswer {
        /// Well-formed login + member record; the timestamp comes from the atom.
        Ok,
        /// Login succeeds but carries no `user_id`.
        NoUser,
        /// Member record succeeds but carries no `shut_up_timestamp`.
        NoTimestamp,
        /// `get_login_info` answers `status: failed`.
        Failed,
    }

    struct FakeOneBot {
        url: String,
        paths: Arc<Mutex<Vec<String>>>,
        shut_up: Arc<AtomicI64>,
        probe: Arc<Mutex<ProbeAnswer>>,
        send_fails: Arc<AtomicBool>,
    }

    impl FakeOneBot {
        fn spawn(shut_up_seconds: i64) -> Self {
            let server = tiny_http::Server::http("127.0.0.1:0").expect("bind fake OneBot");
            let port = server
                .server_addr()
                .to_ip()
                .expect("fake server must listen on an IP socket")
                .port();
            let paths = Arc::new(Mutex::new(Vec::new()));
            let shut_up = Arc::new(AtomicI64::new(shut_up_seconds));
            let probe = Arc::new(Mutex::new(ProbeAnswer::Ok));
            let send_fails = Arc::new(AtomicBool::new(false));
            let (paths2, shut_up2, probe2, send_fails2) = (
                paths.clone(),
                shut_up.clone(),
                probe.clone(),
                send_fails.clone(),
            );
            thread::spawn(move || {
                for request in server.incoming_requests() {
                    paths2
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .push(request.url().to_string());
                    let mode = *probe2.lock().unwrap_or_else(|poison| poison.into_inner());
                    let reply = fake_reply(
                        request.url(),
                        mode,
                        shut_up2.load(Ordering::SeqCst),
                        send_fails2.load(Ordering::SeqCst),
                    );
                    let header =
                        tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
                            .expect("static header is valid");
                    let _ = request.respond(tiny_http::Response::from_string(reply.to_string()).with_header(header));
                }
            });
            Self {
                url: format!("http://127.0.0.1:{port}"),
                paths,
                shut_up,
                probe,
                send_fails,
            }
        }

        fn requests(&self) -> Vec<String> {
            self.paths
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone()
        }

        fn sent(&self) -> bool {
            self.requests()
                .iter()
                .any(|path| path.ends_with("/send_group_msg"))
        }

        fn set_shut_up(&self, seconds: i64) {
            self.shut_up.store(seconds, Ordering::SeqCst);
        }

        fn set_probe(&self, answer: ProbeAnswer) {
            *self.probe.lock().unwrap_or_else(|poison| poison.into_inner()) = answer;
        }

        fn fail_sends(&self) {
            self.send_fails.store(true, Ordering::SeqCst);
        }
    }

    fn fake_reply(
        url: &str,
        probe: ProbeAnswer,
        shut_up: i64,
        send_fails: bool,
    ) -> Value {
        if url.ends_with("/get_login_info") {
            return match probe {
                ProbeAnswer::Failed => {
                    json!({"status":"failed","retcode":1404,"wording":"no login info"})
                }
                ProbeAnswer::NoUser => json!({"status":"ok","retcode":0,"data":{}}),
                _ => json!({"status":"ok","retcode":0,"data":{"user_id":10000}}),
            };
        }
        if url.ends_with("/get_group_member_info") {
            return match probe {
                ProbeAnswer::NoTimestamp => json!({"status":"ok","retcode":0,"data":{}}),
                _ => json!({"status":"ok","retcode":0,"data":{"shut_up_timestamp":shut_up}}),
            };
        }
        if url.ends_with("/send_group_msg") {
            return if send_fails {
                json!({"status":"failed","retcode":100,"wording":"send failed"})
            } else {
                json!({"status":"ok","retcode":0,"data":{"message_id":1}})
            };
        }
        json!({"status":"ok","retcode":0,"data":{}})
    }

    fn set_policy(dir: &std::path::Path, group: i64, enabled: bool) {
        let req: NodeRequest = serde_json::from_value(json!({
            "node_id": "qq_set_reply_policy",
            "data_dir": dir.to_str().unwrap_or_default(),
            "group": group.to_string(),
            "enabled": enabled,
        }))
        .expect("NodeRequest");
        handle_qq_set_reply_policy(&req).expect("policy write");
    }

    fn send_req(dir: &std::path::Path, url: &str, group: i64) -> NodeRequest {
        serde_json::from_value(json!({
            "node_id": "qq_send",
            "data_dir": dir.to_str().unwrap_or_default(),
            "target": format!("group:{group}"),
            "message": "hello",
            "payload": {"onebot_url": url},
        }))
        .expect("NodeRequest")
    }

    fn refusal_error(resp: NodeResponse) -> String {
        assert!(!resp.ok);
        assert_eq!(resp.node_id, "qq_send");
        resp.error.expect("refusal carries an error")
    }

    // disabled：返回 read-only 文案，且连 OneBot 都不连（URL 指向必然拒绝的端口）。
    #[test]
    fn disabled_group_is_refused_before_any_network() {
        let dir = temp_dir();
        let group = 910_000_001;
        set_policy(&dir, group, false);
        let resp = handle_qq_send(&send_req(&dir, "http://127.0.0.1:1", group)).expect("refusal");
        let error = refusal_error(resp);
        assert!(error.starts_with(&format!(
            "read-only channel: reply policy is disabled for group {group}; you can read but must not send"
        )));
        assert!(error.ends_with(STOP_RETRY), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // muted：拒绝文案带 HH:MM 与剩余分钟数，且没有 send_group_msg 请求。
    #[test]
    fn muted_group_is_refused_with_minutes_and_no_send() {
        let dir = temp_dir();
        let group = 910_000_002;
        set_policy(&dir, group, true);
        let now = now_ms();
        let fake = FakeOneBot::spawn((now / 1000 + 600) as i64);
        forget_mute_probe(group);
        let error = refusal_error(handle_qq_send(&send_req(&dir, &fake.url, group)).expect("refusal"));
        assert!(error.starts_with(&format!("muted in group {group} until ")), "{error}");
        assert!(error.contains(" minutes left). "), "{error}");
        assert!(error.ends_with(STOP_RETRY), "{error}");
        let minutes: i64 = error
            .split('(')
            .nth(1)
            .and_then(|rest| rest.split(' ').next())
            .and_then(|n| n.parse().ok())
            .expect("minutes left");
        assert!((9..=10).contains(&minutes), "{error}");
        assert!(mute_until_for(group).is_some(), "confirmed ban is recorded");
        assert!(!fake.sent(), "no send_group_msg may be attempted: {:?}", fake.requests());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // B：禁言从未来变 0 之后，下一次发送会重新探测并真的发出去。
    #[test]
    fn lifting_the_ban_lets_the_next_send_through() {
        let dir = temp_dir();
        let group = 910_000_003;
        set_policy(&dir, group, true);
        let fake = FakeOneBot::spawn((now_ms() / 1000 + 600) as i64);
        forget_mute_probe(group);
        let error = refusal_error(handle_qq_send(&send_req(&dir, &fake.url, group)).expect("refusal"));
        assert!(error.contains("muted in group"), "{error}");
        assert!(!fake.sent());

        fake.set_shut_up(0);
        forget_mute_probe(group);
        let resp = handle_qq_send(&send_req(&dir, &fake.url, group)).expect("send");
        assert!(resp.ok, "{:?}", resp.error);
        assert!(fake.sent(), "the lifted ban must allow send_group_msg");
        assert_eq!(mute_until_for(group), None, "the recorded ban is cleared");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 静音群只记账、不开回合：短消息和正常消息都不触发 agent（入站落盘仍在
    // handle_onebot_event 里，这里只断言触发闸门）；可发言的群仍由噪音过滤挡掉，
    // 私聊同理。
    #[test]
    fn muted_groups_never_open_a_turn() {
        with_isolated_fixtures(|root| {
            let data_dir = root.join("data");
            std::fs::create_dir_all(&data_dir).expect("data dir");
            std::fs::write(
                data_dir.join("qq_reply_policies.json"),
                json!({
                    "default": {"enabled": false},
                    "groups": {"111": {"enabled": true}}
                })
                .to_string(),
            )
            .expect("write policy");
            let message = |kind: &str, group: &str, text: &str| IncomingMessage {
                message_type: kind.to_string(),
                sender_id: group.to_string(),
                user_id: "789".to_string(),
                message: text.to_string(),
                message_id: Some(1),
                reply_to_msg_id: None,
                sender_name: None,
                sender_role: None,
                sent_at_ms: None,
                raw_event: None,
            };
            assert!(
                !should_trigger(&message("group", "123456", "ok")),
                "静音群只记账、不开回合"
            );
            assert!(
                !should_trigger(&message("group", "123456", "这是一条正常消息")),
                "静音群只记账、不开回合"
            );
            assert!(
                !should_trigger(&message("group", "111", "ok")),
                "an enabled group still filters noise"
            );
            assert!(
                should_trigger(&message("group", "111", "这是一条正常消息")),
                "a normal message always triggers"
            );
            assert!(
                !should_trigger(&message("private", "789", "ok")),
                "private short noise is still filtered"
            );
        });
    }

    // 私聊不受群策略/禁言闸门影响（群号相同的策略行也不该拦 private）。
    #[test]
    fn private_targets_bypass_the_group_gate() {
        let dir = temp_dir();
        set_policy(&dir, 910_000_009, false);
        let fake = FakeOneBot::spawn(0);
        let req: NodeRequest = serde_json::from_value(json!({
            "node_id": "qq_send",
            "data_dir": dir.to_str().unwrap_or_default(),
            "target": "private:12345",
            "message": "hello",
            "payload": {"onebot_url": fake.url},
        }))
        .expect("NodeRequest");
        let resp = handle_qq_send(&req).expect("private send");
        assert!(resp.ok, "{:?}", resp.error);
        assert!(fake
            .requests()
            .iter()
            .any(|path| path.ends_with("/send_private_msg")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 探测失败（OneBot 不可用）不是禁言证据：照常发送。
    #[test]
    fn unknown_probe_allows_the_send() {
        let dir = temp_dir();
        let group = 910_000_004;
        set_policy(&dir, group, true);
        let fake = FakeOneBot::spawn(0);
        fake.set_probe(ProbeAnswer::Failed);
        forget_mute_probe(group);
        let resp = handle_qq_send(&send_req(&dir, &fake.url, group)).expect("send");
        assert!(resp.ok, "{:?}", resp.error);
        assert!(fake.sent());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 三态：0 → NotMuted；未来时间戳 → Muted；缺字段 / 接口失败 → Unknown。
    #[test]
    fn probe_returns_the_three_states() {
        let now = 1_700_000_000_000u64;

        let ok = FakeOneBot::spawn(0);
        let group = 910_000_005;
        forget_mute_probe(group);
        assert_eq!(probe_group_mute_at(&ok.url, group, None, now), GroupMute::NotMuted);
        let until = (now / 1000 + 60) * 1000;
        ok.set_shut_up((now / 1000 + 60) as i64);
        // Within the TTL the cached `NotMuted` wins even though OneBot would
        // now report a ban; after the TTL the fresh answer is used.
        assert_eq!(
            probe_group_mute_at(&ok.url, group, None, now + 1_000),
            GroupMute::NotMuted
        );
        assert_eq!(
            probe_group_mute_at(&ok.url, group, None, now + MUTE_PROBE_TTL_MS),
            GroupMute::Muted(until as i64)
        );

        let no_user = FakeOneBot::spawn(0);
        no_user.set_probe(ProbeAnswer::NoUser);
        let group = 910_000_006;
        forget_mute_probe(group);
        assert_eq!(probe_group_mute_at(&no_user.url, group, None, now), GroupMute::Unknown);

        let no_stamp = FakeOneBot::spawn(0);
        no_stamp.set_probe(ProbeAnswer::NoTimestamp);
        let group = 910_000_007;
        forget_mute_probe(group);
        assert_eq!(probe_group_mute_at(&no_stamp.url, group, None, now), GroupMute::Unknown);

        let failed = FakeOneBot::spawn(0);
        failed.set_probe(ProbeAnswer::Failed);
        let group = 910_000_008;
        forget_mute_probe(group);
        assert_eq!(probe_group_mute_at(&failed.url, group, None, now), GroupMute::Unknown);
    }

    // 文案本身：disabled / muted 都要明确说"本轮不要再试"。
    #[test]
    fn refusal_text_names_the_group_and_forbids_retrying() {
        assert_eq!(
            policy_disabled_error(42),
            "read-only channel: reply policy is disabled for group 42; you can read but must not send. Do not retry this turn — end with suspend."
        );
        let until = 1_700_000_000_000i64;
        let muted = muted_error(42, until, (until - 37 * 60_000) as u64);
        assert!(muted.starts_with("muted in group 42 until "), "{muted}");
        assert!(muted.ends_with("(37 minutes left). Do not retry this turn — end with suspend."), "{muted}");
        assert_eq!(format_clock(until).len(), 5);
        assert_eq!(&format_clock(until)[2..3], ":");
    }

    fn write_runtime_config(root: &std::path::Path, groups: &[i64]) {
        write_runtime_config_with_url(root, groups, "");
    }

    fn write_runtime_config_with_url(root: &std::path::Path, groups: &[i64], url: &str) {
        let dir = root.join("fixtures").join(".cordis-drafts");
        std::fs::create_dir_all(&dir).expect("runtime config dir");
        let groups: Vec<String> = groups.iter().map(i64::to_string).collect();
        let mut config = json!({ "test_groups": groups });
        if !url.is_empty() {
            config["onebot_url"] = json!(url);
        }
        std::fs::write(
            dir.join("qq_runtime_config.json"),
            config.to_string(),
        )
        .expect("write runtime config");
    }

    fn notify_req(dir: &std::path::Path, url: &str) -> NodeRequest {
        serde_json::from_value(json!({
            "node_id": "qq_system_notify",
            "message": "notice",
            "payload": {
                "onebot_url": url,
                "data_dir": dir.to_str().unwrap_or_default(),
            },
        }))
        .expect("NodeRequest")
    }

    // 系统通知同样被 disabled 闸门拦下，且不触网。
    #[test]
    fn system_notify_refuses_disabled_groups_without_network() {
        with_isolated_fixtures(|root| {
            write_runtime_config(root, &[920_000_001, 0]);
            let data_dir = root.join("data");
            set_policy(&data_dir, 920_000_001, false);
            let resp = handle_qq_system_notify(&notify_req(&data_dir, "http://127.0.0.1:1"))
                .expect("notify");
            assert!(!resp.ok);
            assert!(resp.error.unwrap_or_default().contains("read-only or muted"));
            let data = resp.data.expect("data");
            assert!(data["sent"].as_array().unwrap().is_empty());
            let refused = data["refused"].as_array().expect("refused");
            assert_eq!(refused.len(), 1);
            assert!(refused[0]["error"].as_str().unwrap().starts_with("read-only channel:"));
        });
    }

    // 系统通知：禁言时拒发；解禁后真的发出去。
    #[test]
    fn system_notify_skips_muted_then_sends_after_the_ban_lifts() {
        with_isolated_fixtures(|root| {
            write_runtime_config(root, &[920_000_002]);
            let data_dir = root.join("data");
            set_policy(&data_dir, 920_000_002, true);
            let fake = FakeOneBot::spawn((now_ms() / 1000 + 600) as i64);
            forget_mute_probe(920_000_002);
            let refused = handle_qq_system_notify(&notify_req(&data_dir, &fake.url))
                .expect("notify");
            assert!(!refused.ok);
            let data = refused.data.expect("data");
            let errors = data["refused"].as_array().expect("refused");
            assert!(errors[0]["error"].as_str().unwrap().starts_with("muted in group"));
            assert!(!fake.sent());

            fake.set_shut_up(0);
            forget_mute_probe(920_000_002);
            let sent = handle_qq_system_notify(&notify_req(&data_dir, &fake.url)).expect("notify");
            assert!(sent.ok, "{:?}", sent.error);
            let data = sent.data.expect("data");
            assert_eq!(data["sent"], json!([920_000_002]));
            assert!(data["refused"].as_array().unwrap().is_empty());
            assert!(fake.sent());
        });
    }

    // 没给 payload.onebot_url 时回落到 runtime config 的地址。
    #[test]
    fn system_notify_falls_back_to_the_runtime_config_url() {
        with_isolated_fixtures(|root| {
            let fake = FakeOneBot::spawn(0);
            write_runtime_config_with_url(root, &[920_000_004], &fake.url);
            let data_dir = root.join("data");
            set_policy(&data_dir, 920_000_004, true);
            forget_mute_probe(920_000_004);
            let req: NodeRequest = serde_json::from_value(json!({
                "node_id": "qq_system_notify",
                "message": "notice",
                "payload": { "data_dir": data_dir.to_str().unwrap_or_default() },
            }))
            .expect("NodeRequest");
            let resp = handle_qq_system_notify(&req).expect("notify");
            assert!(resp.ok, "{:?}", resp.error);
            assert!(fake.sent());
        });
    }

    // 系统通知：OneBot 发送失败也要落到 refused，而不是静默成功。
    #[test]
    fn system_notify_reports_send_failures() {
        with_isolated_fixtures(|root| {
            write_runtime_config(root, &[920_000_003]);
            let data_dir = root.join("data");
            set_policy(&data_dir, 920_000_003, true);
            let fake = FakeOneBot::spawn(0);
            fake.fail_sends();
            forget_mute_probe(920_000_003);
            let resp = handle_qq_system_notify(&notify_req(&data_dir, &fake.url)).expect("notify");
            assert!(!resp.ok);
            let data = resp.data.expect("data");
            assert!(data["sent"].as_array().unwrap().is_empty());
            let refused = data["refused"].as_array().expect("refused");
            assert!(refused[0]["error"].as_str().unwrap().contains("OneBot API error"));
            let _ = std::fs::remove_dir_all(&data_dir);
        });
    }

    // 同一段正文连发两遍是群里看得见的刷屏：这里只钉闸门本身的行为（只走
    // helper，不碰网络路径）——第一次放行、窗口内同一段被拒、换一句放行。
    #[test]
    fn duplicate_send_guard_refuses_identical_body_inside_window() {
        // 闸门表是进程级静态，用专用目标避免与其它用例互相污染。
        let target = "group:700000042";
        let at = 1_700_000_000_000u64;

        // ① 第一次发送放行（还没有任何记录）。
        assert!(
            duplicate_send_refusal_at(target, "  今晚八点开黑 abc  ", at).is_none(),
            "the first send must go out"
        );

        // 发送成功之后才记账（失败的那次不该占住窗口）。
        record_sent_body(target, "  今晚八点开黑 abc  ", at);

        // ② 窗口内同一段正文（只差首尾空白与大小写）被拒。
        let refusal = duplicate_send_refusal_at(target, "今晚八点开黑 ABC", at + 5_000)
            .expect("an identical body inside the window must be refused");
        assert!(refusal.starts_with("duplicate send refused:"), "{refusal}");
        assert!(
            refusal.contains("identical text already went to this group 5 seconds ago"),
            "{refusal}"
        );
        assert!(refusal.contains("do not send it again"), "{refusal}");
        assert!(
            refusal.contains("wait or say something different"),
            "{refusal}"
        );

        // ③ 换一句正文就放行。
        assert!(
            duplicate_send_refusal_at(target, "今晚八点开黑 abc，晚到的自己进", at + 6_000)
                .is_none(),
            "a different body must go out"
        );

        // ④ CQ 段不参与归一化：@ 的人不同就是不同的消息。
        record_sent_body(target, "[CQ:at,qq=111] 看图", at + 7_000);
        assert!(
            duplicate_send_refusal_at(target, "[CQ:at,qq=222] 看图", at + 8_000).is_none(),
            "a different @ segment is a different message"
        );
        assert!(
            duplicate_send_refusal_at(target, "[CQ:at,qq=111] 看图", at + 9_000).is_some(),
            "the same @ segment is the same message"
        );

        // ⑤ 窗口过去之后可以再发同一段（闸门不是永久拉黑）。
        assert!(
            duplicate_send_refusal_at(target, "[CQ:at,qq=111] 看图", at + 9_000 + 120_000)
                .is_none(),
            "the window must expire"
        );
    }
}

#[cfg(test)]
mod group_request_tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    // 请求队列是全局静态：每个用例自己清场，并以自己独有的 flag 前缀隔离。
    fn clear_pending() {
        PENDING_REQUESTS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }

    /// 所有用例共用同一个全局队列，所以用一把锁把它们串行化：拿锁的同时清场。
    static QUEUE_LOCK: Mutex<()> = Mutex::new(());

    fn isolated_queue() -> std::sync::MutexGuard<'static, ()> {
        let guard = QUEUE_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
        clear_pending();
        guard
    }

    fn request_event(
        flag: &str,
        sub_type: &str,
        group: i64,
        user: i64,
        comment: Option<&str>,
    ) -> OneBotEvent {
        let mut value = json!({
            "post_type": "request",
            "request_type": "group",
            "sub_type": sub_type,
            "flag": flag,
            "group_id": group,
            "user_id": user,
        });
        if let Some(comment) = comment {
            value["comment"] = json!(comment);
        }
        serde_json::from_value(value).expect("well-formed request event")
    }

    fn req(value: Value) -> NodeRequest {
        serde_json::from_value(value).expect("well-formed NodeRequest")
    }

    /// `set_group_add_request` 的最小 OneBot stub：记录 (path, body)，
    /// `fail` 为真时回 `status: failed`。只监听 127.0.0.1，不碰真网。
    fn spawn_fake_onebot(fail: bool) -> (String, Arc<Mutex<Vec<(String, Value)>>>) {
        let server = tiny_http::Server::http("127.0.0.1:0").expect("bind fake OneBot server");
        let port = server
            .server_addr()
            .to_ip()
            .expect("fake server must listen on an IP socket")
            .port();
        let seen: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let recorder = seen.clone();
        let fail = AtomicBool::new(fail);
        thread::spawn(move || {
            for mut request in server.incoming_requests() {
                let mut body = String::new();
                let _ = request.as_reader().read_to_string(&mut body);
                let params: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                recorder
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .push((request.url().to_string(), params));
                let reply = if fail.load(Ordering::SeqCst) {
                    json!({"status":"failed","retcode":100,"wording":"set_group_add_request failed"})
                } else {
                    json!({"status":"ok","retcode":0,"data":{}})
                };
                let header =
                    tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
                        .expect("static header is valid");
                let _ = request
                    .respond(tiny_http::Response::from_string(reply.to_string()).with_header(header));
            }
        });
        (format!("http://127.0.0.1:{port}"), seen)
    }

    // 加群申请 / 邀请的 group 请求事件（以前被整个丢掉）必须入队；
    // 同一个 flag 重复投递只刷新一条，不许刷屏。
    #[test]
    fn group_request_events_are_queued_and_deduped() {
        let _guard = isolated_queue();
        assert!(
            !enqueue_group_request(&request_event("", "add", 1, 2, None), now_ms()),
            "没有 flag 的请求无法答复，不能入队"
        );

        handle_onebot_event(&request_event(
            "qreq-1",
            "add",
            910001,
            301,
            Some("  我是  小明 \n"),
        ));
        let waiting = pending_group_requests();
        assert_eq!(waiting.len(), 1, "group 请求事件必须入队");
        assert_eq!(waiting[0].flag, "qreq-1");
        assert_eq!(waiting[0].sub_type, "add");
        assert_eq!(waiting[0].group_id, Some(910001));
        assert_eq!(waiting[0].user_id, Some(301));
        assert_eq!(waiting[0].comment.as_deref(), Some("我是 小明"), "附言要清洗");
        assert!(waiting[0].time_ms > 0);

        // 重复投递：同一个 flag 只留一条。
        handle_onebot_event(&request_event("qreq-1", "add", 910001, 301, Some("再来一次")));
        let waiting = pending_group_requests();
        assert_eq!(waiting.len(), 1, "同一个 flag 不应重复入队");
        assert_eq!(waiting[0].comment.as_deref(), Some("再来一次"));

        // 非 group 请求 / 非请求事件都不进队列。
        let friend: OneBotEvent = serde_json::from_value(json!({
            "post_type": "request",
            "request_type": "friend",
            "flag": "friend-1",
            "user_id": 301
        }))
        .expect("friend request");
        handle_onebot_event(&friend);
        let meta: OneBotEvent = serde_json::from_value(json!({
            "post_type": "meta_event",
            "flag": "meta-1"
        }))
        .expect("meta event");
        handle_onebot_event(&meta);
        assert_eq!(pending_group_requests().len(), 1, "只有 group 请求入队");
        clear_pending();
    }

    // 请求也要正常进入队列，不能因为加群请求把原有 message 逻辑弄坏：
    // request 事件不污染 MESSAGE_QUEUE。
    #[test]
    fn request_events_do_not_touch_the_message_queue() {
        let _guard = isolated_queue();
        MESSAGE_QUEUE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        handle_onebot_event(&request_event("qreq-2", "invite", 910002, 302, None));
        let messages = MESSAGE_QUEUE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len();
        assert_eq!(messages, 0, "请求事件不能进消息队列");
        assert_eq!(pending_group_requests().len(), 1);
        clear_pending();
        MESSAGE_QUEUE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }

    // 队列是有界的：最多保留最近 PENDING_REQUEST_CAP 条，最旧的被淘汰。
    #[test]
    fn queue_keeps_only_the_most_recent_requests() {
        let _guard = isolated_queue();
        for index in 0..(PENDING_REQUEST_CAP + 8) {
            handle_onebot_event(&request_event(
                &format!("qreq-cap-{index}"),
                "add",
                920000 + index as i64,
                300,
                None,
            ));
        }
        let waiting = pending_group_requests();
        assert_eq!(waiting.len(), PENDING_REQUEST_CAP, "队列必须封顶");
        let newest = format!("qreq-cap-{}", PENDING_REQUEST_CAP + 7);
        assert_eq!(waiting.last().map(|r| r.flag.as_str()), Some(newest.as_str()));
        assert!(
            find_pending_group_request("qreq-cap-0").is_none(),
            "最旧的请求应被淘汰"
        );
        assert!(find_pending_group_request(&newest).is_some());
        clear_pending();
    }

    // list 输出：缺省 action 就是 list，条目字段可直接被模型使用。
    #[test]
    fn list_returns_the_pending_requests() {
        let _guard = isolated_queue();
        handle_onebot_event(&request_event(
            "qreq-list",
            "invite",
            910003,
            303,
            Some("拉你进群"),
        ));
        let resp = handle_qq_group_requests(&req(json!({ "node_id": "qq_group_requests" })))
            .expect("list");
        assert!(resp.ok);
        let data = resp.data.expect("data");
        assert_eq!(data["count"], 1);
        let requests = data["requests"].as_array().expect("requests array");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["flag"], "qreq-list");
        assert_eq!(requests[0]["sub_type"], "invite");
        assert_eq!(requests[0]["group_id"], 910003);
        assert_eq!(requests[0]["user_id"], 303);
        assert_eq!(requests[0]["comment"], "拉你进群");
        assert!(requests[0]["time_ms"].as_u64().unwrap_or_default() > 0);
        // 显式 action=list 与缺省等价。
        let explicit = handle_qq_group_requests(&req(json!({
            "node_id": "qq_group_requests",
            "action": "list"
        })))
        .expect("explicit list");
        assert_eq!(explicit.data.expect("data")["count"], 1);
        clear_pending();

        let empty = handle_qq_group_requests(&req(json!({
            "node_id": "qq_group_requests",
            "action": "list"
        })))
        .expect("empty list");
        let data = empty.data.expect("data");
        assert_eq!(data["count"], 0);
        assert!(data["requests"].as_array().expect("array").is_empty());
    }

    // approve / reject 长走 set_group_add_request，成功后从队列移除。
    #[test]
    fn approve_and_reject_call_set_group_add_request() {
        let _guard = isolated_queue();
        let (url, seen) = spawn_fake_onebot(false);
        handle_onebot_event(&request_event("qreq-ok", "add", 930001, 401, Some("放我进去")));
        handle_onebot_event(&request_event("qreq-no", "invite", 930002, 402, None));

        let approved = handle_qq_group_requests(&req(json!({
            "node_id": "qq_group_requests",
            "action": "approve",
            "flag": "qreq-ok",
            "payload": { "onebot_url": url },
        })))
        .expect("approve");
        assert!(approved.ok, "{:?}", approved.error);
        let data = approved.data.expect("data");
        assert_eq!(data["approve"], true);
        assert_eq!(data["removed"], true);
        assert_eq!(data["group_id"], 930001);
        {
            let seen = seen.lock().unwrap_or_else(|p| p.into_inner());
            let (path, params) = seen.last().expect("one set_group_add_request call");
            assert!(path.ends_with("/set_group_add_request"), "path: {path}");
            assert_eq!(params["flag"], "qreq-ok");
            assert_eq!(params["sub_type"], "add");
            assert_eq!(params["approve"], true);
            assert!(params.get("reason").is_none(), "approve 不带 reason");
        }
        assert!(
            find_pending_group_request("qreq-ok").is_none(),
            "批准后从队列移除"
        );
        assert!(
            find_pending_group_request("qreq-no").is_some(),
            "另一条请求不受影响"
        );

        let rejected = handle_qq_group_requests(&req(json!({
            "node_id": "qq_group_requests",
            "action": "reject",
            "flag": "qreq-no",
            "reason": "不认识你",
            "payload": { "onebot_url": url },
        })))
        .expect("reject");
        assert!(rejected.ok, "{:?}", rejected.error);
        let data = rejected.data.expect("data");
        assert_eq!(data["approve"], false);
        assert_eq!(data["reason"], "不认识你");
        {
            let seen = seen.lock().unwrap_or_else(|p| p.into_inner());
            let (path, params) = seen.last().expect("the reject call");
            assert!(path.ends_with("/set_group_add_request"), "path: {path}");
            assert_eq!(params["flag"], "qreq-no");
            assert_eq!(params["sub_type"], "invite");
            assert_eq!(params["approve"], false);
            assert_eq!(params["reason"], "不认识你");
        }
        assert!(find_pending_group_request("qreq-no").is_none());
        clear_pending();
    }

    // flag 不存在 / 缺 flag / 未知 action 都要给出清晰错误，且不触网。
    #[test]
    fn unknown_or_missing_flag_reports_a_clear_error() {
        let _guard = isolated_queue();
        let err = handle_qq_group_requests(&req(json!({
            "node_id": "qq_group_requests",
            "action": "approve",
            "flag": "qreq-ghost"
        })))
        .expect_err("unknown flag");
        assert!(
            err.contains("no pending group request with flag 'qreq-ghost'"),
            "err: {err}"
        );
        assert!(err.contains("action=list"), "err must point at list: {err}");

        let err = handle_qq_group_requests(&req(json!({
            "node_id": "qq_group_requests",
            "action": "reject"
        })))
        .expect_err("missing flag");
        assert!(err.starts_with("flag is required to reject"), "err: {err}");

        let err = handle_qq_group_requests(&req(json!({
            "node_id": "qq_group_requests",
            "action": "explode"
        })))
        .expect_err("unknown action");
        assert!(err.contains("unknown action 'explode'"), "err: {err}");
    }

    // OneBot 报错时请求不能丢：它必须留在队列里供下一次重试。
    #[test]
    fn failed_answer_keeps_the_request_queued() {
        let _guard = isolated_queue();
        let (url, _seen) = spawn_fake_onebot(true);
        handle_onebot_event(&request_event("qreq-retry", "add", 940001, 501, None));
        let err = handle_qq_group_requests(&req(json!({
            "node_id": "qq_group_requests",
            "action": "approve",
            "flag": "qreq-retry",
            "payload": { "onebot_url": url },
        })))
        .expect_err("OneBot failure must surface");
        assert!(err.contains("OneBot API error"), "err: {err}");
        assert!(
            find_pending_group_request("qreq-retry").is_some(),
            "失败的答复不能把请求吃掉"
        );
        clear_pending();
    }

    // 没有 OneBot URL → 明确报错（请求留在队列里，而不是静默消失）。
    #[test]
    fn answering_without_onebot_url_is_an_error() {
        let _guard = isolated_queue();
        {
            let mut state = STATE.lock().unwrap_or_else(|p| p.into_inner());
            state.onebot_url = None;
            state.access_token = None;
        }
        handle_onebot_event(&request_event("qreq-nourl", "add", 950001, 601, None));
        let err = handle_qq_group_requests(&req(json!({
            "node_id": "qq_group_requests",
            "action": "approve",
            "flag": "qreq-nourl"
        })))
        .expect_err("no url");
        assert_eq!(err, "no OneBot URL configured");
        assert!(find_pending_group_request("qreq-nourl").is_some());
        clear_pending();
    }

    // 节点必须经 handle() 分发（kernel 只经 handle() 调插件）。
    #[test]
    fn handle_dispatches_group_requests() {
        let _guard = isolated_queue();
        let resp = handle(&req(json!({
            "node_id": "qq_group_requests",
            "action": "list"
        })))
        .expect("dispatch");
        assert_eq!(resp.node_id, "qq_group_requests");
        assert!(resp.ok);
    }

    // 文档表：节点必须存在且 agent_accessible（kernel 只认 docs 里的标志）。
    #[test]
    fn docs_mark_group_requests_agent_accessible() {
        let node = docs_value()
            .nodes
            .into_iter()
            .find(|node| node.id == "qq_group_requests")
            .expect("qq_group_requests must be documented");
        assert!(node.agent_accessible, "agent 必须能答加群请求");
        let action = &node.input_schema["properties"]["action"];
        let variants = action["enum"].as_array().expect("action enum");
        for expected in ["list", "approve", "reject"] {
            assert!(
                variants.iter().any(|v| v == expected),
                "action must offer {expected}: {variants:?}"
            );
        }
        assert!(node.input_schema["properties"].get("flag").is_some());
        assert!(node.input_schema["properties"].get("reason").is_some());
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::with_isolated_fixtures;
    use super::*;

    fn sample_msg() -> IncomingMessage {
        IncomingMessage {
            message_type: "group".to_string(),
            sender_id: "123456".to_string(),
            user_id: "789".to_string(),
            message: "hello".to_string(),
            message_id: Some(1),
            reply_to_msg_id: None,
            sender_name: None,
            sender_role: None,
            sent_at_ms: None,
            raw_event: None,
        }
    }

    fn clear_queue() {
        MESSAGE_QUEUE
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clear();
        RECENT_MESSAGE_IDS
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clear();
    }

    // 线上第 19 轮：整条消息只有一个 @。渲染后是 `@[id=…,name=…]`（约 25 字节），
    // 于是 `text.len() > 2` 放行、开了一轮无事可答的回合，模型把那句空话写成裸正文，
    // 整轮被判 no_tool_call 丢掉。@ 不是说话：剥掉提及之后没有字，就不该起轮。
    #[test]
    fn a_bare_mention_does_not_open_a_turn() {
        for poke in [
            "@[id=3832224285,name=环]",
            " @[id=3832224285,name=环] ",
            "@[id=3832224285,name=环]@[id=3832224285,name=环]",
            "@[id=3832224285,name=环] ？",
        ] {
            assert!(
                !should_process(poke),
                "a wordless poke must not open a turn: {poke:?}"
            );
            assert!(carries_no_words(poke), "no words in {poke:?}");
        }
        for spoken in [
            "@[id=3832224285,name=环]在吗",
            "@[id=3832224285,name=环] 图：[image: https://e.com/a.png]",
            "这是一条正常消息",
        ] {
            assert!(should_process(spoken), "this is speech: {spoken:?}");
            assert!(!carries_no_words(spoken), "this is speech: {spoken:?}");
        }
    }

    /// The documented poll path (`qq_fetch_messages`) must hand back the same
    /// per-message context the live poller sends through `build_envelope`.
    ///
    /// A bare `IncomingMessage` leaves the model with no literal send target and
    /// no end-of-turn rule, so it writes a one-line reply as prose and the
    /// runtime drops the whole turn as `no_tool_call`. Both halves are asserted
    /// here: the legacy `messages` array keeps the old shape, and `data.items`
    /// carries `reply_target` plus the turn contract in `notes`.
    #[test]
    fn qq_fetch_messages_carries_the_turn_contract() {
        with_isolated_fixtures(|_root| {
            clear_queue();
            MESSAGE_QUEUE
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push_back(sample_msg());

            let resp = handle_qq_fetch_messages().expect("fetch must succeed");
            assert!(resp.ok);
            assert_eq!(resp.node_id, "qq_fetch_messages");

            // The legacy array is unchanged in shape: one entry, same text.
            let legacy = resp.messages.as_ref().expect("legacy messages array");
            let bare = legacy
                .iter()
                .find(|msg| msg.sender_id == "123456" && msg.message == "hello")
                .expect("the queued message must still come back in `messages`");
            assert_eq!(bare.message_type, "group");

            // …and the same message also carries the per-turn context.
            let data = resp.data.expect("data carries the per-message context");
            let items = data["items"].as_array().expect("items array");
            let item = items
                .iter()
                .find(|item| item["reply_target"] == "group:123456")
                .expect("the group message must carry a literal reply target");
            assert!(item["index"].as_u64().is_some(), "index must be set: {item}");
            assert_eq!(item["policy_enabled"], false, "{item}");

            let display = item["display"].as_str().expect("display");
            assert!(display.ends_with("]: hello"), "{display}");

            let notes = item["notes"].as_str().expect("notes");
            assert!(notes.starts_with("[reply policy: "), "{notes}");
            for required in [
                "\"node_id\":\"qq_send\"",
                "\"node_id\":\"suspend\"",
                "只写正文",
            ] {
                assert!(
                    notes.contains(required),
                    "notes must contain {required:?}: {notes}"
                );
            }
            assert_eq!(
                notes.matches("[turn contract: ").count(),
                1,
                "the turn contract is restated exactly once: {notes}"
            );

            clear_queue();
        });
    }
}

#[cfg(test)]
mod docs_tests {
    use super::*;

    /// Longest node summary the kernel keeps; anything longer is dropped from
    /// the generated artifact, which then fails the reload check with
    /// `docs mismatch: expected N nodes, got N-1`.
    const SUMMARY_CHAR_CAP: usize = 400;

    /// The node ids `Cargo.toml` declares, read from the manifest itself so the
    /// test fails as soon as the two drift apart.
    fn declared_node_ids() -> Vec<String> {
        let manifest = include_str!("../Cargo.toml");
        let start = manifest
            .find("declared_nodes")
            .expect("declared_nodes in Cargo.toml");
        let rest = &manifest[start..];
        let open = rest.find('[').expect("declared_nodes list");
        let close = rest[open..].find(']').expect("declared_nodes list closes");
        rest[open + 1..open + close]
            .split(',')
            .map(|entry| entry.trim().trim_matches('"').trim().to_string())
            .filter(|id| !id.is_empty())
            .collect()
    }

    /// docs_value() as the artifact sees it: plain JSON, same key names.
    fn docs_json() -> Value {
        serde_json::to_value(docs_value()).expect("docs must serialise")
    }

    fn accessible_ids() -> Vec<String> {
        let mut ids: Vec<String> = Vec::new();
        for node in docs_value().nodes.iter().filter(|n| n.agent_accessible) {
            ids.push(node.id.clone());
        }
        ids
    }

    // declared_nodes 与 docs 必须一一对应：少一条就是 reload 的 docs mismatch，
    // 多一条就是文档里出现了 Cargo.toml 认不出的节点。
    #[test]
    fn every_declared_node_is_documented() {
        let docs = docs_json();
        let documented: Vec<String> = docs["nodes"]
            .as_array()
            .expect("nodes array")
            .iter()
            .filter_map(|node| node["id"].as_str().map(str::to_string))
            .collect();
        let declared = declared_node_ids();
        let missing: Vec<&String> = declared
            .iter()
            .filter(|id| !documented.contains(id))
            .collect();
        assert!(
            missing.is_empty(),
            "declared in Cargo.toml but missing from docs_value(): {missing:?}"
        );
        let undeclared: Vec<&String> = documented
            .iter()
            .filter(|id| !declared.contains(id))
            .collect();
        assert!(
            undeclared.is_empty(),
            "documented but not declared in Cargo.toml: {undeclared:?}"
        );
        assert_eq!(documented.len(), declared.len(), "{documented:?}");
    }

    // 摘要超长会被 kernel 从产物里丢掉，节点看起来就像没写文档。
    #[test]
    fn every_node_summary_fits_the_kernels_size_cap() {
        let docs = docs_json();
        let mut offenders: Vec<String> = Vec::new();
        for node in docs["nodes"].as_array().expect("nodes array") {
            let id = node["id"].as_str().unwrap_or("<missing id>");
            let summary = node["summary"].as_str().unwrap_or("");
            let len = summary.chars().count();
            if len > SUMMARY_CHAR_CAP {
                offenders.push(format!("{id}: {len} chars"));
            }
        }
        assert!(
            offenders.is_empty(),
            "summaries above {SUMMARY_CHAR_CAP} chars are dropped from the artifact \
             (docs mismatch on reload): {offenders:?}"
        );
    }

    // 群主/管理员与回复策略节点必须对 agent 开放。
    #[test]
    fn docs_mark_new_nodes_agent_accessible() {
        let ids = accessible_ids();
        for expected in [
            "qq_get_group_members",
            "qq_get_group_roles",
            "qq_get_reply_policy",
            "qq_set_reply_policy",
            "qq_get_sent",
            "qq_recall",
            "qq_get_msg",
        ] {
            let found = ids.iter().any(|id| id == expected);
            assert!(
                found,
                "node {expected} must be agent_accessible, have {ids:?}"
            );
        }
    }

    // B：`qq_get_group_info` 的 output schema 必须声明真实字段（含
    // OneBot 的 `data.data` 嵌套）——否则即使文档进了 prompt，模型也不知道
    // 该读 `data.data.member_count`。
    #[test]
    fn group_info_documents_its_output_fields() {
        let docs = docs_value();
        let node = docs
            .nodes
            .iter()
            .find(|n| n.id == "qq_get_group_info")
            .expect("qq_get_group_info must be documented");
        let data = &node.output_schema["properties"]["data"]["properties"];
        let has_nested = data["data"]["properties"].as_object().is_some();
        assert!(has_nested, "data.data must be typed: {data}");
        let inner = &data["data"]["properties"];
        for field in ["group_name", "member_count", "max_member_count"] {
            let declared = inner.get(field).is_some();
            assert!(declared, "data.data.{field} must be declared: {inner}");
        }
    }

    // The bot kept answering with plain chat text (once even starting with a
    // plain text starting with a `[id=...]` fragment), which the runtime cannot
    // parse. The hint must state that the final output is JSON-only and that
    // chat text (including CQ codes) belongs inside a qq_send message.
}

// ═══════════════════════════════════════════════════════════════════════
// 声明 ↔ 文档：`[package.metadata.cordis] declared_nodes` 里的每一个 id 都
// 必须真的出现在 `docs_value()` 里，而且只能出现在「真实节点」那一段。
//
// 为什么要有这条：`task_node_doc(...)` 写的是任务节点区，kernel 算文档节点
// 数时**不数**它，于是 declared_nodes 说有 16 个、产物里只有 14 个：
//
//   ABI mismatch for plugin qq: ... diff=["docs mismatch: expected 16 nodes, got 14"]
//
// 插件因此根本加载不起来。方向永远是「把节点写进文档」，不是「少声明几个」。
// ═══════════════════════════════════════════════════════════════════════
#[cfg(test)]
mod declared_node_docs_tests {
    use super::*;

    /// `declared_nodes` 里列出的节点 id，从 crate 自己的 Cargo.toml 读出来
    /// （与 `tests/docs_summary_budget.rs::declared_node_ids` 同一套解析），
    /// 这样声明和文档一漂移，测试立刻炸。
    fn declared_node_ids() -> Vec<String> {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let manifest = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        let start = manifest
            .find("declared_nodes")
            .expect("declared_nodes in Cargo.toml");
        let rest = &manifest[start..];
        let open = rest.find('[').expect("declared_nodes list");
        let close = rest[open..].find(']').expect("declared_nodes list closes");
        rest[open + 1..open + close]
            .split(',')
            .map(|entry| entry.trim().trim_matches('"').trim().to_string())
            .filter(|id| !id.is_empty())
            .collect()
    }

    /// `docs_value()` 里 kernel 会算数的那批节点 id：序列化后的 JSON 形状就是
    /// 产物 `docs/agent/interfaces.json` 的形状，`node_type: "task"` 的节点
    /// kernel 不计入「已文档节点」（`task_node_doc` 写的就是这一段），所以这里
    /// 与 kernel 同样把它们排除。用 JSON 而不是结构体字段，是为了和 16 vs 14
    /// 的那条 ABI diff 用同一份依据。
    fn documented_node_ids() -> Vec<String> {
        let docs = serde_json::to_value(docs_value()).expect("docs must serialise");
        docs["nodes"]
            .as_array()
            .expect("nodes array")
            .iter()
            .filter(|node| node["node_type"].as_str() != Some("task"))
            .filter_map(|node| node["id"].as_str().map(str::to_string))
            .collect()
    }

    /// 每个声明的节点都必须被 `docs_value()` 记为真实节点；反过来，docs 里
    /// 也不许冒出 Cargo.toml 认不出的节点。任务节点算「没写文档」——这正是
    /// docs mismatch 的成因。
    #[test]
    fn docs_value_documents_every_declared_node() {
        let declared = declared_node_ids();
        assert!(!declared.is_empty(), "Cargo.toml declares no nodes");
        let documented = documented_node_ids();
        let missing: Vec<&String> = declared
            .iter()
            .filter(|id| !documented.contains(id))
            .collect();
        assert!(
            missing.is_empty(),
            "declared in Cargo.toml but not documented by docs_value(): {missing:?}"
        );
        let undeclared: Vec<&String> = documented
            .iter()
            .filter(|id| !declared.contains(id))
            .collect();
        assert!(
            undeclared.is_empty(),
            "documented by docs_value() but not declared in Cargo.toml: {undeclared:?}"
        );
    }
}

// ═══════════════════════════════════════════════════════════════════════
// P2-12 回归：runtime-config 路径解析。
//
// `$CORDIS_FIXTURES_ROOT` 仍优先；env 缺失时的回落原先写死成
// `/root/CordisClaw/fixtures/...`，而那在本机是**另一个 checkout**——从
// /root/CordisClaw-minori 起的 runtime 会读写 /root/CordisClaw 的草稿文件。
// 现在回落是 cwd 相对的 `fixtures/.cordis-drafts/...`。
// ═══════════════════════════════════════════════════════════════════════
#[cfg(test)]
mod runtime_config_path_tests {
    use super::test_support::with_isolated_fixtures;
    use super::*;

    #[test]
    fn fixtures_root_env_selects_the_drafts_file() {
        with_isolated_fixtures(|root| {
            let expected = root
                .join("fixtures")
                .join(".cordis-drafts/qq_runtime_config.json");
            assert_eq!(runtime_config_path(), expected);
        });
    }

    #[test]
    fn env_root_path_is_never_the_foreign_checkout() {
        with_isolated_fixtures(|_root| {
            let resolved = runtime_config_path();
            let foreign = resolved.starts_with("/root/CordisClaw/");
            assert!(!foreign, "resolved={}", resolved.display());
        });
    }
}

// ═══════════════════════════════════════════════════════════════════════
// 裸图片链接落盘（qq_fetch_image_url）：域名闸门、类型嗅探、错误文案。
// 下载 + 内容寻址写盘的正向链路在 tests/fetch_image_url.rs（本地 tiny_http
// stub，经 kernel 同一个入口 __test_call_handle 调用）。
// ═══════════════════════════════════════════════════════════════════════
#[cfg(test)]
mod image_fetch_tests {
    use super::test_support::temp_dir;
    use super::*;

    fn req(value: Value) -> NodeRequest {
        serde_json::from_value(value).expect("NodeRequest")
    }

    // 只认 QQ 图床：`*.qq.com` / `*.qpic.cn`（以及域根本身）。
    #[test]
    fn host_gate_accepts_only_qq_image_hosts() {
        for host in [
            "multimedia.nt.qq.com.cn",
            "gchat.qpic.cn",
            "c2cpicdw.qpic.cn",
            "qpic.cn",
            "qq.com",
            "MULTIMEDIA.NT.QQ.COM.CN",
            // QQ 小程序卡片封面用的腾讯 UGC 图床。
            "pic.ugcimg.cn",
            "qq.ugcimg.cn",
            "UGCIMG.CN",
        ] {
            assert!(image_url_host_allowed(host), "{host} must be allowed");
        }
        for host in [
            "evil.com",
            "qq.com.evil.com",
            "notqq.com",
            "qpic.cn.example.org",
            // 只是"长得像" ugcimg.cn 的域名同样不在白名单里。
            "evil-ugcimg.cn",
            "ugcimg.cn.evil.com",
            "notugcimg.cn",
            "",
            "127.0.0.1",
        ] {
            // 回环地址在生产模式下也是拒绝的（测试模式单独允许，见下一段）。
            if image_host_is_loopback(host) {
                continue;
            }
            assert!(!image_url_host_allowed(host), "{host} must be refused");
        }
    }

    // 卡片封面：`pic.ugcimg.cn` / `qq.ugcimg.cn` 放行，仿冒域名拒绝，而且
    // 报错文案必须点名 `*.ugcimg.cn`——模型据此才知道该找什么样的链接。
    #[test]
    fn ugcimg_card_covers_pass_but_lookalike_hosts_do_not() {
        image_url_check("https://pic.ugcimg.cn/cover/a.png")
            .expect("pic.ugcimg.cn must pass the host gate");
        image_url_check("https://qq.ugcimg.cn/cover/a.png")
            .expect("qq.ugcimg.cn must pass the host gate");
        for host in ["evil-ugcimg.cn", "ugcimg.cn.evil.com", "notugcimg.cn"] {
            let error = image_url_check(&format!("https://{host}/cover/a.png"))
                .expect_err("a look-alike host must be refused");
            assert!(error.starts_with("outside:"), "{error}");
            assert!(
                error.contains(host),
                "the refusal must name the host: {error}"
            );
            assert!(
                error.contains("*.ugcimg.cn"),
                "the refusal must list the UGC image host: {error}"
            );
        }
    }

    // 测试模式下回环地址放行（本地 stub 用），但域名闸门仍然只认 http/https。
    #[test]
    fn loopback_is_allowed_in_test_mode() {
        assert!(image_url_host_allowed("localhost"));
        assert!(image_url_host_allowed("127.0.0.1"));
        // 非 http(s) 一律拒绝，错误以 outside 打头。
        let error = image_url_check("file:///etc/passwd").expect_err("file:// must be refused");
        assert!(error.starts_with("outside:"), "{error}");
        let error = image_url_check("ftp://gchat.qpic.cn/a.png").expect_err("ftp must be refused");
        assert!(error.starts_with("outside:"), "{error}");
        // QQ 图床形状的 URL（就是入站消息里那种）过闸门。
        image_url_check(
            "https://multimedia.nt.qq.com.cn/download?appid=1407&fileid=abc&rkey=xyz",
        )
        .expect("a real QQ image URL must pass the host gate");
        // 其它域名 → outside。
        let error = image_url_check("https://evil.example.com/a.png")
            .expect_err("a foreign host must be refused");
        assert!(error.starts_with("outside:"), "{error}");
        assert!(error.contains("evil.example.com"), "{error}");
    }

    // URL 拆分：scheme / host / port，带 userinfo 与 IPv6 也不能把域名搞错。
    #[test]
    fn url_split_takes_the_authority_apart() {
        assert_eq!(
            split_http_url("https://gchat.qpic.cn/a.png").unwrap(),
            (
                "https".to_string(),
                "gchat.qpic.cn".to_string(),
                String::new()
            )
        );
        assert_eq!(
            split_http_url("http://127.0.0.1:8080/x").unwrap(),
            ("http".to_string(), "127.0.0.1".to_string(), "8080".to_string())
        );
        assert_eq!(
            split_http_url("http://user:pw@[::1]:9/x").unwrap(),
            ("http".to_string(), "::1".to_string(), "9".to_string())
        );
        assert!(split_http_url("gchat.qpic.cn/a.png").is_err());
        assert!(split_http_url("https://gchat.qpic.cn:ab/a.png").is_err());
    }

    // 类型按文件头嗅探（URL 后缀不可信），扩展名跟着嗅探结果走。
    #[test]
    fn mime_is_sniffed_from_the_bytes() {
        assert_eq!(sniff_image_mime(b"\x89PNG\r\n\x1a\n...."), "image/png");
        assert_eq!(sniff_image_mime(&[0xFF, 0xD8, 0xFF, 0x00]), "image/jpeg");
        assert_eq!(sniff_image_mime(b"GIF89a...."), "image/gif");
        assert_eq!(sniff_image_mime(b"RIFF\0\0\0\0WEBPVP8 "), "image/webp");
        assert_eq!(sniff_image_mime(b"BM...."), "image/bmp");
        assert_eq!(
            sniff_image_mime(b"<html>nope"),
            "application/octet-stream"
        );
        assert_eq!(image_mime_ext("image/png"), "png");
        assert_eq!(image_mime_ext("image/jpeg"), "jpg");
        assert_eq!(image_mime_ext("image/webp"), "webp");
        assert_eq!(image_mime_ext("application/octet-stream"), "bin");
    }

    // 缓存目录与存图同一个根：`<data_dir>/media`。
    #[test]
    fn cache_dir_is_the_media_dir() {
        let dir = temp_dir();
        let dir_s = dir.to_str().unwrap_or_default();
        assert_eq!(image_cache_dir(Some(dir_s)), dir.join("media"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 缺 url → ok:false + 一句能照着改的错误；外面域名 → ok:false + outside。
    #[test]
    fn missing_url_and_foreign_host_are_ok_false() {
        let dir = temp_dir();
        let dir_s = dir.to_str().unwrap_or_default();
        for request in [
            json!({ "node_id": "qq_fetch_image_url", "data_dir": dir_s }),
            json!({ "node_id": "qq_fetch_image_url", "data_dir": dir_s, "url": "   " }),
        ] {
            let resp = handle_qq_fetch_image_url(&req(request)).expect("no URL is an answer");
            assert!(!resp.ok);
            let error = resp.error.unwrap_or_default();
            assert!(error.starts_with("url is required for qq_fetch_image_url"), "{error}");
        }

        let resp = handle_qq_fetch_image_url(&req(json!({
            "node_id": "qq_fetch_image_url",
            "data_dir": dir_s,
            "url": "https://evil.example.com/a.png",
        })))
        .expect("a foreign host is an answer");
        assert!(!resp.ok);
        let error = resp.error.clone().unwrap_or_default();
        assert!(error.starts_with("outside:"), "{error}");
        // 失败响应里 data 与顶层共享同一个 error，模型两处读到的都一样。
        let data = resp.data.expect("data");
        assert_eq!(data["error"], json!(error));
        assert!(data["path"].is_null());
        // 域名被拒时绝不建目录、绝不写文件。
        assert!(!dir.join("media").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 401/403 就是 rkey 过期：文案要直说，而不是一句泛泛的下载失败。
    #[test]
    fn expired_links_say_rkey_expired() {
        let url = "https://multimedia.nt.qq.com.cn/download?rkey=old";
        for status in [401u16, 403] {
            let text = image_status_error(url, status);
            assert!(text.contains("rkey expired or forbidden"), "{text}");
            assert!(text.contains(&format!("HTTP {status}")), "{text}");
            assert!(text.contains("ask the sender to resend"), "{text}");
        }
        assert!(image_status_error(url, 404).contains("image not found"));
        assert!(image_status_error(url, 500).contains("download failed"));
        assert!(
            image_too_large(IMAGE_FETCH_MAX_BYTES as u64 + 1).contains("image too large"),
            "the cap must be named"
        );
    }

    // 12MB 上限：`Content-Length` 已经超限时连 body 都不用读。
    #[test]
    fn oversized_content_length_is_refused_before_reading() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                        IMAGE_FETCH_MAX_BYTES + 1
                    )
                    .as_bytes(),
                );
            }
        });
        let error = image_fetch_bytes(&format!("http://{addr}/huge.png"))
            .expect_err("an oversized image must be refused");
        assert!(error.starts_with("image too large:"), "{error}");
    }

    // 节点必须进 handle() 分发（kernel 只经 handle() 调插件）。
    #[test]
    fn handle_dispatches_the_fetch_node() {
        let dir = temp_dir();
        let resp = handle(&req(json!({
            "node_id": "qq_fetch_image_url",
            "data_dir": dir.to_str().unwrap_or_default(),
            "url": "https://evil.example.com/a.png",
        })))
        .expect("dispatch");
        assert_eq!(resp.node_id, "qq_fetch_image_url");
        assert!(!resp.ok);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 文档表：节点必须在 docs 里且 agent_accessible（kernel 只认这个标志）。
    #[test]
    fn docs_mark_the_fetch_node_agent_accessible() {
        let node = docs_value()
            .nodes
            .into_iter()
            .find(|node| node.id == "qq_fetch_image_url")
            .expect("qq_fetch_image_url must be documented");
        assert!(node.agent_accessible, "agent 必须能把图片链接落盘");
        assert!(
            node.summary.contains("先落盘"),
            "summary must say the purpose: {}",
            node.summary
        );
        assert!(
            node.summary.contains("outside") && node.summary.contains("12MB"),
            "summary must name the host gate and the size cap: {}",
            node.summary
        );
        assert_eq!(
            node.input_schema["properties"]["node_id"]["const"],
            "qq_fetch_image_url"
        );
        assert!(node.input_schema["properties"].get("url").is_some());
        let data = &node.output_schema["properties"]["data"]["properties"];
        for field in ["path", "sha256", "bytes", "mime", "error"] {
            assert!(data.get(field).is_some(), "data.{field} must be declared");
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════
// 图片入站：正文里的 `[image: url]` 要原样交给 kernel（多模态 content part）。
// ═══════════════════════════════════════════════════════════════════════
#[cfg(test)]
mod image_url_tests {
    use super::*;

    fn msg(text: &str) -> IncomingMessage {
        IncomingMessage {
            message_type: "group".to_string(),
            sender_id: "123456".to_string(),
            user_id: "789".to_string(),
            message: text.to_string(),
            message_id: Some(1),
            reply_to_msg_id: None,
            sender_name: None,
            sender_role: None,
            sent_at_ms: None,
            raw_event: None,
        }
    }

    #[test]
    fn collect_returns_urls_in_order() {
        let urls = collect_image_urls("前 [image: https://a/1.png] 中 [image: https://a/2.jpg] 后");
        assert_eq!(urls, vec!["https://a/1.png", "https://a/2.jpg"]);
    }

    #[test]
    fn collect_ignores_placeholders_without_url() {
        let urls = collect_image_urls("[image file: abc.image] [image] [sticker]");
        assert!(urls.is_empty());
    }

    #[test]
    fn collect_tolerates_unterminated_and_empty_markers() {
        assert!(collect_image_urls("[image: https://a/1.png").is_empty());
        assert!(collect_image_urls("[image:   ]").is_empty());
        assert!(collect_image_urls("没有图").is_empty());
    }

    // 图片地址必须随 envelope 一起交出去，否则 kernel 根本不知道有图。
    #[test]
    fn build_envelope_carries_image_urls() {
        let env: Value =
            serde_json::from_str(&build_envelope(&msg("看这个 [image: https://a/1.png]"))).unwrap();
        let urls = env["images"].as_array().expect("images array");
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0], "https://a/1.png");
        let display = env["display"].as_str().unwrap_or_default();
        assert!(display.contains("[image: https://a/1.png]"), "{display}");
    }

    #[test]
    fn build_envelope_without_images_still_has_the_field() {
        let env: Value = serde_json::from_str(&build_envelope(&msg("纯文字"))).unwrap();
        let urls = env["images"].as_array().expect("images array");
        assert!(urls.is_empty());
    }

    // 默认文案是"本群不允许发言"；开启后的文案明确"被 @ 不是发言理由"。
    #[test]
    fn default_policy_text_matches_the_boolean_switch() {
        let disabled = policy_text(false);
        assert_eq!(disabled, POLICY_TEXT_DISABLED);
        assert!(disabled.contains("不允许你发言"), "{disabled}");
        assert!(disabled.contains("不要调用 qq_send"), "{disabled}");

        let enabled = policy_text(true);
        assert_eq!(enabled, POLICY_TEXT_ENABLED);
        assert!(enabled.contains("允许你发言"), "{enabled}");
        assert!(enabled.contains("不要求你回应"), "{enabled}");
        assert!(enabled.contains("被 @ 或被点名不是发言理由"), "{enabled}");
        assert!(enabled.contains("没有正面价值就保持沉默"), "{enabled}");
    }
}

// ═══════════════════════════════════════════════════════════════════════
// B 前半段：hint 不许再把"沉默"当默认。
//
// 线上实测：改了策略之后，普通群聊 100 个回合只回 3 次，连 @ 都会漏答
// （8 次 @ 里 5 次 1.5 秒内直接 suspend、零工具调用）。原因是 hint 里还留着
// "For images, stickers, casual chat, or ambiguous messages: suspend immediately
// — do NOT call any kernel tool"，而它排在策略段之后（越靠后越强势）。
// 现在只保留"这类消息不要调用内核自省工具"，是否回复交给策略行。
// ═══════════════════════════════════════════════════════════════════════
#[cfg(test)]
mod channel_hint_tests {
    use super::*;

    fn hint() -> String {
        docs_value().system_hint.expect("qq must ship a system hint")
    }

    // The channel hint carries mechanics only. Personality lives in the
    // runtime's persona (soul), so style and "when to speak" must not appear
    // here — a second copy in a plugin drifts from the real persona.
    #[test]
    fn the_hint_carries_mechanics_not_personality() {
        let hint = hint();
        for required in [
            "qq_send",
            "{\"node_id\":\"suspend\"}",
            "msg=<id>",
            "reply_to",
            "{setting:bot_uin}",
            "qq_set_group_memory",
            "[CQ:at,qq=<uid>]",
            "[CQ:image,file=<url>]",
            "[muted: ...]",
        ] {
            assert!(hint.contains(required), "hint must mention {required:?}: {hint}");
        }
        for forbidden in ["【说话方式】", "【被说的时候】", "别抬杠", "像群里的人一样自然聊天"] {
            let present = hint.contains(forbidden);
            assert!(!present, "personality belongs in the persona, not here: {forbidden:?}");
        }
    }

    // Short enough to stay a channel card rather than a manual. The cap moved
    // from 900 to 1000 for the【先看是哪个渠道】paragraph: the card is injected
    // into every session, so it must say which channel it is talking about (and
    // that a Feishu session keeps its JSON envelope) before it forbids anything.
    // It moved from 1000 to 1300 for the【贴表情】paragraph: the message-reaction
    // recipe (endpoint + body + how to confirm the like landed) cannot be said
    // in fewer words without dropping the part the model actually needs.
    #[test]
    fn the_hint_stays_a_channel_card() {
        let hint = hint();
        assert!(
            hint.chars().count() < 1300,
            "channel hint must stay short: {} chars",
            hint.chars().count()
        );
    }
}

// ═══════════════════════════════════════════════════════════════════════
// 判权：谁能改本群策略 / 记忆。
//
// 规则在插件（kernel 不认识群主/管理员）；"谁在要求"由 kernel 通过
// payload.__meta 转交（模型伪造不了）。角色从 get_group_member_list 取，
// 10 分钟缓存；查不到就拒绝（fail closed）。
// ═══════════════════════════════════════════════════════════════════════
#[cfg(test)]
mod auth_tests {
    use super::test_support::temp_dir;
    use super::*;

    /// 起一个最小 OneBot HTTP stub，只回 get_group_member_list。
    fn member_stub(roles: &'static [(&'static str, &'static str)]) -> String {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            for _ in 0..4 {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let members: Vec<Value> = roles
                    .iter()
                    .map(|(uid, role)| json!({ "user_id": uid.parse::<i64>().unwrap_or(0), "role": role }))
                    .collect();
                let body = json!({ "status": "ok", "retcode": 0, "data": members }).to_string();
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(body.as_bytes());
            }
        });
        format!("http://{addr}")
    }

    fn req_with_meta(
        node: &str,
        dir: &std::path::Path,
        group: &str,
        actor: &str,
        url: &str,
    ) -> NodeRequest {
        serde_json::from_value(json!({
            "node_id": node,
            "data_dir": dir.to_str().unwrap_or_default(),
            "group": group,
            "mode": "chatty",
            "payload": {
                "onebot_url": url,
                "__meta": { "actor": format!("qq:{actor}"), "target": format!("group:{group}") }
            }
        }))
        .expect("NodeRequest")
    }

    // 批准迭代的渠道策略：操作员名单、或群主/管理员；普通成员不授予。
    #[test]
    fn approve_iteration_capability_follows_operator_list_and_room_role() {
        let operators = vec!["1751557948".to_string()];
        assert!(approve_iteration_decision(None, "1751557948", &operators));
        assert!(approve_iteration_decision(
            Some("owner"),
            "1001",
            &operators
        ));
        assert!(approve_iteration_decision(
            Some("Admin"),
            "1002",
            &operators
        ));
        assert!(!approve_iteration_decision(
            Some("member"),
            "1003",
            &operators
        ));
        assert!(!approve_iteration_decision(None, "1003", &operators));
        // 空名单 + 报不出角色 → 不授予（安全默认）。
        assert!(!approve_iteration_decision(None, "1003", &[]));
    }

    // 没有 __meta（CLI / 运维直接 invoke）→ 视为操作员，放行。
    #[test]
    fn cli_invoke_without_meta_is_allowed() {
        let dir = temp_dir();
        let req: NodeRequest = serde_json::from_value(json!({
            "node_id": "qq_set_reply_policy",
            "data_dir": dir.to_str().unwrap_or_default(),
            "group": "800001",
            "mode": "quiet",
        }))
        .expect("req");
        let resp = handle_qq_set_reply_policy(&req).expect("operator path must work");
        assert!(resp.ok);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 群主 / 管理员可以改本群策略。
    #[test]
    fn owner_and_admin_can_change_their_group() {
        let dir = temp_dir();
        let url = member_stub(&[("1001", "owner"), ("2002", "admin"), ("3003", "member")]);
        for (actor, group) in [("1001", "800002"), ("2002", "800003")] {
            let req = req_with_meta("qq_set_reply_policy", &dir, group, actor, &url);
            let resp = handle_qq_set_reply_policy(&req).unwrap_or_else(|e| panic!("{actor}: {e}"));
            assert!(resp.ok, "{actor}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Memory is the agent's own memo: a plain member's message in the same
    // group may trigger a write (no owner/admin gate), cross-group may not.
    #[test]
    fn agent_may_write_memory_for_the_originating_group_only() {
        let dir = temp_dir();
        let req: NodeRequest = serde_json::from_value(json!({
            "node_id": "qq_set_group_memory",
            "data_dir": dir.to_str().unwrap_or_default(),
            "group": "800004",
            "memory": "这个群喜欢玩笑，别太正式",
            "payload": {
                "__meta": { "actor": "qq:3003", "target": "group:800004" }
            }
        }))
        .expect("req");
        let resp = handle_qq_set_group_memory(&req).expect("memory write must be allowed");
        assert!(resp.ok);
        assert_eq!(
            resp.data.as_ref().expect("data")["memory"],
            "这个群喜欢玩笑，别太正式"
        );

        // A memory write aimed at another group is refused.
        let cross: NodeRequest = serde_json::from_value(json!({
            "node_id": "qq_set_group_memory",
            "data_dir": dir.to_str().unwrap_or_default(),
            "group": "800005",
            "memory": "别的群",
            "payload": {
                "__meta": { "actor": "qq:3003", "target": "group:800004" }
            }
        }))
        .expect("req");
        let err = handle_qq_set_group_memory(&cross).expect_err("cross-group must be refused");
        assert_eq!(
            err,
            "you can only change the memory of the group this message came from"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 普通群员不能改，且错误文本要说清原因。
    #[test]
    fn plain_member_is_rejected() {
        let dir = temp_dir();
        let url = member_stub(&[("1001", "owner"), ("3003", "member")]);
        let req = req_with_meta("qq_set_reply_policy", &dir, "800004", "3003", &url);
        let err = handle_qq_set_reply_policy(&req).expect_err("member must be rejected");
        assert_eq!(
            err,
            "only the group owner or an admin can change this group's reply policy"
        );
        // 被拒时不许落盘。
        let touched = policies_path(Some(dir.to_str().unwrap_or_default())).exists();
        assert!(!touched, "a rejected write must not create the file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 角色查不到（接口失败 / 群里没这个人）→ 拒绝（fail closed）。
    #[test]
    fn unknown_role_is_denied() {
        let dir = temp_dir();
        let url = member_stub(&[("1001", "owner")]);
        let req = req_with_meta("qq_set_reply_policy", &dir, "800005", "9999", &url);
        let err = handle_qq_set_reply_policy(&req).expect_err("unknown actor must be denied");
        let mentions_permission = err.contains("owner or an admin");
        assert!(mentions_permission, "err: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 不能改「别的群」的策略（模型被诱导时拦住）。
    #[test]
    fn cannot_touch_a_group_other_than_the_originating_one() {
        let dir = temp_dir();
        let url = member_stub(&[("1001", "owner")]);
        let mut req = req_with_meta("qq_set_reply_policy", &dir, "800006", "1001", &url);
        // 消息来自 800006，但要求改 800007。
        req.payload
            .as_mut()
            .and_then(|p| p.get_mut("__meta"))
            .and_then(|m| m.as_object_mut())
            .map(|m| m.insert("target".to_string(), json!("group:800007")));
        let err = handle_qq_set_reply_policy(&req).expect_err("cross-group write must be denied");
        let explains =
            err.contains("only change the reply policy of the group this message came from");
        assert!(explains, "err: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 全局 default 只认运营白名单；白名单为空时连群主也不行。
    #[test]
    fn global_default_requires_the_operator_allowlist() {
        let dir = temp_dir();
        let url = member_stub(&[("1001", "owner")]);
        let req: NodeRequest = serde_json::from_value(json!({
            "node_id": "qq_set_reply_policy",
            "data_dir": dir.to_str().unwrap_or_default(),
            "mode": "quiet",
            "payload": { "onebot_url": url, "__meta": { "actor": "qq:1001" } }
        }))
        .expect("req");
        let err = handle_qq_set_reply_policy(&req).expect_err("global change must need allowlist");
        let mentions_operators = err.contains("qq_operators.json");
        assert!(mentions_operators, "err: {err}");

        // 把 1001 加进白名单后放行。
        std::fs::write(dir.join("qq_operators.json"), r#"{"operators":["1001"]}"#)
            .expect("write allowlist");
        let resp = handle_qq_set_reply_policy(&req).expect("allowlisted operator may change it");
        assert!(resp.ok);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 记忆是 agent 自己的备忘：普通群员的消息也能触发写入（同群），
    // 但策略写入仍然要 owner/admin —— 它改变的是群里所有人看到的行为。
    #[test]
    fn memory_is_self_written_but_policy_stays_gated() {
        let dir = temp_dir();
        let url = member_stub(&[("1001", "owner"), ("3003", "member")]);
        let mut req = req_with_meta("qq_set_group_memory", &dir, "800008", "3003", &url);
        req.memory = Some("x".to_string());
        let resp = handle_qq_set_group_memory(&req).expect("the agent may keep its own memo");
        assert!(resp.ok);

        // 同一个普通群员改策略 → 仍被拒。
        let policy = req_with_meta("qq_set_reply_policy", &dir, "800008", "3003", &url);
        let err = handle_qq_set_reply_policy(&policy).expect_err("policy stays gated");
        assert!(err.contains("owner or an admin"), "err: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ═══════════════════════════════════════════════════════════════════════
// 存图：群消息图片落盘（`data/media/<群号>/`，配置 data/qq_media_archive.json）。
// 这里只测纯函数 + 目录拼装，不发任何网络请求（下载分支靠 eprintln 降级）。
// ═══════════════════════════════════════════════════════════════════════
#[cfg(test)]
mod media_archive_tests {
    use super::test_support::temp_dir;
    use super::*;

    fn write_config(dir: &std::path::Path, body: &str) {
        std::fs::write(dir.join("qq_media_archive.json"), body).expect("write media archive config");
    }

    // 缺文件 / 空对象 / 只给一部分字段 → 其余字段都是缺省值。
    #[test]
    fn config_defaults_to_enabled_and_all_groups() {
        let dir = temp_dir();
        let dir_s = dir.to_str().unwrap_or_default();
        let config = media_archive_config(Some(dir_s));
        assert!(config.enabled, "缺配置时默认开启");
        assert_eq!(config.groups, vec!["*".to_string()]);
        assert!(config.dir.is_empty(), "dir 缺省为空 → data/media");

        write_config(&dir, "{}");
        let config = media_archive_config(Some(dir_s));
        assert!(config.enabled);
        assert_eq!(config.groups, vec!["*".to_string()]);

        // 只写 groups：enabled 仍然是缺省的 true；只写 enabled：groups 仍是 ["*"]。
        write_config(&dir, r#"{"groups":["12345"]}"#);
        let config = media_archive_config(Some(dir_s));
        assert!(config.enabled);
        assert_eq!(config.groups, vec!["12345".to_string()]);
        assert!(config.dir.is_empty());
        write_config(&dir, r#"{"enabled":false}"#);
        let config = media_archive_config(Some(dir_s));
        assert!(!config.enabled);
        assert_eq!(config.groups, vec!["*".to_string()]);

        // 坏 JSON → 默认（配置坏了也不能把收消息拖下水）。
        write_config(&dir, "{not json");
        let config = media_archive_config(Some(dir_s));
        assert!(config.enabled);
        assert_eq!(config.groups, vec!["*".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // groups 判定：`*` = 全部群；否则按群号精确匹配（条目两侧空白忽略）。
    #[test]
    fn group_filter_accepts_star_or_exact_id() {
        let all = vec!["*".to_string()];
        assert!(media_archive_group_allowed(&all, "123456"));
        let only = vec!["123456".to_string(), " 999 ".to_string()];
        assert!(media_archive_group_allowed(&only, "123456"));
        assert!(media_archive_group_allowed(&only, "999"), "条目两侧空白要忽略");
        assert!(!media_archive_group_allowed(&only, "123457"));
        assert!(!media_archive_group_allowed(&[], "123456"), "空列表 = 一个群都不存");
    }

    // 扩展名只看 URL 路径（查询串 / 锚点不参与），认不出就 bin。
    #[test]
    fn ext_comes_from_url_path() {
        assert_eq!(media_archive_ext("https://a/b/c.PNG"), "png");
        assert_eq!(media_archive_ext("https://a/b/c.jpg?x=1.png"), "jpg");
        assert_eq!(media_archive_ext("https://a/b/c.jpeg#frag"), "jpeg");
        assert_eq!(media_archive_ext("https://a/c.gif"), "gif");
        assert_eq!(media_archive_ext("https://a/c.webp"), "webp");
        assert_eq!(media_archive_ext("https://a/c.bmp"), "bmp");
        assert_eq!(media_archive_ext("https://a/c.avif"), "bin");
        assert_eq!(media_archive_ext("https://a/c"), "bin");
        assert_eq!(media_archive_ext(""), "bin");
    }

    // 文件名形状：{now_ms}_{user_id}_{message_id_or_0}_{index}.{ext}
    #[test]
    fn file_name_follows_the_documented_shape() {
        let name =
            media_archive_file_name(1_700_000_000_000, "789", Some(42), 0, "https://a/1.png");
        assert_eq!(name, "1700000000000_789_42_0.png");
        // 没有 message_id 用 0；user_id 里的分隔符收成下划线（挡路径穿越）。
        let name = media_archive_file_name(1, "78/9", None, 2, "https://a/x");
        assert_eq!(name, "1_78_9_0_2.bin");
    }

    // 关闭 / 群不在名单 / 私聊 → None，且一个目录都不建。
    #[test]
    fn disabled_or_unlisted_group_returns_none() {
        let dir = temp_dir();
        let dir_s = dir.to_str().unwrap_or_default();
        let disabled = MediaArchiveConfig {
            enabled: false,
            ..MediaArchiveConfig::default()
        };
        assert!(media_archive_plan(Some(dir_s), &disabled, "group", "1").is_none());
        assert!(media_archive_prepare_dir(Some(dir_s), &disabled, "group", "1").is_none());

        let listed = MediaArchiveConfig {
            groups: vec!["2".to_string()],
            ..MediaArchiveConfig::default()
        };
        assert!(media_archive_prepare_dir(Some(dir_s), &listed, "group", "1").is_none());
        assert!(media_archive_prepare_dir(Some(dir_s), &listed, "private", "2").is_none());
        assert!(!dir.join("media").exists(), "跳过时不应创建目录");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 目录拼装：缺省 dir → <data_dir>/media/<群号>，显式 dir → <dir>/<群号>，
    // 并且 create_dir_all 真的把目录建出来。
    #[test]
    fn group_dir_is_created_under_the_data_dir() {
        let dir = temp_dir();
        let dir_s = dir.to_str().unwrap_or_default();
        let config = MediaArchiveConfig::default();
        let group_dir = media_archive_prepare_dir(Some(dir_s), &config, "group", "123456")
            .expect("enabled archive should prepare a dir");
        assert_eq!(group_dir, dir.join("media").join("123456"));
        assert!(group_dir.is_dir(), "目录必须真的被创建");

        let explicit = dir.join("pics");
        let config = MediaArchiveConfig {
            dir: explicit.to_str().unwrap_or_default().to_string(),
            ..MediaArchiveConfig::default()
        };
        let group_dir = media_archive_prepare_dir(Some(dir_s), &config, "group", "42")
            .expect("explicit dir should win");
        assert_eq!(group_dir, explicit.join("42"));
        assert!(group_dir.is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 一个只发一次固定字节的极简 HTTP stub，用来覆盖下载线程本体。
    fn serve_once(body: &'static [u8]) -> String {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                        body.len()
                    )
                    .as_bytes(),
                );
                let _ = stream.write_all(body);
            }
        });
        format!("http://{addr}/a.png")
    }

    // 下载线程本体：写到给定路径，内容原样落盘。
    #[test]
    fn fetch_all_writes_the_downloaded_bytes() {
        let dir = std::env::temp_dir().join(format!("qq-media-fetch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let target = dir.join("one.png");
        media_archive_fetch_all(&[(serve_once(b"PNGDATA"), target.clone())]);
        assert_eq!(std::fs::read(&target).expect("read"), b"PNGDATA");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 一张失败不能拖垮其余：后面的图仍然落盘。
    #[test]
    fn fetch_all_keeps_going_after_a_failure() {
        let dir = std::env::temp_dir().join(format!("qq-media-fail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let good = dir.join("good.png");
        media_archive_fetch_all(&[
            ("http://127.0.0.1:1/none.png".to_string(), dir.join("bad.png")),
            (serve_once(b"OK"), good.clone()),
        ]);
        assert_eq!(std::fs::read(&good).expect("good read"), b"OK");
        assert!(!dir.join("bad.png").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 非群消息 / 没有图：直接跳过，不读配置、更不发网络请求。
    #[test]
    fn spawn_skips_non_group_and_empty_urls() {
        let urls = vec!["https://example.invalid/a.png".to_string()];
        assert!(spawn_media_archive("private", "1", "2", Some(3), &urls).is_none());
        assert!(spawn_media_archive("group", "1", "2", Some(3), &[]).is_none());
    }
}

// ═══════════════════════════════════════════════════════════════════════
// 出站记录（qq_sent）：qq_send 追加、qq_get_sent 读回。只走一条固定路径。
// ═══════════════════════════════════════════════════════════════════════
#[cfg(test)]
mod sent_history_tests {
    use super::test_support::temp_dir;
    use super::*;

    fn req(value: Value) -> NodeRequest {
        serde_json::from_value(value).expect("NodeRequest")
    }

    fn data_of(resp: &NodeResponse) -> Value {
        resp.data.clone().unwrap_or(Value::Null)
    }

    // 路径只由群号拼出来：`<data_dir>/qq_sent/<群号>.jsonl`，没有第二个入口。
    #[test]
    fn history_path_is_built_from_the_group_id_only() {
        let dir = temp_dir();
        let dir_s = dir.to_str().unwrap_or_default();
        assert_eq!(
            sent_history_path(Some(dir_s), "123456"),
            dir.join("qq_sent").join("123456.jsonl")
        );
        // 私聊目标落到 private-<uid>，和群分开。
        assert_eq!(sent_history_bucket(TargetKind::Group, 123456), "123456");
        assert_eq!(sent_history_bucket(TargetKind::Private, 789), "private-789");
        // 路径穿越没有意义：分隔符在拼文件名之前就收成下划线。
        let escaped = sent_history_path(Some(dir_s), "../../etc/passwd");
        assert_eq!(escaped.parent(), Some(dir.join("qq_sent").as_path()));
        let name = escaped
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_string();
        assert!(!name.contains('/') && !name.contains(".."), "{name}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 追加 → 读回；按时间升序；坏行跳过；文件不存在是空数组。
    #[test]
    fn append_and_read_roundtrip_keeps_order() {
        let dir = temp_dir();
        let dir_s = dir.to_str().unwrap_or_default();
        assert!(
            read_sent_history(Some(dir_s), "42", 50).is_empty(),
            "缺文件 = 没有历史 = 空数组"
        );

        record_sent_message(Some(dir_s), "group:42", "42", "第一条", Some(1));
        record_sent_message(Some(dir_s), "group:42", "42", "第二条", None);
        let items = read_sent_history(Some(dir_s), "42", 50);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].message, "第一条");
        assert_eq!(items[1].message, "第二条");
        assert!(items[0].at_ms <= items[1].at_ms, "升序");
        assert_eq!(items[0].msg_id, Some(1));
        assert_eq!(items[1].msg_id, None, "渠道没给 message_id 就是 null");

        // 只给尾部 limit 条，仍保持升序；limit = 0 一条都不给。
        let tail = read_sent_history(Some(dir_s), "42", 1);
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].message, "第二条");
        assert!(read_sent_history(Some(dir_s), "42", 0).is_empty());

        // 坏行不会让整份历史读不出来。
        let path = sent_history_path(Some(dir_s), "42");
        let mut body = std::fs::read_to_string(&path).expect("read history");
        body.push_str("{not json\n");
        std::fs::write(&path, body).expect("write history");
        assert_eq!(read_sent_history(Some(dir_s), "42", 50).len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 写盘失败不能影响发送：记录函数自己吞掉错误。
    #[test]
    fn write_failure_is_not_fatal() {
        let dir = temp_dir();
        // 普通文件占住 `qq_sent`，create_dir_all 必然失败。
        std::fs::write(dir.join("qq_sent"), b"not a directory").expect("occupy qq_sent");
        let dir_s = dir.to_str().unwrap_or_default();
        record_sent_message(Some(dir_s), "group:1", "1", "x", None);
        assert!(read_sent_history(Some(dir_s), "1", 10).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // limit 解析：缺省 50、上限 500、数字字符串也认、负数/非数字报错。
    #[test]
    fn limit_defaults_and_is_capped() {
        assert_eq!(node_limit_arg(None, None), Ok(SENT_HISTORY_DEFAULT_LIMIT));
        assert_eq!(node_limit_arg(Some(&json!({})), None), Ok(50));
        assert_eq!(node_limit_arg(Some(&json!({ "limit": 3 })), None), Ok(3));
        assert_eq!(node_limit_arg(Some(&json!({ "limit": "7" })), None), Ok(7));
        assert_eq!(node_limit_arg(Some(&json!({ "limit": 10_000 })), None), Ok(500));
        assert_eq!(node_limit_arg(Some(&json!({ "limit": null })), None), Ok(50));
        // 顶层字段（直接 invoke）同样生效，payload 优先。
        assert_eq!(node_limit_arg(None, Some(&json!(9))), Ok(9));
        assert_eq!(
            node_limit_arg(Some(&json!({ "limit": 2 })), Some(&json!(9))),
            Ok(2)
        );
        let err = node_limit_arg(Some(&json!({ "limit": -1 })), None).expect_err("负数");
        assert!(err.contains("limit must be a non-negative integer"), "{err}");
        let err = node_limit_arg(Some(&json!({ "limit": "many" })), None).expect_err("非数字");
        assert!(err.contains("limit must be a non-negative integer"), "{err}");
    }

    // 节点：group 必填、`group:<id>` 前缀也认、经 handle() 分发。
    #[test]
    fn node_requires_group_and_dispatches() {
        let dir = temp_dir();
        let dir_s = dir.to_str().unwrap_or_default();
        let err = handle(&req(json!({ "node_id": "qq_get_sent", "data_dir": dir_s })))
            .expect_err("group is required");
        assert_eq!(err, "group is required for qq_get_sent");
        let blank = req(json!({ "node_id": "qq_get_sent", "data_dir": dir_s, "group": "   " }));
        assert_eq!(
            handle(&blank).expect_err("blank group"),
            "group is required for qq_get_sent"
        );

        record_sent_message(Some(dir_s), "group:555", "555", "hi", Some(9));
        for group in ["555", "group:555", " group:555 "] {
            let resp = handle(&req(json!({
                "node_id": "qq_get_sent",
                "data_dir": dir_s,
                "group": group,
            })))
            .expect("dispatch");
            assert_eq!(resp.node_id, "qq_get_sent");
            assert!(resp.ok);
            assert_eq!(
                data_of(&resp)["items"].as_array().map(Vec::len),
                Some(1),
                "{group}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ═══════════════════════════════════════════════════════════════════════
// 入站记录（qq_events）：去重之后的每条入站消息落一行，qq_count_messages
// 在那条路径上数条数（区间过滤 + 文件不存在 = 0 条）。
// ═══════════════════════════════════════════════════════════════════════
#[cfg(test)]
mod event_log_tests {
    use super::test_support::temp_dir;
    use super::*;

    fn req(value: Value) -> NodeRequest {
        serde_json::from_value(value).expect("NodeRequest")
    }

    fn data_of(resp: &NodeResponse) -> Value {
        resp.data.clone().unwrap_or(Value::Null)
    }

    // 路径只由 bucket 拼出来：`<data_dir>/qq_events/<bucket>.jsonl`，分隔符收成下划线。
    #[test]
    fn log_path_is_built_from_the_bucket_only() {
        let dir = temp_dir();
        let dir_s = dir.to_str().unwrap_or_default();
        assert_eq!(
            event_log_path(Some(dir_s), "123456"),
            dir.join("qq_events").join("123456.jsonl")
        );
        assert_eq!(event_log_bucket("group", "123456"), "123456");
        assert_eq!(event_log_bucket("private", "789"), "private-789");
        let escaped = event_log_path(Some(dir_s), "../etc/passwd");
        assert_eq!(escaped.parent(), Some(dir.join("qq_events").as_path()));
        let name = escaped
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_string();
        assert!(!name.contains('/') && !name.contains(".."), "{name}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 时间边界：unix ms、数字字符串、UTC 日期都认；空 / null = 不设界；
    // 其它写法给可读错误。
    #[test]
    fn time_bounds_accept_ms_and_utc_date_strings() {
        assert_eq!(node_time_bound_arg(None, None, "since"), Ok(None));
        assert_eq!(
            node_time_bound_arg(Some(&json!({ "since": null })), None, "since"),
            Ok(None)
        );
        assert_eq!(
            node_time_bound_arg(Some(&json!({ "since": "  " })), None, "since"),
            Ok(None)
        );
        assert_eq!(
            node_time_bound_arg(Some(&json!({ "since": 1_700_000_000_000i64 })), None, "since"),
            Ok(Some(1_700_000_000_000))
        );
        assert_eq!(
            node_time_bound_arg(Some(&json!({ "since": "1700000000000" })), None, "since"),
            Ok(Some(1_700_000_000_000))
        );
        // 日期按 UTC：1970-01-01 00:00:00 → 0；1970-01-02 → 86_400_000。
        assert_eq!(parse_utc_time_bound("1970-01-01"), Some(0));
        assert_eq!(parse_utc_time_bound("1970-01-01 00:00:01"), Some(1_000));
        assert_eq!(parse_utc_time_bound("1970-01-02"), Some(86_400_000));
        assert_eq!(parse_utc_time_bound("1970-01-01 00:00:00"), Some(0));
        assert_eq!(parse_utc_time_bound("not a date"), None);
        assert_eq!(parse_utc_time_bound("1970-01-01 00:00"), None);

        // 顶层字段（直接 invoke）也认，payload 优先。
        assert_eq!(
            node_time_bound_arg(None, Some(&json!(5)), "until"),
            Ok(Some(5))
        );
        assert_eq!(
            node_time_bound_arg(Some(&json!({ "until": 7 })), Some(&json!(5)), "until"),
            Ok(Some(7))
        );
        let err = node_time_bound_arg(Some(&json!({ "since": "yesterday" })), None, "since")
            .expect_err("unparseable time must be rejected");
        assert!(
            err.starts_with("since must be unix ms or a UTC date string"),
            "{err}"
        );
        let err = node_time_bound_arg(Some(&json!({ "since": true })), None, "since")
            .expect_err("a boolean is not a time");
        assert!(err.starts_with("since must be"), "{err}");
    }

    // 文件不存在 = 0 条（不是错误）：ok=true，first_ms / last_ms 为 null。
    #[test]
    fn missing_log_is_zero_messages_not_an_error() {
        let dir = temp_dir();
        let dir_s = dir.to_str().unwrap_or_default();
        let resp = handle(&req(json!({
            "node_id": "qq_count_messages",
            "data_dir": dir_s,
            "group": "900001",
        })))
        .expect("dispatch");
        assert_eq!(resp.node_id, "qq_count_messages");
        assert!(resp.ok, "{resp:?}");
        let data = data_of(&resp);
        assert_eq!(data["group"], "900001");
        assert_eq!(data["count"], 0);
        assert!(data["first_ms"].is_null());
        assert!(data["last_ms"].is_null());
        assert!(resp.error.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 落盘 → 数条数：全部、区间过滤（两端都含）、坏行跳过、first/last 是区间里的最早 / 最晚。
    #[test]
    fn counting_filters_by_range_and_skips_bad_lines() {
        let dir = temp_dir();
        let dir_s = dir.to_str().unwrap_or_default();
        let bucket = event_log_bucket("group", "900002");
        for at_ms in [1_000i64, 2_000, 3_000] {
            record_inbound_event_at(
                Some(dir_s),
                &bucket,
                Some("900002"),
                "789",
                Some(at_ms),
                at_ms,
            );
        }
        // 手插一条坏行：一条坏记录不能让整份日志读不出来。
        let path = event_log_path(Some(dir_s), &bucket);
        let mut body = std::fs::read_to_string(&path).expect("read event log");
        body.push_str("{not json\n");
        std::fs::write(&path, body).expect("write event log");

        // 全部：3 条，first/last 是 1000 / 3000。
        let all = handle(&req(json!({
            "node_id": "qq_count_messages",
            "data_dir": dir_s,
            "group": "900002",
        })))
        .expect("count all");
        assert!(all.ok, "{all:?}");
        let data = data_of(&all);
        assert_eq!(data["count"], 3, "{data}");
        assert_eq!(data["first_ms"], 1_000);
        assert_eq!(data["last_ms"], 3_000);

        // 区间过滤：两端都含。
        let ranged = handle(&req(json!({
            "node_id": "qq_count_messages",
            "data_dir": dir_s,
            "group": "900002",
            "since": 2_000,
            "until": 3_000,
        })))
        .expect("count ranged");
        let data = data_of(&ranged);
        assert_eq!(data["count"], 2, "{data}");
        assert_eq!(data["first_ms"], 2_000);
        assert_eq!(data["last_ms"], 3_000);

        // 只给 since：一条都不落在区间里 → 0 条，first/last 为 null。
        let none = handle(&req(json!({
            "node_id": "qq_count_messages",
            "data_dir": dir_s,
            "group": "900002",
            "since": 10_000,
        })))
        .expect("count none");
        let data = data_of(&none);
        assert_eq!(data["count"], 0, "{data}");
        assert!(data["first_ms"].is_null());
        assert!(data["last_ms"].is_null());

        // 日期字符串（UTC）也能当边界：1970-01-01 00:00:02 之后的最后一条。
        let dated = handle(&req(json!({
            "node_id": "qq_count_messages",
            "data_dir": dir_s,
            "group": "900002",
            "payload": { "since": "1970-01-01 00:00:02", "until": "1970-01-01 00:00:03" },
        })))
        .expect("count dated");
        let data = data_of(&dated);
        assert_eq!(data["count"], 2, "{data}");
        assert_eq!(data["first_ms"], 2_000);
        assert_eq!(data["last_ms"], 3_000);

        // 私聊桶单独一个文件，群号不会把私聊的记录数进来。
        record_inbound_event_at(Some(dir_s), "private-789", None, "789", None, 5_000);
        let direct = handle(&req(json!({
            "node_id": "qq_count_messages",
            "data_dir": dir_s,
            "group": "private-789",
        })))
        .expect("count private");
        assert_eq!(data_of(&direct)["count"], 1, "{direct:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // group 必填；写盘失败不报错也不影响收消息（记录是旁路）。
    #[test]
    fn group_is_required_and_write_failure_is_swallowed() {
        let dir = temp_dir();
        let dir_s = dir.to_str().unwrap_or_default();
        for request in [
            json!({ "node_id": "qq_count_messages", "data_dir": dir_s }),
            json!({ "node_id": "qq_count_messages", "data_dir": dir_s, "group": "   " }),
        ] {
            let err = handle(&req(request)).expect_err("group is required");
            assert_eq!(err, "group is required for qq_count_messages");
        }
        // `group:<id>` 前缀也认（模型常把 reply_target 整串抄过来）。
        let resp = handle(&req(json!({
            "node_id": "qq_count_messages",
            "data_dir": dir_s,
            "group": "group:900003",
        })))
        .expect("count with group: prefix");
        assert_eq!(data_of(&resp)["group"], "900003");

        // 普通文件占住 `qq_events` → create_dir_all 失败，记录函数自己吞掉错误。
        std::fs::write(dir.join("qq_events"), b"not a directory").expect("occupy qq_events");
        record_inbound_event(Some(dir_s), "900004", Some("900004"), "789", Some(1));
        let resp = handle(&req(json!({
            "node_id": "qq_count_messages",
            "data_dir": dir_s,
            "group": "900004",
        })))
        .expect("count after a failed write");
        assert_eq!(data_of(&resp)["count"], 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 文档：节点必须进 docs 且 agent_accessible（kernel 只认 docs 里的标志）。
    #[test]
    fn docs_mark_count_messages_agent_accessible() {
        let node = docs_value()
            .nodes
            .into_iter()
            .find(|node| node.id == "qq_count_messages")
            .expect("qq_count_messages must be documented");
        assert!(node.agent_accessible, "agent 必须能数入站消息");
        assert_eq!(
            node.input_schema["properties"]["node_id"]["const"],
            "qq_count_messages"
        );
        for field in ["group", "since", "until", "data_dir"] {
            assert!(
                node.input_schema["properties"].get(field).is_some(),
                "input {field} must be declared"
            );
        }
        let data = &node.output_schema["properties"]["data"]["properties"];
        for field in ["group", "count", "first_ms", "last_ms"] {
            assert!(data.get(field).is_some(), "data.{field} must be declared");
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════
// 合并转发（qq_get_forward_msg）：入站事件只有 `[chat history: id=<id>]`，
// 节点把那个 id 变成模型能读的文本。flatten 是纯函数，不发网络请求。
// ═══════════════════════════════════════════════════════════════════════
#[cfg(test)]
mod forward_tests {
    use super::*;

    fn sample_forward() -> Value {
        json!({
            "status": "ok",
            "retcode": 0,
            "data": {
                "messages": [
                    {
                        "sender": { "nickname": "小红", "card": "小明" },
                        "content": [
                            { "type": "text", "data": { "text": "你好" } },
                            { "type": "image", "data": { "url": "https://e/1.png" } }
                        ]
                    },
                    {
                        "sender": { "nickname": "小红", "card": "" },
                        "content": [
                            { "type": "at", "data": { "qq": "12345" } },
                            { "type": "face", "data": { "id": "1" } },
                            { "type": "text", "data": { "text": "看这个" } }
                        ]
                    },
                    {
                        "content": [{ "type": "text", "data": { "text": "无名字" } }]
                    }
                ]
            }
        })
    }

    // 群名片优先，空名片回落昵称，都没有就是「未知」；图片/表情/@ 都是占位符。
    #[test]
    fn flatten_renders_card_lines_and_placeholders() {
        let text = flatten_forward_nodes(&sample_forward());
        assert_eq!(
            text,
            "小明: 你好[图片]\n小红: [@12345][表情]看这个\n未知: 无名字"
        );
        assert_eq!(text.lines().count(), 3, "one line per node: {text}");

        // 裸数组（`messages` 本身就是数组）也要接受。
        let bare = json!(sample_forward()["data"]["messages"].clone());
        assert_eq!(flatten_forward_nodes(&bare), text);
    }

    // NapCat 常把节点正文放在 `message`（段数组）或 `raw_message`（CQ 字符串）：
    // 以前只读 `content`，结果每条都是「昵称: 」后面一片空。
    #[test]
    fn flatten_falls_back_to_message_and_raw_message() {
        let data = json!({
            "data": { "messages": [
                {
                    "sender": { "nickname": "甲" },
                    "message": [
                        { "type": "text", "data": { "text": "段数组正文" } },
                        { "type": "record", "data": {} }
                    ]
                },
                {
                    "sender": { "nickname": "乙" },
                    "raw_message": "  CQ 字符串正文  "
                },
                {
                    // content 为空串 → 继续看 message；message 也空 → raw_message。
                    "sender": { "nickname": "丙" },
                    "content": "   ",
                    "message": [],
                    "raw_message": "最后"
                },
                {
                    // 三个字段都缺：仍然是「未知」昵称 + 空正文，不 panic。
                    "content": []
                }
            ]}
        });
        assert_eq!(
            flatten_forward_nodes(&data),
            "甲: 段数组正文[语音]\n乙: CQ 字符串正文\n丙: 最后\n未知: "
        );
        // content 优先于 message / raw_message。
        let prefer = json!({"messages": [{
            "sender": { "card": "名片" },
            "content": [{ "type": "text", "data": { "text": "content 赢" } }],
            "message": [{ "type": "text", "data": { "text": "message" } }],
            "raw_message": "raw"
        }]});
        assert_eq!(flatten_forward_nodes(&prefer), "名片: content 赢");
    }

    // 正文既可以是段数组，也可以是字符串（直接 trim 返回）。
    #[test]
    fn flatten_segments_accepts_strings_and_arrays() {
        assert_eq!(
            flatten_forward_segments(Some(&json!("  纯文本正文 "))),
            "纯文本正文"
        );
        assert_eq!(flatten_forward_segments(Some(&json!("   "))), "");
        assert_eq!(flatten_forward_segments(None), "");
        assert_eq!(flatten_forward_segments(Some(&json!(42))), "");
        // 占位符渲染不变。
        assert_eq!(
            flatten_forward_segments(Some(&json!([
                { "type": "text", "data": { "text": "看图" } },
                { "type": "image", "data": { "url": "https://e/1.png" } },
                { "type": "face", "data": { "id": "1" } },
                { "type": "video", "data": {} },
                { "type": "file", "data": { "name": "a.txt" } },
                { "type": "reply", "data": { "id": "1" } },
                { "type": "poke", "data": {} }
            ]))),
            "看图[图片][表情][视频][文件: a.txt][引用][poke]"
        );
    }

    // 空的 message 列表 → 空字符串（不是 `<name>: ` 这种空行）。
    #[test]
    fn flatten_of_empty_message_list_is_empty() {
        assert_eq!(
            flatten_forward_nodes(&json!({"status":"ok","retcode":0,"data":{"messages":[]}})),
            ""
        );
        assert_eq!(flatten_forward_nodes(&json!({"data":{}})), "");
        assert_eq!(flatten_forward_nodes(&Value::Null), "");
    }

    // 没有 id 就走错误路径：不 panic、不发请求、错误文本直接可读。
    #[test]
    fn handle_without_id_reports_the_error_path() {
        let req: NodeRequest =
            serde_json::from_str(r#"{"node_id":"qq_get_forward_msg"}"#).expect("NodeRequest");
        let err = handle(&req).expect_err("missing id must be an error");
        assert_eq!(err, "id is required for qq_get_forward_msg");

        // 空白 id / 非标量 id 同样算缺。
        let blank: NodeRequest = serde_json::from_value(json!({
            "node_id": "qq_get_forward_msg",
            "payload": { "id": "   " }
        }))
        .expect("NodeRequest");
        // A numeric id is accepted (payload.id may be a number).
        let numeric: NodeRequest = serde_json::from_value(json!({
            "node_id": "qq_get_forward_msg",
            "payload": { "id": 123456 }
        }))
        .expect("NodeRequest");
        assert_eq!(forward_msg_id(&blank), None);
        assert_eq!(forward_msg_id(&numeric).as_deref(), Some("123456"));
    }

    // kernel 的 `check_agent_accessible` 只认 docs 里的标志。
    #[test]
    fn docs_mark_forward_node_agent_accessible() {
        let node = docs_value()
            .nodes
            .into_iter()
            .find(|node| node.id == "qq_get_forward_msg")
            .expect("qq_get_forward_msg must be documented");
        assert!(node.agent_accessible, "agent must be able to read a forward");
        assert_eq!(
            node.input_schema["properties"]["node_id"]["const"],
            "qq_get_forward_msg"
        );
        assert!(node.input_schema["properties"].get("id").is_some());
        assert!(node.input_schema["properties"].get("message_id").is_some());
        assert!(node.output_schema["properties"]["data"]["properties"]
            .get("text")
            .is_some());
    }
}

// ═══════════════════════════════════════════════════════════════════════
// 撤回（qq_recall）：OneBot v11 `delete_msg`。
//
// 三重约定：
//   1. `message_id` 字符串 / 数字 / `msg=<id>` 整串都接受；缺了报清楚。
//   2. 成功 → ok=true + message（撤的是哪一条）+ data（上游原响应）。
//   3. 失败（不是自己发的 / 消息不存在 / 上游超时）→ ok=false，`error`
//      **带上游原文**；不是本地 Err，因为调用方要的是事实。
// ═══════════════════════════════════════════════════════════════════════
#[cfg(test)]
mod recall_tests {
    use super::test_support::with_isolated_fixtures;
    use super::*;
    use std::sync::{Arc, Mutex};

    fn req(value: Value) -> NodeRequest {
        serde_json::from_value(value).expect("well-formed NodeRequest")
    }

    type SeenCalls = Arc<Mutex<Vec<(String, Value)>>>;

    /// 最小 OneBot stub：记录 (path, 参数)，`fail` 为真时回 `status: failed`。
    /// 只监听 127.0.0.1，不碰真网。
    fn spawn_fake_onebot(fail: bool) -> (String, SeenCalls) {
        let server = tiny_http::Server::http("127.0.0.1:0").expect("bind fake OneBot server");
        let port = server
            .server_addr()
            .to_ip()
            .expect("fake server must listen on an IP socket")
            .port();
        let seen: SeenCalls = Arc::new(Mutex::new(Vec::new()));
        let recorder = seen.clone();
        thread::spawn(move || {
            for mut request in server.incoming_requests() {
                let mut body = String::new();
                let _ = request.as_reader().read_to_string(&mut body);
                let params: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                recorder
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .push((request.url().to_string(), params));
                let reply = if fail {
                    json!({
                        "status": "failed",
                        "retcode": 100,
                        "wording": "delete_msg failed: message not found"
                    })
                } else {
                    json!({"status":"ok","retcode":0,"data":{}})
                };
                let header =
                    tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
                        .expect("static header is valid");
                let _ = request
                    .respond(tiny_http::Response::from_string(reply.to_string()).with_header(header));
            }
        });
        (format!("http://127.0.0.1:{port}"), seen)
    }

    // 数字 / 数字字符串 / `msg=<id>` 都收敛成同一个裸 id；空白与非标量算没给。
    #[test]
    fn message_id_accepts_numbers_strings_and_the_header_fragment() {
        let one = |value: Value| recall_message_id(&req(json!({ "node_id": "qq_recall", "payload": { "message_id": value } })));
        assert_eq!(one(json!(42)).as_deref(), Some("42"));
        assert_eq!(one(json!("42")).as_deref(), Some("42"));
        assert_eq!(one(json!("  42  ")).as_deref(), Some("42"));
        assert_eq!(one(json!("msg=42")).as_deref(), Some("42"));
        assert_eq!(one(json!(" msg=42 ")).as_deref(), Some("42"));
        // 非数字 id（有些后端用字符串）原样保留。
        assert_eq!(one(json!("abc-1")).as_deref(), Some("abc-1"));
        // 空白 / null / 对象 / 布尔都不是 id。
        assert_eq!(one(json!("   ")), None);
        assert_eq!(one(json!(null)), None);
        assert_eq!(one(json!({ "x": 1 })), None);
        assert_eq!(one(json!(true)), None);

        // 没给 payload.message_id 时退到 payload.id、顶层 message_id、顶层
        // message（直接 invoke 常常把裸 id 放在这几处）。
        assert_eq!(
            recall_message_id(&req(json!({
                "node_id": "qq_recall",
                "payload": { "id": 7 }
            })))
            .as_deref(),
            Some("7")
        );
        assert_eq!(
            recall_message_id(&req(json!({"node_id": "qq_recall", "message_id": 8})))
                .as_deref(),
            Some("8")
        );
        assert_eq!(
            recall_message_id(&req(json!({"node_id": "qq_recall", "message": " 9 "})))
                .as_deref(),
            Some("9")
        );
        assert_eq!(recall_message_id(&req(json!({"node_id": "qq_recall"}))), None);
        // payload 优先于顶层。
        assert_eq!(
            recall_message_id(&req(json!({
                "node_id": "qq_recall",
                "message_id": 2,
                "payload": { "message_id": 1 }
            })))
            .as_deref(),
            Some("1")
        );
    }

    // 参数形态：能当整数就发数字（go-cqhttp / NapCat 按 int 解析），
    // 否则原样发字符串，不把一个合法 id 弄坏。
    #[test]
    fn message_id_goes_upstream_as_a_number_when_it_parses() {
        assert_eq!(recall_id_param("42"), json!(42));
        assert_eq!(recall_id_param("-7"), json!(-7));
        assert_eq!(recall_id_param("abc-1"), json!("abc-1"));
    }

    // 成功：真的调 delete_msg，参数就是那个 id，响应带 message 与上游 data。
    #[test]
    fn recall_calls_delete_msg_and_reports_success() {
        let (url, seen) = spawn_fake_onebot(false);
        let resp = handle(&req(json!({
            "node_id": "qq_recall",
            "message_id": 4242,
            "payload": { "onebot_url": url },
        })))
        .expect("recall through handle");
        assert!(resp.ok, "{:?}", resp.error);
        assert_eq!(resp.node_id, "qq_recall");
        assert_eq!(resp.message.as_deref(), Some("recalled message 4242"));
        assert!(resp.error.is_none());
        assert_eq!(resp.data.expect("data")["status"], "ok");

        let calls = seen.lock().unwrap_or_else(|p| p.into_inner());
        let (path, params) = calls.last().expect("one delete_msg call");
        assert!(path.ends_with("/delete_msg"), "path: {path}");
        assert_eq!(params["message_id"], json!(4242));
    }

    // 失败：ok=false，error 里是上游原文（retcode + wording），不是本地文案。
    #[test]
    fn upstream_failure_surfaces_as_ok_false_with_the_raw_error() {
        let (url, _seen) = spawn_fake_onebot(true);
        let resp = handle_qq_recall(&req(json!({
            "node_id": "qq_recall",
            "payload": { "message_id": "555", "onebot_url": url },
        })))
        .expect("a failed recall is still an answer");
        assert!(!resp.ok);
        assert_eq!(resp.node_id, "qq_recall");
        assert_eq!(resp.message.as_deref(), Some("failed to recall message 555"));
        let error = resp.error.expect("error carries the upstream text");
        assert!(error.contains("retcode=100"), "err: {error}");
        assert!(
            error.contains("delete_msg failed: message not found"),
            "upstream wording must survive verbatim: {error}"
        );
        // 实际发出去的参数也回给调用方，方便核对撤的是哪一条。
        assert_eq!(resp.data.expect("data")["message_id"], json!(555));
    }

    // 传输层失败（没起 OneBot / 超时）同样落到 ok=false + 上游原文。
    #[test]
    fn transport_failure_also_reports_the_upstream_text() {
        let resp = handle_qq_recall(&req(json!({
            "node_id": "qq_recall",
            "message_id": 1,
            "payload": { "onebot_url": "http://127.0.0.1:1" },
        })))
        .expect("transport failure is an answer, not a local Err");
        assert!(!resp.ok);
        let error = resp.error.unwrap_or_default();
        assert!(error.contains("HTTP POST"), "err: {error}");
    }

    // 缺 message_id / 全空白 → 本地可读错误，不触网。
    #[test]
    fn missing_message_id_is_rejected_before_any_network() {
        for request in [
            json!({ "node_id": "qq_recall" }),
            json!({ "node_id": "qq_recall", "payload": { "message_id": "   " } }),
            json!({ "node_id": "qq_recall", "message_id": null }),
        ] {
            let err = handle_qq_recall(&req(request)).expect_err("message_id is required");
            assert!(
                err.starts_with("message_id is required for qq_recall"),
                "err: {err}"
            );
        }
    }

    // 没有 OneBot 地址 → 明确报错（和其它节点同一句文案）。
    #[test]
    fn recall_without_onebot_url_is_an_error() {
        with_isolated_fixtures(|_root| {
            {
                let mut state = STATE.lock().unwrap_or_else(|p| p.into_inner());
                state.onebot_url = None;
                state.access_token = None;
            }
            let err = handle_qq_recall(&req(json!({
                "node_id": "qq_recall",
                "message_id": 1
            })))
            .expect_err("no url configured");
            assert_eq!(err, "no OneBot URL configured");
        });
    }

    // 文档表：节点必须在 docs 里且 agent_accessible（kernel 只认这个标志），
    // 否则模型调它会被拒成 "not allowed to call qq::qq_recall"。
    #[test]
    fn docs_mark_recall_agent_accessible() {
        let node = docs_value()
            .nodes
            .into_iter()
            .find(|node| node.id == "qq_recall")
            .expect("qq_recall must be documented");
        assert!(node.agent_accessible, "agent 必须能撤回自己发的消息");
        assert_eq!(
            node.input_schema["properties"]["node_id"]["const"],
            "qq_recall"
        );
        assert!(node.input_schema["properties"].get("message_id").is_some());
        assert!(node.output_schema["properties"].get("error").is_some());
    }
    // ── 图片兜底（docs 3.0f）──────────────────────────────────────────────

    const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
    const JPEG_BYTES: &[u8] = b"\xFF\xD8\xFF\xe0rest";

    fn scratch_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("qq-img-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    fn inbound(raw: Value, text: &str) -> IncomingMessage {
        IncomingMessage {
            message_type: "group".to_string(),
            sender_id: "1".to_string(),
            user_id: "2".to_string(),
            message: text.to_string(),
            message_id: Some(7),
            reply_to_msg_id: None,
            sender_name: None,
            sender_role: None,
            sent_at_ms: None,
            raw_event: Some(raw),
        }
    }

    #[test]
    fn collect_image_refs_reads_url_and_file_in_order() {
        let raw = json!({"message": [
            {"type": "text", "data": {"text": "hi"}},
            {"type": "image", "data": {"url": "https://a/1.png", "file": "1.png"}},
            {"type": "image", "data": {}},
            {"type": "image", "data": {"url": "https://a/2.png"}},
        ]});
        let refs = collect_image_refs(Some(&raw));
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].file, "1.png");
        assert_eq!(refs[1].url, "https://a/2.png");
    }

    #[test]
    fn collect_image_refs_ignores_unusable_events() {
        assert!(collect_image_refs(None).is_empty());
        let plain = json!({"message": "raw text"});
        assert!(collect_image_refs(Some(&plain)).is_empty());
        let no_data = json!({"message": [{"type": "image"}]});
        assert!(collect_image_refs(Some(&no_data)).is_empty());
    }

    #[test]
    fn store_media_bytes_is_content_addressed_and_idempotent() {
        let dir = scratch_dir("store");
        let base = dir.to_str().expect("utf8 dir");
        let first = store_media_bytes(PNG_BYTES, Some(base)).expect("store");
        let second = store_media_bytes(PNG_BYTES, Some(base)).expect("store again");
        assert_eq!(first, second);
        let cond = first.starts_with("data/media/");
        assert!(cond, "{first}");
        let name = first.trim_start_matches("data/media/");
        assert!(dir.join("media").join(name).is_file());
    }

    #[test]
    fn resolve_image_source_prefers_local_bytes_and_falls_back_to_the_url() {
        let dir = scratch_dir("resolve");
        let base = dir.to_str().expect("utf8 dir");
        let reference = ImageRef {
            url: "https://a/1.png".to_string(),
            file: "1.png".to_string(),
        };
        let stored = resolve_image_source_with(&reference, &|_: &str| Ok(PNG_BYTES.to_vec()), Some(base));
        let cond = stored.starts_with("data/media/");
        assert!(cond, "{stored}");
        let failed = resolve_image_source_with(&reference, &|_: &str| Err("boom".to_string()), None);
        assert_eq!(failed, "https://a/1.png");
        let no_file = ImageRef {
            url: "https://a/2.png".to_string(),
            file: String::new(),
        };
        let skipped = resolve_image_source_with(&no_file, &|_: &str| Ok(PNG_BYTES.to_vec()), Some(base));
        assert_eq!(skipped, "https://a/2.png");
        // data_dir 是个普通文件时 create_dir_all 失败，走落盘失败回落。
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, b"x").expect("write blocker");
        let blocking = blocker.to_str().expect("utf8 blocker");
        let store_failed = resolve_image_source_with(&reference, &|_: &str| Ok(PNG_BYTES.to_vec()), Some(blocking));
        assert_eq!(store_failed, "https://a/1.png");
    }

    #[test]
    fn envelope_images_prefers_segments_and_falls_back_to_rendered_text() {
        let raw = json!({"message": [{"type": "image", "data": {"url": "https://a/1.png", "file": "1.png"}}]});
        let message = inbound(raw, "看图 [image: https://a/from-text.png]");
        let resolved = envelope_images(&message, &|reference: &ImageRef| format!("resolved:{}", reference.file));
        assert_eq!(resolved, vec!["resolved:1.png".to_string()]);
        let plain = inbound(json!({"message": "raw"}), "看图 [image: https://a/from-text.png]");
        let fallback = envelope_images(&plain, &|reference: &ImageRef| reference.url.clone());
        assert_eq!(fallback, vec!["https://a/from-text.png".to_string()]);
        let empty = envelope_images(&inbound(json!({"message": "raw"}), "纯文字"), &|r: &ImageRef| r.url.clone());
        assert!(empty.is_empty());
    }

    /// 极简 `get_image` stub：只应答一次，回 `reply()` 的 JSON。
    fn spawn_get_image_stub(reply: impl Fn() -> Value + Send + 'static) -> String {
        let server = tiny_http::Server::http("127.0.0.1:0").expect("bind get_image stub");
        let port = server
            .server_addr()
            .to_ip()
            .expect("stub listens on an IP socket")
            .port();
        thread::spawn(move || {
            for request in server.incoming_requests().take(1) {
                let header =
                    tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
                        .expect("static header");
                let response = tiny_http::Response::from_string(reply().to_string())
                    .with_header(header);
                let _ = request.respond(response);
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    /// 这组测试共用全局 `STATE`，必须串行，否则互相把 onebot_url 清掉。
    static STATE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn set_onebot_base(base: Option<String>) {
        let mut state = STATE.lock().expect("lock STATE");
        state.onebot_url = base;
        state.access_token = None;
    }

    #[test]
    fn onebot_image_bytes_reads_the_local_path_returned_by_get_image() {
        let _guard = STATE_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = scratch_dir("getimage");
        let file = dir.join("pic.jpg");
        std::fs::write(&file, JPEG_BYTES).expect("write pic");
        let path_text = file.display().to_string();
        let base = spawn_get_image_stub(move || {
            json!({"status": "ok", "retcode": 0, "data": {"file": path_text}})
        });
        set_onebot_base(Some(base));
        let bytes = onebot_image_bytes("abc.jpg").expect("bytes");
        set_onebot_base(None);
        assert_eq!(bytes, JPEG_BYTES);
    }

    #[test]
    fn onebot_image_bytes_reports_a_missing_local_path() {
        let _guard = STATE_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let base = spawn_get_image_stub(|| json!({"status": "ok", "retcode": 0, "data": {}}));
        set_onebot_base(Some(base));
        let err = onebot_image_bytes("abc.jpg").expect_err("no local path");
        set_onebot_base(None);
        let cond = err.contains("no local path");
        assert!(cond, "{err}");
    }

    #[test]
    fn fetch_image_url_falls_back_to_the_onebot_local_copy() {
        let _guard = STATE_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = scratch_dir("fallback");
        let file = dir.join("pic.jpg");
        std::fs::write(&file, JPEG_BYTES).expect("write pic");
        let path_text = file.display().to_string();
        let base = spawn_get_image_stub(move || {
            json!({"status": "ok", "retcode": 0, "data": {"file": path_text}})
        });
        set_onebot_base(Some(base));
        let dir_s = dir.to_str().expect("utf8 dir");
        let response = handle_qq_fetch_image_url(&req(json!({
            "node_id": "qq_fetch_image_url",
            "data_dir": dir_s,
            // 直链必定失败：127.0.0.1:1 拒绝连接。
            "url": "http://127.0.0.1:1/x.png",
            "payload": {"file": "abc.jpg"},
        })))
        .expect("node ok");
        set_onebot_base(None);
        assert!(response.ok, "{response:?}");
        let data = response.data.expect("data");
        assert_eq!(data["mime"], "image/jpeg");
        assert_eq!(data["bytes"], JPEG_BYTES.len());
    }

}
