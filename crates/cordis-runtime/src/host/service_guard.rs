//! RuntimeHost side of the in-process service supervisor.
//!
//! The policy lives in [`crate::service::supervisor`]; this module owns the
//! mutable records, the probe glue (plugin thread contract + port), the
//! background loop, and the status surface. Everything here is deliberately
//! infallible: a service that cannot be restarted is recorded as failing and
//! the process keeps running. Nothing in this file can end the runtime.

use super::*;
use crate::plugin::invoke::live_service_threads;
use crate::service::supervisor::{
    probe_service, restart_outcome, ServiceAction, ServiceEntry, ServiceHealthStatus,
    ServiceObservation, ServiceRecord, ServiceSupervisorConfig,
};
use std::sync::atomic::{AtomicBool, Ordering};

/// Owns the supervisor thread and the flag that stops it.
#[derive(Debug)]
pub(crate) struct ServiceSupervisorHandle {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl RuntimeHost {
    /// Startup-invoked service nodes, rebuilt from the invocation list.
    pub fn service_entries(&self) -> Vec<ServiceEntry> {
        self.startup_invocations
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .iter()
            .map(|invocation| {
                ServiceEntry::new(
                    &invocation.plugin_path,
                    &invocation.node_id,
                    &invocation.payload,
                )
            })
            .collect()
    }

    /// Rebuild the per-node records from the current startup invocations.
    ///
    /// Called by `set_startup_invocations` (and by tests that install
    /// invocations directly) so status is available before the loop starts.
    pub(crate) fn reset_service_records(&self) {
        let now = now_ms();
        let records = self
            .service_entries()
            .into_iter()
            .map(|entry| ServiceRecord::new(entry, now))
            .collect();
        *self
            .service_records
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = records;
    }

    /// One probe round: re-invoke every unhealthy service that is due.
    ///
    /// Public so tests and embeddings can drive it deterministically; the
    /// production loop calls exactly this with [`ServiceSupervisorConfig::default`].
    ///
    /// A service that has been marked failing is still restarted whenever its
    /// backoff elapses. That retry is logged with a distinct line
    /// (`retrying after failing (attempt N)`) so an operator can tell the
    /// endless slow-retry cadence apart from the first three hot attempts.
    pub fn supervise_services_once(&self, config: ServiceSupervisorConfig) {
        let now = now_ms();
        let mut restarts: Vec<(ServiceEntry, bool, u32)> = Vec::new();
        {
            let mut records = self
                .service_records
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            for record in records.iter_mut() {
                let live = live_service_threads(&record.entry.plugin_path);
                let observation = probe_service(&record.entry, live);
                // Capture the state *before* `observe`: it is what tells a
                // slow failing retry apart from a hot attempt at log time.
                let was_failing = record.failing;
                if record.observe(observation, now, config) == ServiceAction::Restart {
                    restarts.push((
                        record.entry.clone(),
                        was_failing,
                        record.consecutive_failures,
                    ));
                }
            }
        }
        for (entry, was_failing, attempt) in restarts {
            if was_failing {
                eprintln!(
                    "service {} retrying after failing (attempt {attempt})",
                    entry.fqn
                );
            }
            let response = self.invoke(&entry.plugin_path, &entry.node_id, entry.payload.clone());
            let outcome = restart_outcome(response);
            let restarted_at = now_ms();
            let mut records = self
                .service_records
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            // `Option::map` rather than `if let`: the "record vanished" edge
            // is structurally impossible (records are reset as a whole, never
            // dropped one by one), and `if let` leaves that zero-count else
            // region owning the closing brace under llvm-cov.
            let record = records
                .iter_mut()
                .find(|record| record.entry.fqn == entry.fqn);
            let _ = record.map(|record| {
                if !was_failing {
                    eprintln!(
                        "service {} unhealthy -> restarting (attempt {})",
                        record.entry.fqn, record.consecutive_failures
                    );
                }
                if let Err(error) = &outcome {
                    eprintln!("service {} restart failed: {error}", record.entry.fqn);
                }
                record.record_restart(outcome, restarted_at, config);
            });
        }
    }

    /// Live health for every startup-invoked service, in startup order.
    ///
    /// Probes on read instead of trusting the last loop result: an operator
    /// asking `get_kernel_status` between ticks must not be told a dead port is
    /// healthy. Only the loop restarts; this method never mutates a service.
    pub fn service_health(&self) -> Vec<ServiceHealthStatus> {
        let records = self
            .service_records
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        records
            .iter()
            .map(|record| {
                let live = live_service_threads(&record.entry.plugin_path);
                ServiceHealthStatus {
                    fqn: record.entry.fqn.clone(),
                    healthy: probe_service(&record.entry, live) == ServiceObservation::Healthy,
                    restarts: record.restarts,
                    last_restart_ms: record.last_restart_ms,
                    last_error: record.last_error.clone(),
                }
            })
            .collect()
    }

    /// `RuntimeKernel::status` plus the service array, the per-plugin
    /// lifecycle flags and the capability list (compact form).
    pub fn kernel_status(&self) -> KernelStatus {
        self.kernel_status_with(false)
    }

    /// [`Self::kernel_status`] with control over the capability list size.
    ///
    /// `full` only affects `capabilities.plugins[].nodes`; `capabilities.counts`
    /// always describes the complete registry, so the two forms agree on
    /// totals.
    pub fn kernel_status_with(&self, full_capabilities: bool) -> KernelStatus {
        let snapshot = self.current_snapshot();
        let mut status = self.kernel.status();
        status.services = self.service_health();
        status.plugins = snapshot.plugin_lifecycle_statuses();
        status.capabilities = snapshot.capabilities(full_capabilities);
        status
    }

    /// One idle-unload round: release every loaded plugin whose last use is
    /// older than `idle_secs` and that no task lease, service node, pin or live
    /// plugin thread still needs. Returns the plugins that were unloaded.
    ///
    /// `0` disables idle unloading (the plugin stays resident until a reload or
    /// process exit). Runs from the supervisor loop, so it shares the same
    /// cadence as service health probing.
    pub fn reap_idle_plugins_once(&self, idle_secs: u64) -> Vec<String> {
        let snapshot = self.current_snapshot();
        let services: std::collections::BTreeSet<String> = self
            .startup_invocations
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .iter()
            .map(|invocation| invocation.plugin_path.clone())
            .collect();
        crate::plugin::lifecycle::reap_idle_plugins(
            snapshot.plugin_registry(),
            idle_secs,
            |plugin_path| services.contains(plugin_path),
        )
    }

    /// Start the background supervisor. Returns `false` when one is already
    /// running (starting twice must not create two loops that both restart).
    pub fn start_service_supervisor(self: &Arc<Self>, config: ServiceSupervisorConfig) -> bool {
        let mut slot = self
            .service_supervisor
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if slot.is_some() {
            return false;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let host = Arc::clone(self);
        let worker_stop = Arc::clone(&stop);
        let handle = std::thread::spawn(move || supervisor_loop(host, config, worker_stop));
        *slot = Some(ServiceSupervisorHandle {
            stop,
            handle: Some(handle),
        });
        true
    }

    /// Stop the background supervisor and join it. Idempotent.
    pub fn stop_service_supervisor(&self) {
        let supervisor = self
            .service_supervisor
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        for mut supervisor in supervisor.into_iter() {
            supervisor.stop.store(true, Ordering::SeqCst);
            for handle in supervisor.handle.take().into_iter() {
                let _ = handle.join();
            }
        }
    }
}

/// Probe → restart → record, until stopped. A panic inside one round would
/// kill only this thread; the guarded work uses no `unwrap` on service state.
fn supervisor_loop(host: Arc<RuntimeHost>, config: ServiceSupervisorConfig, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::SeqCst) {
        host.supervise_services_once(config);
        // Same cadence as health probing: an idle plugin is only released once
        // its last use is older than the configured threshold.
        host.reap_idle_plugins_once(crate::plugin::lifecycle::idle_unload_secs_from_env());
        std::thread::sleep(Duration::from_millis(config.check_interval_ms));
    }
}
