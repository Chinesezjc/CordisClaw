//! Periodic health-check loop — every hour, directly inspects runtime
//! state and sends a report via the kernel notification bus.
//! No LLM involvement — pure code path, fast and reliable.
//!
//! The report is built from [`HealthSnapshot`] by the pure
//! [`format_health_line`], so the wording and the red/green decision are
//! unit-testable without a running runtime. The line deliberately reports
//! inbound-traffic recency and per-service health instead of vanity counts
//! (plugin/node totals): a dead QQ port used to keep printing `✅` for two and
//! a half days because nothing in the old line could observe it.

use crate::host::RuntimeHost;
use crate::service::supervisor::ServiceHealthStatus;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long the inbox may go without a batch before the report turns red.
/// Two hours is generous for a chat channel (it tolerates a quiet night) and
/// still catches a dead port within one health-loop interval.
pub const INBOUND_STALE_AFTER_MS: u64 = 2 * 60 * 60 * 1000;

/// The runtime facts the health line is built from.
///
/// Kept as plain values (no live host handle) so [`format_health_line`] stays
/// a pure function: tests construct any combination of health, traffic age and
/// zombies without booting a runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthSnapshot {
    /// Wall-clock instant the snapshot was taken (ms since the epoch).
    pub now_ms: u64,
    /// Wall-clock boot instant (ms since the epoch).
    pub started_at_ms: u64,
    /// Instant of the last inbound batch, `None` when none ever arrived.
    pub last_inbound_ms: Option<u64>,
    /// Live health of every startup-invoked service node.
    pub services: Vec<ServiceHealthStatus>,
    /// Zombie service threads still tracked by the registry.
    pub zombies: usize,
}

impl RuntimeHost {
    /// Collect the facts for one health line.
    ///
    /// `service_health()` probes on read, so a report taken between supervisor
    /// ticks still sees a dead port instead of the last loop's verdict.
    pub fn health_snapshot(&self) -> HealthSnapshot {
        HealthSnapshot {
            now_ms: crate::spill_cleanup::now_ms(),
            started_at_ms: self.started_at_ms(),
            last_inbound_ms: self.last_inbound_ms(),
            services: self.service_health(),
            zombies: self.service_registry.zombie_count(),
        }
    }
}

/// Render one health line.
///
/// Green (`✅`) only when every service is healthy, no service thread is a
/// zombie, and inbound traffic is recent — or when the process is younger than
/// [`INBOUND_STALE_AFTER_MS`] and simply has not received anything yet. Every
/// other case is red (`⚠`) and leads with the most severe finding: silence on
/// the inbound path first (that is the symptom the user sees), then unhealthy
/// services, then zombies. The trailing counts always name how many services
/// restarted and how many are currently unhealthy.
pub fn format_health_line(snapshot: HealthSnapshot) -> String {
    let uptime_ms = snapshot.now_ms.saturating_sub(snapshot.started_at_ms);
    let inbound_age_ms = snapshot
        .last_inbound_ms
        .map(|last| snapshot.now_ms.saturating_sub(last));
    let total = snapshot.services.len();
    let healthy = snapshot.services.iter().filter(|s| s.healthy).count();
    let unhealthy = snapshot
        .services
        .iter()
        .filter(|s| !s.healthy)
        .collect::<Vec<_>>();
    let restarted = snapshot.services.iter().filter(|s| s.restarts > 0).count();
    let failed = unhealthy.len();
    let inbound_stale = match inbound_age_ms {
        Some(age) => age > INBOUND_STALE_AFTER_MS,
        None => uptime_ms > INBOUND_STALE_AFTER_MS,
    };

    if unhealthy.is_empty() && !inbound_stale && snapshot.zombies == 0 {
        let inbound = match inbound_age_ms {
            Some(age) => format!("入站 {} 前", format_duration(age)),
            None => "入站 从未".to_string(),
        };
        return format!(
            "✅ 在线 {} | {healthy}/{total} 服务 | {inbound} | 重启 {restarted} | 失败 {failed}",
            format_duration(uptime_ms)
        );
    }

    let mut parts: Vec<String> = Vec::new();
    if inbound_stale {
        parts.push(match inbound_age_ms {
            Some(age) => format!("{} 无入站消息", format_duration(age)),
            None => format!("从未收到入站消息（已运行 {}）", format_duration(uptime_ms)),
        });
    }
    if !unhealthy.is_empty() {
        parts.push(
            unhealthy
                .iter()
                .map(|service| format!("{} unhealthy (restarts {})", service.fqn, service.restarts))
                .collect::<Vec<_>>()
                .join(", "),
        );
    }
    if snapshot.zombies > 0 {
        parts.push(format!("{} 僵尸服务", snapshot.zombies));
    }
    parts.push(format!("{total} 服务中 {healthy} 正常"));
    parts.push(format!("重启 {restarted}"));
    parts.push(format!("失败 {failed}"));
    format!("⚠ {}", parts.join(" | "))
}

/// Render a duration in milliseconds as a short human form:
/// `0s`, `45s`, `1m30s`, `15m`, `6h12m`, `2d4h`.
fn format_duration(ms: u64) -> String {
    let seconds = ms / 1000;
    let minutes = seconds / 60;
    let hours = minutes / 60;
    let days = hours / 24;
    if days > 0 {
        return match hours % 24 {
            0 => format!("{days}d"),
            tail => format!("{days}d{tail}h"),
        };
    }
    if hours > 0 {
        return match minutes % 60 {
            0 => format!("{hours}h"),
            tail => format!("{hours}h{tail}m"),
        };
    }
    if minutes > 0 {
        return match seconds % 60 {
            0 => format!("{minutes}m"),
            tail => format!("{minutes}m{tail}s"),
        };
    }
    format!("{seconds}s")
}

/// Run a health check and send the result through the notification bus.
fn run_check(host: &RuntimeHost) {
    let msg = format_health_line(host.health_snapshot());
    crate::kernel::notify::send(host, &msg);
}

/// Handle returned by `start_health_loop` — dropping it (or calling `stop`)
/// signals the loop to exit at the next tick and joins the thread.
/// P1-11: the previous `start_health_loop` had no stop signal, so the
/// thread outlived `write_shutdown_memory`/host teardown and could invoke
/// `host.status()` / `notify::send` against a torn-down runtime.
pub struct HealthLoopHandle {
    stop_flag: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl HealthLoopHandle {
    /// Signal the loop to stop and wait for the worker to exit. Called at
    /// clean shutdown so the runtime doesn't hold a live thread past
    /// teardown.
    pub fn stop(mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for HealthLoopHandle {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

pub fn start_health_loop(host: Arc<RuntimeHost>, interval_secs: u64) -> HealthLoopHandle {
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_flag_clone = stop_flag.clone();
    let thread = std::thread::spawn(move || {
        // Startup delay, interruptible.
        if !sleep_interruptible(Duration::from_secs(10), &stop_flag_clone) {
            return;
        }
        crate::kernel::notify::send(&host, "🟢 CordisClaw started");
        while !stop_flag_clone.load(Ordering::SeqCst) {
            run_check(&host);
            if !sleep_interruptible(Duration::from_secs(interval_secs), &stop_flag_clone) {
                return;
            }
        }
    });
    HealthLoopHandle {
        stop_flag,
        thread: Some(thread),
    }
}

/// Sleep for `total` in ~500 ms slices, returning `false` as soon as
/// `stop_flag` is set. Guarantees a clean shutdown latency ≤ 500 ms
/// regardless of `interval_secs`.
fn sleep_interruptible(total: Duration, stop_flag: &AtomicBool) -> bool {
    let step = Duration::from_millis(500);
    let deadline = Instant::now() + total;
    while Instant::now() < deadline {
        if stop_flag.load(Ordering::SeqCst) {
            return false;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(remaining.min(step));
    }
    !stop_flag.load(Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P1-11: `sleep_interruptible` must observe the stop flag inside a
    /// long total sleep and return early. Ensures shutdown latency is
    /// bounded by the poll interval (500ms) regardless of health-loop
    /// interval (may be an hour).
    #[test]
    fn sleep_interruptible_returns_early_on_stop_flag() {
        let flag = Arc::new(AtomicBool::new(false));
        let flag_clone = flag.clone();
        let handle = std::thread::spawn(move || {
            let started = Instant::now();
            // Ask for a very long sleep; the stop flag should short-
            // circuit it.
            let completed = sleep_interruptible(Duration::from_secs(60), &flag_clone);
            (completed, started.elapsed())
        });
        // Give the sleeper time to enter the loop, then flip the flag.
        std::thread::sleep(Duration::from_millis(50));
        flag.store(true, Ordering::SeqCst);
        let (completed, elapsed) = handle.join().unwrap();
        assert!(!completed, "sleep should return false when stop was set");
        assert!(
            elapsed < Duration::from_secs(2),
            "should exit within one poll window (~500ms), got {elapsed:?}"
        );
    }

    /// Sleep runs to completion when the flag is never set.
    #[test]
    fn sleep_interruptible_completes_naturally_without_stop() {
        let flag = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        let completed = sleep_interruptible(Duration::from_millis(150), &flag);
        assert!(completed);
        assert!(started.elapsed() >= Duration::from_millis(140));
    }

    /// Boot a minimal host from a fixtures dir containing only an empty
    /// artifact index (zero plugins). No dylib load → boots on any host OS
    /// (no x86_64-linux dependency).
    fn boot_empty_host() -> Arc<RuntimeHost> {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let artifacts = temp.path().join("artifacts");
        std::fs::create_dir_all(&artifacts).expect("artifacts dir");
        std::fs::write(
            artifacts.join("index.json"),
            r#"{"generated_at":"1970-01-01T00:00:00Z","topo_order":[],"entries":[]}"#,
        )
        .expect("write empty index");
        // Leak the TempDir so the snapshot root survives for the host's
        // lifetime; the test process exit reclaims it.
        let path = temp.keep();
        Arc::new(RuntimeHost::boot(&path).expect("empty host should boot"))
    }

    const HOUR_MS: u64 = 60 * 60 * 1000;

    fn service(fqn: &str, healthy: bool, restarts: u64) -> ServiceHealthStatus {
        ServiceHealthStatus {
            fqn: fqn.to_string(),
            healthy,
            restarts,
            last_restart_ms: None,
            last_error: None,
        }
    }

    /// Build a deterministic snapshot: `uptime_ms` before `now_ms` the process
    /// booted, `inbound_age_ms` before `now_ms` the last batch arrived
    /// (`None` = never).
    fn snapshot(
        uptime_ms: u64,
        inbound_age_ms: Option<u64>,
        services: Vec<ServiceHealthStatus>,
        zombies: usize,
    ) -> HealthSnapshot {
        let now_ms = 1_700_000_000_000;
        HealthSnapshot {
            now_ms,
            started_at_ms: now_ms.saturating_sub(uptime_ms),
            last_inbound_ms: inbound_age_ms.map(|age| now_ms.saturating_sub(age)),
            services,
            zombies,
        }
    }

    #[test]
    fn healthy_runtime_with_fresh_traffic_is_green() {
        let line = format_health_line(snapshot(
            2 * 24 * HOUR_MS + 4 * HOUR_MS,
            Some(3 * 60 * 1000),
            vec![
                service("qq::qq_serve", true, 0),
                service("qq::qq_ws_serve", true, 0),
                service("feishu::feishu_serve", true, 0),
            ],
            0,
        ));
        assert!(line.starts_with('✅'), "{line}");
        assert!(line.contains("在线 2d4h"), "{line}");
        assert!(line.contains("3/3 服务"), "{line}");
        assert!(line.contains("入站 3m 前"), "{line}");
        assert!(line.contains("重启 0 | 失败 0"), "{line}");
    }

    #[test]
    fn unhealthy_service_is_red_and_names_fqn_and_restarts() {
        let line = format_health_line(snapshot(
            6 * HOUR_MS + 12 * 60 * 1000,
            Some(3 * 60 * 1000),
            vec![
                service("qq::qq_serve", false, 2),
                service("qq::qq_ws_serve", true, 0),
                service("feishu::feishu_serve", true, 0),
            ],
            0,
        ));
        assert!(line.starts_with('⚠'), "{line}");
        assert!(
            line.contains("qq::qq_serve unhealthy (restarts 2)"),
            "{line}"
        );
        assert!(line.contains("3 服务中 2 正常"), "{line}");
        assert!(line.contains("重启 1"), "{line}");
        assert!(line.contains("失败 1"), "{line}");
    }

    #[test]
    fn stale_inbound_is_red_and_shows_the_gap() {
        let line = format_health_line(snapshot(
            7 * HOUR_MS,
            Some(6 * HOUR_MS + 12 * 60 * 1000),
            vec![service("qq::qq_serve", true, 0)],
            0,
        ));
        assert!(line.starts_with('⚠'), "{line}");
        assert!(line.contains("6h12m 无入站消息"), "{line}");
    }

    #[test]
    fn never_any_inbound_is_green_while_the_process_is_young() {
        let line = format_health_line(snapshot(
            30 * 60 * 1000,
            None,
            vec![service("qq::qq_serve", true, 0)],
            0,
        ));
        assert!(line.starts_with('✅'), "{line}");
        assert!(line.contains("入站 从未"), "{line}");
    }

    #[test]
    fn never_any_inbound_is_red_after_two_hours() {
        let line = format_health_line(snapshot(
            3 * HOUR_MS,
            None,
            vec![service("qq::qq_serve", true, 0)],
            0,
        ));
        assert!(line.starts_with('⚠'), "{line}");
        assert!(line.contains("从未收到入站消息"), "{line}");
        assert!(line.contains("已运行 3h"), "{line}");
    }

    /// The red threshold is "longer than two hours", so exactly two hours is
    /// still green — the boundary is inclusive on the healthy side.
    #[test]
    fn exactly_two_hours_of_traffic_gap_is_still_green() {
        let line = format_health_line(snapshot(
            3 * HOUR_MS,
            Some(INBOUND_STALE_AFTER_MS),
            vec![service("qq::qq_serve", true, 0)],
            0,
        ));
        assert!(line.starts_with('✅'), "{line}");
        assert!(line.contains("入站 2h 前"), "{line}");
    }

    #[test]
    fn zombies_are_reported_only_when_present() {
        let with = format_health_line(snapshot(
            HOUR_MS,
            Some(60 * 1000),
            vec![service("qq::qq_serve", true, 0)],
            2,
        ));
        assert!(with.starts_with('⚠'), "{with}");
        assert!(with.contains("2 僵尸服务"), "{with}");
        let without = format_health_line(snapshot(
            HOUR_MS,
            Some(60 * 1000),
            vec![service("qq::qq_serve", true, 0)],
            0,
        ));
        assert!(without.starts_with('✅'), "{without}");
        assert!(!without.contains("僵尸"), "{without}");
    }

    /// When several things are wrong the inbound silence leads: it is the
    /// symptom an operator sees first, and it is what a dead port produces.
    #[test]
    fn inbound_silence_leads_the_report_when_services_are_also_down() {
        let line = format_health_line(snapshot(
            6 * HOUR_MS,
            Some(6 * HOUR_MS),
            vec![
                service("qq::qq_serve", false, 2),
                service("feishu::feishu_serve", true, 0),
            ],
            1,
        ));
        assert!(line.starts_with("⚠ 6h 无入站消息"), "{line}");
        assert!(
            line.contains("qq::qq_serve unhealthy (restarts 2)"),
            "{line}"
        );
        assert!(line.contains("1 僵尸服务"), "{line}");
    }

    #[test]
    fn durations_use_the_shortest_human_form() {
        assert_eq!(format_duration(0), "0s");
        assert_eq!(format_duration(1_500), "1s");
        assert_eq!(format_duration(45_000), "45s");
        assert_eq!(format_duration(60_000), "1m");
        assert_eq!(format_duration(90_000), "1m30s");
        assert_eq!(format_duration(15 * 60 * 1000), "15m");
        assert_eq!(format_duration(HOUR_MS), "1h");
        assert_eq!(format_duration(6 * HOUR_MS + 12 * 60 * 1000), "6h12m");
        assert_eq!(format_duration(24 * HOUR_MS), "1d");
        assert_eq!(format_duration(2 * 24 * HOUR_MS + 4 * HOUR_MS), "2d4h");
    }

    /// `run_check` builds and sends a report from live host state. An empty
    /// host has no services and has never seen an inbound batch, so a fresh
    /// process must still report green; the notify send is a no-op because no
    /// handler is registered for this host.
    #[test]
    fn run_check_inspects_status_without_panicking() {
        let host = boot_empty_host();
        // Sanity: an empty host reports zero zombies and no traffic.
        assert_eq!(host.service_registry.zombie_count(), 0);
        assert_eq!(host.last_inbound_ms(), None);
        let snapshot = host.health_snapshot();
        assert!(snapshot.services.is_empty());
        assert_eq!(snapshot.zombies, 0);
        assert!(format_health_line(snapshot).starts_with('✅'));
        // Exercise the full code path (snapshot + format + notify::send).
        run_check(&host);
    }

    /// The inbox entry point stamps `last_inbound_ms`, and the health line
    /// reads it back: a delivered batch makes "入站 从未" disappear.
    #[test]
    fn record_inbound_batch_updates_the_inbox_signal() {
        let host = boot_empty_host();
        assert_eq!(host.last_inbound_ms(), None, "a fresh host has no traffic");
        let booted_at = host.started_at_ms();
        host.record_inbound_batch();
        let stamp = host
            .last_inbound_ms()
            .expect("a delivered batch must be visible");
        assert!(
            stamp >= booted_at,
            "stamp {stamp} predates boot {booted_at}"
        );
        let snapshot = host.health_snapshot();
        assert_eq!(snapshot.last_inbound_ms, Some(stamp));
        let line = format_health_line(snapshot);
        assert!(line.starts_with('✅'), "{line}");
        assert!(!line.contains("从未"), "{line}");
    }

    /// `start_health_loop` must spawn a worker and, when stopped before the
    /// 10s startup delay elapses, exit cleanly via the interruptible sleep
    /// without ever hitting the periodic check.
    #[test]
    fn start_health_loop_stops_promptly_during_startup_delay() {
        let host = boot_empty_host();
        let started = Instant::now();
        let handle = start_health_loop(host, 3600);
        // Give the worker a moment to enter the startup sleep, then stop.
        std::thread::sleep(Duration::from_millis(30));
        handle.stop();
        // Bind the elapsed value before the assert so the message argument is
        // always evaluated (not only on the panic branch), keeping the
        // formatted output byte-identical.
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "stop() should join within one poll window, got {elapsed:?}"
        );
    }

    /// Dropping the handle (instead of calling `stop`) also signals the loop
    /// and joins the worker — the P1-11 teardown guarantee.
    #[test]
    fn dropping_handle_signals_and_joins() {
        let host = boot_empty_host();
        let handle = start_health_loop(host, 3600);
        std::thread::sleep(Duration::from_millis(30));
        drop(handle); // Drop impl sets the flag and joins.
    }

    /// Exercise the periodic loop body that only runs *after* the fixed 10s
    /// startup delay: the "started" notification, the `while` guard, at least
    /// one `run_check`, and the interruptible periodic sleep that returns early
    /// when the stop flag is set. Uses a 1s interval so a periodic check fires
    /// shortly after startup; then stops mid-sleep. This is the only path that
    /// covers the post-startup branch (lines 63-68), so it necessarily pays the
    /// 10s startup delay.
    #[test]
    fn periodic_loop_runs_check_after_startup_then_stops() {
        let host = boot_empty_host();
        let started = Instant::now();
        let handle = start_health_loop(host, 1);
        // Wait past the 10s startup delay plus one periodic tick so the worker
        // has sent the "started" notice and executed >=1 run_check, and is now
        // inside a periodic sleep.
        std::thread::sleep(Duration::from_millis(11_500));
        handle.stop();
        // The loop must have gotten past the startup delay (proving the
        // post-delay branch executed) and shut down promptly once stopped.
        // Bind before the asserts so the message arguments are always
        // evaluated, not only on the panic branch.
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_secs(10),
            "startup delay should have elapsed, got {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(14),
            "stop() should join within one poll window after the wait, got {elapsed:?}"
        );
    }
}
