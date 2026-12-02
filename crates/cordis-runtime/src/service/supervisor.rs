//! In-process supervision of the Task services a startup invocation started.
//!
//! The incident this exists for: `cordisclaw` stayed `active` for three days
//! while `qq_serve` (8099) and `qq_ws_serve` (8002) had stopped listening. The
//! process was healthy by systemd's definition and dead by the only definition
//! that matters — nothing accepted events. Restarting the unit would fix it but
//! throws away every live session, so the recovery has to happen **inside** the
//! process: notice the service is gone, re-invoke its node, and keep the
//! process alive even when that fails.
//!
//! This module owns the policy (pure, deterministically testable) and the
//! probes. `crate::host` owns the loop that calls the plugin runtime, and the
//! runtime's `KernelStatus.services` exposes the result so "healthy" is never
//! an assumption.
//!
//! Health has two independent criteria, both applied when they apply:
//!
//! 1. **Listening port** — a node whose startup payload declares `port` must
//!    still have a socket bound there. `TcpListener::bind` is the probe: a
//!    successful bind means nobody is listening (unhealthy), `AddrInUse` means
//!    somebody is (healthy). No external command, no `/proc` parsing.
//! 2. **Service-thread contract** — a plugin that exports
//!    `_cordis_live_service_threads` must report at least one live thread. A
//!    service whose thread panicked or returned leaves zero behind while the
//!    process (and its listening flag in plugin statics) happily lies.
//!
//! A node with neither signal is treated as healthy: the supervisor only acts
//! on evidence. Guessing would let a perfectly good service be killed and
//! re-invoked forever.

use crate::core::error::RuntimeError;
use crate::plugin::abi::PluginResponse;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::net::TcpListener;

/// How the supervisor paces probes and restarts.
///
/// `Default` is the production policy: probe every five seconds, wait two
/// seconds after a restart before judging it (a just-spawned listener is not
/// instantly observable in every plugin), and after three failed restarts back
/// off to a slow-but-endless retry: five minutes, ten, twenty, then every
/// thirty minutes forever.
///
/// `failing` is a *slow retry state*, not a terminal one. The 2026-12-02
/// incident is the reason: after three failed restarts the old policy only
/// reported `Failing` and never invoked the node again, so a transient failure
/// became a twenty-hour outage (the retries stopped eighteen hours before
/// anyone noticed) that only a human restart could end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceSupervisorConfig {
    /// Delay between probe rounds.
    pub check_interval_ms: u64,
    /// How long a just-restarted service is given before it is judged again.
    pub restart_grace_ms: u64,
    /// First backoff once a service is marked failing; doubles per retry.
    pub failing_retry_ms: u64,
    /// Upper bound of the failing backoff. A failing service retries forever at
    /// this cadence instead of being abandoned.
    pub max_failing_retry_ms: u64,
    /// Failed restarts in a row before the service is marked failing.
    pub max_consecutive_failures: u32,
}

impl Default for ServiceSupervisorConfig {
    fn default() -> Self {
        Self {
            check_interval_ms: 5_000,
            restart_grace_ms: 2_000,
            failing_retry_ms: 300_000,
            max_failing_retry_ms: 1_800_000,
            max_consecutive_failures: 3,
        }
    }
}

/// One startup-invoked service node, as the supervisor sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceEntry {
    /// `plugin_path::node_id`, the identity used by diagnostics and status.
    pub fqn: String,
    pub plugin_path: String,
    pub node_id: String,
    /// The payload replayed by a restart — byte-identical to startup's.
    pub payload: String,
    /// Listen port declared by the payload, if any.
    pub port: Option<u16>,
}

impl ServiceEntry {
    pub fn new(plugin_path: &str, node_id: &str, payload: &str) -> Self {
        Self {
            fqn: format!("{plugin_path}::{node_id}"),
            plugin_path: plugin_path.to_string(),
            node_id: node_id.to_string(),
            payload: payload.to_string(),
            port: declared_port(payload),
        }
    }
}

/// Pull the first `"port"` out of a startup payload.
///
/// `fixtures/startup_invoke.json` nests the real payload under a wrapper
/// (`{"node_id":…,"payload":{"port":8099}}`), so a top-level lookup is not
/// enough. Recursive search keeps this working for every channel plugin
/// without teaching the runtime each plugin's payload shape.
pub fn declared_port(payload: &str) -> Option<u16> {
    let value: Value = serde_json::from_str(payload).ok()?;
    find_port(&value)
}

fn find_port(value: &Value) -> Option<u16> {
    match value {
        Value::Object(map) => map
            .get("port")
            .and_then(Value::as_u64)
            .and_then(|port| u16::try_from(port).ok())
            .or_else(|| map.values().find_map(find_port)),
        Value::Array(items) => items.iter().find_map(find_port),
        _ => None,
    }
}

/// Whether something holds a LISTEN socket on `port`.
///
/// `bind` succeeds iff the port is free, so a failure is the positive signal.
/// Only `AddrInUse` counts: a permission error on a privileged port must not be
/// mistaken for a live listener.
pub fn port_is_listening(port: u16) -> bool {
    matches!(
        TcpListener::bind(("0.0.0.0", port)),
        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse
    )
}

/// Result of probing one service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceObservation {
    Healthy,
    Unhealthy(String),
}

/// Apply every health criterion that has evidence for this node.
///
/// `live_threads` is `None` when the plugin does not export the thread
/// contract; it is *not* zero in that case. Conflating "no contract" with
/// "zero threads" is exactly the false-kill this guards against.
pub fn probe_service(entry: &ServiceEntry, live_threads: Option<u64>) -> ServiceObservation {
    let mut failure: Option<String> = None;
    if let Some(port) = entry.port {
        if !port_is_listening(port) {
            failure = Some(format!("port {port} is not listening"));
        }
    }
    if let Some(live) = live_threads {
        if live == 0 {
            failure.get_or_insert_with(|| {
                format!(
                    "plugin {} reports 0 live service threads",
                    entry.plugin_path
                )
            });
        }
    }
    match failure {
        Some(reason) => ServiceObservation::Unhealthy(reason),
        None => ServiceObservation::Healthy,
    }
}

/// What the supervisor should do after observing a service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceAction {
    /// Nothing to do this round (healthy, or waiting out a grace/backoff).
    Idle,
    /// The service is unhealthy and due: re-invoke it. This covers both the
    /// first three hot retries and every slow retry after the service has been
    /// marked failing.
    Restart,
    /// Restart budget just ran out; report failing and start the slow-retry
    /// cadence. The next due probe returns `Restart`, never `Failing` again.
    Failing,
}

/// Supervisor bookkeeping for one node. One record lives for the process
/// lifetime; counters survive individual restarts so a crash loop is visible
/// instead of hiding in a log line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceRecord {
    pub entry: ServiceEntry,
    /// When this service was first registered with the supervisor.
    pub started_at_ms: u128,
    /// Last time a probe said healthy.
    pub last_healthy_ms: Option<u128>,
    /// Re-invocations attempted (successful or not).
    pub restarts: u64,
    /// Unhealthy observations since the last healthy one.
    pub consecutive_failures: u32,
    /// Timestamp of the most recent re-invocation attempt.
    pub last_restart_ms: Option<u128>,
    /// Most recent failure reason (kept after recovery as history).
    pub last_error: Option<String>,
    /// True once `max_consecutive_failures` restarts failed: hot retries stop,
    /// but the service is *not* abandoned — it is retried every
    /// `failing_backoff_ms`, doubling up to `max_failing_retry_ms`.
    pub failing: bool,
    /// Backoff that the next failing retry waits. Doubles per retry, capped.
    pub failing_backoff_ms: u64,
    /// Earliest time the next probe may act.
    pub next_check_ms: u128,
}

impl ServiceRecord {
    pub fn new(entry: ServiceEntry, now_ms: u128) -> Self {
        Self {
            entry,
            started_at_ms: now_ms,
            last_healthy_ms: None,
            restarts: 0,
            consecutive_failures: 0,
            last_restart_ms: None,
            last_error: None,
            failing: false,
            failing_backoff_ms: 0,
            next_check_ms: now_ms,
        }
    }

    /// Fold one probe into the record and decide what to do.
    ///
    /// The grace period is enforced through `next_check_ms`: after a restart
    /// the record is not due again until the service has had a chance to come
    /// up, so one dead service cannot burn its whole restart budget in three
    /// consecutive ticks. Once failing, the same clock enforces the (much
    /// longer) retry backoff; `record_restart` re-arms it after every attempt.
    pub fn observe(
        &mut self,
        observation: ServiceObservation,
        now_ms: u128,
        config: ServiceSupervisorConfig,
    ) -> ServiceAction {
        if now_ms < self.next_check_ms {
            return ServiceAction::Idle;
        }
        match observation {
            ServiceObservation::Healthy => {
                self.last_healthy_ms = Some(now_ms);
                self.consecutive_failures = 0;
                self.failing = false;
                self.failing_backoff_ms = 0;
                self.next_check_ms = now_ms + u128::from(config.check_interval_ms);
                ServiceAction::Idle
            }
            ServiceObservation::Unhealthy(reason) => {
                if self.failing {
                    // Not terminal: every due probe is one more restart
                    // attempt. `record_restart` schedules the next backoff, and
                    // the pre-arm here keeps the five-minute floor even if the
                    // record disappears before the outcome is recorded.
                    self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                    self.last_error = Some(reason);
                    self.next_check_ms = now_ms + u128::from(self.failing_backoff_ms);
                    return ServiceAction::Restart;
                }
                if self.consecutive_failures >= config.max_consecutive_failures {
                    self.failing = true;
                    self.failing_backoff_ms = config.failing_retry_ms;
                    self.last_error = Some(format!(
                        "failing after {} restart attempts: {reason}",
                        self.consecutive_failures
                    ));
                    self.next_check_ms = now_ms + u128::from(config.failing_retry_ms);
                    return ServiceAction::Failing;
                }
                self.consecutive_failures += 1;
                self.last_error = Some(reason);
                self.next_check_ms = now_ms + u128::from(config.restart_grace_ms);
                ServiceAction::Restart
            }
        }
    }

    /// Record the outcome of the re-invocation the previous `observe` asked
    /// for. A failed restart still consumes one attempt.
    ///
    /// While failing, the next attempt is scheduled with the doubled backoff
    /// (capped by `max_failing_retry_ms` and floored by `failing_retry_ms`), so
    /// a permanent outage is retried forever instead of being reported forever.
    pub fn record_restart(
        &mut self,
        outcome: Result<(), String>,
        now_ms: u128,
        config: ServiceSupervisorConfig,
    ) {
        self.restarts += 1;
        self.last_restart_ms = Some(now_ms);
        if let Err(error) = outcome {
            self.last_error = Some(format!("restart failed: {error}"));
        }
        if self.failing {
            let backoff = self
                .failing_backoff_ms
                .saturating_mul(2)
                .min(config.max_failing_retry_ms)
                .max(config.failing_retry_ms);
            self.failing_backoff_ms = backoff;
            self.next_check_ms = now_ms + u128::from(backoff);
        } else {
            self.next_check_ms = now_ms + u128::from(config.restart_grace_ms);
        }
    }
}

/// Wire shape exposed through `get_kernel_status` and the control socket.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServiceHealthStatus {
    pub fqn: String,
    pub healthy: bool,
    pub restarts: u64,
    pub last_restart_ms: Option<u128>,
    pub last_error: Option<String>,
}

/// Interpret a re-invocation response as success or failure.
///
/// A plugin reports a refused start as `{"ok":false,"error":…}` with a process
/// exit code of zero, so `Result` alone would call a dead service "restarted".
/// Missing `ok` is treated as success: nodes that answer with a bare payload
/// did start (the startup path uses the same convention).
pub fn restart_outcome(response: Result<PluginResponse, RuntimeError>) -> Result<(), String> {
    match response {
        Err(error) => Err(error.to_string()),
        Ok(response) => {
            let value: Value = serde_json::from_str(&response.payload).unwrap_or(Value::Null);
            match value.get("ok").and_then(Value::as_bool) {
                Some(false) => Err(value
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("plugin reported ok=false")
                    .to_string()),
                _ => Ok(()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::abi::PluginResponse;
    use serde_json::json;

    fn entry(port: Option<u16>) -> ServiceEntry {
        let payload = match port {
            Some(port) => format!(r#"{{"payload":{{"port":{port}}}}}"#),
            None => r#"{"payload":{}}"#.to_string(),
        };
        ServiceEntry::new("qq", "qq_serve", &payload)
    }

    fn config() -> ServiceSupervisorConfig {
        ServiceSupervisorConfig {
            check_interval_ms: 100,
            restart_grace_ms: 50,
            failing_retry_ms: 500,
            max_failing_retry_ms: 3_000,
            max_consecutive_failures: 3,
        }
    }

    fn free_port() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
        let port = listener.local_addr().expect("local addr").port();
        drop(listener);
        port
    }

    fn response(payload: Value) -> PluginResponse {
        PluginResponse {
            payload: payload.to_string(),
        }
    }

    #[test]
    fn default_config_is_the_production_policy() {
        let config = ServiceSupervisorConfig::default();
        assert_eq!(
            (
                config.check_interval_ms,
                config.restart_grace_ms,
                config.failing_retry_ms,
                config.max_failing_retry_ms,
                config.max_consecutive_failures,
            ),
            (5_000, 2_000, 300_000, 1_800_000, 3)
        );
    }

    #[test]
    fn service_entry_derives_fqn_port_and_keeps_payload() {
        let entry = ServiceEntry::new("qq", "qq_serve", r#"{"payload":{"port":8099}}"#);
        assert_eq!(entry.fqn, "qq::qq_serve");
        assert_eq!(entry.port, Some(8099));
        assert_eq!(entry.node_id, "qq_serve");
        assert_eq!(entry.plugin_path, "qq");
        assert_eq!(entry.payload, r#"{"payload":{"port":8099}}"#);
    }

    #[test]
    fn declared_port_finds_nested_and_array_ports_but_ignores_junk() {
        assert_eq!(
            declared_port(r#"{"node_id":"qq_serve","payload":{"port":8099}}"#),
            Some(8099)
        );
        assert_eq!(declared_port(r#"{"wrappers":[{"port":8002}]}"#), Some(8002));
        // A `port` that is not a u16 is ignored, including one that would wrap.
        assert_eq!(declared_port(r#"{"port":70000}"#), None);
        assert_eq!(declared_port(r#"{"port":"8099"}"#), None);
        assert_eq!(declared_port(r#"{"other":1}"#), None);
        assert_eq!(declared_port("not json"), None);
    }

    #[test]
    fn port_probe_sees_a_held_listener_and_a_free_port() {
        let held = TcpListener::bind("127.0.0.1:0").expect("bind held");
        let port = held.local_addr().expect("local addr").port();
        assert!(port_is_listening(port), "held listener must read as up");
        drop(held);
        assert!(
            !port_is_listening(free_port()),
            "a free port must read as down"
        );
    }

    #[test]
    fn probe_uses_both_health_criteria() {
        // No evidence at all: healthy by default, never killed on a guess.
        assert_eq!(
            probe_service(&entry(None), None),
            ServiceObservation::Healthy
        );

        let port = free_port();
        let dead = entry(Some(port));
        assert_eq!(
            probe_service(&dead, None),
            ServiceObservation::Unhealthy(format!("port {port} is not listening"))
        );

        let held = TcpListener::bind("127.0.0.1:0").expect("bind held");
        let listening = entry(Some(held.local_addr().expect("addr").port()));
        assert_eq!(
            probe_service(&listening, None),
            ServiceObservation::Healthy,
            "a bound port and no contract means healthy"
        );
        assert_eq!(
            probe_service(&listening, Some(0)),
            ServiceObservation::Unhealthy("plugin qq reports 0 live service threads".to_string())
        );
        assert_eq!(
            probe_service(&listening, Some(2)),
            ServiceObservation::Healthy
        );

        // Port and contract both bad: the port message wins because it is the
        // first evidence collected, but the node is unhealthy either way.
        assert_eq!(
            probe_service(&dead, Some(0)),
            ServiceObservation::Unhealthy(format!("port {port} is not listening"))
        );
    }

    #[test]
    fn healthy_observation_clears_failure_streak_and_failing_flag() {
        let mut record = ServiceRecord::new(entry(None), 0);
        record.consecutive_failures = 2;
        record.failing = true;
        record.failing_backoff_ms = 3_000;
        record.next_check_ms = 10;
        assert_eq!(
            record.observe(ServiceObservation::Healthy, 100, config()),
            ServiceAction::Idle
        );
        assert_eq!(record.last_healthy_ms, Some(100));
        assert_eq!(record.consecutive_failures, 0);
        assert!(!record.failing);
        assert_eq!(record.failing_backoff_ms, 0, "backoff resets on recovery");
        assert_eq!(record.next_check_ms, 200);
    }

    #[test]
    fn probe_before_next_check_is_idle() {
        let mut record = ServiceRecord::new(entry(None), 0);
        record.next_check_ms = 100;
        assert_eq!(
            record.observe(
                ServiceObservation::Unhealthy("gone".to_string()),
                99,
                config()
            ),
            ServiceAction::Idle
        );
        assert_eq!(record.consecutive_failures, 0, "not due means no attempt");
    }

    #[test]
    fn first_failures_request_restarts_then_mark_failing() {
        let mut record = ServiceRecord::new(entry(None), 0);
        let config = config();

        // Three failed restarts are allowed, each after its grace period.
        for (now, attempt) in [(0u128, 1u32), (50, 2), (100, 3)] {
            record.next_check_ms = now;
            assert_eq!(
                record.observe(
                    ServiceObservation::Unhealthy("gone".to_string()),
                    now,
                    config
                ),
                ServiceAction::Restart,
                "attempt {attempt} must be allowed"
            );
            assert_eq!(record.consecutive_failures, attempt);
            record.record_restart(Ok(()), now, config);
            assert_eq!(record.restarts, u64::from(attempt));
            assert_eq!(record.last_restart_ms, Some(now));
        }

        // The fourth unhealthy observation exhausts the hot budget: the
        // service is marked failing and the slow-retry cadence starts.
        record.next_check_ms = 150;
        assert_eq!(
            record.observe(
                ServiceObservation::Unhealthy("gone".to_string()),
                150,
                config
            ),
            ServiceAction::Failing
        );
        assert!(record.failing);
        assert_eq!(record.consecutive_failures, 3);
        assert_eq!(record.next_check_ms, 150 + 500);
        assert_eq!(record.failing_backoff_ms, 500);
        assert!(
            record
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains("failing after 3 restart attempts")),
            "last_error: {:?}",
            record.last_error
        );

        // Failing is a *slow retry* state, never a terminal one: the probe is
        // idle until the five-minute (here: 500 ms) backoff has elapsed...
        assert_eq!(
            record.observe(
                ServiceObservation::Unhealthy("still gone".to_string()),
                649,
                config
            ),
            ServiceAction::Idle,
            "the backoff must be waited out"
        );
        // ...and then it is one more restart attempt, not another report.
        assert_eq!(
            record.observe(
                ServiceObservation::Unhealthy("still gone".to_string()),
                650,
                config
            ),
            ServiceAction::Restart,
            "a due failing service must be retried, not merely reported"
        );
        assert_eq!(record.consecutive_failures, 4);
        record.record_restart(Ok(()), 650, config);
        assert_eq!(record.restarts, 4);
        assert_eq!(record.failing_backoff_ms, 1_000);

        // Exponential backoff, capped: 1s, 2s, then 3s forever (the production
        // cap is 30 minutes). Every due probe keeps retrying.
        for (now, expected_backoff) in [(1_650u128, 2_000u64), (3_650, 3_000), (6_650, 3_000)] {
            assert!(
                record.next_check_ms <= now,
                "backoff at {now} must have elapsed: {}",
                record.next_check_ms
            );
            assert_eq!(
                record.observe(
                    ServiceObservation::Unhealthy("still gone".to_string()),
                    now,
                    config
                ),
                ServiceAction::Restart
            );
            record.record_restart(Ok(()), now, config);
            assert_eq!(record.failing_backoff_ms, expected_backoff);
            assert_eq!(record.next_check_ms, now + u128::from(expected_backoff));
        }
        assert_eq!(record.restarts, 7, "failing services are retried forever");
        assert!(record.failing, "still failing until a probe says healthy");
        assert_eq!(
            record.last_error.as_deref(),
            Some("still gone"),
            "the latest probe reason is kept for diagnostics"
        );
    }

    #[test]
    fn failed_restart_while_failing_keeps_the_capped_backoff() {
        let mut record = ServiceRecord::new(entry(None), 0);
        record.failing = true;
        record.consecutive_failures = 3;
        record.failing_backoff_ms = 3_000;
        record.next_check_ms = 0;
        assert_eq!(
            record.observe(
                ServiceObservation::Unhealthy("gone".to_string()),
                10,
                config()
            ),
            ServiceAction::Restart
        );
        record.record_restart(Err("cannot bind".to_string()), 10, config());
        assert_eq!(record.restarts, 1);
        assert_eq!(
            record.last_error.as_deref(),
            Some("restart failed: cannot bind")
        );
        assert_eq!(record.failing_backoff_ms, 3_000, "cap holds");
        assert_eq!(record.next_check_ms, 10 + 3_000);
        // The floor also holds: a config whose cap is below the base cannot
        // collapse the retry interval.
        let small_cap = ServiceSupervisorConfig {
            max_failing_retry_ms: 100,
            ..config()
        };
        record.record_restart(Ok(()), 0, small_cap);
        assert_eq!(record.failing_backoff_ms, 500);
    }

    #[test]
    fn failed_restart_is_reported_and_still_counts() {
        let mut record = ServiceRecord::new(entry(None), 0);
        record.observe(
            ServiceObservation::Unhealthy("gone".to_string()),
            0,
            config(),
        );
        record.record_restart(Err("cannot bind".to_string()), 5, config());
        assert_eq!(record.restarts, 1);
        assert_eq!(record.last_restart_ms, Some(5));
        assert_eq!(
            record.last_error.as_deref(),
            Some("restart failed: cannot bind")
        );
        assert_eq!(record.next_check_ms, 55);
    }

    #[test]
    fn restart_outcome_reads_plugin_ok_and_error_fields() {
        assert_eq!(restart_outcome(Ok(response(json!({"ok": true})))), Ok(()));
        assert_eq!(
            restart_outcome(Ok(response(json!({"message": "no ok field"})))),
            Ok(())
        );
        assert_eq!(
            restart_outcome(Ok(response(
                json!({"ok": false, "error": "cannot bind 0.0.0.0:8099"})
            ))),
            Err("cannot bind 0.0.0.0:8099".to_string())
        );
        assert_eq!(
            restart_outcome(Ok(response(json!({"ok": false})))),
            Err("plugin reported ok=false".to_string())
        );
        assert_eq!(
            restart_outcome(Ok(response(json!("not an object")))),
            Ok(())
        );
        assert_eq!(
            restart_outcome(Ok(PluginResponse {
                payload: "not json".to_string(),
            })),
            Ok(())
        );
        assert_eq!(
            restart_outcome(Err(RuntimeError::InvalidArgument {
                message: "boom".to_string(),
            })),
            Err("invalid argument: boom".to_string())
        );
    }
}
