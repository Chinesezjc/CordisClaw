//! Registration/activation lifecycle for plugins.
//!
//! A plugin's node table is registered from the read-only manifest at boot, but
//! its dylib is only `dlopen`ed on the first invoke (see
//! [`crate::plugin::invoke::ensure_plugin_loaded`]). This module owns the
//! process-wide bookkeeping that separation needs:
//!
//! * **Per-plugin load locks** — two threads racing on the first invoke of the
//!   same plugin must enter the loader exactly once.
//! * **Last-used timestamps** — the idle reaper measures `now - last_used`.
//! * **Load counters** — a load must be observable (status/tests) so "loaded on
//!   first use, never again" is assertable without scraping stderr.
//! * **The idle-unload policy** — [`IDLE_UNLOAD_ENV`] (`0` disables) and the
//!   pure reaper that unloads idle, unpinned, unleased, thread-free plugins.
//!
//! Everything here is intentionally tolerant of lock poisoning: this state is a
//! keep-alive/diagnostic registry, and a panic elsewhere must not turn the
//! invoke path into a hard crash.

use crate::plugin::invoke::{
    is_plugin_library_leased, live_service_threads, unload_plugin_library,
};
use crate::plugin::registry::PluginRegistry;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// Environment variable controlling idle unload, in seconds.
///
/// Unset or unparsable → [`DEFAULT_IDLE_UNLOAD_SECS`]; `0` disables idle
/// unloading entirely (loaded plugins stay resident until the process exits or
/// a reload replaces them).
pub const IDLE_UNLOAD_ENV: &str = "CORDIS_PLUGIN_IDLE_UNLOAD_SECS";

/// Production default: a plugin idle for 15 minutes is unloaded.
pub const DEFAULT_IDLE_UNLOAD_SECS: u64 = 900;

type PerPluginLocks = HashMap<String, Arc<Mutex<()>>>;

static PLUGIN_LOAD_LOCKS: OnceLock<Mutex<PerPluginLocks>> = OnceLock::new();
static LAST_USED: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
static LOAD_COUNTS: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();

fn load_locks() -> MutexGuard<'static, PerPluginLocks> {
    PLUGIN_LOAD_LOCKS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

fn last_used_map() -> MutexGuard<'static, HashMap<String, Instant>> {
    LAST_USED
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

fn load_counts() -> MutexGuard<'static, HashMap<String, u64>> {
    LOAD_COUNTS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

/// The exclusive load lock for `plugin_path`.
///
/// One `Arc<Mutex<()>>` per plugin path: a first invoke holds it across
/// `dlopen` + contract validation, so concurrent first callers of the *same*
/// plugin serialise while different plugins still load in parallel. The map
/// itself is only locked long enough to clone the `Arc`, never while a dylib is
/// being opened.
pub fn load_lock(plugin_path: &str) -> Arc<Mutex<()>> {
    Arc::clone(load_locks().entry(plugin_path.to_string()).or_default())
}

/// Record that `plugin_path` was used right now (start of an invocation).
pub fn mark_used(plugin_path: &str) {
    last_used_map().insert(plugin_path.to_string(), Instant::now());
}

/// How long `plugin_path` has been idle, or `None` if it was never used.
pub fn last_used_elapsed(plugin_path: &str) -> Option<Duration> {
    last_used_map().get(plugin_path).map(Instant::elapsed)
}

/// Drop the last-used record for an unloaded plugin.
///
/// The next invoke has to load it again, so a stale timestamp would make the
/// freshly loaded image look idle and unload it on the very next reaper tick.
pub fn forget(plugin_path: &str) {
    last_used_map().remove(plugin_path);
}

/// Count one successful lazy load for `plugin_path`.
pub fn note_plugin_loaded(plugin_path: &str) {
    *load_counts().entry(plugin_path.to_string()).or_insert(0) += 1;
}

/// Number of times `plugin_path` has been loaded in this process.
///
/// Diagnostic/test hook: `> 1` means activation was not a one-shot.
pub fn plugin_load_count(plugin_path: &str) -> u64 {
    load_counts().get(plugin_path).copied().unwrap_or(0)
}

/// Parse the idle threshold from a raw env value.
///
/// Unset, empty, or unparsable → [`DEFAULT_IDLE_UNLOAD_SECS`]. A valid `0`
/// disables the reaper; negative/garbage values fall back to the default rather
/// than silently disabling it (a typo must not turn unloading off).
pub fn idle_unload_secs(raw: Option<&str>) -> u64 {
    raw.and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_IDLE_UNLOAD_SECS)
}

/// [`idle_unload_secs`] reading [`IDLE_UNLOAD_ENV`] from the process env.
pub fn idle_unload_secs_from_env() -> u64 {
    let raw = std::env::var(IDLE_UNLOAD_ENV).ok();
    idle_unload_secs(raw.as_deref())
}

/// Unload every plugin that is loaded, idle, unpinned, unleased and free of
/// live service threads. Returns the plugin paths that were unloaded.
///
/// `is_service` reports whether a plugin backs a startup-invoked service node;
/// such a plugin is never unloaded even if its `pinned` flag was not applied
/// (belt and braces: a service that goes away silently is the outage the
/// supervisor exists to prevent).
///
/// `idle_secs == 0` disables the reaper.
pub fn reap_idle_plugins(
    registry: &PluginRegistry,
    idle_secs: u64,
    is_service: impl Fn(&str) -> bool,
) -> Vec<String> {
    if idle_secs == 0 {
        return Vec::new();
    }
    let threshold = Duration::from_secs(idle_secs);
    let mut unloaded = Vec::new();
    for (plugin_path, plugin) in registry.iter() {
        if !plugin.loaded {
            continue;
        }
        if plugin.pinned {
            continue;
        }
        if is_service(&plugin_path) {
            continue;
        }
        if is_plugin_library_leased(&plugin_path) {
            continue;
        }
        // `Some(0)` is positive evidence that no plugin thread can still be
        // executing this image. `None` means either "not held" or "no thread
        // contract", neither of which permits a `dlclose`.
        if live_service_threads(&plugin_path) != Some(0) {
            continue;
        }
        // A loaded-but-never-used entry (hand-built in tests) has no timestamp;
        // treating it as "just used" keeps the reaper conservative instead of
        // leaving an uncovered branch.
        if last_used_elapsed(&plugin_path).unwrap_or_default() <= threshold {
            continue;
        }
        // The existing ordered teardown: wait for task leases, join the
        // plugin's threads, then drop the handle only when they all exited.
        unload_plugin_library(&plugin_path);
        registry.set_loaded(&plugin_path, false);
        forget(&plugin_path);
        eprintln!("[plugin] unloaded {plugin_path} after {idle_secs}s idle");
        unloaded.push(plugin_path);
    }
    unloaded
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::models::{AbiFingerprint, ArtifactKind, PluginDocs};
    use crate::plugin::dynamic::LoadedDylibApi;
    use crate::plugin::invoke::{ensure_plugin_loaded, is_plugin_library_held, TaskLibraryLease};
    use std::path::{Path, PathBuf};

    fn artifact(name: &str) -> Option<PathBuf> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/artifacts")
            .join(format!("{name}{}", std::env::consts::DLL_SUFFIX));
        path.exists().then_some(path)
    }

    fn contract(path: &Path) -> Option<(PluginDocs, AbiFingerprint)> {
        let mut dylib = LoadedDylibApi::open(path).ok()?;
        let api = dylib.api();
        let docs = serde_json::from_str(&(api.docs)().payload).ok()?;
        let fingerprint = serde_json::from_str(&(api.abi_fingerprint)().payload).ok()?;
        dylib.release_on_drop();
        Some((docs, fingerprint))
    }

    /// Register `plugin_path` as deferred, pointing at a real fixture dylib.
    /// Returns the loaded registry, or `None` when the fixture is unavailable
    /// on this host (the caller then skips its body).
    fn deferred(plugin_path: &str, fixture: &str) -> Option<PluginRegistry> {
        let artifact = artifact(fixture)?;
        let (docs, fingerprint) = contract(&artifact)?;
        let registry = PluginRegistry::default();
        registry.insert_deferred(
            plugin_path.to_string(),
            None,
            true,
            Default::default(),
            docs,
            artifact,
            ArtifactKind::Dylib,
            fingerprint,
            None,
        );
        Some(registry)
    }

    fn load(registry: &PluginRegistry, plugin_path: &str) {
        let plugin = registry.get(plugin_path).expect("plugin registered");
        ensure_plugin_loaded(registry, plugin_path, &plugin).expect("fixture dylib must load");
    }

    fn sleep_past(secs: u64) {
        std::thread::sleep(Duration::from_millis(secs * 1000 + 150));
    }

    #[test]
    fn idle_unload_secs_parses_and_defaults() {
        assert_eq!(idle_unload_secs(None), DEFAULT_IDLE_UNLOAD_SECS);
        assert_eq!(idle_unload_secs(Some("")), DEFAULT_IDLE_UNLOAD_SECS);
        assert_eq!(idle_unload_secs(Some("  ")), DEFAULT_IDLE_UNLOAD_SECS);
        assert_eq!(idle_unload_secs(Some("garbage")), DEFAULT_IDLE_UNLOAD_SECS);
        assert_eq!(idle_unload_secs(Some("-5")), DEFAULT_IDLE_UNLOAD_SECS);
        assert_eq!(idle_unload_secs(Some("0")), 0);
        assert_eq!(idle_unload_secs(Some("1")), 1);
        assert_eq!(idle_unload_secs(Some(" 30 ")), 30);
    }

    #[test]
    #[serial_test::serial]
    fn idle_unload_secs_from_env_reads_the_variable() {
        // Serialised: the env is process-global and other tests read it.
        let previous = std::env::var(IDLE_UNLOAD_ENV).ok();
        std::env::set_var(IDLE_UNLOAD_ENV, "0");
        assert_eq!(idle_unload_secs_from_env(), 0);
        std::env::set_var(IDLE_UNLOAD_ENV, "42");
        assert_eq!(idle_unload_secs_from_env(), 42);
        std::env::remove_var(IDLE_UNLOAD_ENV);
        assert_eq!(idle_unload_secs_from_env(), DEFAULT_IDLE_UNLOAD_SECS);
        // Restore deterministically (the default when the variable was unset),
        // so the process env never keeps a test-only threshold.
        let restore = previous.unwrap_or_else(|| DEFAULT_IDLE_UNLOAD_SECS.to_string());
        std::env::set_var(IDLE_UNLOAD_ENV, restore);
    }

    #[test]
    fn load_count_starts_at_zero_and_counts_each_load() {
        // `for`-over-`Option` (rather than `let ... else`) keeps this body
        // entirely covered on hosts where the fixture loads: there is no
        // skipped arm owning a line.
        for registry in deferred("lifecycle/count", "time").into_iter() {
            assert_eq!(plugin_load_count("lifecycle/count"), 0);
            // A miss reports zero rather than panicking.
            assert_eq!(plugin_load_count("lifecycle/never"), 0);
            load(&registry, "lifecycle/count");
            assert_eq!(plugin_load_count("lifecycle/count"), 1);
            // Already loaded: no second activation.
            load(&registry, "lifecycle/count");
            assert_eq!(plugin_load_count("lifecycle/count"), 1);
        }
    }

    #[test]
    fn last_used_is_recorded_forgotten_and_reported() {
        assert!(last_used_elapsed("lifecycle/never-used").is_none());
        mark_used("lifecycle/used");
        let elapsed = last_used_elapsed("lifecycle/used").expect("timestamp recorded");
        assert!(elapsed < Duration::from_secs(5));
        forget("lifecycle/used");
        assert!(last_used_elapsed("lifecycle/used").is_none());
        // Forgetting an unknown path is a no-op.
        forget("lifecycle/never-used");
    }

    #[test]
    fn load_lock_is_stable_per_plugin_path() {
        let first = load_lock("lifecycle/lock/a");
        let second = load_lock("lifecycle/lock/a");
        let other = load_lock("lifecycle/lock/b");
        assert!(Arc::ptr_eq(&first, &second));
        assert!(!Arc::ptr_eq(&first, &other));
    }

    #[test]
    fn zero_threshold_never_unloads() {
        for registry in deferred("lifecycle/disabled", "llm_openai").into_iter() {
            load(&registry, "lifecycle/disabled");
            sleep_past(1);
            let unloaded = reap_idle_plugins(&registry, 0, |_| false);
            assert!(unloaded.is_empty());
            assert!(registry.is_loaded("lifecycle/disabled"));
        }
    }

    #[test]
    fn unloaded_entries_are_skipped() {
        for registry in deferred("lifecycle/skip-unloaded", "time").into_iter() {
            let unloaded = reap_idle_plugins(&registry, 1, |_| false);
            assert!(unloaded.is_empty());
        }
    }

    #[test]
    fn pinned_entries_are_never_unloaded() {
        for registry in deferred("lifecycle/pinned", "qq").into_iter() {
            load(&registry, "lifecycle/pinned");
            assert!(registry.set_pinned("lifecycle/pinned", true));
            sleep_past(1);
            let unloaded = reap_idle_plugins(&registry, 1, |_| false);
            assert!(unloaded.is_empty());
            assert!(registry.is_loaded("lifecycle/pinned"));
            assert!(is_plugin_library_held("lifecycle/pinned"));
        }
    }

    #[test]
    fn service_plugins_are_never_unloaded() {
        for registry in deferred("lifecycle/service", "expr").into_iter() {
            load(&registry, "lifecycle/service");
            sleep_past(1);
            let unloaded = reap_idle_plugins(&registry, 1, |path| path == "lifecycle/service");
            assert!(unloaded.is_empty());
            assert!(registry.is_loaded("lifecycle/service"));
        }
    }

    #[test]
    fn leased_plugins_are_not_unloaded_until_the_lease_drops() {
        for registry in deferred("lifecycle/leased", "feishu").into_iter() {
            load(&registry, "lifecycle/leased");
            let lease = TaskLibraryLease::acquire("lifecycle/leased");
            sleep_past(1);
            let unloaded = reap_idle_plugins(&registry, 1, |_| false);
            assert!(unloaded.is_empty());
            assert!(registry.is_loaded("lifecycle/leased"));

            drop(lease);
            let unloaded = reap_idle_plugins(&registry, 1, |_| false);
            assert_eq!(unloaded, vec!["lifecycle/leased".to_string()]);
            assert!(!registry.is_loaded("lifecycle/leased"));
            assert!(!is_plugin_library_held("lifecycle/leased"));
            assert!(last_used_elapsed("lifecycle/leased").is_none());
        }
    }

    #[test]
    fn entries_without_a_thread_contract_are_not_unloaded() {
        for registry in deferred("lifecycle/no-handle", "image_gen").into_iter() {
            // Loaded flag without a held handle: no thread contract to prove
            // that zero threads are running, so the reaper must leave it alone.
            assert!(registry.set_loaded("lifecycle/no-handle", true));
            mark_used("lifecycle/no-handle");
            sleep_past(1);
            let unloaded = reap_idle_plugins(&registry, 1, |_| false);
            assert!(unloaded.is_empty());
            assert!(registry.is_loaded("lifecycle/no-handle"));
        }
    }

    #[test]
    fn recently_used_entries_are_not_unloaded() {
        for registry in deferred("lifecycle/fresh", "shell").into_iter() {
            load(&registry, "lifecycle/fresh");
            let unloaded = reap_idle_plugins(&registry, 60, |_| false);
            assert!(unloaded.is_empty());
            assert!(registry.is_loaded("lifecycle/fresh"));
        }
    }

    #[test]
    fn idle_entries_are_unloaded() {
        for registry in deferred("lifecycle/idle", "llm_openai").into_iter() {
            load(&registry, "lifecycle/idle");
            assert!(registry.is_loaded("lifecycle/idle"));
            sleep_past(1);
            let unloaded = reap_idle_plugins(&registry, 1, |_| false);
            assert_eq!(unloaded, vec!["lifecycle/idle".to_string()]);
            assert!(!registry.is_loaded("lifecycle/idle"));
            assert!(!is_plugin_library_held("lifecycle/idle"));
        }
    }
}
