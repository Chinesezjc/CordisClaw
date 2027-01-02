//! Coverage for `plugin::invoke` — the `PluginInvoker` façade and the
//! `invoke_registered_plugin` dispatch/validation branches.
//!
//! ## Why a hand-built registry
//!
//! The prebuilt fixture dylibs under `fixtures/artifacts/` are loadable on
//! this host (they are native `.dylib`s), but `index.json` records the
//! artifacts' `target_triple` as `x86_64-unknown-linux-gnu`. The loader
//! compares that recorded triple against the host triple and marks every
//! dylib plugin `Unavailable(AbiMismatch)` before it is ever opened
//! (loader.rs). Consequently `PluginInvoker::load(fixtures_root)` yields a
//! registry in which no dylib plugin is `Loaded`, so the *success* path of
//! `invoke_registered_plugin` is unreachable through that door on a
//! cross-triple checkout.
//!
//! To drive the real dylib invoke path deterministically, these tests read
//! the *actual* ABI fingerprint and docs directly out of a fixture dylib
//! (via the public `LoadedDylibApi`) and hand-register a `Loaded` entry
//! through `PluginRegistry::insert_loaded`. That entry's recorded
//! fingerprint/docs then match what the dylib exports at invoke time, so the
//! fingerprint-and-docs contract checks pass and the plugin's `handle` runs.
//! Mismatch branches are covered by registering a deliberately wrong
//! fingerprint / docs.

use cordis_plugin_sdk::{NodeDoc, NodeType};
use cordis_runtime::agent_api::AgentToolHost;
use cordis_runtime::core::error::RuntimeError;
use cordis_runtime::core::models::{
    AbiFingerprint, ArtifactKind, PluginDocs, PluginExecution, PluginLoadResult,
    PluginUnavailableReason,
};
use cordis_runtime::host::{RuntimeHost, StartupInvocation};
use cordis_runtime::plugin::artifact::sha256_file;
use cordis_runtime::plugin::dynamic::{
    last_retention_diagnostic_for, released_dylib_count, retained_dylib_count,
    retention_diagnostic, LoadedDylibApi,
};
use cordis_runtime::plugin::invoke::{
    invoke_registered_plugin, is_plugin_library_held, unload_plugin_library,
    unload_plugin_library_with_timeout, PluginInvoker,
};
use cordis_runtime::plugin::lifecycle::plugin_load_count;
use cordis_runtime::plugin::registry::PluginRegistry;
use cordis_runtime::service::supervisor::ServiceSupervisorConfig;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn artifacts_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/artifacts")
        .canonicalize()
        .expect("fixtures/artifacts must exist")
}

/// prepare-artifacts 按宿主平台命名产物（Linux `time.so` / macOS
/// `time.dylib`），路径必须用 DLL_SUFFIX 拼接而不能写死。
fn time_artifact() -> PathBuf {
    artifacts_dir().join(format!("time{}", std::env::consts::DLL_SUFFIX))
}

/// Read the real ABI fingerprint and docs a fixture dylib exports, so a
/// hand-registered `Loaded` entry passes the runtime contract checks.
fn dylib_fingerprint_and_docs(dylib: &Path) -> (AbiFingerprint, PluginDocs) {
    let api = LoadedDylibApi::open(dylib).expect("fixture dylib should dlopen on host");
    let api = api.api();
    let fp: AbiFingerprint =
        serde_json::from_str(&(api.abi_fingerprint)().payload).expect("fingerprint json");
    let docs: PluginDocs = serde_json::from_str(&(api.docs)().payload).expect("docs json");
    (fp, docs)
}

/// Hand-register a fixture dylib as a `Loaded` plugin whose recorded
/// fingerprint/docs match what the dylib actually exports.
fn register_loaded_dylib(
    registry: &PluginRegistry,
    plugin_path: &str,
    artifact: &Path,
) -> PluginDocs {
    let (fp, docs) = dylib_fingerprint_and_docs(artifact);
    registry.insert_loaded(
        plugin_path.to_string(),
        None,
        true,
        BTreeSet::new(),
        docs.clone(),
        artifact.to_path_buf(),
        ArtifactKind::Dylib,
        fp,
        None,
    );
    docs
}

/// Hand-register a fixture dylib the way the loader does after this change:
/// `Loaded` (its manifest node table is known) but **not** `loaded`, so the
/// first invoke has to activate it.
fn register_deferred_dylib(
    registry: &PluginRegistry,
    plugin_path: &str,
    artifact: &Path,
) -> PluginDocs {
    let (fp, docs) = dylib_fingerprint_and_docs(artifact);
    registry.insert_deferred(
        plugin_path.to_string(),
        None,
        true,
        BTreeSet::new(),
        docs.clone(),
        artifact.to_path_buf(),
        ArtifactKind::Dylib,
        fp,
        None,
    );
    docs
}

// ---------------------------------------------------------------------------
// PluginInvoker façade
// ---------------------------------------------------------------------------

// `PluginInvoker::load` boots off the real fixtures tree; the accessors
// expose the fixtures root and the populated registry. Even where dylibs are
// AbiMismatch, the registry is non-empty and the root round-trips.
#[test]
fn invoker_load_exposes_root_and_registry() {
    let root = PluginInvoker::default_fixtures_root();
    let invoker = PluginInvoker::load(&root).expect("fixtures should load");
    assert_eq!(invoker.fixtures_root(), root.as_path());
    assert!(
        !invoker.plugin_registry().is_empty(),
        "fixtures declare plugins, registry must be non-empty"
    );
}

// `PluginInvoker::default_fixtures_root` resolves to an existing directory
// containing the plugins tree.
#[test]
fn default_fixtures_root_points_at_fixtures() {
    let root = PluginInvoker::default_fixtures_root();
    assert!(root.join("plugins").exists(), "root={}", root.display());
}

// `PluginInvoker::invoke` forwards to `invoke_registered_plugin`; invoking an
// unknown plugin path surfaces `PluginNotRegistered` through the façade.
#[test]
fn invoker_invoke_unknown_plugin_is_not_registered() {
    let invoker =
        PluginInvoker::load(PluginInvoker::default_fixtures_root()).expect("fixtures load");
    let err = invoker
        .invoke("no/such/plugin", "n", "{}".to_string())
        .expect_err("unknown plugin must error");
    assert!(matches!(err, RuntimeError::PluginNotRegistered { .. }));
}

// ---------------------------------------------------------------------------
// invoke_registered_plugin — validation / error branches
// ---------------------------------------------------------------------------

#[test]
fn unregistered_plugin_errors() {
    let registry = PluginRegistry::default();
    let err =
        invoke_registered_plugin(&registry, "ghost", "n", "{}".to_string()).expect_err("must fail");
    assert!(
        matches!(&err, RuntimeError::PluginNotRegistered { plugin_path } if plugin_path == "ghost"),
        "wrong variant: {err:?}"
    );
}

// A plugin registered as Unavailable must not be invoked; the recorded reason
// and `required` flag are propagated verbatim.
#[test]
fn unavailable_plugin_propagates_reason() {
    let registry = PluginRegistry::default();
    registry.insert_unavailable(
        "down".to_string(),
        None,
        true,
        BTreeSet::new(),
        PluginUnavailableReason::InitFailed,
        vec!["boom".to_string()],
    );
    let err =
        invoke_registered_plugin(&registry, "down", "n", "{}".to_string()).expect_err("must fail");
    assert!(
        matches!(&err, RuntimeError::PluginUnavailable { plugin_path, reason, required } if plugin_path == "down" && *reason == PluginUnavailableReason::InitFailed && *required),
        "wrong variant: {err:?}"
    );
}

// A Loaded dylib whose docs lack the requested node id must surface
// `NodeDocsNotFound` (the node-existence guard fires before the artifact is
// opened).
#[test]
fn loaded_dylib_missing_node_errors() {
    let registry = PluginRegistry::default();
    register_loaded_dylib(&registry, "time", &time_artifact());
    let err = invoke_registered_plugin(&registry, "time", "no_such_node", "{}".to_string())
        .expect_err("missing node must fail");
    assert!(
        matches!(&err, RuntimeError::NodeDocsNotFound { plugin_path, node_id } if plugin_path == "time" && node_id == "no_such_node"),
        "wrong variant: {err:?}"
    );
}

// A malformed (non-JSON) payload must be rejected with `InvalidArgument`
// before dispatch into the dylib handle (payload node_id injection step).
#[test]
fn loaded_dylib_rejects_non_json_payload() {
    let registry = PluginRegistry::default();
    register_loaded_dylib(&registry, "time", &time_artifact());
    let err = invoke_registered_plugin(&registry, "time", "time_now", "not json".to_string())
        .expect_err("malformed payload must fail");
    assert!(
        matches!(&err, RuntimeError::InvalidArgument { message } if message.contains("not valid JSON")),
        "wrong variant: {err:?}"
    );
}

// A plugin first registered `Unavailable` (so its artifact_path / artifact_kind
// / abi_fingerprint are all `None`) and then re-marked `Loaded` via
// `reload_plugin_entry` (which sets only docs + fingerprint, leaving
// artifact_path `None`) must surface the artifact-path `Invariant` guard rather
// than panicking on the `ok_or_else` unwrap. This is the only construction that
// yields a `Loaded` entry with a missing artifact path (`insert_loaded` always
// fills every field), so it is the sole door onto invoke.rs' artifact-path
// invariant arm.
#[test]
fn reloaded_entry_missing_artifact_path_is_invariant() {
    let registry = PluginRegistry::default();
    registry.insert_unavailable(
        "reloaded".to_string(),
        None,
        true,
        BTreeSet::new(),
        PluginUnavailableReason::InitFailed,
        vec!["initial failure".to_string()],
    );
    // reload re-marks it Loaded and sets docs (declaring node "n") + fingerprint
    // but does NOT populate artifact_path/kind.
    assert!(registry.reload_plugin_entry(
        "reloaded",
        json_docs("reloaded", "n"),
        any_fingerprint()
    ));

    let err = invoke_registered_plugin(&registry, "reloaded", "n", "{}".to_string())
        .expect_err("loaded-but-no-artifact-path must be an invariant error");
    assert!(
        matches!(&err, RuntimeError::Invariant { message } if message.contains("missing artifact path") && message.contains("reloaded")),
        "wrong variant: {err:?}"
    );
}

// A valid-JSON but *non-object* payload (a JSON array) parses fine, but
// `as_object_mut()` returns `None`, so the node_id-injection block is skipped
// (the `if let Some(obj)` false arm). The payload is forwarded verbatim; the
// `time` plugin cannot parse an array into its NodeRequest and reports the
// failure in-band (`ok:false`), so the invoke itself still succeeds.
#[test]
fn loaded_dylib_non_object_payload_skips_node_id_injection() {
    let registry = PluginRegistry::default();
    register_loaded_dylib(&registry, "time", &time_artifact());

    let resp = invoke_registered_plugin(&registry, "time", "time_now", "[]".to_string())
        .expect("array payload still invokes; plugin reports parse failure in-band");
    let value: serde_json::Value = serde_json::from_str(&resp.payload).expect("response json");
    assert_eq!(
        value.get("ok").and_then(|v| v.as_bool()),
        Some(false),
        "resp={}",
        resp.payload
    );
}

// ---------------------------------------------------------------------------
// invoke_registered_plugin — dylib success path
// ---------------------------------------------------------------------------

// The full success path: open the dylib, verify abi_kind == Rust, match the
// fingerprint, match the docs, inject node_id, and run `handle`. The `time`
// plugin's `time_now` node is a pure Router that needs no external resources.
#[test]
fn loaded_dylib_router_invoke_succeeds() {
    let registry = PluginRegistry::default();
    register_loaded_dylib(&registry, "time", &time_artifact());

    let resp = invoke_registered_plugin(&registry, "time", "time_now", "{}".to_string())
        .expect("time_now should invoke");
    let value: serde_json::Value = serde_json::from_str(&resp.payload).expect("response json");
    assert_eq!(value.get("ok").and_then(|v| v.as_bool()), Some(true));
    assert!(value.get("timestamp").is_some(), "resp={}", resp.payload);
    // node_id injection: the plugin echoes back the node id it received.
    assert_eq!(
        value.get("node_id").and_then(|v| v.as_str()),
        Some("time_now")
    );
}

// node_id injection must not clobber a node_id the caller already supplied
// (the `or_insert_with` only fills a missing key). The plugin still routes on
// the request node_id argument, so a matching explicit value is harmless and
// round-trips.
#[test]
fn loaded_dylib_invoke_preserves_explicit_node_id() {
    let registry = PluginRegistry::default();
    register_loaded_dylib(&registry, "time", &time_artifact());

    let resp = invoke_registered_plugin(
        &registry,
        "time",
        "time_now",
        r#"{"node_id":"time_now"}"#.to_string(),
    )
    .expect("invoke");
    let value: serde_json::Value = serde_json::from_str(&resp.payload).expect("json");
    assert_eq!(value.get("ok").and_then(|v| v.as_bool()), Some(true));
}

// A Task node keeps its dylib alive after invocation. `feishu_send` is a Task
// node; called with an empty payload it fails fast inside the plugin
// ("target is required for feishu_send …") *before* touching the network or
// any config, so it deterministically exercises the is_task keep-alive branch.
// The fixture exports no `_cordis_create_service`, so the vtable sub-branch is
// skipped (documented as unreachable without a custom service dylib).
#[test]
fn loaded_dylib_task_node_keeps_alive_and_returns() {
    let registry = PluginRegistry::default();
    register_loaded_dylib(
        &registry,
        "feishu",
        &artifacts_dir().join(format!("feishu{}", std::env::consts::DLL_SUFFIX)),
    );

    let resp = invoke_registered_plugin(&registry, "feishu", "feishu_send", "{}".to_string())
        .expect("feishu_send should return a structured error, not fail the invoke");
    let value: serde_json::Value = serde_json::from_str(&resp.payload).expect("json");
    // Plugin-level failure is reported in-band (ok:false), not as a
    // RuntimeError — the invoke itself succeeded.
    assert_eq!(value.get("ok").and_then(|v| v.as_bool()), Some(false));

    // Invoking the same Task node again must still succeed (re-entrant
    // keep-alive replaces the handle in-place rather than erroring).
    let resp2 = invoke_registered_plugin(&registry, "feishu", "feishu_send", "{}".to_string())
        .expect("second invoke");
    assert!(!resp2.payload.is_empty());
}

// `unload_plugin_library` is the reload-path teardown. It is `remove`-based,
// so calling it for a path that was never held is a harmless no-op; calling it
// after a Task invocation joins the plugin's threads and then releases the
// handle (this fixture has no live threads, so the join is immediate).
#[test]
fn unload_plugin_library_is_idempotent_noop_for_unknown() {
    // Never registered — must not panic.
    unload_plugin_library("no/such/task/plugin");

    // After a real Task invocation the handle exists; joining twice is still
    // safe.
    let registry = PluginRegistry::default();
    register_loaded_dylib(
        &registry,
        "feishu",
        &artifacts_dir().join(format!("feishu{}", std::env::consts::DLL_SUFFIX)),
    );
    let _ = invoke_registered_plugin(&registry, "feishu", "feishu_send", "{}".to_string())
        .expect("task invoke");
    unload_plugin_library("feishu");
    unload_plugin_library("feishu");
}

// ---------------------------------------------------------------------------
// Registration / activation separation
// ---------------------------------------------------------------------------
//
// A manifest-registered dylib starts with `loaded == false`. The first invoke
// activates it (one `dlopen` under a per-plugin lock, with the manifest as the
// contract); later invokes reuse the resident image. These tests drive that
// gate directly with a hand-built registry, because the real fixtures loader
// path is covered by the boot-registration test below.

// First invoke loads; the second does not. The process-wide load counter is
// the observable "activation happened once" signal.
#[test]
fn deferred_plugin_loads_on_first_invoke_only() {
    let artifact = time_artifact();
    let registry = PluginRegistry::default();
    register_deferred_dylib(&registry, "lazy/first", &artifact);
    assert!(!registry.is_loaded("lazy/first"));

    let before = plugin_load_count("lazy/first");
    let first = invoke_registered_plugin(&registry, "lazy/first", "time_now", "{}".to_string())
        .expect("first invoke must activate and run");
    assert!(first.payload.contains("time_now"), "{}", first.payload);
    assert_eq!(plugin_load_count("lazy/first"), before + 1);
    assert!(registry.is_loaded("lazy/first"));
    assert!(is_plugin_library_held("lazy/first"));

    let second = invoke_registered_plugin(&registry, "lazy/first", "time_now", "{}".to_string())
        .expect("second invoke must run without loading again");
    assert!(second.payload.contains("time_now"), "{}", second.payload);
    assert_eq!(
        plugin_load_count("lazy/first"),
        before + 1,
        "a loaded plugin must never be activated twice"
    );
}

// Four threads race on the very first invoke of the same plugin: exactly one
// activation may happen.
#[test]
fn concurrent_first_invokes_load_the_plugin_once() {
    let artifact = time_artifact();
    let registry = PluginRegistry::default();
    register_deferred_dylib(&registry, "lazy/race", &artifact);
    let barrier = Arc::new(Barrier::new(4));
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let registry = registry.clone();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                invoke_registered_plugin(&registry, "lazy/race", "time_now", "{}".to_string())
                    .map(|response| response.payload)
            })
        })
        .collect();
    for handle in handles {
        let payload = handle
            .join()
            .expect("thread must not panic")
            .expect("invoke");
        assert!(payload.contains("time_now"), "{payload}");
    }
    assert_eq!(
        plugin_load_count("lazy/race"),
        1,
        "concurrent first calls must share a single dlopen"
    );
    assert!(registry.is_loaded("lazy/race"));
}

// The manifest declares a node the library does not export: refuse the call,
// naming both counts, and leave the plugin unactivated/unavailable.
#[test]
fn deferred_node_count_mismatch_is_rejected_with_both_numbers() {
    let artifact = time_artifact();
    let (fp, mut docs) = dylib_fingerprint_and_docs(&artifact);
    let mut extra = docs.nodes[0].clone();
    extra.id = "time_second".to_string();
    docs.nodes.push(extra);
    let registry = PluginRegistry::default();
    registry.insert_deferred(
        "lazy/count".to_string(),
        None,
        true,
        BTreeSet::new(),
        docs,
        artifact,
        ArtifactKind::Dylib,
        fp,
        None,
    );

    let err = invoke_registered_plugin(&registry, "lazy/count", "time_now", "{}".to_string())
        .expect_err("a node-count mismatch must be refused");
    let text = err.to_string();
    assert!(
        text.contains("manifest declares 2 node(s), dylib has 1"),
        "error must name both counts: {text}"
    );
    assert!(!registry.is_loaded("lazy/count"));
    assert!(matches!(
        registry.get("lazy/count").unwrap().load_result,
        PluginLoadResult::Unavailable(PluginUnavailableReason::ContractViolation)
    ));
}

// A fingerprint that disagrees with the library is refused at activation.
#[test]
fn deferred_abi_fingerprint_mismatch_is_rejected() {
    let artifact = time_artifact();
    let (mut fp, docs) = dylib_fingerprint_and_docs(&artifact);
    fp.crate_hash = "crate_wrong_v1".to_string();
    let registry = PluginRegistry::default();
    registry.insert_deferred(
        "lazy/abi".to_string(),
        None,
        true,
        BTreeSet::new(),
        docs,
        artifact,
        ArtifactKind::Dylib,
        fp,
        None,
    );

    let err = invoke_registered_plugin(&registry, "lazy/abi", "time_now", "{}".to_string())
        .expect_err("an ABI mismatch must be refused");
    assert!(
        matches!(&err, RuntimeError::AbiMismatch { plugin_path, .. } if plugin_path == "lazy/abi"),
        "wrong variant: {err:?}"
    );
    assert!(!registry.is_loaded("lazy/abi"));
}

// Same node count but a different contract (summary changed): the full docs
// comparison still refuses the call.
#[test]
fn deferred_docs_mismatch_same_node_count_is_contract_violation() {
    let artifact = time_artifact();
    let (fp, mut docs) = dylib_fingerprint_and_docs(&artifact);
    docs.nodes[0].summary = "a different summary".to_string();
    let registry = PluginRegistry::default();
    registry.insert_deferred(
        "lazy/docs".to_string(),
        None,
        true,
        BTreeSet::new(),
        docs,
        artifact,
        ArtifactKind::Dylib,
        fp,
        None,
    );

    let err = invoke_registered_plugin(&registry, "lazy/docs", "time_now", "{}".to_string())
        .expect_err("a docs mismatch must be refused");
    assert!(
        matches!(&err, RuntimeError::PluginUnavailable { plugin_path, reason, .. }
            if plugin_path == "lazy/docs" && *reason == PluginUnavailableReason::ContractViolation),
        "wrong variant: {err:?}"
    );
    assert!(!registry.is_loaded("lazy/docs"));
}

// A deferred plugin whose artifact vanished between boot and first use is
// refused at activation and downgraded, exactly like the old eager path.
#[test]
fn deferred_missing_artifact_is_rejected_at_activation() {
    let (fp, docs) = dylib_fingerprint_and_docs(&time_artifact());
    let registry = PluginRegistry::default();
    registry.insert_deferred(
        "lazy/missing".to_string(),
        None,
        true,
        BTreeSet::new(),
        docs,
        PathBuf::from("/nonexistent/lazy-plugin.so"),
        ArtifactKind::Dylib,
        fp,
        None,
    );
    let err = invoke_registered_plugin(&registry, "lazy/missing", "time_now", "{}".to_string())
        .expect_err("an unopenable artifact must be refused");
    assert!(
        err.to_string().contains("load dylib failed"),
        "unexpected error: {err:?}"
    );
    assert!(!registry.is_loaded("lazy/missing"));
    assert!(matches!(
        registry.get("lazy/missing").unwrap().load_result,
        PluginLoadResult::Unavailable(PluginUnavailableReason::SymbolMissing)
    ));
}

// A deferred JSON/process artifact has no image to map: the first invoke marks
// it loaded without touching a dylib, then dispatches through the process path.
#[test]
fn deferred_json_artifact_is_marked_loaded_without_dlopen() {
    let dir = tempfile::tempdir().expect("tempdir");
    let artifact = dir.path().join("plugin.json");
    std::fs::write(&artifact, "{}").expect("write artifact stub");
    let registry = PluginRegistry::default();
    registry.insert_deferred(
        "lazy/json".to_string(),
        None,
        true,
        BTreeSet::new(),
        json_docs("lazy/json", "echo_node"),
        artifact,
        ArtifactKind::Json,
        any_fingerprint(),
        Some(PluginExecution::Process {
            command: "/bin/cat".to_string(),
            args: vec![],
        }),
    );

    let resp = invoke_registered_plugin(
        &registry,
        "lazy/json",
        "echo_node",
        r#"{"v":1}"#.to_string(),
    )
    .expect("deferred JSON artifact must dispatch");
    assert_eq!(resp.payload, r#"{"v":1}"#);
    assert!(registry.is_loaded("lazy/json"));
    assert_eq!(plugin_load_count("lazy/json"), 0);
}

// Boot-time registration is manifest-only: every dylib plugin is registered
// with its declared nodes while `loaded == false` and no library is mapped.
#[test]
fn boot_registers_all_nodes_from_manifest_without_dlopen() {
    let root = PluginInvoker::default_fixtures_root();
    let invoker = PluginInvoker::load(&root).expect("fixtures must load");
    let registry = invoker.plugin_registry();

    let index_path = root.join("artifacts/index.json");
    let index =
        cordis_runtime::plugin::artifact::load_artifact_index(&index_path).expect("artifact index");
    let declared_nodes: usize = index
        .entries
        .iter()
        .map(|entry| entry.docs.nodes.len())
        .sum();
    let registered_nodes: usize = registry
        .iter()
        .map(|(_, plugin)| {
            plugin
                .docs
                .as_ref()
                .map(|docs| docs.nodes.len())
                .unwrap_or_default()
        })
        .sum();
    assert_eq!(
        registered_nodes, declared_nodes,
        "every manifest node must be registered before any dlopen"
    );
    for (path, plugin) in registry.iter() {
        assert!(!plugin.loaded, "{path} must be registered but not loaded");
        assert!(!plugin.pinned, "{path} is not a startup service at boot");
        assert!(
            !is_plugin_library_held(&path),
            "{path} must not be mapped before its first invoke"
        );
    }
}

// ---------------------------------------------------------------------------
// invoke_registered_plugin — fingerprint / docs mismatch (runtime downgrade)
// ---------------------------------------------------------------------------

// If the registry records an ABI fingerprint that differs from what the
// dylib exports at runtime, the invoke must fail with `AbiMismatch` (carrying
// the field-level diff) and the registry entry must be downgraded to
// Unavailable(AbiMismatch).
#[test]
fn fingerprint_mismatch_downgrades_and_errors() {
    let registry = PluginRegistry::default();
    let artifact = time_artifact();
    let (_real_fp, docs) = dylib_fingerprint_and_docs(&artifact);
    // Register with a deliberately wrong crate_hash.
    let wrong_fp = AbiFingerprint {
        rustc_version: "rustc-wrong".to_string(),
        target_triple: "wrong-triple".to_string(),
        crate_hash: "crate_wrong_v9".to_string(),
        api_hash: "api_v2".to_string(),
    };
    registry.insert_loaded(
        "time".to_string(),
        None,
        true,
        BTreeSet::new(),
        docs,
        artifact,
        ArtifactKind::Dylib,
        wrong_fp,
        None,
    );

    let err = invoke_registered_plugin(&registry, "time", "time_now", "{}".to_string())
        .expect_err("fingerprint mismatch must fail");
    assert!(
        matches!(&err, RuntimeError::AbiMismatch { plugin_path, fingerprint_diff, .. } if plugin_path == "time" && fingerprint_diff.iter().any(|d| d.contains("crate_hash"))),
        "wrong variant: {err:?}"
    );

    // Registry entry was downgraded.
    let plugin = registry.get("time").expect("still present");
    assert!(matches!(
        plugin.load_result,
        cordis_runtime::core::models::PluginLoadResult::Unavailable(
            PluginUnavailableReason::AbiMismatch
        )
    ));
}

// If the recorded docs differ from what the dylib exports (fingerprint still
// matches), the invoke must fail with the plugin downgraded to
// Unavailable(ContractViolation).
#[test]
fn docs_mismatch_downgrades_to_contract_violation() {
    let registry = PluginRegistry::default();
    let artifact = time_artifact();
    let (fp, mut docs) = dylib_fingerprint_and_docs(&artifact);
    // Keep node ids intact (so the node-existence guard passes) but perturb a
    // docs field the runtime compares, forcing docs inequality.
    docs.plugin_version = "999.999.999".to_string();
    registry.insert_loaded(
        "time".to_string(),
        None,
        true,
        BTreeSet::new(),
        docs,
        artifact,
        ArtifactKind::Dylib,
        fp,
        None,
    );

    let err = invoke_registered_plugin(&registry, "time", "time_now", "{}".to_string())
        .expect_err("docs mismatch must fail");
    assert!(
        matches!(&err, RuntimeError::PluginUnavailable { reason, .. } if *reason == PluginUnavailableReason::ContractViolation),
        "wrong variant: {err:?}"
    );
    let plugin = registry.get("time").expect("present");
    assert!(matches!(
        plugin.load_result,
        cordis_runtime::core::models::PluginLoadResult::Unavailable(
            PluginUnavailableReason::ContractViolation
        )
    ));
}

// A bad artifact path (dylib that fails to dlopen: missing symbol / not a
// dylib) must downgrade the plugin to Unavailable(SymbolMissing) and return
// the open error.
#[test]
fn unopenable_dylib_downgrades_to_symbol_missing() {
    let registry = PluginRegistry::default();
    // A real JSON file with a .dylib extension: dlopen will fail.
    let bogus = artifacts_dir().join("index.json");
    let (fp, docs) = dylib_fingerprint_and_docs(&time_artifact());
    registry.insert_loaded(
        "time".to_string(),
        None,
        true,
        BTreeSet::new(),
        docs,
        // Force the dylib branch: real index.json is not a loadable library,
        // but ArtifactKind::Dylib routes it through LoadedDylibApi::open.
        bogus,
        ArtifactKind::Dylib,
        fp,
        None,
    );

    let err = invoke_registered_plugin(&registry, "time", "time_now", "{}".to_string())
        .expect_err("open must fail");
    // The open error is an Io error tagged with the artifact path.
    assert!(matches!(err, RuntimeError::Io { .. }), "err={err:?}");

    let plugin = registry.get("time").expect("present");
    assert!(matches!(
        plugin.load_result,
        cordis_runtime::core::models::PluginLoadResult::Unavailable(
            PluginUnavailableReason::SymbolMissing
        )
    ));
}

// ---------------------------------------------------------------------------
// invoke_registered_plugin — JSON-artifact (subprocess) path
// ---------------------------------------------------------------------------
//
// No fixture ships a JSON-artifact plugin, so these tests synthesise one: a
// registry entry with `ArtifactKind::Json` and a `PluginExecution::Process`
// pointing at a stock system binary. `artifact_kind != Dylib && !is_dylib_path`
// routes the invoke into `invoke_json_artifact`, which spawns the command,
// pipes the payload to stdin, and returns trimmed stdout.

/// Docs carrying a single Router node with the given id — the node-existence
/// guard in `invoke_registered_plugin` requires the node to be declared.
fn json_docs(plugin_path: &str, node_id: &str) -> PluginDocs {
    PluginDocs {
        plugin_id: plugin_path.replace('/', "_"),
        plugin_path: plugin_path.to_string(),
        plugin_version: "0.1.0".to_string(),
        abi_version: 2,
        command_name: None,
        nodes: vec![NodeDoc {
            id: node_id.to_string(),
            summary: "json artifact node".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
            output_schema: serde_json::json!({"type": "object"}),
            side_effects: vec![],
            failure_modes: vec![],
            node_type: NodeType::Router,
            agent_accessible: true,
        }],
        system_hint: None,
    }
}

fn any_fingerprint() -> AbiFingerprint {
    AbiFingerprint {
        rustc_version: "rustc-test".to_string(),
        target_triple: "test-triple".to_string(),
        crate_hash: "crate_json_v1".to_string(),
        api_hash: "api_v2".to_string(),
    }
}

/// Register a JSON-artifact plugin with an explicit execution strategy. The
/// artifact path is a real temp file with a `.json` extension so the dylib
/// short-circuit (`is_dylib_path`) does not fire.
fn register_json_plugin(
    registry: &PluginRegistry,
    plugin_path: &str,
    node_id: &str,
    artifact: &Path,
    execution: Option<PluginExecution>,
) {
    registry.insert_loaded(
        plugin_path.to_string(),
        None,
        true,
        BTreeSet::new(),
        json_docs(plugin_path, node_id),
        artifact.to_path_buf(),
        ArtifactKind::Json,
        any_fingerprint(),
        execution,
    );
}

// Happy path: `cat` echoes the piped payload back on stdout; the invoke
// returns it trimmed.
#[test]
fn json_artifact_process_roundtrips_stdin_to_stdout() {
    let dir = tempfile::tempdir().expect("tempdir");
    let artifact = dir.path().join("plugin.json");
    std::fs::write(&artifact, "{}").expect("write artifact stub");

    let registry = PluginRegistry::default();
    register_json_plugin(
        &registry,
        "json/echo",
        "echo_node",
        &artifact,
        Some(PluginExecution::Process {
            command: "/bin/cat".to_string(),
            args: vec![],
        }),
    );

    let resp = invoke_registered_plugin(
        &registry,
        "json/echo",
        "echo_node",
        r#"{"hello":"world"}"#.to_string(),
    )
    .expect("cat should echo payload");
    // node_id is NOT injected on the JSON path (injection is dylib-only), so
    // cat returns exactly what was piped.
    assert_eq!(resp.payload, r#"{"hello":"world"}"#);
}

// A JSON-artifact plugin with no execution strategy must surface
// `PluginExecutionUnsupported`.
#[test]
fn json_artifact_without_execution_is_unsupported() {
    let dir = tempfile::tempdir().expect("tempdir");
    let artifact = dir.path().join("plugin.json");
    std::fs::write(&artifact, "{}").expect("write artifact stub");

    let registry = PluginRegistry::default();
    register_json_plugin(&registry, "json/noexec", "n", &artifact, None);

    let err = invoke_registered_plugin(&registry, "json/noexec", "n", "{}".to_string())
        .expect_err("no execution strategy must fail");
    assert!(
        matches!(&err, RuntimeError::PluginExecutionUnsupported { plugin_path, .. } if plugin_path == "json/noexec"),
        "wrong variant: {err:?}"
    );
}

// A relative command is resolved against the artifact's parent directory. We
// drop a tiny executable script next to the artifact and reference it by name.
#[test]
fn json_artifact_relative_command_resolves_against_artifact_dir() {
    let dir = tempfile::tempdir().expect("tempdir");
    let artifact = dir.path().join("plugin.json");
    std::fs::write(&artifact, "{}").expect("write artifact stub");

    let script = dir.path().join("run.sh");
    std::fs::write(&script, "#!/bin/sh\ncat\n").expect("write script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perm = std::fs::metadata(&script).expect("meta").permissions();
        perm.set_mode(0o755);
        std::fs::set_permissions(&script, perm).expect("chmod");
    }

    let registry = PluginRegistry::default();
    register_json_plugin(
        &registry,
        "json/rel",
        "n",
        &artifact,
        Some(PluginExecution::Process {
            // Relative: resolved next to plugin.json.
            command: "run.sh".to_string(),
            args: vec![],
        }),
    );

    let resp = invoke_registered_plugin(&registry, "json/rel", "n", "payload-body".to_string())
        .expect("relative command should resolve and run");
    assert_eq!(resp.payload, "payload-body");
}

// A process that exits non-zero must surface `PluginInvocationFailed`; the
// stderr text is carried through as the message when present.
#[test]
fn json_artifact_non_zero_exit_reports_stderr() {
    let dir = tempfile::tempdir().expect("tempdir");
    let artifact = dir.path().join("plugin.json");
    std::fs::write(&artifact, "{}").expect("write artifact stub");

    let script = dir.path().join("fail.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\ncat > /dev/null\necho 'boom detail' >&2\nexit 3\n",
    )
    .expect("write script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perm = std::fs::metadata(&script).expect("meta").permissions();
        perm.set_mode(0o755);
        std::fs::set_permissions(&script, perm).expect("chmod");
    }

    let registry = PluginRegistry::default();
    register_json_plugin(
        &registry,
        "json/fail",
        "n",
        &artifact,
        Some(PluginExecution::Process {
            command: script.to_string_lossy().to_string(),
            args: vec![],
        }),
    );

    let err = invoke_registered_plugin(&registry, "json/fail", "n", "{}".to_string())
        .expect_err("non-zero exit must fail");
    assert!(
        matches!(&err, RuntimeError::PluginInvocationFailed { plugin_path, message } if plugin_path == "json/fail" && message.contains("boom detail")),
        "wrong variant: {err:?}"
    );
}

// Spawn failure (command does not exist) must surface `PluginInvocationFailed`
// tagged with the plugin path and a "spawn ... failed" message.
#[test]
fn json_artifact_spawn_failure_is_reported() {
    let dir = tempfile::tempdir().expect("tempdir");
    let artifact = dir.path().join("plugin.json");
    std::fs::write(&artifact, "{}").expect("write artifact stub");

    let registry = PluginRegistry::default();
    register_json_plugin(
        &registry,
        "json/nospawn",
        "n",
        &artifact,
        Some(PluginExecution::Process {
            command: "/nonexistent/definitely/not/a/binary".to_string(),
            args: vec![],
        }),
    );

    let err = invoke_registered_plugin(&registry, "json/nospawn", "n", "{}".to_string())
        .expect_err("spawn must fail");
    assert!(
        matches!(&err, RuntimeError::PluginInvocationFailed { plugin_path, message } if plugin_path == "json/nospawn" && message.contains("spawn")),
        "wrong variant: {err:?}"
    );
}

// Non-zero exit with EMPTY stderr must fall back to a synthesized
// "process exited with status ..." message (the `if stderr.is_empty()` arm).
#[test]
fn json_artifact_non_zero_exit_empty_stderr_synthesizes_message() {
    let dir = tempfile::tempdir().expect("tempdir");
    let artifact = dir.path().join("plugin.json");
    std::fs::write(&artifact, "{}").expect("write artifact stub");

    let registry = PluginRegistry::default();
    register_json_plugin(
        &registry,
        "json/silentfail",
        "n",
        &artifact,
        // 先读完 stdin 再以 1 退出且不输出任何内容：直接用 `false` 的话
        // 进程不读 stdin 立即退出，runtime 写 payload 收到 EPIPE，错误
        // 停在 "write stdin failed" 而到不了本用例要覆盖的空 stderr
        // 合成分支（Linux 上必现）。
        Some(PluginExecution::Process {
            command: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), "cat > /dev/null; exit 1".to_string()],
        }),
    );

    let err = invoke_registered_plugin(&registry, "json/silentfail", "n", "{}".to_string())
        .expect_err("non-zero exit must fail");
    assert!(
        matches!(&err, RuntimeError::PluginInvocationFailed { plugin_path, message } if plugin_path == "json/silentfail" && message.contains("process exited with status")),
        "wrong variant: {err:?}"
    );
}

// Stdout that is not valid UTF-8 must surface `PluginInvocationFailed` with a
// "stdout was not utf-8" message (the `String::from_utf8` error arm).
#[test]
fn json_artifact_non_utf8_stdout_is_rejected() {
    let dir = tempfile::tempdir().expect("tempdir");
    let artifact = dir.path().join("plugin.json");
    std::fs::write(&artifact, "{}").expect("write artifact stub");

    let script = dir.path().join("binary_out.sh");
    // 必须先读完 stdin：runtime 会向子进程写 payload，脚本立即退出会让
    // 该写入收到 EPIPE，错误停在 "write stdin failed" 而到不了 utf-8
    // 校验分支（Linux 上进程退出快，实测必现）。消费 stdin 后再输出
    // 一个 0xFF 字节 — 永远不是合法 UTF-8 — 然后以 0 退出。
    std::fs::write(&script, "#!/bin/sh\ncat > /dev/null\nprintf '\\377'\n").expect("write script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perm = std::fs::metadata(&script).expect("meta").permissions();
        perm.set_mode(0o755);
        std::fs::set_permissions(&script, perm).expect("chmod");
    }

    let registry = PluginRegistry::default();
    register_json_plugin(
        &registry,
        "json/binout",
        "n",
        &artifact,
        Some(PluginExecution::Process {
            command: script.to_string_lossy().to_string(),
            args: vec![],
        }),
    );

    let err = invoke_registered_plugin(&registry, "json/binout", "n", "{}".to_string())
        .expect_err("non-utf8 stdout must fail");
    assert!(
        matches!(&err, RuntimeError::PluginInvocationFailed { plugin_path, message } if plugin_path == "json/binout" && message.contains("not utf-8")),
        "wrong variant: {err:?}"
    );
}

// A child that exits WITHOUT reading its stdin, combined with a large payload
// that overflows the pipe buffer, forces `write_all(payload)` to fail with
// EPIPE (BrokenPipe) → the "write stdin failed" branch of invoke_json_artifact.
// The write is retried via a small loop because the child's exit races the
// first write; a payload far larger than the pipe capacity (64 KiB on Linux,
// smaller on macOS) makes the broken-pipe outcome deterministic once the child
// is gone.
#[test]
fn json_artifact_stdin_write_failure_is_reported() {
    use std::io::Write;

    let dir = tempfile::tempdir().expect("tempdir");
    let artifact = dir.path().join("plugin.json");
    std::fs::write(&artifact, "{}").expect("write artifact stub");

    // Child closes stdin immediately (never reads) and exits 0.
    let script = dir.path().join("noread.sh");
    std::fs::write(&script, "#!/bin/sh\nexec 0<&-\nexit 0\n").expect("write script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perm = std::fs::metadata(&script).expect("meta").permissions();
        perm.set_mode(0o755);
        std::fs::set_permissions(&script, perm).expect("chmod");
    }

    // A multi-megabyte JSON payload: far larger than any pipe buffer, so once
    // the child is gone the runtime's `write_all` cannot complete and returns
    // BrokenPipe. Kept valid JSON so the earlier payload guards don't trip.
    let big = format!(r#"{{"blob":"{}"}}"#, "x".repeat(8 * 1024 * 1024));

    let registry = PluginRegistry::default();
    register_json_plugin(
        &registry,
        "json/nostdin",
        "n",
        &artifact,
        Some(PluginExecution::Process {
            command: script.to_string_lossy().to_string(),
            args: vec![],
        }),
    );

    // Sanity check the local pipe semantics this test relies on: writing a
    // large buffer to a spawned process that has closed stdin must eventually
    // error. If this platform buffers the entire payload without error (highly
    // unlikely at 8 MiB), skip rather than produce a flaky failure.
    {
        use std::process::{Command, Stdio};
        let mut probe = Command::new(&script)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn probe");
        let _ = probe.wait();
        let write_errs = probe
            .stdin
            .as_mut()
            .map(|s| s.write_all(big.as_bytes()).is_err())
            .unwrap_or(true);
        if !write_errs {
            eprintln!("[skip] host buffered the full payload; EPIPE not observable");
            return;
        }
    }

    let err = invoke_registered_plugin(&registry, "json/nostdin", "n", big)
        .expect_err("stdin write to a closed pipe must fail");
    assert!(
        matches!(&err, RuntimeError::PluginInvocationFailed { plugin_path, message } if plugin_path == "json/nostdin" && message.contains("write stdin failed")),
        "wrong variant: {err:?}"
    );
}

// ---------------------------------------------------------------------------
// invoke_registered_plugin — Task-node service vtable block (invoke.rs 256-272)
// ---------------------------------------------------------------------------
//
// The service-vtable sub-branch runs only when ALL of these hold:
//   1. the node is `NodeType::Task` (is_task = true),
//   2. the dylib exports `_cordis_create_service`, and
//   3. that function returns a non-null `ServiceVTable`,
// after which the host calls `(vtable.start)(vtable.data)`.
//
// No prebuilt fixture under `fixtures/artifacts/` exports
// `_cordis_create_service`, so we compile a purpose-built one (`svcmini`) here.
// It cannot be a rustc-hand-written cdylib: the invoke path first enforces the
// `cordis_plugin_api_rust_v2` entry symbol, an exact abi_fingerprint match, and
// an exact docs match (invoke.rs 145-213) before ever reaching the service
// block, so the dylib must genuinely link `cordis-plugin-sdk` (built from this
// same repo + toolchain, so `AbiFingerprint::current_build` lines up with the
// host). `register_loaded_dylib` reads the fingerprint/docs straight out of the
// compiled dylib, so those two gates pass by construction.
//
// `svcmini` declares two Task nodes:
//   - `svc_task`: `_cordis_create_service` returns a real vtable whose `start`
//     writes a marker file (via COV_SVC_OUT) → exercises the
//     `(vtable.start)(vtable.data)` call.
//   - `svc_null`: `_cordis_create_service` returns null → exercises the
//     `if !vtable.is_null()` false branch (create called, no start).
//
// ...plus one non-Task node:
//   - `svc_service`: a plain node whose `handle` spawns a detached thread that
//     writes a marker (via COV_SVC_THREAD_OUT) after a short delay → the
//     regression guard for a service node's dylib being unloaded while its
//     thread still runs (the `qq::qq_serve` SIGSEGV).

/// lib.rs for the `svcmini` service plugin. Kept in the test so the fixture is
/// self-contained and versioned with the coverage it drives.
const SVCMINI_LIB_RS: &str = r##"//! svcmini — a minimal Task-node plugin exporting `_cordis_create_service`.

use cordis_plugin_sdk::service_threads::ServiceThreads;
use cordis_plugin_sdk::{
    export_plugin_api, json_response, node_doc, service_vtable, task_node_doc, AbiFingerprint,
    PluginRequest, PluginResponse, ServiceVTable,
};
use serde_json::json;

fn svc_start(_data: *mut std::ffi::c_void) -> i32 {
    if let Ok(path) = std::env::var("COV_SVC_OUT") {
        let _ = std::fs::write(path, "started");
    }
    0
}

fn svc_stop(_data: *mut std::ffi::c_void) -> i32 {
    0
}

#[no_mangle]
pub extern "C" fn _cordis_create_service(
    node_id: *const std::ffi::c_char,
) -> *const ServiceVTable {
    let id = unsafe { std::ffi::CStr::from_ptr(node_id) }
        .to_string_lossy()
        .into_owned();
    // `svc_task` gets a real vtable (drives the `(vtable.start)(...)` call);
    // any other node id (e.g. `svc_null`) returns null so the host takes the
    // `if !vtable.is_null()` false branch.
    if id != "svc_task" {
        return std::ptr::null();
    }
    let vtable = service_vtable! {
        data = std::ptr::null_mut(),
        start = svc_start,
        stop = svc_stop,
    };
    Box::into_raw(Box::new(vtable))
}

fn docs_value() -> cordis_plugin_sdk::PluginDocs {
    cordis_plugin_sdk::plugin_docs(
        "svcmini",
        "svcmini",
        "0.1.0",
        None,
        vec![
            task_node_doc(
                "svc_task",
                "A background service task node.",
                json!({ "type": "object" }),
                json!({ "type": "object" }),
                &[],
                &[],
            )
            .with_agent_accessible(),
            task_node_doc(
                "svc_null",
                "A task node whose create_service returns null.",
                json!({ "type": "object" }),
                json!({ "type": "object" }),
                &[],
                &[],
            )
            .with_agent_accessible(),
            node_doc(
                "svc_service",
                "A plain node that starts a background service thread.",
                json!({ "type": "object" }),
                json!({ "type": "object" }),
                &[],
                &[],
            )
            .with_agent_accessible(),
            node_doc(
                "svc_stuck",
                "A plain node whose registered thread ignores the shutdown flag.",
                json!({ "type": "object" }),
                json!({ "type": "object" }),
                &[],
                &[],
            )
            .with_agent_accessible(),
            node_doc(
                "svc_ping",
                "A plain node that starts no thread at all.",
                json!({ "type": "object" }),
                json!({ "type": "object" }),
                &[],
                &[],
            )
            .with_agent_accessible(),
        ],
        None,
    )
}

fn abi_fingerprint_value() -> AbiFingerprint {
    AbiFingerprint::current_build("crate_svcmini_v1", "api_v2")
}

/// Start the detached thread that models a plugin's background service (HTTP
/// server / message poller). It keeps running after `handle` returns, i.e.
/// while the host has already dropped the dylib handle it opened.
fn spawn_service_thread() {
    // Registered with the SDK, so the runtime can join it before `dlclose`.
    let _ticket = ServiceThreads::spawn("svcmini.service", || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        if let Ok(path) = std::env::var("COV_SVC_THREAD_OUT") {
            let _ = std::fs::write(path, svc_thread_marker());
        }
    });
}

/// Models a plugin whose thread ignores the unload signal: `join_all` must
/// time out, and the runtime must keep the mapping instead of unmapping code
/// under the still-running thread.
fn spawn_stuck_thread() {
    let _ticket = ServiceThreads::spawn("svcmini.stuck", || {
        while std::env::var("COV_SVC_STUCK_RELEASE").is_err() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    });
}

/// Kept out of line so the marker text really is produced by code in this
/// dylib's text segment: if the mapping were released, the thread would jump
/// into unmapped memory (SIGSEGV) instead of reaching this function.
#[inline(never)]
fn svc_thread_marker() -> &'static str {
    "thread-still-running"
}

fn api_handle(req: PluginRequest) -> PluginResponse {
    let node_id = serde_json::from_str::<serde_json::Value>(&req.payload)
        .ok()
        .and_then(|value| value.get("node_id").and_then(|id| id.as_str()).map(String::from));
    if node_id.as_deref() == Some("svc_service") {
        spawn_service_thread();
    }
    if node_id.as_deref() == Some("svc_stuck") {
        spawn_stuck_thread();
    }
    json_response(&json!({ "ok": true }))
}

export_plugin_api! {
    abi_fingerprint = abi_fingerprint_value(),
    docs = docs_value(),
    handle = api_handle,
}

cordis_plugin_sdk::allow_plugin_unload!();
"##;

/// Repo root (three levels up from this test crate's manifest).
fn svc_repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root")
}

/// Build a purpose-built plugin dylib in a TempDir and return
/// `(temp, dylib_path)`.
///
/// The dylib depends on `cordis-plugin-sdk` via a `crates/` symlink back to the
/// repo, so it is compiled with the same SDK source + toolchain as the host
/// (making `AbiFingerprint::current_build` match at invoke time). Returns None
/// if cargo/rustc is unavailable so callers can skip rather than fail.
fn build_plugin_dylib(package: &str, lib_rs: &str) -> Option<(tempfile::TempDir, PathBuf)> {
    let temp = tempfile::TempDir::new().expect("tempdir");
    let root = temp.path();
    let plugin_dir = root.join(package);
    std::fs::create_dir_all(plugin_dir.join("src")).expect("plugin src");

    std::fs::write(
        plugin_dir.join("Cargo.toml"),
        format!(
            r#"[package]
name = "{package}"
version = "0.1.0"
edition = "2021"

[lib]
crate-type = ["rlib", "dylib"]

[package.metadata.cordis]
plugin_path = "{package}"
abi_kind = "rust"

[package.metadata.cordis.abi_fingerprint]
crate_hash = "crate_{package}_v1"
api_hash = "api_v2"

[dependencies]
cordis-plugin-sdk = {{ path = "../crates/cordis-plugin-sdk" }}
serde = {{ version = "1", features = ["derive"] }}
serde_json = {{ version = "1", features = ["preserve_order"] }}
"#
        ),
    )
    .expect("write plugin manifest");
    std::fs::write(plugin_dir.join("src/lib.rs"), lib_rs).expect("write plugin lib.rs");

    // The manifest's `../crates/cordis-plugin-sdk` path dependency resolves via
    // this symlink to the repo `crates/`.
    #[cfg(unix)]
    std::os::unix::fs::symlink(svc_repo_root().join("crates"), root.join("crates"))
        .expect("symlink crates");
    #[cfg(not(unix))]
    {
        return None;
    }

    // Pin the child cargo's output dir explicitly rather than mutating this
    // process's CARGO_TARGET_DIR: `std::env::set_var`/`remove_var` are
    // process-global and would race with sibling tests running in parallel.
    // `.env(...)` scopes the override to the child only.
    let target_dir = root.join(format!("{package}-target"));
    let status = std::process::Command::new("cargo")
        .arg("build")
        .current_dir(&plugin_dir)
        .env("CARGO_TARGET_DIR", &target_dir)
        .status();
    let Ok(status) = status else {
        eprintln!("[skip] cargo not runnable for {package} build");
        return None;
    };
    if !status.success() {
        eprintln!("[skip] {package} build failed");
        return None;
    }

    let dylib = target_dir.join("debug").join(format!(
        "{}{package}{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    ));
    dylib.exists().then_some((temp, dylib))
}

fn build_svcmini_dylib() -> Option<(tempfile::TempDir, PathBuf)> {
    build_plugin_dylib("svcmini", SVCMINI_LIB_RS)
}

fn build_legacy_dylib() -> Option<(tempfile::TempDir, PathBuf)> {
    build_plugin_dylib("legacy", LEGACY_LIB_RS)
}

/// A plugin built *without* the SDK's `export_plugin_api!` macro: it exports
/// the vtable by hand and therefore has no `_cordis_join_service_threads`
/// symbol. This is exactly the shape of every artifact built before the
/// thread-contract change, and it must take the retain-fallback path.
const LEGACY_LIB_RS: &str = r##"//! legacy — a pre-thread-contract plugin: raw thread, no join symbols.

use cordis_plugin_sdk::{
    json_response, node_doc, plugin_docs, AbiFingerprint, DylibAbiKind, PluginRequest,
    PluginResponse, RustPluginApiV2,
};
use serde_json::json;

fn docs_value() -> PluginResponse {
    json_response(&plugin_docs(
        "legacy",
        "legacy",
        "0.1.0",
        None,
        vec![node_doc(
            "legacy_serve",
            "Spawns a raw, unregistered thread.",
            json!({ "type": "object" }),
            json!({ "type": "object" }),
            &[],
            &[],
        )],
        None,
    ))
}

fn fingerprint_value() -> PluginResponse {
    json_response(&AbiFingerprint::current_build("crate_legacy_v1", "api_v2"))
}

fn api_handle(_req: PluginRequest) -> PluginResponse {
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_millis(150));
        if let Ok(path) = std::env::var("COV_LEGACY_THREAD_OUT") {
            let _ = std::fs::write(path, legacy_marker());
        }
    });
    json_response(&json!({ "ok": true }))
}

#[inline(never)]
fn legacy_marker() -> &'static str {
    "legacy-thread-ran"
}

#[no_mangle]
pub static cordis_plugin_api_rust_v2: RustPluginApiV2 = RustPluginApiV2 {
    abi_kind: DylibAbiKind::Rust,
    abi_fingerprint: fingerprint_value,
    docs: docs_value,
    handle: api_handle,
};
"##;

// The full service path: a Task node whose dylib exports
// `_cordis_create_service` returning a non-null vtable. Invoking it must reach
// `(vtable.start)(vtable.data)` — asserted via the marker file the plugin's
// `start` writes. Also confirms the handle response still round-trips and the
// keep-alive registration happened (dropped afterwards).
#[serial_test::serial]
#[test]
fn task_service_vtable_start_is_invoked() {
    let Some((_temp, dylib)) = build_svcmini_dylib() else {
        return; // skip: toolchain unavailable
    };
    let registry = PluginRegistry::default();
    register_loaded_dylib(&registry, "svcmini", &dylib);

    let marker = _temp.path().join("svc_started.marker");
    std::env::set_var("COV_SVC_OUT", &marker);
    let _ = std::fs::remove_file(&marker);

    let resp = invoke_registered_plugin(&registry, "svcmini", "svc_task", "{}".to_string())
        .expect("svc_task invoke should succeed");
    let value: serde_json::Value = serde_json::from_str(&resp.payload).expect("json");
    assert_eq!(value.get("ok").and_then(|v| v.as_bool()), Some(true));

    // The plugin's `start` wrote the marker → the `(vtable.start)(...)` call ran.
    let written =
        std::fs::read_to_string(&marker).expect("service start must have written the marker file");
    assert_eq!(written, "started");

    std::env::remove_var("COV_SVC_OUT");
    // Release the keep-alive dylib handle registered by the Task invoke.
    unload_plugin_library("svcmini");
}

// A Task node's handle is joined and then released when the reload path
// unloads it. `svcmini`'s Task service spawns no thread, so the join is
// immediate and the mapping is really `dlclose`d — the no-leak half of the
// fix. (The old behaviour retained every Task mapping forever.)
#[test]
#[serial_test::serial]
fn task_library_is_joined_and_released_on_unload() {
    let Some((_temp, dylib)) = build_svcmini_dylib() else {
        return; // skip: toolchain unavailable
    };
    let registry = PluginRegistry::default();
    register_loaded_dylib(&registry, "svcmini", &dylib);
    std::env::set_var("COV_SVC_OUT", _temp.path().join("release.marker"));

    // Two Task invokes: the second replaces the held handle with the same
    // image, which releases the duplicate `dlopen` reference instead of
    // accumulating mappings.
    assert!(!is_plugin_library_held("svcmini"));
    invoke_registered_plugin(&registry, "svcmini", "svc_task", "{}".to_string())
        .expect("first task invoke");
    invoke_registered_plugin(&registry, "svcmini", "svc_task", "{}".to_string())
        .expect("second task invoke");
    assert!(
        is_plugin_library_held("svcmini"),
        "one handle per plugin path, not one per invocation"
    );

    let released_before = released_dylib_count();
    let retained_before = retained_dylib_count();
    unload_plugin_library("svcmini");
    assert_eq!(
        released_dylib_count(),
        released_before + 1,
        "a clean join must release the dylib, not retain it"
    );
    assert_eq!(
        retained_dylib_count(),
        retained_before,
        "no leak after a clean unload"
    );
    assert!(!is_plugin_library_held("svcmini"));

    std::env::remove_var("COV_SVC_OUT");
}

// The null-vtable sub-branch: a Task node whose `_cordis_create_service`
// returns null. The `create_sym` lookup succeeds and `create(...)` is called,
// but the `if !vtable.is_null()` guard is false, so `start` is never invoked.
// The invoke still succeeds and the dylib is still kept alive.
#[serial_test::serial]
#[test]
fn task_service_null_vtable_skips_start() {
    let Some((_temp, dylib)) = build_svcmini_dylib() else {
        return; // skip: toolchain unavailable
    };
    let registry = PluginRegistry::default();
    register_loaded_dylib(&registry, "svcmini", &dylib);

    let marker = _temp.path().join("null_started.marker");
    std::env::set_var("COV_SVC_OUT", &marker);
    let _ = std::fs::remove_file(&marker);

    let resp = invoke_registered_plugin(&registry, "svcmini", "svc_null", "{}".to_string())
        .expect("svc_null invoke should succeed");
    let value: serde_json::Value = serde_json::from_str(&resp.payload).expect("json");
    assert_eq!(value.get("ok").and_then(|v| v.as_bool()), Some(true));

    // create_service returned null → start was NOT called → no marker file.
    assert!(
        !marker.exists(),
        "null vtable must not invoke start (no marker expected)"
    );

    std::env::remove_var("COV_SVC_OUT");
    unload_plugin_library("svcmini");
}

// A node that starts a background service is not necessarily declared
// `NodeType::Task`: `qq::qq_serve` (HTTP server + message poller) is a plain
// node, so the invoke path used to drop the dylib handle it opened once
// `handle` returned. If that drop `dlclose`s the library, the service's own
// thread keeps running in unmapped code — the 2026-11-26 SIGSEGV, whose gdb
// backtrace showed the thread entry jumping to address 0.
//
// `svc_service` registers its thread through the SDK; invoking it must hold
// the dylib, and unloading must join the thread *before* releasing the
// mapping. The marker is written by `#[inline(never)]` dylib code after the
// invoke returned, so a premature `dlclose` would fault instead of writing it.
#[serial_test::serial]
#[test]
fn service_node_threads_keep_the_dylib_mapped_until_joined() {
    let Some((temp, dylib)) = build_svcmini_dylib() else {
        return; // skip: toolchain unavailable
    };
    let registry = PluginRegistry::default();
    register_loaded_dylib(&registry, "svcmini", &dylib);

    let marker = temp.path().join("svc_thread.marker");
    std::env::set_var("COV_SVC_THREAD_OUT", &marker);
    let _ = std::fs::remove_file(&marker);

    let released_before = released_dylib_count();
    let resp = invoke_registered_plugin(&registry, "svcmini", "svc_service", "{}".to_string())
        .expect("service-node invoke should succeed");
    let value: serde_json::Value = serde_json::from_str(&resp.payload).expect("json");
    assert_eq!(value.get("ok").and_then(|v| v.as_bool()), Some(true));

    // The dylib opened for this invoke was kept mapped because its registered
    // thread is still running.
    assert!(
        is_plugin_library_held("svcmini"),
        "a service node with live threads must keep its dylib mapped"
    );
    assert_eq!(
        released_dylib_count(),
        released_before,
        "the mapping must not be dlclose'd while a thread is registered"
    );

    // Ordered unload: join (waits for the 300 ms thread) → drop. The marker
    // can only be written if the thread ran to completion while the dylib was
    // still mapped.
    unload_plugin_library("svcmini");
    assert_eq!(
        released_dylib_count(),
        released_before + 1,
        "after a clean join the mapping is released, not retained"
    );
    assert!(!is_plugin_library_held("svcmini"));
    assert_eq!(
        std::fs::read_to_string(&marker)
            .expect("the service thread must finish before the dylib is unloaded"),
        "thread-still-running"
    );

    std::env::remove_var("COV_SVC_THREAD_OUT");
}

// Opted-in plugin, no thread started by this node: the invoke path may
// `dlclose` immediately. That is the "join clean → no mapping leak" branch.
#[serial_test::serial]
#[test]
fn an_opted_in_plugin_without_threads_is_released_at_invoke() {
    let Some((_temp, dylib)) = build_svcmini_dylib() else {
        return; // skip: toolchain unavailable
    };
    let registry = PluginRegistry::default();
    register_loaded_dylib(&registry, "svcmini", &dylib);

    let released_before = released_dylib_count();
    invoke_registered_plugin(&registry, "svcmini", "svc_ping", "{}".to_string())
        .expect("svc_ping invoke should succeed");
    assert_eq!(
        released_dylib_count(),
        released_before + 1,
        "an opted-in plugin with zero live threads must be unloaded"
    );
    assert!(
        !is_plugin_library_held("svcmini"),
        "nothing holds an opted-in, thread-free plugin"
    );
}

// Replacing a held handle with one that maps a *different* image (a rebuilt
// artifact) must join the old image's threads instead of releasing a duplicate
// reference: the two images have separate thread sets.
#[serial_test::serial]
#[test]
fn replacing_the_artifact_image_joins_the_old_handle() {
    let Some((_temp, dylib)) = build_svcmini_dylib() else {
        return; // skip: toolchain unavailable
    };
    let registry = PluginRegistry::default();
    register_loaded_dylib(&registry, "svcmini", &dylib);
    invoke_registered_plugin(&registry, "svcmini", "svc_task", "{}".to_string())
        .expect("first invoke");
    assert!(is_plugin_library_held("svcmini"));

    // A copy is a distinct inode → distinct image.
    let copy = _temp
        .path()
        .join(format!("libsvcmini-copy{}", std::env::consts::DLL_SUFFIX));
    std::fs::copy(&dylib, &copy).expect("copy dylib");
    register_loaded_dylib(&registry, "svcmini", &copy);
    let released_before = released_dylib_count();
    invoke_registered_plugin(&registry, "svcmini", "svc_task", "{}".to_string())
        .expect("second invoke");
    assert_eq!(
        released_dylib_count(),
        released_before + 1,
        "the old image's handle must be joined and released"
    );
    assert!(is_plugin_library_held("svcmini"));
    unload_plugin_library("svcmini");
}

// A registered thread that ignores the shutdown flag makes the join time out.
// The runtime must not unload the dylib in that case: it keeps the mapping and
// emits the exact diagnostic.
#[serial_test::serial]
#[test]
fn a_thread_that_refuses_to_exit_keeps_the_dylib_retained() {
    let Some((_temp, dylib)) = build_svcmini_dylib() else {
        return; // skip: toolchain unavailable
    };
    let registry = PluginRegistry::default();
    register_loaded_dylib(&registry, "svcmini", &dylib);

    std::env::remove_var("COV_SVC_STUCK_RELEASE");
    invoke_registered_plugin(&registry, "svcmini", "svc_stuck", "{}".to_string())
        .expect("svc_stuck invoke should succeed");

    let retained_before = retained_dylib_count();
    unload_plugin_library_with_timeout("svcmini", 50);
    assert!(
        retained_dylib_count() > retained_before,
        "an unjoined thread must keep its mapping alive"
    );
    assert_eq!(
        last_retention_diagnostic_for(&dylib),
        Some(retention_diagnostic(&dylib)),
        "the retention diagnostic must name the plugin path verbatim"
    );

    // Release the thread; the mapping stays retained (that is the point of the
    // fallback) but the thread must not outlive this test.
    std::env::set_var("COV_SVC_STUCK_RELEASE", "1");
    std::thread::sleep(std::time::Duration::from_millis(200));
    std::env::remove_var("COV_SVC_STUCK_RELEASE");
}

// A dylib built *before* the thread contract has no join symbols at all. The
// runtime cannot know when its threads are gone, so it must retain the mapping
// and report `plugin {path} unloaded without joined threads; retained`.
#[serial_test::serial]
#[test]
fn a_legacy_dylib_without_the_thread_contract_is_retained_with_a_diagnostic() {
    let Some((temp, dylib)) = build_legacy_dylib() else {
        return; // skip: toolchain unavailable
    };
    let registry = PluginRegistry::default();
    register_loaded_dylib(&registry, "legacy", &dylib);

    let marker = temp.path().join("legacy.thread");
    std::env::set_var("COV_LEGACY_THREAD_OUT", &marker);
    let _ = std::fs::remove_file(&marker);

    invoke_registered_plugin(&registry, "legacy", "legacy_serve", "{}".to_string())
        .expect("legacy invoke should succeed");

    // No opt-in: the handle is held (never released on the invoke path).
    assert!(
        is_plugin_library_held("legacy"),
        "a dylib without `_cordis_allows_unload` must not be released"
    );

    // The reload path asks to unload; with no opt-in the runtime must keep the
    // mapping and say so.
    let retained_before = retained_dylib_count();
    unload_plugin_library("legacy");
    assert!(
        retained_dylib_count() > retained_before,
        "a pre-opt-in dylib must be retained instead of dlclose'd"
    );
    assert!(!is_plugin_library_held("legacy"));
    assert_eq!(
        last_retention_diagnostic_for(&dylib),
        Some(retention_diagnostic(&dylib)),
        "the fallback diagnostic must be byte-exact and name the dylib path"
    );
    // The raw thread keeps executing the retained mapping and writes its
    // marker; this is why retaining (instead of unloading) is the safe
    // fallback.
    let mut written = None;
    for _ in 0..100 {
        written = std::fs::read_to_string(&marker).ok();
        if written.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(written.as_deref(), Some("legacy-thread-ran"));

    std::env::remove_var("COV_LEGACY_THREAD_OUT");
}

/// A service plugin whose Task node starts an immediately-exiting thread. It
/// writes one line per start to the path in its payload, so the test can count
/// re-invocations from outside the plugin.
const SUICIDE_LIB_RS: &str = r##"//! suicide — a Task service whose thread exits the moment it starts.

use cordis_plugin_sdk::service_threads::ServiceThreads;
use cordis_plugin_sdk::{
    export_plugin_api, json_response, plugin_docs, task_node_doc, AbiFingerprint, PluginRequest,
    PluginResponse,
};
use serde_json::{json, Value};

fn api_handle(request: PluginRequest) -> PluginResponse {
    let value: Value = serde_json::from_str(&request.payload).unwrap_or(Value::Null);
    if let Some(path) = value.get("marker").and_then(Value::as_str) {
        let path = path.to_string();
        // Registered with ServiceThreads, so the runtime can observe that it
        // died (`_cordis_live_service_threads() == 0`). The thread writes its
        // marker then returns immediately: a service that "started" and is
        // already gone, which is precisely what the supervisor must catch.
        let _ticket = ServiceThreads::spawn("suicide.service", move || {
            use std::io::Write;
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
            {
                let _ = writeln!(file, "started");
            }
        });
    }
    json_response(&json!({ "ok": true }))
}

fn docs_value() -> cordis_plugin_sdk::PluginDocs {
    plugin_docs(
        "suicide",
        "suicide",
        "0.1.0",
        None,
        vec![task_node_doc(
            "suicide_serve",
            "A task service whose background thread exits immediately.",
            json!({ "type": "object" }),
            json!({ "type": "object" }),
            &[],
            &[],
        )],
        None,
    )
}

fn abi_fingerprint_value() -> AbiFingerprint {
    AbiFingerprint::current_build("crate_suicide_v1", "api_v2")
}

export_plugin_api! {
    abi_fingerprint = abi_fingerprint_value(),
    docs = docs_value(),
    handle = api_handle,
}

cordis_plugin_sdk::allow_plugin_unload!();
"##;

/// Build the suicide plugin once per test process. The shared helper in this
/// file writes a manifest whose fingerprint is `crate_suicide_v1`, matching
/// `abi_fingerprint_value` below.
fn suicide_dylib() -> Option<&'static (tempfile::TempDir, PathBuf)> {
    static BUILD: OnceLock<Option<(tempfile::TempDir, PathBuf)>> = OnceLock::new();
    BUILD
        .get_or_init(|| build_plugin_dylib("suicide", SUICIDE_LIB_RS))
        .as_ref()
}

/// Write a one-plugin artifact index whose cached docs/fingerprint come from
/// the dylib itself, so the loader's drift check is a no-op.
fn write_fixture_root(root: &Path, dylib: &Path) {
    std::fs::create_dir_all(root.join("artifacts")).expect("artifacts dir");
    std::fs::create_dir_all(root.join("plugins")).expect("plugins dir");
    let mut library = LoadedDylibApi::open(dylib).expect("open built dylib");
    let fingerprint: Value =
        serde_json::from_str(&(library.api().abi_fingerprint)().payload).expect("fingerprint");
    let docs: Value = serde_json::from_str(&(library.api().docs)().payload).expect("docs");
    library.release_on_drop();
    drop(library);
    let sha256 = sha256_file(dylib).expect("hash dylib");
    let generated_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs().to_string())
        .unwrap_or_else(|_| "0".to_string());
    let index = json!({
        "schema_version": 2,
        "generated_at": generated_at,
        "topo_order": ["suicide"],
        "entries": [{
            "plugin_path": "suicide",
            "version": "0.1.0",
            "abi_fingerprint": fingerprint,
            "artifact_path": dylib.display().to_string(),
            "sha256": sha256,
            "built_at": "0",
            "parent": null,
            "required": true,
            "grants_from_parent": [],
            "docs": docs,
            "exports": [],
            "execution": null,
            "artifact_kind": "dylib",
            "build_fingerprint": "",
            "input_probe": { "files": [] },
            "local_path_deps": []
        }]
    });
    std::fs::write(
        root.join("artifacts/index.json"),
        serde_json::to_string_pretty(&index).expect("serialize index"),
    )
    .expect("write index");
}

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
    let port = listener.local_addr().expect("local addr").port();
    drop(listener);
    port
}

fn started_count(marker: &Path) -> usize {
    std::fs::read_to_string(marker)
        .map(|text| text.lines().filter(|line| *line == "started").count())
        .unwrap_or(0)
}

fn wait_until(what: &str, timeout: Duration, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if condition() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for {what}");
}

fn fast_config(max_consecutive_failures: u32, failing_retry_ms: u64) -> ServiceSupervisorConfig {
    ServiceSupervisorConfig {
        check_interval_ms: 40,
        restart_grace_ms: 40,
        failing_retry_ms,
        max_failing_retry_ms: failing_retry_ms.max(1) * 4,
        max_consecutive_failures,
    }
}

fn health_for<'a>(
    services: &'a [cordis_runtime::service::supervisor::ServiceHealthStatus],
    fqn: &str,
) -> &'a cordis_runtime::service::supervisor::ServiceHealthStatus {
    services
        .iter()
        .find(|service| service.fqn == fqn)
        .unwrap_or_else(|| panic!("no service {fqn} in {services:?}"))
}

/// A service thread that dies right after starting must be re-invoked by the
/// supervisor, while the process stays usable. Also asserts the `services`
/// status shape and that a `qq_serve` whose port is closed reads unhealthy.
#[test]
#[serial_test::serial]
fn supervisor_restarts_a_suicide_service_and_reports_unhealthy_qq() {
    let Some((_temp, dylib)) = suicide_dylib() else {
        return;
    };
    let fixtures = tempfile::tempdir().expect("fixtures root");
    write_fixture_root(fixtures.path(), dylib);

    let marker = fixtures.path().join("starts.log");
    let host = Arc::new(RuntimeHost::boot(fixtures.path()).expect("boot host"));
    let invocation = StartupInvocation {
        plugin_path: "suicide".to_string(),
        node_id: "suicide_serve".to_string(),
        payload: json!({ "marker": marker }).to_string(),
    };
    host.set_startup_invocations(vec![invocation.clone()]);

    // Start it once by hand, exactly as `run_serve` does at boot.
    let response = host
        .invoke(
            &invocation.plugin_path,
            &invocation.node_id,
            invocation.payload.clone(),
        )
        .expect("initial service invoke");
    assert!(response.payload.contains("\"ok\":true"));
    wait_until(
        "the suicide thread to start",
        Duration::from_secs(5),
        || started_count(&marker) >= 1,
    );

    // The supervisor gets an unhealthy service (its thread is already gone)
    // and must restart it in-process.
    assert!(host.start_service_supervisor(fast_config(100, 1_000)));
    assert!(
        !host.start_service_supervisor(fast_config(100, 1_000)),
        "starting twice must not create a second loop"
    );
    wait_until(
        "the supervisor to restart the suicide service",
        Duration::from_secs(10),
        || {
            started_count(&marker) >= 2
                && host
                    .service_health()
                    .iter()
                    .any(|service| service.restarts >= 1)
        },
    );

    let health = host.service_health();
    assert_eq!(health.len(), 1);
    assert_eq!(health[0].fqn, "suicide::suicide_serve");
    assert!(!health[0].healthy, "a dead service thread is unhealthy");
    assert!(health[0].restarts >= 1);
    assert!(health[0].last_restart_ms.is_some());
    assert!(health[0].last_error.is_some());

    // The process is still a working runtime, not a zombie: the snapshot is
    // intact and the host still answers status.
    assert!(!host.status().current_snapshot_id.is_empty());
    assert!(
        host.current_snapshot()
            .plugin_registry()
            .iter()
            .any(|(plugin_path, _)| plugin_path == "suicide"),
        "the plugin is still loaded after the service died"
    );

    // `get_kernel_status` carries the services array with exactly the
    // documented shape.
    let value = serde_json::to_value(host.kernel_status()).expect("serialize kernel status");
    let services = value["services"].as_array().expect("services array");
    assert_eq!(services.len(), 1);
    let keys: BTreeSet<String> = services[0]
        .as_object()
        .expect("service object")
        .keys()
        .cloned()
        .collect();
    let expected: BTreeSet<String> = [
        "fqn",
        "healthy",
        "restarts",
        "last_restart_ms",
        "last_error",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    assert_eq!(keys, expected, "service status shape: {}", services[0]);

    // Stop the loop before changing what it watches.
    host.stop_service_supervisor();

    // The incident's exact symptom: `qq_serve` has no listener. Health must say
    // unhealthy, without inventing a restart that never happened.
    let dead_port = free_port();
    host.set_startup_invocations(vec![StartupInvocation {
        plugin_path: "qq".to_string(),
        node_id: "qq_serve".to_string(),
        payload: json!({ "payload": { "port": dead_port } }).to_string(),
    }]);
    let status = host.kernel_status();
    assert_eq!(status.services.len(), 1);
    assert_eq!(status.services[0].fqn, "qq::qq_serve");
    assert!(
        !status.services[0].healthy,
        "closed port {dead_port} must read unhealthy"
    );
    assert_eq!(status.services[0].restarts, 0);
    host.stop_service_supervisor();
}

/// Three failed restarts mark the service failing; the supervisor then keeps
/// retrying it at the slow (exponentially backed-off) cadence instead of either
/// hammering it or abandoning it forever.
#[test]
#[serial_test::serial]
fn supervisor_marks_a_service_failing_after_three_restarts() {
    let Some((_temp, dylib)) = suicide_dylib() else {
        return;
    };
    let fixtures = tempfile::tempdir().expect("fixtures root");
    write_fixture_root(fixtures.path(), dylib);
    let marker = fixtures.path().join("starts.log");
    let ghost_port = free_port();
    let host = Arc::new(RuntimeHost::boot(fixtures.path()).expect("boot host"));
    let suicide = StartupInvocation {
        plugin_path: "suicide".to_string(),
        node_id: "suicide_serve".to_string(),
        payload: json!({ "marker": marker }).to_string(),
    };
    // A startup entry for a plugin that is not registered: re-invoking it
    // returns an error, which must count as one failed restart (not a panic and
    // not a process exit).
    let ghost = StartupInvocation {
        plugin_path: "ghost".to_string(),
        node_id: "ghost_serve".to_string(),
        payload: json!({ "payload": { "port": ghost_port } }).to_string(),
    };
    host.set_startup_invocations(vec![suicide.clone(), ghost.clone()]);

    host.invoke(
        &suicide.plugin_path,
        &suicide.node_id,
        suicide.payload.clone(),
    )
    .expect("initial service invoke");
    wait_until(
        "the suicide thread to start",
        Duration::from_secs(5),
        || started_count(&marker) >= 1,
    );

    // One manual round first, with a long grace, so the ghost's failed
    // re-invocation is observable before later probes overwrite `last_error`.
    host.supervise_services_once(ServiceSupervisorConfig {
        check_interval_ms: 40,
        restart_grace_ms: 10_000,
        failing_retry_ms: 10_000,
        max_failing_retry_ms: 40_000,
        max_consecutive_failures: 3,
    });
    {
        let services = host.service_health();
        let ghost_health = health_for(&services, "ghost::ghost_serve");
        assert_eq!(ghost_health.restarts, 1);
        assert!(
            ghost_health
                .last_error
                .as_deref()
                .is_some_and(|error| error.starts_with("restart failed:")),
            "ghost last_error: {:?}",
            ghost_health.last_error
        );
    }
    // Rebuild the records so the background loop starts from a clean clock.
    host.set_startup_invocations(vec![suicide, ghost]);

    // 1s initial backoff while failing: long enough that a 120ms observation
    // window proves there is no hot retry even on a loaded/instrumented
    // runner, short enough that the test can then observe the slow retry.
    assert!(host.start_service_supervisor(fast_config(3, 1_000)));

    wait_until("three failed restarts", Duration::from_secs(10), || {
        let services = host.service_health();
        health_for(&services, "suicide::suicide_serve").restarts >= 3
            && health_for(&services, "suicide::suicide_serve")
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains("failing after 3 restart attempts"))
    });
    {
        let services = host.service_health();
        let suicide_health = health_for(&services, "suicide::suicide_serve");
        assert!(!suicide_health.healthy);
        assert_eq!(suicide_health.restarts, 3);
        assert!(
            suicide_health
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains("failing after 3 restart attempts")),
            "last_error: {:?}",
            suicide_health.last_error
        );
        let ghost_health = health_for(&services, "ghost::ghost_serve");
        assert!(!ghost_health.healthy);
        assert_eq!(ghost_health.restarts, 3);
    }

    // Wait less than the failing backoff and prove no hot retry happened.
    let before = health_for(&host.service_health(), "suicide::suicide_serve").restarts;
    std::thread::sleep(Duration::from_millis(120));
    let after = health_for(&host.service_health(), "suicide::suicide_serve").restarts;
    assert_eq!(
        after, before,
        "a failing service must not be restarted on every probe tick"
    );

    // The 2026-12-02 incident: failing used to be terminal. Once the backoff
    // elapses the supervisor must try again, and keep trying.
    wait_until(
        "a failing service to be retried",
        Duration::from_secs(10),
        || {
            let services = host.service_health();
            let health = health_for(&services, "suicide::suicide_serve");
            // The supervisor may publish the new restart count a tick before
            // the failing health bit; waiting for both removes that race.
            health.restarts > before && !health.healthy
        },
    );
    let services = host.service_health();
    let retried = health_for(&services, "suicide::suicide_serve");
    assert!(!retried.healthy);
    assert!(
        retried.restarts > before,
        "a failing service must be retried after its backoff"
    );

    host.stop_service_supervisor();
}

// ---------------------------------------------------------------------------
// `get_kernel_status` capabilities: manifest-only, never a dlopen.
// ---------------------------------------------------------------------------

fn copy_fixture_tree(source: &Path, target: &Path) {
    std::fs::create_dir_all(target).expect("create copy target");
    for entry in std::fs::read_dir(source).expect("read copy source") {
        let entry = entry.expect("copy entry");
        let from = entry.path();
        let to = target.join(entry.file_name());
        if from.is_dir() {
            copy_fixture_tree(&from, &to);
        } else {
            std::fs::copy(&from, &to).expect("copy fixture file");
        }
    }
}

/// The status surface must answer "what can you do?" from the registered
/// manifest alone: no dylib may be opened to build the list.
#[test]
fn kernel_status_capabilities_come_from_the_manifest_without_dlopen() {
    let source = PluginInvoker::default_fixtures_root();
    let temp = tempfile::TempDir::new().expect("tempdir");
    copy_fixture_tree(&source.join("artifacts"), &temp.path().join("artifacts"));
    for name in ["notify_handlers.json", "startup_invoke.json"] {
        let from = source.join(name);
        if from.exists() {
            std::fs::copy(&from, temp.path().join(name)).expect("copy top-level fixture file");
        }
    }
    let config = temp.path().join("config");
    std::fs::create_dir_all(&config).expect("config dir");
    std::fs::write(
        config.join("runtime.yaml"),
        format!(
            "runtime:\n  snapshot_root: {}\n",
            temp.path().join("snapshots").display()
        ),
    )
    .expect("runtime.yaml");

    let host = RuntimeHost::boot(temp.path()).expect("boot real fixtures");
    let before_video_frames = plugin_load_count("vision");

    // Call the real tool, not just the host method: this is the surface the
    // agent sees when it asks "what can you do?".
    let status = AgentToolHost::agent_kernel_status(&host, false).expect("get_kernel_status tool");
    let capabilities = &status["capabilities"];

    // Plugins are sorted by path.
    let paths: Vec<&str> = capabilities["plugins"]
        .as_array()
        .expect("plugins array")
        .iter()
        .map(|plugin| plugin["path"].as_str().expect("plugin path"))
        .collect();
    let mut sorted = paths.clone();
    sorted.sort_unstable();
    assert_eq!(paths, sorted);

    // Counts describe the whole registry, not just the compact listing.
    let snapshot = host.current_snapshot();
    let mut nodes = 0;
    let mut agent_accessible_nodes = 0;
    for (_, registered) in snapshot.plugin_registry().iter() {
        let docs = registered
            .docs
            .as_ref()
            .expect("every fixture plugin carries docs");
        nodes += docs.nodes.len();
        agent_accessible_nodes += docs
            .nodes
            .iter()
            .filter(|node| node.agent_accessible)
            .count();
    }
    assert_eq!(
        capabilities["counts"]["plugins"],
        snapshot.plugin_registry().len()
    );
    assert_eq!(capabilities["counts"]["nodes"], nodes);
    assert_eq!(
        capabilities["counts"]["agent_accessible_nodes"],
        agent_accessible_nodes
    );

    // The vision plugin is present and its video_frames node is callable.
    let vision = capabilities["plugins"]
        .as_array()
        .expect("plugins array")
        .iter()
        .find(|plugin| plugin["path"] == "vision")
        .expect("vision must be registered");
    assert_eq!(vision["loaded"], false);
    assert_eq!(vision["pinned"], false);
    let video_frames = vision["nodes"]
        .as_array()
        .expect("vision nodes")
        .iter()
        .find(|node| node["id"] == "video_frames")
        .expect("vision must expose video_frames");
    assert_eq!(video_frames["agent_accessible"], true);
    assert!(
        video_frames["summary"]
            .as_str()
            .expect("summary is a string")
            .contains("Sample 1-16 still frames"),
        "summary should come from the docs: {video_frames}"
    );

    // Compact form: a node the agent may not call is not listed, while the
    // per-plugin counts still describe the full declaration.
    let filesystem = capabilities["plugins"]
        .as_array()
        .expect("plugins array")
        .iter()
        .find(|plugin| plugin["path"] == "filesystem")
        .expect("filesystem must be registered");
    let filesystem_docs = snapshot
        .plugin_registry()
        .get("filesystem")
        .and_then(|registered| registered.docs)
        .expect("filesystem docs");
    assert_eq!(filesystem["node_count"], filesystem_docs.nodes.len());
    assert_eq!(
        filesystem["agent_accessible_node_count"],
        filesystem_docs
            .nodes
            .iter()
            .filter(|node| node.agent_accessible)
            .count()
    );
    let compact_ids: Vec<&str> = filesystem["nodes"]
        .as_array()
        .expect("filesystem nodes")
        .iter()
        .map(|node| node["id"].as_str().expect("node id"))
        .collect();
    assert_eq!(
        compact_ids.len(),
        filesystem_docs
            .nodes
            .iter()
            .filter(|node| node.agent_accessible)
            .count()
    );
    assert!(!compact_ids.contains(&"fs_write"), "{compact_ids:?}");

    // `full=true` lists the inaccessible node too, callable nodes first.
    let full_status =
        AgentToolHost::agent_kernel_status(&host, true).expect("get_kernel_status full");
    let full = &full_status["capabilities"];
    let filesystem_full = full["plugins"]
        .as_array()
        .expect("plugins array")
        .iter()
        .find(|plugin| plugin["path"] == "filesystem")
        .expect("filesystem must be registered");
    let full_nodes = filesystem_full["nodes"]
        .as_array()
        .expect("filesystem full nodes");
    assert_eq!(full_nodes.len(), filesystem_docs.nodes.len());
    assert!(full_nodes
        .iter()
        .any(|node| node["id"] == "fs_write" && node["agent_accessible"] == false));
    let first_inaccessible = full_nodes
        .iter()
        .position(|node| node["agent_accessible"] == false)
        .expect("fs_write is inaccessible");
    assert!(full_nodes[..first_inaccessible]
        .iter()
        .all(|node| node["agent_accessible"] == true));
    assert_eq!(full["counts"], capabilities["counts"]);

    // Only the kernel's JSON builtin is resident; every dylib stayed closed.
    for plugin in capabilities["plugins"].as_array().expect("plugins array") {
        let path = plugin["path"].as_str().expect("plugin path");
        let expected = path == "cordis";
        assert_eq!(
            plugin["loaded"], expected,
            "{path} loaded={}",
            plugin["loaded"]
        );
        assert_eq!(plugin["pinned"], false, "{path} must not be pinned");
    }
    assert_eq!(plugin_load_count("vision"), before_video_frames);
}
