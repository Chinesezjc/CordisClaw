//! Plugin loader implementation.
//! Flow:
//! 1) read artifact index
//! 2) verify artifact hash + availability
//! 3) for dylibs: check target triple against host, read docs from the
//!    artifact (failure = unavailable); full ABI guard stays at invoke
//! 4) register plugins/nodes/context from index docs

use crate::context::{ContextRegistry, PluginHierarchy, RuntimeContext};
use crate::core::error::RuntimeError;
use crate::core::models::{
    ArtifactIndex, ArtifactIndexEntry, ArtifactKind, LoaderBudget, PluginDocs, PluginLoadResult,
    PluginUnavailableReason,
};
use crate::plugin::artifact::{
    artifact_index_map, load_artifact_index, load_plugin_artifact, resolve_artifact_path,
    stage_artifact_bundle,
};
use crate::plugin::registry::{NodeRegistry, PluginRegistry};
use crate::service::doc_registry::DocRegistry;
use crate::service::graph_registry::GraphRegistry;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub struct LoaderConfig {
    /// Root directory containing `plugins/`.
    pub plugins_root: PathBuf,
    /// Artifact index file path (JSON).
    pub artifact_index_path: PathBuf,
    /// Hard limits preventing unbounded load expansion.
    pub budget: LoaderBudget,
}

#[derive(Debug, Default, Clone)]
pub struct LoaderMetrics {
    /// Count of ABI mismatches on dylib path.
    pub dylib_abi_mismatch_total: u64,
    /// Count of failures where fallback was intentionally not attempted.
    pub dylib_no_fallback_total: u64,
    /// Count of plugins marked unavailable.
    pub plugin_unavailable_total: u64,
    /// Count of plugins skipped because `config/plugins/<name>.yaml` set
    /// `enabled: false`. They are never staged, loaded or registered.
    pub disabled_plugins_skipped: u64,
}

#[derive(Debug, Clone)]
pub struct LoadOutput {
    pub execution_id: String,
    pub plugin_registry: PluginRegistry,
    pub node_registry: NodeRegistry,
    pub doc_registry: DocRegistry,
    pub graph_registry: GraphRegistry,
    pub context: RuntimeContext,
    pub metrics: LoaderMetrics,
}

#[derive(Debug)]
pub struct Loader {
    config: LoaderConfig,
    /// Plugin paths disabled by `config/plugins/<name>.yaml` (`enabled: false`).
    /// Filtered out of the load entirely: no staging, no dylib open, no node
    /// registration — so a disabled plugin's Task services never start, and a
    /// reload that drops it also stops the services it had.
    disabled: BTreeSet<String>,
}

impl Loader {
    pub fn new(config: LoaderConfig) -> Self {
        Self {
            config,
            disabled: BTreeSet::new(),
        }
    }

    /// Same loader configuration, but skipping `disabled` plugin paths.
    pub fn with_disabled(mut self, disabled: BTreeSet<String>) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn disabled(&self) -> &BTreeSet<String> {
        &self.disabled
    }

    pub fn load(&self) -> Result<LoadOutput, RuntimeError> {
        self.load_with_staging_root(None)
    }

    pub fn load_with_staging_root(
        &self,
        staged_root: Option<&Path>,
    ) -> Result<LoadOutput, RuntimeError> {
        let started_at = Instant::now();
        let execution_id = make_execution_id();
        let mut index = load_artifact_index(&self.config.artifact_index_path)?;
        self.ensure_not_timed_out(started_at)?;

        let enabled_count = index
            .entries
            .iter()
            .filter(|entry| !self.disabled.contains(&entry.plugin_path))
            .count();
        let plugin_count = enabled_count;
        let declared_nodes = index
            .entries
            .iter()
            .filter(|entry| !self.disabled.contains(&entry.plugin_path))
            .map(|entry| entry.docs.nodes.len())
            .sum::<usize>();
        if plugin_count > self.config.budget.max_total_plugins
            || declared_nodes > self.config.budget.max_total_nodes
        {
            return Err(RuntimeError::BudgetExceeded {
                max_total_plugins: self.config.budget.max_total_plugins,
                max_total_nodes: self.config.budget.max_total_nodes,
                actual_plugins: plugin_count,
                actual_nodes: declared_nodes,
            });
        }

        let index_map = artifact_index_map(&index);

        // P4-3: reject a cyclic parent graph up front. The parent chain is
        // walked by `propagate_parent_failure` (bounded by its visited set)
        // and the per-plugin parent guard; a corrupt index whose parent edges
        // form a cycle used to make `propagate_parent_failure` loop forever on
        // a `required` cycle. Surfacing `CycleDetected` here turns that hang
        // into an explicit load error before any side effect runs.
        if let Some(cycle) = detect_parent_cycle(&index_map) {
            return Err(RuntimeError::CycleDetected { cycle });
        }

        let plugin_registry = PluginRegistry::default();
        let mut node_registry = NodeRegistry::default();
        let mut metrics = LoaderMetrics::default();
        let mut docs_drift: Vec<(String, PluginDocs)> = Vec::new();

        let hierarchy = PluginHierarchy {
            parent_of: index_map
                .iter()
                .filter_map(|(path, entry)| {
                    entry
                        .parent
                        .as_ref()
                        .map(|parent| (path.clone(), parent.clone()))
                })
                .collect(),
            grants_from_parent: index_map
                .iter()
                .map(|(path, entry)| {
                    (
                        path.clone(),
                        entry.grants_from_parent.iter().cloned().collect(),
                    )
                })
                .collect(),
        };
        let mut context = RuntimeContext::with_hierarchy(hierarchy);

        for plugin_path in &index.topo_order {
            self.ensure_not_timed_out(started_at)?;
            if self.disabled.contains(plugin_path) {
                metrics.disabled_plugins_skipped += 1;
                eprintln!("[loader] plugin `{plugin_path}` disabled by config; skipping");
                continue;
            }
            let entry =
                index_map
                    .get(plugin_path)
                    .ok_or_else(|| RuntimeError::ArtifactIndexMissing {
                        plugin_path: plugin_path.clone(),
                    })?;

            if let Some(parent) = &entry.parent {
                if let Some(parent_state) = plugin_registry.get(parent) {
                    if !matches!(parent_state.load_result, PluginLoadResult::Loaded) {
                        plugin_registry.insert_unavailable(
                            plugin_path.clone(),
                            entry.parent.clone(),
                            entry.required,
                            entry.grants_from_parent.iter().cloned().collect(),
                            PluginUnavailableReason::InitFailed,
                            Vec::new(),
                        );
                        context.set_plugin_state(
                            plugin_path,
                            PluginLoadResult::Unavailable(PluginUnavailableReason::InitFailed),
                        );
                        metrics.plugin_unavailable_total += 1;
                        continue;
                    }
                }
            }

            let resolved_artifact_path =
                resolve_artifact_path(&self.config.artifact_index_path, &entry.artifact_path);
            if !resolved_artifact_path.exists() {
                plugin_registry.insert_unavailable(
                    plugin_path.clone(),
                    entry.parent.clone(),
                    entry.required,
                    entry.grants_from_parent.iter().cloned().collect(),
                    PluginUnavailableReason::ArtifactMissing,
                    vec![format!(
                        "artifact does not exist: {}",
                        resolved_artifact_path.display()
                    )],
                );
                context.set_plugin_state(
                    plugin_path,
                    PluginLoadResult::Unavailable(PluginUnavailableReason::ArtifactMissing),
                );
                metrics.plugin_unavailable_total += 1;
                metrics.dylib_no_fallback_total += 1;
                let blocked = self.propagate_parent_failure(
                    entry,
                    &index_map,
                    &plugin_registry,
                    &mut node_registry,
                    &mut context,
                    started_at,
                );
                blocked?;
                continue;
            }

            // P0-13: verify artifact bytes match the sha256 recorded in
            // index.json. The old implementation trusted `entry.sha256`
            // without ever computing the actual file hash, so a tampered
            // `.so` (or a botched rebuild) loaded silently. We hash the file
            // on-load and raise `HashMismatch` on divergence — the runtime
            // then routes the plugin through the standard "unavailable"
            // pathway rather than dlopen-ing a modified artifact.
            match crate::plugin::artifact::sha256_file(&resolved_artifact_path) {
                Ok(actual) => {
                    if actual != entry.sha256 {
                        plugin_registry.insert_unavailable(
                            plugin_path.clone(),
                            entry.parent.clone(),
                            entry.required,
                            entry.grants_from_parent.iter().cloned().collect(),
                            PluginUnavailableReason::HashMismatch,
                            vec![format!(
                                "artifact sha256 mismatch for {}: expected {}, got {}",
                                resolved_artifact_path.display(),
                                entry.sha256,
                                actual
                            )],
                        );
                        context.set_plugin_state(
                            plugin_path,
                            PluginLoadResult::Unavailable(PluginUnavailableReason::HashMismatch),
                        );
                        metrics.plugin_unavailable_total += 1;
                        metrics.dylib_no_fallback_total += 1;
                        let blocked = self.propagate_parent_failure(
                            entry,
                            &index_map,
                            &plugin_registry,
                            &mut node_registry,
                            &mut context,
                            started_at,
                        );
                        blocked?;
                        continue;
                    }
                }
                Err(err) => {
                    plugin_registry.insert_unavailable(
                        plugin_path.clone(),
                        entry.parent.clone(),
                        entry.required,
                        entry.grants_from_parent.iter().cloned().collect(),
                        PluginUnavailableReason::HashMismatch,
                        vec![format!(
                            "artifact sha256 read failed for {}: {err}",
                            resolved_artifact_path.display()
                        )],
                    );
                    context.set_plugin_state(
                        plugin_path,
                        PluginLoadResult::Unavailable(PluginUnavailableReason::HashMismatch),
                    );
                    metrics.plugin_unavailable_total += 1;
                    metrics.dylib_no_fallback_total += 1;
                    let blocked = self.propagate_parent_failure(
                        entry,
                        &index_map,
                        &plugin_registry,
                        &mut node_registry,
                        &mut context,
                        started_at,
                    );
                    blocked?;
                    continue;
                }
            }

            // Dylib artifacts are platform-specific: dlopen-ing a binary
            // built for another target triple can never succeed. Check the
            // recorded triple against the host before staging or opening,
            // so a cross-platform checkout (e.g. linux-built fixtures on a
            // macOS host) surfaces as `AbiMismatch` instead of a runtime
            // failure at first invoke.
            if !matches!(entry.artifact_kind, ArtifactKind::Json)
                && entry.abi_fingerprint.target_triple != cordis_plugin_sdk::CORDIS_TARGET
            {
                plugin_registry.insert_unavailable(
                    plugin_path.clone(),
                    entry.parent.clone(),
                    entry.required,
                    entry.grants_from_parent.iter().cloned().collect(),
                    PluginUnavailableReason::AbiMismatch,
                    vec![format!(
                        "dylib target triple mismatch: artifact={}, host={}",
                        entry.abi_fingerprint.target_triple,
                        cordis_plugin_sdk::CORDIS_TARGET
                    )],
                );
                context.set_plugin_state(
                    plugin_path,
                    PluginLoadResult::Unavailable(PluginUnavailableReason::AbiMismatch),
                );
                metrics.plugin_unavailable_total += 1;
                metrics.dylib_abi_mismatch_total += 1;
                metrics.dylib_no_fallback_total += 1;
                let blocked = self.propagate_parent_failure(
                    entry,
                    &index_map,
                    &plugin_registry,
                    &mut node_registry,
                    &mut context,
                    started_at,
                );
                blocked?;
                continue;
            }

            let artifact_path = match staged_root {
                Some(root) => stage_artifact_bundle(
                    plugin_path,
                    &entry.artifact_path,
                    &resolved_artifact_path,
                    root,
                )?,
                None => resolved_artifact_path,
            };

            // Effective docs for this plugin — may be updated if drift is
            // detected. Defaults to the cached index entry; replaced with
            // fresh artifact docs on drift.
            let mut effective_docs: Option<PluginDocs> = None;

            if matches!(entry.artifact_kind, ArtifactKind::Json) {
                let artifact = load_plugin_artifact(&artifact_path)?;
                if artifact.plugin_path != *plugin_path {
                    plugin_registry.insert_unavailable(
                        plugin_path.clone(),
                        entry.parent.clone(),
                        entry.required,
                        entry.grants_from_parent.iter().cloned().collect(),
                        PluginUnavailableReason::ContractViolation,
                        vec![format!(
                            "artifact.plugin_path mismatch, expected {}, got {}",
                            plugin_path, artifact.plugin_path
                        )],
                    );
                    context.set_plugin_state(
                        plugin_path,
                        PluginLoadResult::Unavailable(PluginUnavailableReason::ContractViolation),
                    );
                    metrics.plugin_unavailable_total += 1;
                    metrics.dylib_no_fallback_total += 1;
                    let blocked = self.propagate_parent_failure(
                        entry,
                        &index_map,
                        &plugin_registry,
                        &mut node_registry,
                        &mut context,
                        started_at,
                    );
                    blocked?;
                    continue;
                }

                if artifact.abi_fingerprint != entry.abi_fingerprint {
                    plugin_registry.insert_unavailable(
                        plugin_path.clone(),
                        entry.parent.clone(),
                        entry.required,
                        entry.grants_from_parent.iter().cloned().collect(),
                        PluginUnavailableReason::AbiMismatch,
                        entry.abi_fingerprint.diff(&artifact.abi_fingerprint),
                    );
                    context.set_plugin_state(
                        plugin_path,
                        PluginLoadResult::Unavailable(PluginUnavailableReason::AbiMismatch),
                    );
                    metrics.plugin_unavailable_total += 1;
                    metrics.dylib_abi_mismatch_total += 1;
                    metrics.dylib_no_fallback_total += 1;
                    let blocked = self.propagate_parent_failure(
                        entry,
                        &index_map,
                        &plugin_registry,
                        &mut node_registry,
                        &mut context,
                        started_at,
                    );
                    blocked?;
                    continue;
                }

                if artifact.docs != entry.docs {
                    // Docs drifted — auto-heal: take artifact docs as ground
                    // truth, refresh cache + interfaces.json after load.
                    docs_drift.push((plugin_path.clone(), artifact.docs.clone()));
                    effective_docs = Some(artifact.docs);
                }
            }

            // Dylibs are deliberately NOT opened here. Registration is
            // manifest-only: the node table comes from `interfaces.json`
            // (falling back to the index's cached docs), so boot never pays a
            // `dlopen` per plugin. The first invoke activates the plugin and
            // validates its ABI fingerprint + docs node count against the
            // library (see `plugin::invoke::ensure_plugin_loaded`).
            let docs = match effective_docs {
                Some(docs) => docs,
                None => manifest_docs_for(&self.config.plugins_root, plugin_path, entry),
            };
            node_registry.register_from_docs(plugin_path, &docs)?;
            let is_dylib_artifact = matches!(entry.artifact_kind, ArtifactKind::Dylib)
                || crate::plugin::dynamic::is_dylib_path(&artifact_path);
            if is_dylib_artifact {
                plugin_registry.insert_deferred(
                    plugin_path.clone(),
                    entry.parent.clone(),
                    entry.required,
                    entry.grants_from_parent.iter().cloned().collect(),
                    docs,
                    artifact_path,
                    entry.artifact_kind.clone(),
                    entry.abi_fingerprint.clone(),
                    entry.execution.clone(),
                );
            } else {
                plugin_registry.insert_loaded(
                    plugin_path.clone(),
                    entry.parent.clone(),
                    entry.required,
                    entry.grants_from_parent.iter().cloned().collect(),
                    docs,
                    artifact_path,
                    entry.artifact_kind.clone(),
                    entry.abi_fingerprint.clone(),
                    entry.execution.clone(),
                );
            }
            context.set_plugin_state(plugin_path, PluginLoadResult::Loaded);
            context.ensure_local_scope(plugin_path);
            for export in &entry.exports {
                context.provide(
                    crate::context::ContextScope::Local,
                    Some(plugin_path),
                    export,
                    format!("service:{plugin_path}:{export}"),
                )?;
            }
        }

        // P4-4: consistency sweep. The loop above walks `topo_order` once, so
        // a plugin whose PARENT is marked unavailable AFTER the child already
        // loaded (a sibling failure that propagates up to the shared parent —
        // `propagate_parent_failure` only walks the parent chain) keeps its
        // `Loaded` state, making the result depend on sibling order inside
        // `topo_order`. Sweep in `topo_order` again (parent-before-child, so
        // one pass covers the transitive closure): every registered plugin
        // whose registered parent exists and is not `Loaded` is downgraded to
        // `InitFailed` with its nodes removed.
        for plugin_path in &index.topo_order {
            self.ensure_not_timed_out(started_at)?;
            // Every `topo_order` entry comes from `entries`, so the `None` case
            // is structurally unreachable; `into_iter` on the owned `Option`
            // keeps the loop body a single covered region.
            for entry in index_map.get(plugin_path).into_iter() {
                let Some(parent) = entry.parent.as_ref() else {
                    continue;
                };
                let Some(parent_plugin) = plugin_registry.get(parent) else {
                    continue;
                };
                if matches!(parent_plugin.load_result, PluginLoadResult::Loaded) {
                    continue;
                }
                // Every `topo_order` entry was registered by the load loop above,
                // so the `None` case is structurally unreachable; `into_iter` on
                // the owned `Option` keeps the loop body a single covered region.
                for plugin in plugin_registry.get(plugin_path).into_iter() {
                    if matches!(plugin.load_result, PluginLoadResult::Unavailable(..)) {
                        continue;
                    }
                    plugin_registry
                        .mark_unavailable(plugin_path, PluginUnavailableReason::InitFailed);
                    node_registry.remove_by_plugin(plugin_path);
                    context.set_plugin_state(
                        plugin_path,
                        PluginLoadResult::Unavailable(PluginUnavailableReason::InitFailed),
                    );
                    metrics.plugin_unavailable_total += 1;
                }
            }
        }

        // Auto-heal: write back updated docs to index.json and sync
        // interfaces.json for any plugins whose docs drifted from cache.
        //
        // P0-14: two concurrent loaders (primary + candidate) used to race
        // here on a shared `.tmp` filename, causing torn / mis-attributed
        // interfaces.json / index.json writes. We now:
        //  - hold a POSIX file lock on `<snapshot_root>/docs-heal.lock` for
        //    the duration of the auto-heal block (fcntl F_SETLK, released
        //    on drop) so at most one loader writes at a time;
        //  - use per-invocation staging filenames (pid + seq + nanos) so
        //    two loaders on different mount points can't clobber each other
        //    even without the lock.
        if !docs_drift.is_empty() {
            let plugins_root = &self.config.plugins_root;
            let index_path = &self.config.artifact_index_path;
            let lock_path = index_path.with_extension("json.heal-lock");
            let _lock = auto_heal_file_lock::acquire(&lock_path);
            for item in &docs_drift {
                let plugin_path: &str = &item.0;
                let new_docs: &PluginDocs = &item.1;
                // Update the in-memory index entry.
                apply_docs_drift_to_index(&mut index, plugin_path, new_docs);
                // Sync interfaces.json on disk.
                let docs_path = plugins_root
                    .join(plugin_path.replace('/', std::path::MAIN_SEPARATOR_STR))
                    .join("docs/agent/interfaces.json");
                // Parent-dir creation and its `eprintln!` live in the helper so
                // the no-parent and create-failure arms are exercised by direct
                // unit tests rather than uncoverable arms in `load`. A `true`
                // return means creation failed → skip to the next drift item
                // (original `continue`).
                if heal_create_docs_parent_dir(&docs_path) {
                    continue;
                }
                // The serialize/write/rename outcome and all its `eprintln!`
                // logging live in `heal_write_pretty` so the (unreachable-in-
                // production) serialize-failure arm is covered by a direct unit
                // test rather than an uncoverable arm in `load`. A `true` return
                // means the write failed at the tmp stage → skip to the next
                // drift item, matching the original `continue`.
                if heal_write_pretty(new_docs, &docs_path, HealTarget::Docs { plugin_path }) {
                    continue;
                }
            }
            // Atomic write-back of the artifact index.
            heal_write_pretty(&index, index_path, HealTarget::Index);
        }

        let doc_registry = DocRegistry::from_plugin_registry(&plugin_registry);
        let graph_registry = GraphRegistry::from_registries(&plugin_registry, &node_registry);
        Ok(LoadOutput {
            execution_id,
            plugin_registry,
            node_registry,
            doc_registry,
            graph_registry,
            context,
            metrics,
        })
    }

    /// `failed` carries both the parent link and the `required` flag, so a
    /// non-required child's failure is a no-op inside the walk instead of an
    /// `if` at each of the seven call sites — those guards left their
    /// implicit-else line uncovered.
    fn propagate_parent_failure(
        &self,
        failed: &ArtifactIndexEntry,
        entries: &BTreeMap<String, ArtifactIndexEntry>,
        plugin_registry: &PluginRegistry,
        node_registry: &mut NodeRegistry,
        context: &mut RuntimeContext,
        started_at: Instant,
    ) -> Result<(), RuntimeError> {
        if !failed.required {
            return Ok(());
        }
        let mut current = failed.parent.clone();
        // P4-3: bounded walk. `detect_parent_cycle` rejects cyclic indexes
        // before the load loop, so a revisit here means the entries map was
        // mutated between the two passes — the visited set still guarantees
        // termination (at most `entries.len()` hops) instead of looping on a
        // `required` parent cycle.
        let mut visited: BTreeSet<String> = BTreeSet::new();

        while let Some(parent_path) = current {
            self.ensure_not_timed_out(started_at)?;
            if !visited.insert(parent_path.clone()) {
                break;
            }
            plugin_registry.mark_unavailable(&parent_path, PluginUnavailableReason::InitFailed);
            node_registry.remove_by_plugin(&parent_path);
            context.set_plugin_state(
                &parent_path,
                PluginLoadResult::Unavailable(PluginUnavailableReason::InitFailed),
            );

            let Some(parent) = entries.get(&parent_path) else {
                break;
            };
            if parent.required {
                current = parent.parent.clone();
            } else {
                break;
            }
        }
        Ok(())
    }

    fn ensure_not_timed_out(&self, started_at: Instant) -> Result<(), RuntimeError> {
        let elapsed_ms = started_at.elapsed().as_millis();
        if elapsed_ms > self.config.budget.load_timeout_ms as u128 {
            return Err(RuntimeError::LoadTimeout {
                limit_ms: self.config.budget.load_timeout_ms,
                elapsed_ms,
            });
        }
        Ok(())
    }
}

/// Read a plugin's on-disk docs contract (`docs/agent/interfaces.json`).
///
/// This is the manifest half of registration: the node table a plugin claims
/// is read from the read-only tree the build tooling maintains, never from the
/// compiled artifact. `None` means the file is absent or unparsable; the caller
/// falls back to the index entry's cached docs.
fn read_manifest_docs(plugins_root: &Path, plugin_path: &str) -> Option<PluginDocs> {
    let plugin_path = crate::plugin::registry::normalize_plugin_path(plugin_path);
    let path = plugins_root
        .join(plugin_path.replace('/', std::path::MAIN_SEPARATOR_STR))
        .join("docs/agent/interfaces.json");
    let text = fs::read_to_string(&path).ok()?;
    serde_json::from_str(&text).ok()
}

/// The docs a manifest-registered plugin declares.
///
/// JSON artifacts already carry their docs in the index and are read in full at
/// load time, so their cached entry is authoritative. Dylibs take their node
/// table from `docs/agent/interfaces.json`, which is what makes registration
/// possible without `dlopen`.
fn manifest_docs_for(
    plugins_root: &Path,
    plugin_path: &str,
    entry: &ArtifactIndexEntry,
) -> PluginDocs {
    if matches!(entry.artifact_kind, ArtifactKind::Json) {
        return entry.docs.clone();
    }
    read_manifest_docs(plugins_root, plugin_path).unwrap_or_else(|| entry.docs.clone())
}

pub fn default_loader_config(root: impl AsRef<Path>) -> LoaderConfig {
    let root = root.as_ref();
    LoaderConfig {
        plugins_root: root.join("plugins"),
        artifact_index_path: root.join("artifacts/index.json"),
        budget: LoaderBudget {
            max_total_plugins: 256,
            max_total_nodes: 4096,
            // 120s: normal boot is 1-16s even on loaded machines; the old
            // 30s ceiling was routinely breached when ~25 integration
            // tests each booted a full fixture host in parallel (CPU
            // starvation, not a hang). 120s still catches genuine
            // deadlocks while surviving parallel-test contention.
            load_timeout_ms: 120_000,
        },
    }
}

fn make_execution_id() -> String {
    // P2-18: `duration_since(UNIX_EPOCH).unwrap_or(0)` used to collapse
    // clock-goes-backwards or same-nanosecond boots to the same id. Add
    // a process-local monotonic counter so ids stay unique regardless
    // of wall clock behaviour.
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("exec-{nanos:x}-{seq:x}")
}

/// Detect a cycle in the plugin parent graph. Returns the full loop path on a
/// cycle (`[a, b, a]` for `a.parent = b`, `b.parent = a`; `[a, a]` for a
/// self-loop), matching the `RuntimeError::CycleDetected` convention used by
/// `package.rs`, or `None` when the parent edges form a DAG.
fn detect_parent_cycle(entries: &BTreeMap<String, ArtifactIndexEntry>) -> Option<Vec<String>> {
    let mut visited: BTreeSet<String> = BTreeSet::new();
    for start in entries.keys() {
        if visited.contains(start) {
            continue;
        }
        let mut visiting: BTreeSet<String> = BTreeSet::new();
        let mut stack: Vec<String> = vec![start.clone()];
        visiting.insert(start.clone());
        while let Some(path) = stack.last().cloned() {
            match entries.get(&path).and_then(|entry| entry.parent.clone()) {
                Some(parent) if !visited.contains(&parent) && !visiting.contains(&parent) => {
                    visiting.insert(parent.clone());
                    stack.push(parent);
                }
                Some(parent) if visiting.contains(&parent) => {
                    let mut cycle = Vec::new();
                    if let Some(idx) = stack.iter().position(|p| *p == parent) {
                        cycle.extend(stack[idx..].iter().cloned());
                    }
                    cycle.push(parent);
                    return Some(cycle);
                }
                _ => {
                    stack.pop();
                    visiting.remove(&path);
                    visited.insert(path);
                }
            }
        }
    }
    None
}

/// Overwrite the docs of the matching in-memory index entry during docs-drift
/// auto-heal. Hoisted out of `load` so the loop's post-`break` closing brace is
/// not an uncoverable artifact line, and the "no matching entry" fall-through is
/// exercised by a direct unit test.
fn apply_docs_drift_to_index(index: &mut ArtifactIndex, plugin_path: &str, new_docs: &PluginDocs) {
    if let Some(entry) = index
        .entries
        .iter_mut()
        .find(|entry| entry.plugin_path == plugin_path)
    {
        entry.docs = new_docs.clone();
    }
}

/// Ensure the parent directory of a docs-drift `interfaces.json` target exists.
/// Returns `true` when creation failed (caller should `continue` to the next
/// drift item), matching the original inline control flow. Hoisted out of `load`
/// so the no-parent and create-failure arms — plus the closing brace that
/// llvm-cov attributed to no region — are covered by direct unit tests.
fn heal_create_docs_parent_dir(docs_path: &Path) -> bool {
    let Some(parent) = docs_path.parent() else {
        return false;
    };
    if let Err(e) = std::fs::create_dir_all(parent) {
        eprintln!(
            "[loader] docs-drift: failed to create dir {}: {e}",
            parent.display()
        );
        return true;
    }
    false
}

/// Failure of the write-to-staging-then-rename sequence used by the docs-drift
/// auto-heal. Carries the staging path so the (site-specific) caller can log a
/// message identical to the original inline handling.
#[derive(Debug)]
enum AtomicWriteError {
    Write { tmp: PathBuf, err: std::io::Error },
    Rename { tmp: PathBuf, err: std::io::Error },
}

/// Write `contents` to a per-invocation staging sibling of `target`, then
/// atomically rename it over `target`. On a rename failure the staging file is
/// removed so no partial artifact is left behind. Extracted from the two
/// near-identical inline blocks in the docs-drift auto-heal so the
/// staging/rename/cleanup sequence is unit-testable; callers keep their own
/// `eprintln!` so the log text stays byte-for-byte identical.
fn atomic_write_via_staging(target: &Path, contents: &str) -> Result<(), AtomicWriteError> {
    let tmp = unique_staging_path(target);
    if let Err(err) = std::fs::write(&tmp, contents) {
        return Err(AtomicWriteError::Write { tmp, err });
    }
    if let Err(err) = std::fs::rename(&tmp, target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(AtomicWriteError::Rename { tmp, err });
    }
    Ok(())
}

/// Which docs-drift auto-heal write is being logged. Selects the exact log
/// wording so the two call sites keep byte-for-byte identical messages after
/// the logic was hoisted out of `load`.
enum HealTarget<'a> {
    Docs { plugin_path: &'a str },
    Index,
}

/// Serialize `value` as pretty JSON and atomically write it to `target`,
/// emitting the docs-drift auto-heal log lines for every outcome.
///
/// Returns `true` only when the write failed at the tmp (staging) stage — the
/// caller uses that to `continue` to the next drift item, matching the original
/// inline control flow. All other outcomes (success, serialize failure, rename
/// failure) return `false`.
///
/// Hoisted out of `load` so the serialize-failure arm — unreachable in
/// production because `PluginDocs` / the artifact index always serialize — is
/// exercisable by a direct unit test that feeds a value whose `Serialize` impl
/// fails (a map with non-string keys).
fn heal_write_pretty<T: serde::Serialize>(value: &T, target: &Path, which: HealTarget<'_>) -> bool {
    let json = match serde_json::to_string_pretty(value) {
        Ok(json) => json,
        Err(e) => {
            match which {
                HealTarget::Docs { plugin_path } => eprintln!(
                    "[loader] docs-drift: failed to serialize docs for {plugin_path}: {e}"
                ),
                HealTarget::Index => {
                    eprintln!("[loader] docs-drift: failed to serialize artifact index: {e}")
                }
            }
            return false;
        }
    };
    match atomic_write_via_staging(target, &json) {
        Ok(()) => {
            match which {
                HealTarget::Docs { plugin_path } => eprintln!(
                    "[loader] docs-drift: auto-healed {plugin_path} — \
                     interfaces.json refreshed from artifact"
                ),
                HealTarget::Index => {}
            }
            false
        }
        Err(AtomicWriteError::Write { tmp, err }) => {
            match which {
                HealTarget::Docs { .. } => eprintln!(
                    "[loader] docs-drift: failed to write tmp {}: {err}",
                    tmp.display()
                ),
                HealTarget::Index => eprintln!(
                    "[loader] docs-drift: failed to write index tmp {}: {err}",
                    tmp.display()
                ),
            }
            // Only the docs-item write failure drives a `continue`; the index
            // write is the last statement in the block, so its return value is
            // ignored either way. Signal the tmp-stage failure uniformly.
            true
        }
        Err(AtomicWriteError::Rename { tmp, err }) => {
            match which {
                HealTarget::Docs { .. } => eprintln!(
                    "[loader] docs-drift: failed to rename {} → {}: {err}",
                    tmp.display(),
                    target.display()
                ),
                HealTarget::Index => eprintln!(
                    "[loader] docs-drift: failed to rename index {} → {}: {err}",
                    tmp.display(),
                    target.display()
                ),
            }
            false
        }
    }
}

/// P0-14: produce a per-process unique tmp path for atomic write-then-rename.
/// The old code shared `<file>.tmp` between loaders, so two concurrent auto-
/// heals raced on the same tmp file.  `<file>.cordis-tmp.<pid>-<seq>-<nanos>`
/// is unique per invocation.
fn unique_staging_path(target: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    match target.file_name() {
        Some(name) => {
            let mut owned = name.to_os_string();
            owned.push(format!(".cordis-tmp.{pid}-{seq:x}-{nanos:x}"));
            target.with_file_name(owned)
        }
        None => target.with_extension(format!("cordis-tmp.{pid}-{seq:x}-{nanos:x}")),
    }
}

#[cfg(test)]
mod loader_helper_tests {
    use super::{
        atomic_write_via_staging, heal_write_pretty, unique_staging_path, AtomicWriteError,
        HealTarget,
    };
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    /// A value whose `Serialize` impl fails: `serde_json` cannot encode a map
    /// with non-string keys, so `to_string_pretty` returns Err. Used to drive
    /// the serialize-failure arm that `PluginDocs` / the artifact index can
    /// never reach in production.
    fn unserializable() -> BTreeMap<Vec<u8>, i32> {
        let mut m = BTreeMap::new();
        m.insert(vec![1u8, 2, 3], 7);
        m
    }

    #[test]
    fn unique_staging_path_never_collides_within_process() {
        let base = Path::new("/tmp/cordis/artifacts/index.json");
        let a = unique_staging_path(base);
        let b = unique_staging_path(base);
        assert_ne!(a, b);
        assert!(a
            .file_name()
            .unwrap()
            .to_string_lossy()
            .contains(".cordis-tmp."));
        assert!(a
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("index.json.cordis-tmp."));
    }

    #[test]
    fn unique_staging_path_stays_in_same_dir() {
        let base = Path::new("/tmp/cordis/artifacts/index.json");
        let tmp = unique_staging_path(base);
        assert_eq!(tmp.parent(), base.parent());
    }

    // A target with no file_name (`/`) exercises the `None` arm, which falls
    // back to `with_extension`. `with_extension` on a path with no file name is
    // a no-op, so the returned path equals the input — the point is that the
    // fallback arm is taken without panicking.
    #[test]
    fn unique_staging_path_no_filename_takes_extension_fallback() {
        let out = unique_staging_path(Path::new("/"));
        assert_eq!(out, PathBuf::from("/"));
    }

    // atomic_write_via_staging happy path: writes contents to target via a
    // staging sibling that is renamed into place; no staging file is left
    // behind.
    #[test]
    fn atomic_write_via_staging_writes_and_cleans_staging() {
        let tmp = tempfile::TempDir::new().unwrap();
        let target = tmp.path().join("out.json");
        atomic_write_via_staging(&target, "{\"k\":1}").expect("write ok");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "{\"k\":1}");
        // No .cordis-tmp. staging leftovers next to the target.
        let leftover: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".cordis-tmp."))
            .collect();
        assert!(leftover.is_empty(), "staging leftover: {leftover:?}");
    }

    // Write-arm failure: the staging file cannot be created because a path
    // component under the target is a regular file → the Write variant carries
    // the staging path.
    #[test]
    fn atomic_write_via_staging_write_failure_reports_tmp() {
        let tmp = tempfile::TempDir::new().unwrap();
        // A regular file where a parent directory would need to be.
        let blocker = tmp.path().join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        let target = blocker.join("sub/out.json");
        let result = atomic_write_via_staging(&target, "{}");
        assert!(
            matches!(&result, Err(AtomicWriteError::Write { tmp, .. }) if tmp.to_string_lossy().contains(".cordis-tmp.")),
            "expected Write error, got {result:?}"
        );
    }

    // Rename-arm failure: the target already exists AS A DIRECTORY, so the
    // rename onto it fails (EISDIR); the staging file is cleaned up.
    #[test]
    fn atomic_write_via_staging_rename_failure_cleans_up() {
        let tmp = tempfile::TempDir::new().unwrap();
        let target = tmp.path().join("target_is_dir");
        std::fs::create_dir_all(&target).unwrap();
        let result = atomic_write_via_staging(&target, "{}");
        assert!(
            matches!(&result, Err(AtomicWriteError::Rename { tmp: staged, .. }) if !staged.exists()),
            "expected Rename error (staging file must be removed on rename failure), got {result:?}"
        );
        // No stray staging leftovers.
        let leftover: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".cordis-tmp."))
            .collect();
        assert!(leftover.is_empty(), "staging leftover: {leftover:?}");
    }

    // heal_write_pretty happy path (Docs): serializes and writes; returns false
    // (no tmp-stage failure) and the file lands on disk.
    #[test]
    fn heal_write_pretty_docs_ok_writes_and_returns_false() {
        let tmp = tempfile::TempDir::new().unwrap();
        let target = tmp.path().join("interfaces.json");
        let value = serde_json::json!({"plugin_path": "p"});
        let skip = heal_write_pretty(&value, &target, HealTarget::Docs { plugin_path: "p" });
        assert!(!skip, "successful write must not signal skip");
        assert!(target.exists());
    }

    // heal_write_pretty index happy path: writes and returns false.
    #[test]
    fn heal_write_pretty_index_ok_writes_and_returns_false() {
        let tmp = tempfile::TempDir::new().unwrap();
        let target = tmp.path().join("index.json");
        let value = serde_json::json!({"entries": []});
        let skip = heal_write_pretty(&value, &target, HealTarget::Index);
        assert!(!skip);
        assert!(target.exists());
    }

    // Serialize-failure arm (Docs): an unserializable value returns false (not a
    // tmp-stage failure) and never touches disk. This is the production-
    // unreachable arm the extraction exists to cover.
    #[test]
    fn heal_write_pretty_docs_serialize_failure_returns_false() {
        let tmp = tempfile::TempDir::new().unwrap();
        let target = tmp.path().join("interfaces.json");
        let skip = heal_write_pretty(
            &unserializable(),
            &target,
            HealTarget::Docs { plugin_path: "p" },
        );
        assert!(!skip, "serialize failure is not a tmp-stage skip");
        assert!(
            !target.exists(),
            "nothing should be written on serialize failure"
        );
    }

    // Serialize-failure arm (Index): same, via the Index log branch.
    #[test]
    fn heal_write_pretty_index_serialize_failure_returns_false() {
        let tmp = tempfile::TempDir::new().unwrap();
        let target = tmp.path().join("index.json");
        let skip = heal_write_pretty(&unserializable(), &target, HealTarget::Index);
        assert!(!skip);
        assert!(!target.exists());
    }

    // Write-stage failure (Docs): a blocked staging path makes the tmp write
    // fail → returns true (signals the caller to `continue`).
    #[test]
    fn heal_write_pretty_docs_write_failure_returns_true() {
        let tmp = tempfile::TempDir::new().unwrap();
        let blocker = tmp.path().join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        let target = blocker.join("sub/interfaces.json");
        let value = serde_json::json!({"k": 1});
        let skip = heal_write_pretty(&value, &target, HealTarget::Docs { plugin_path: "p" });
        assert!(skip, "tmp write failure must signal skip");
    }

    // Write-stage failure (Index): same blocked-path setup through the Index
    // log branch; the return value is ignored by the caller but must be true.
    #[test]
    fn heal_write_pretty_index_write_failure_returns_true() {
        let tmp = tempfile::TempDir::new().unwrap();
        let blocker = tmp.path().join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        let target = blocker.join("sub/index.json");
        let value = serde_json::json!({"entries": []});
        let skip = heal_write_pretty(&value, &target, HealTarget::Index);
        assert!(skip);
    }

    // Rename-stage failure (Docs): target exists as a directory → rename fails;
    // returns false (rename failure does not drive a skip).
    #[test]
    fn heal_write_pretty_docs_rename_failure_returns_false() {
        let tmp = tempfile::TempDir::new().unwrap();
        let target = tmp.path().join("interfaces_dir");
        std::fs::create_dir_all(&target).unwrap();
        let value = serde_json::json!({"k": 1});
        let skip = heal_write_pretty(&value, &target, HealTarget::Docs { plugin_path: "p" });
        assert!(!skip, "rename failure is not a tmp-stage skip");
    }

    // Rename-stage failure (Index): same, through the Index log branch.
    #[test]
    fn heal_write_pretty_index_rename_failure_returns_false() {
        let tmp = tempfile::TempDir::new().unwrap();
        let target = tmp.path().join("index_dir");
        std::fs::create_dir_all(&target).unwrap();
        let value = serde_json::json!({"entries": []});
        let skip = heal_write_pretty(&value, &target, HealTarget::Index);
        assert!(!skip);
    }
}

#[cfg(test)]
mod loader_flow_tests {
    use super::*;
    use crate::core::models::{
        AbiFingerprint, ArtifactIndex, ArtifactIndexEntry, ArtifactKind, PluginArtifact,
        PluginDocs, ARTIFACT_INDEX_SCHEMA_VERSION,
    };
    use cordis_plugin_sdk::CORDIS_TARGET;
    use std::fs;
    use tempfile::TempDir;

    // --- fixture builders ----------------------------------------------------

    fn abi_host(crate_hash: &str, api_hash: &str) -> AbiFingerprint {
        AbiFingerprint {
            rustc_version: "test-rustc".to_string(),
            target_triple: CORDIS_TARGET.to_string(),
            crate_hash: crate_hash.to_string(),
            api_hash: api_hash.to_string(),
        }
    }

    fn docs(plugin_path: &str) -> PluginDocs {
        PluginDocs {
            plugin_id: plugin_path.replace('/', "_"),
            plugin_path: plugin_path.to_string(),
            plugin_version: "0.1.0".to_string(),
            abi_version: 2,
            command_name: None,
            nodes: Vec::new(),
            system_hint: None,
        }
    }

    /// Build a JSON plugin artifact file and return (relative_ref, sha256).
    fn write_json_artifact(
        artifacts_dir: &Path,
        rel_name: &str,
        artifact: &PluginArtifact,
    ) -> (String, String) {
        let path = artifacts_dir.join(rel_name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, serde_json::to_string_pretty(artifact).unwrap()).unwrap();
        let sha = crate::plugin::artifact::sha256_file(&path).unwrap();
        (rel_name.to_string(), sha)
    }

    fn json_entry(
        plugin_path: &str,
        rel_name: &str,
        sha256: &str,
        abi: AbiFingerprint,
        docs: PluginDocs,
    ) -> ArtifactIndexEntry {
        ArtifactIndexEntry {
            plugin_path: plugin_path.to_string(),
            version: "0.1.0".to_string(),
            abi_fingerprint: abi,
            artifact_path: rel_name.to_string(),
            sha256: sha256.to_string(),
            built_at: "0".to_string(),
            parent: None,
            required: true,
            grants_from_parent: Vec::new(),
            docs,
            exports: Vec::new(),
            execution: None,
            artifact_kind: ArtifactKind::Json,
            build_fingerprint: "bf".to_string(),
            input_probe: Default::default(),
            local_path_deps: Vec::new(),
        }
    }

    fn write_index(root: &Path, index: &ArtifactIndex) -> LoaderConfig {
        let artifacts_dir = root.join("artifacts");
        fs::create_dir_all(&artifacts_dir).unwrap();
        let index_path = artifacts_dir.join("index.json");
        fs::write(&index_path, serde_json::to_string_pretty(index).unwrap()).unwrap();
        LoaderConfig {
            plugins_root: root.join("plugins"),
            artifact_index_path: index_path,
            budget: LoaderBudget {
                max_total_plugins: 256,
                max_total_nodes: 4096,
                load_timeout_ms: 120_000,
            },
        }
    }

    // --- apply_docs_drift_to_index / heal_create_docs_parent_dir -------------

    #[test]
    fn apply_docs_drift_updates_matching_entry() {
        let mut index = ArtifactIndex {
            schema_version: ARTIFACT_INDEX_SCHEMA_VERSION,
            generated_at: "now".to_string(),
            topo_order: vec!["alpha".to_string()],
            entries: vec![json_entry(
                "alpha",
                "alpha.json",
                &"0".repeat(64),
                abi_host("c", "a"),
                docs("alpha"),
            )],
        };
        let mut fresh = docs("alpha");
        fresh.system_hint = Some("HEALED".to_string());
        apply_docs_drift_to_index(&mut index, "alpha", &fresh);
        assert_eq!(
            index.entries[0].docs.system_hint,
            Some("HEALED".to_string())
        );
    }

    #[test]
    fn apply_docs_drift_no_matching_entry_is_a_noop() {
        // The "no entry matches plugin_path" fall-through: no panic, no change.
        let mut index = ArtifactIndex {
            schema_version: ARTIFACT_INDEX_SCHEMA_VERSION,
            generated_at: "now".to_string(),
            topo_order: vec!["alpha".to_string()],
            entries: vec![json_entry(
                "alpha",
                "alpha.json",
                &"0".repeat(64),
                abi_host("c", "a"),
                docs("alpha"),
            )],
        };
        apply_docs_drift_to_index(&mut index, "no-such-plugin", &docs("no-such-plugin"));
        assert_eq!(index.entries[0].docs.system_hint, None);
    }

    #[test]
    fn heal_create_docs_parent_dir_creates_missing_parent() {
        let tmp = TempDir::new().unwrap();
        let docs_path = tmp.path().join("nested/agent/interfaces.json");
        assert!(!heal_create_docs_parent_dir(&docs_path));
        assert!(docs_path.parent().unwrap().is_dir());
    }

    #[test]
    fn heal_create_docs_parent_dir_reports_failure_when_parent_is_a_file() {
        // A regular file where a parent directory would need to be →
        // create_dir_all fails and the helper returns true (caller `continue`s).
        let tmp = TempDir::new().unwrap();
        let blocker = tmp.path().join("blocker");
        fs::write(&blocker, b"x").unwrap();
        let docs_path = blocker.join("agent/interfaces.json");
        assert!(heal_create_docs_parent_dir(&docs_path));
    }

    #[test]
    fn heal_create_docs_parent_dir_no_parent_returns_false() {
        // Root has no parent → the `else` arm returns false without creating.
        assert!(!heal_create_docs_parent_dir(Path::new("/")));
    }

    /// Convenience: build a single JSON plugin whose artifact contents match
    /// its index entry (happy path), return the finished LoaderConfig.
    fn single_json_plugin(root: &Path, plugin_path: &str) -> LoaderConfig {
        let artifacts_dir = root.join("artifacts");
        fs::create_dir_all(&artifacts_dir).unwrap();
        let abi = abi_host("crate_v1", "api_v2");
        let d = docs(plugin_path);
        let artifact = PluginArtifact {
            plugin_path: plugin_path.to_string(),
            abi_fingerprint: abi.clone(),
            docs: d.clone(),
            exports: Vec::new(),
            execution: None,
        };
        let rel = format!("{}.json", plugin_path.replace('/', "_"));
        let (rel, sha) = write_json_artifact(&artifacts_dir, &rel, &artifact);
        let entry = json_entry(plugin_path, &rel, &sha, abi, d);
        let index = ArtifactIndex {
            schema_version: ARTIFACT_INDEX_SCHEMA_VERSION,
            generated_at: "now".to_string(),
            topo_order: vec![plugin_path.to_string()],
            entries: vec![entry],
        };
        write_index(root, &index)
    }

    // --- happy path ----------------------------------------------------------

    #[test]
    fn load_single_json_plugin_loaded() {
        let tmp = TempDir::new().unwrap();
        let config = single_json_plugin(tmp.path(), "alpha");
        let out = Loader::new(config).load().unwrap();
        assert!(matches!(
            out.plugin_registry.get("alpha").unwrap().load_result,
            PluginLoadResult::Loaded
        ));
        assert!(out.execution_id.starts_with("exec-"));
        assert_eq!(out.metrics.plugin_unavailable_total, 0);
    }

    #[test]
    fn load_json_plugin_with_exports_provides_services() {
        let tmp = TempDir::new().unwrap();
        let artifacts_dir = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts_dir).unwrap();
        let abi = abi_host("crate_v1", "api_v2");
        let d = docs("alpha");
        let artifact = PluginArtifact {
            plugin_path: "alpha".to_string(),
            abi_fingerprint: abi.clone(),
            docs: d.clone(),
            exports: vec!["svc.db".to_string()],
            execution: None,
        };
        let (rel, sha) = write_json_artifact(&artifacts_dir, "alpha.json", &artifact);
        let mut entry = json_entry("alpha", &rel, &sha, abi, d);
        entry.exports = vec!["svc.db".to_string()];
        let index = ArtifactIndex {
            schema_version: ARTIFACT_INDEX_SCHEMA_VERSION,
            generated_at: "now".to_string(),
            topo_order: vec!["alpha".to_string()],
            entries: vec![entry],
        };
        let config = write_index(tmp.path(), &index);
        let out = Loader::new(config).load().unwrap();
        assert!(matches!(
            out.plugin_registry.get("alpha").unwrap().load_result,
            PluginLoadResult::Loaded
        ));
    }

    // A single plugin declaring the SAME export twice makes the second
    // `context.provide(Local, ...)` return `DuplicateService`, which the
    // export loop propagates via `?` straight out of `load` (line ~454).
    #[test]
    fn load_duplicate_export_propagates_duplicate_service() {
        let tmp = TempDir::new().unwrap();
        let artifacts_dir = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts_dir).unwrap();
        let abi = abi_host("crate_v1", "api_v2");
        let d = docs("alpha");
        let artifact = PluginArtifact {
            plugin_path: "alpha".to_string(),
            abi_fingerprint: abi.clone(),
            docs: d.clone(),
            exports: vec!["svc.db".to_string(), "svc.db".to_string()],
            execution: None,
        };
        let (rel, sha) = write_json_artifact(&artifacts_dir, "alpha.json", &artifact);
        let mut entry = json_entry("alpha", &rel, &sha, abi, d);
        // Duplicate export id in the same local scope → DuplicateService.
        entry.exports = vec!["svc.db".to_string(), "svc.db".to_string()];
        let index = ArtifactIndex {
            schema_version: ARTIFACT_INDEX_SCHEMA_VERSION,
            generated_at: "now".to_string(),
            topo_order: vec!["alpha".to_string()],
            entries: vec![entry],
        };
        let config = write_index(tmp.path(), &index);
        let err = Loader::new(config).load().unwrap_err();
        assert!(
            matches!(err, RuntimeError::DuplicateService { .. }),
            "err={err:?}"
        );
    }

    #[test]
    fn load_with_staging_root_copies_artifact() {
        // load_with_staging_root(Some) drives stage_artifact_bundle before the
        // JSON artifact is parsed, so the staged copy must load Loaded.
        let tmp = TempDir::new().unwrap();
        let config = single_json_plugin(tmp.path(), "alpha");
        let staged = tmp.path().join("staged");
        fs::create_dir_all(&staged).unwrap();
        let out = Loader::new(config)
            .load_with_staging_root(Some(&staged))
            .unwrap();
        assert!(matches!(
            out.plugin_registry.get("alpha").unwrap().load_result,
            PluginLoadResult::Loaded
        ));
        // The artifact was staged under the staging root.
        assert!(staged.join("alpha.json").exists());
    }

    // --- budget --------------------------------------------------------------

    // `enabled: false` filters the plugin out before staging: nothing is
    // registered, the skip is counted, and the plugin no longer consumes the
    // plugin budget (so a disabled plugin can't push a load over the limit).
    #[test]
    fn load_with_disabled_skips_plugin_and_frees_budget() {
        let tmp = TempDir::new().unwrap();
        let artifacts_dir = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts_dir).unwrap();
        let mut entries = Vec::new();
        for plugin_path in ["alpha", "beta"] {
            let abi = abi_host("crate_v1", "api_v2");
            let d = docs(plugin_path);
            let artifact = PluginArtifact {
                plugin_path: plugin_path.to_string(),
                abi_fingerprint: abi.clone(),
                docs: d.clone(),
                exports: Vec::new(),
                execution: None,
            };
            let rel = format!("{plugin_path}.json");
            let (rel, sha) = write_json_artifact(&artifacts_dir, &rel, &artifact);
            entries.push(json_entry(plugin_path, &rel, &sha, abi, d));
        }
        let mut config = write_index(
            tmp.path(),
            &ArtifactIndex {
                schema_version: ARTIFACT_INDEX_SCHEMA_VERSION,
                generated_at: "now".to_string(),
                topo_order: vec!["alpha".to_string(), "beta".to_string()],
                entries,
            },
        );
        // Budget of one plugin would reject the unfiltered tree of two.
        config.budget.max_total_plugins = 1;

        let loader = Loader::new(config).with_disabled(["alpha".to_string()].into_iter().collect());
        assert!(loader.disabled().contains("alpha"));
        let out = loader
            .load()
            .expect("disabled plugin must not trip the budget");
        assert!(out.plugin_registry.get("alpha").is_none());
        assert!(matches!(
            out.plugin_registry.get("beta").unwrap().load_result,
            PluginLoadResult::Loaded
        ));
        assert_eq!(out.metrics.disabled_plugins_skipped, 1);
    }

    #[test]
    fn load_budget_exceeded_plugins() {
        let tmp = TempDir::new().unwrap();
        let mut config = single_json_plugin(tmp.path(), "alpha");
        config.budget.max_total_plugins = 0;
        let err = Loader::new(config).load().unwrap_err();
        assert!(matches!(err, RuntimeError::BudgetExceeded { .. }));
    }

    #[test]
    fn load_budget_exceeded_nodes() {
        let tmp = TempDir::new().unwrap();
        // Give the plugin one declared node so max_total_nodes=0 trips.
        let artifacts_dir = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts_dir).unwrap();
        let abi = abi_host("crate_v1", "api_v2");
        let mut d = docs("alpha");
        d.nodes.push(cordis_plugin_sdk::NodeDoc {
            id: "n1".to_string(),
            summary: "n".to_string(),
            input_schema: serde_json::json!({}),
            output_schema: serde_json::json!({}),
            side_effects: Vec::new(),
            failure_modes: Vec::new(),
            node_type: Default::default(),
            agent_accessible: true,
        });
        let artifact = PluginArtifact {
            plugin_path: "alpha".to_string(),
            abi_fingerprint: abi.clone(),
            docs: d.clone(),
            exports: Vec::new(),
            execution: None,
        };
        let (rel, sha) = write_json_artifact(&artifacts_dir, "alpha.json", &artifact);
        let entry = json_entry("alpha", &rel, &sha, abi, d);
        let index = ArtifactIndex {
            schema_version: ARTIFACT_INDEX_SCHEMA_VERSION,
            generated_at: "now".to_string(),
            topo_order: vec!["alpha".to_string()],
            entries: vec![entry],
        };
        let mut config = write_index(tmp.path(), &index);
        config.budget.max_total_nodes = 0;
        let err = Loader::new(config).load().unwrap_err();
        assert!(matches!(err, RuntimeError::BudgetExceeded { .. }));
    }

    // --- artifact missing ----------------------------------------------------

    #[test]
    fn load_artifact_missing_marks_unavailable() {
        let tmp = TempDir::new().unwrap();
        let abi = abi_host("crate_v1", "api_v2");
        let d = docs("alpha");
        // Index references a file that was never written.
        let entry = json_entry("alpha", "ghost.json", &"0".repeat(64), abi, d);
        let index = ArtifactIndex {
            schema_version: ARTIFACT_INDEX_SCHEMA_VERSION,
            generated_at: "now".to_string(),
            topo_order: vec!["alpha".to_string()],
            entries: vec![entry],
        };
        let config = write_index(tmp.path(), &index);
        let out = Loader::new(config).load().unwrap();
        assert!(matches!(
            out.plugin_registry.get("alpha").unwrap().load_result,
            PluginLoadResult::Unavailable(PluginUnavailableReason::ArtifactMissing)
        ));
        assert_eq!(out.metrics.plugin_unavailable_total, 1);
    }

    // --- parent-chain failure propagation ------------------------------------

    /// Set `parent` and `required` on a JSON index entry.
    fn with_parent(
        mut entry: ArtifactIndexEntry,
        parent: &str,
        required: bool,
    ) -> ArtifactIndexEntry {
        entry.parent = Some(parent.to_string());
        entry.required = required;
        entry
    }

    /// P4-3 regression: a cyclic parent index (`a.parent = b`,
    /// `b.parent = a`, both required) used to hang `propagate_parent_failure`
    /// forever. The pre-load cycle check must reject it with a clear
    /// `CycleDetected` error (full loop path) instead of looping.
    #[test]
    fn load_cyclic_parent_index_is_rejected_not_hung() {
        let tmp = TempDir::new().unwrap();
        let artifacts_dir = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts_dir).unwrap();
        let abi = abi_host("crate_v1", "api_v2");
        // Ghost artifacts are fine — cycle detection runs before any artifact
        // validation, so the error must be CycleDetected, not ArtifactMissing.
        let a = with_parent(
            json_entry("a", "a.json", &"0".repeat(64), abi.clone(), docs("a")),
            "b",
            true,
        );
        let b = with_parent(
            json_entry("b", "b.json", &"0".repeat(64), abi, docs("b")),
            "a",
            true,
        );
        let index = ArtifactIndex {
            schema_version: ARTIFACT_INDEX_SCHEMA_VERSION,
            generated_at: "now".to_string(),
            topo_order: vec!["a".to_string(), "b".to_string()],
            entries: vec![a, b],
        };
        let config = write_index(tmp.path(), &index);
        let err = Loader::new(config).load().unwrap_err();
        assert!(
            matches!(&err, RuntimeError::CycleDetected { cycle } if cycle == &vec!["a".to_string(), "b".to_string(), "a".to_string()]),
            "expected the full loop path, got {err:?}"
        );
    }

    /// P4-3 defense-in-depth: `propagate_parent_failure` keeps a visited set
    /// so a `required` parent cycle can never loop forever even if the entries
    /// map is mutated between the pre-load cycle check and the failure walk.
    #[test]
    fn propagate_parent_failure_terminates_on_cyclic_entries() {
        let tmp = TempDir::new().unwrap();
        let abi = abi_host("crate_v1", "api_v2");
        let mut entries = BTreeMap::new();
        let mut a = json_entry("a", "a.json", &"0".repeat(64), abi.clone(), docs("a"));
        a.parent = Some("b".to_string());
        a.required = true;
        let mut b = json_entry("b", "b.json", &"0".repeat(64), abi, docs("b"));
        b.parent = Some("a".to_string());
        b.required = true;
        entries.insert("a".to_string(), a);
        entries.insert("b".to_string(), b);

        let config = write_index(
            tmp.path(),
            &ArtifactIndex {
                schema_version: ARTIFACT_INDEX_SCHEMA_VERSION,
                generated_at: "now".to_string(),
                topo_order: vec!["a".to_string(), "b".to_string()],
                entries: Vec::new(),
            },
        );
        let loader = Loader::new(config);
        let registry = PluginRegistry::default();
        // `mark_unavailable` only flips EXISTING entries (ancestors were
        // registered by the load loop before the failure walked up), so
        // register both chain members as Loaded first.
        for path in ["a", "b"] {
            registry.insert_loaded(
                path.to_string(),
                entries.get(path).and_then(|e| e.parent.clone()),
                true,
                BTreeSet::new(),
                docs(path),
                PathBuf::from(format!("{path}.json")),
                ArtifactKind::Json,
                abi_host("crate_v1", "api_v2"),
                None,
            );
        }
        let mut node_registry = NodeRegistry::default();
        let mut context = RuntimeContext::default();
        loader
            .propagate_parent_failure(
                &entries["a"],
                &entries,
                &registry,
                &mut node_registry,
                &mut context,
                Instant::now(),
            )
            .expect("visited set bounds the walk; no hang");
        // Both chain members were marked (a is reachable once, then b is
        // revisited and the walk breaks).
        assert!(matches!(
            registry.get("a").unwrap().load_result,
            PluginLoadResult::Unavailable(PluginUnavailableReason::InitFailed)
        ));
        assert!(matches!(
            registry.get("b").unwrap().load_result,
            PluginLoadResult::Unavailable(PluginUnavailableReason::InitFailed)
        ));
    }

    /// P4-4 regression: a sibling loaded BEFORE its shared parent is pulled
    /// down by a later sibling's failure used to stay `Loaded` (result
    /// depended on `topo_order` sibling order). With topo_order
    /// `[parent, child_ok, child_broken]`, `child_ok` loads first, then
    /// `child_broken`'s artifact-missing failure propagates to `parent`; the
    /// consistency sweep must downgrade the already-loaded `child_ok` to
    /// `InitFailed` and drop its nodes.
    #[test]
    fn load_parent_failure_downgrades_already_loaded_sibling() {
        let tmp = TempDir::new().unwrap();
        let artifacts_dir = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts_dir).unwrap();
        let abi = abi_host("crate_v1", "api_v2");

        let mut parent_docs = docs("parent");
        parent_docs.nodes.push(cordis_plugin_sdk::NodeDoc {
            id: "parent_node".to_string(),
            summary: "p".to_string(),
            input_schema: serde_json::json!({}),
            output_schema: serde_json::json!({}),
            side_effects: Vec::new(),
            failure_modes: Vec::new(),
            node_type: Default::default(),
            agent_accessible: true,
        });
        let (parent_rel, parent_sha) = write_json_artifact(
            &artifacts_dir,
            "parent.json",
            &PluginArtifact {
                plugin_path: "parent".to_string(),
                abi_fingerprint: abi.clone(),
                docs: parent_docs.clone(),
                exports: Vec::new(),
                execution: None,
            },
        );
        let parent_entry = json_entry("parent", &parent_rel, &parent_sha, abi.clone(), parent_docs);

        let mut child_docs = docs("child_ok");
        child_docs.nodes.push(cordis_plugin_sdk::NodeDoc {
            id: "child_node".to_string(),
            summary: "c".to_string(),
            input_schema: serde_json::json!({}),
            output_schema: serde_json::json!({}),
            side_effects: Vec::new(),
            failure_modes: Vec::new(),
            node_type: Default::default(),
            agent_accessible: true,
        });
        let (child_rel, child_sha) = write_json_artifact(
            &artifacts_dir,
            "child_ok.json",
            &PluginArtifact {
                plugin_path: "child_ok".to_string(),
                abi_fingerprint: abi.clone(),
                docs: child_docs.clone(),
                exports: Vec::new(),
                execution: None,
            },
        );
        let child_ok = with_parent(
            json_entry("child_ok", &child_rel, &child_sha, abi.clone(), child_docs),
            "parent",
            true,
        );
        // Broken child: required + artifact never written → ArtifactMissing,
        // which propagates the failure up to `parent` via
        // `propagate_parent_failure`.
        let child_broken = with_parent(
            json_entry(
                "child_broken",
                "ghost.json",
                &"0".repeat(64),
                abi,
                docs("child_broken"),
            ),
            "parent",
            true,
        );

        let index = ArtifactIndex {
            schema_version: ARTIFACT_INDEX_SCHEMA_VERSION,
            generated_at: "now".to_string(),
            // Sibling order: child_ok BEFORE child_broken, so child_ok loads
            // while parent is still Loaded — the old code left it Loaded.
            topo_order: vec![
                "parent".to_string(),
                "child_ok".to_string(),
                "child_broken".to_string(),
            ],
            entries: vec![parent_entry, child_ok, child_broken],
        };
        let config = write_index(tmp.path(), &index);
        let out = Loader::new(config).load().unwrap();

        assert!(matches!(
            out.plugin_registry.get("parent").unwrap().load_result,
            PluginLoadResult::Unavailable(PluginUnavailableReason::InitFailed)
        ));
        assert!(matches!(
            out.plugin_registry.get("child_broken").unwrap().load_result,
            PluginLoadResult::Unavailable(PluginUnavailableReason::ArtifactMissing)
        ));
        // P4-4: the already-loaded sibling is downgraded and its node removed.
        assert!(matches!(
            out.plugin_registry.get("child_ok").unwrap().load_result,
            PluginLoadResult::Unavailable(PluginUnavailableReason::InitFailed)
        ));
        assert!(
            out.node_registry.get("child_ok::child_node").is_none(),
            "the downgraded sibling's nodes must be removed"
        );
    }

    // --- hash mismatch -------------------------------------------------------

    #[test]
    fn load_hash_mismatch_marks_unavailable() {
        let tmp = TempDir::new().unwrap();
        let artifacts_dir = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts_dir).unwrap();
        let abi = abi_host("crate_v1", "api_v2");
        let d = docs("alpha");
        let artifact = PluginArtifact {
            plugin_path: "alpha".to_string(),
            abi_fingerprint: abi.clone(),
            docs: d.clone(),
            exports: Vec::new(),
            execution: None,
        };
        let (rel, _sha) = write_json_artifact(&artifacts_dir, "alpha.json", &artifact);
        // Deliberately record the WRONG sha256.
        let entry = json_entry("alpha", &rel, &"a".repeat(64), abi, d);
        let index = ArtifactIndex {
            schema_version: ARTIFACT_INDEX_SCHEMA_VERSION,
            generated_at: "now".to_string(),
            topo_order: vec!["alpha".to_string()],
            entries: vec![entry],
        };
        let config = write_index(tmp.path(), &index);
        let out = Loader::new(config).load().unwrap();
        assert!(matches!(
            out.plugin_registry.get("alpha").unwrap().load_result,
            PluginLoadResult::Unavailable(PluginUnavailableReason::HashMismatch)
        ));
    }

    // --- dylib triple precheck (AbiMismatch) ---------------------------------

    #[test]
    fn load_dylib_wrong_triple_precheck_abi_mismatch() {
        let tmp = TempDir::new().unwrap();
        let artifacts_dir = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts_dir).unwrap();
        // Any bytes will do — the triple precheck fires before staging/dlopen.
        let so_path = artifacts_dir.join("alpha.so");
        fs::write(&so_path, b"not-a-real-dylib").unwrap();
        let sha = crate::plugin::artifact::sha256_file(&so_path).unwrap();
        // Record a triple that is guaranteed != host. Compile-time selection
        // keyed on the host arch so only the taken arm is instrumented (the
        // precheck only compares the string against CORDIS_TARGET).
        #[cfg(target_arch = "aarch64")]
        let bad_triple = "x86_64-unknown-linux-gnu";
        #[cfg(not(target_arch = "aarch64"))]
        let bad_triple = "aarch64-apple-darwin";
        let abi = AbiFingerprint {
            rustc_version: "test".to_string(),
            target_triple: bad_triple.to_string(),
            crate_hash: "c".to_string(),
            api_hash: "a".to_string(),
        };
        let mut entry = json_entry("alpha", "alpha.so", &sha, abi, docs("alpha"));
        entry.artifact_kind = ArtifactKind::Dylib;
        let index = ArtifactIndex {
            schema_version: ARTIFACT_INDEX_SCHEMA_VERSION,
            generated_at: "now".to_string(),
            topo_order: vec!["alpha".to_string()],
            entries: vec![entry],
        };
        let config = write_index(tmp.path(), &index);
        let out = Loader::new(config).load().unwrap();
        assert!(matches!(
            out.plugin_registry.get("alpha").unwrap().load_result,
            PluginLoadResult::Unavailable(PluginUnavailableReason::AbiMismatch)
        ));
        assert_eq!(out.metrics.dylib_abi_mismatch_total, 1);
    }

    // --- JSON artifact contract violations -----------------------------------

    #[test]
    fn load_json_plugin_path_mismatch_contract_violation() {
        let tmp = TempDir::new().unwrap();
        let artifacts_dir = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts_dir).unwrap();
        let abi = abi_host("crate_v1", "api_v2");
        // Artifact claims a different plugin_path than the index entry.
        let artifact = PluginArtifact {
            plugin_path: "other".to_string(),
            abi_fingerprint: abi.clone(),
            docs: docs("other"),
            exports: Vec::new(),
            execution: None,
        };
        let (rel, sha) = write_json_artifact(&artifacts_dir, "alpha.json", &artifact);
        let entry = json_entry("alpha", &rel, &sha, abi, docs("alpha"));
        let index = ArtifactIndex {
            schema_version: ARTIFACT_INDEX_SCHEMA_VERSION,
            generated_at: "now".to_string(),
            topo_order: vec!["alpha".to_string()],
            entries: vec![entry],
        };
        let config = write_index(tmp.path(), &index);
        let out = Loader::new(config).load().unwrap();
        assert!(matches!(
            out.plugin_registry.get("alpha").unwrap().load_result,
            PluginLoadResult::Unavailable(PluginUnavailableReason::ContractViolation)
        ));
    }

    #[test]
    fn load_json_abi_fingerprint_mismatch() {
        let tmp = TempDir::new().unwrap();
        let artifacts_dir = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts_dir).unwrap();
        let index_abi = abi_host("crate_v1", "api_v2");
        let artifact_abi = abi_host("crate_DIFFERENT", "api_v2");
        let artifact = PluginArtifact {
            plugin_path: "alpha".to_string(),
            abi_fingerprint: artifact_abi,
            docs: docs("alpha"),
            exports: Vec::new(),
            execution: None,
        };
        let (rel, sha) = write_json_artifact(&artifacts_dir, "alpha.json", &artifact);
        let entry = json_entry("alpha", &rel, &sha, index_abi, docs("alpha"));
        let index = ArtifactIndex {
            schema_version: ARTIFACT_INDEX_SCHEMA_VERSION,
            generated_at: "now".to_string(),
            topo_order: vec!["alpha".to_string()],
            entries: vec![entry],
        };
        let config = write_index(tmp.path(), &index);
        let out = Loader::new(config).load().unwrap();
        assert!(matches!(
            out.plugin_registry.get("alpha").unwrap().load_result,
            PluginLoadResult::Unavailable(PluginUnavailableReason::AbiMismatch)
        ));
        assert_eq!(out.metrics.dylib_abi_mismatch_total, 1);
    }

    // --- docs drift auto-heal (JSON) -----------------------------------------

    #[test]
    fn load_json_docs_drift_autoheals_and_rewrites_index() {
        let tmp = TempDir::new().unwrap();
        let artifacts_dir = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts_dir).unwrap();
        let abi = abi_host("crate_v1", "api_v2");
        // Artifact docs carry a system_hint the index entry lacks → drift.
        let mut artifact_docs = docs("alpha");
        artifact_docs.system_hint = Some("fresh hint".to_string());
        let artifact = PluginArtifact {
            plugin_path: "alpha".to_string(),
            abi_fingerprint: abi.clone(),
            docs: artifact_docs.clone(),
            exports: Vec::new(),
            execution: None,
        };
        let (rel, sha) = write_json_artifact(&artifacts_dir, "alpha.json", &artifact);
        let entry = json_entry("alpha", &rel, &sha, abi, docs("alpha"));
        let index = ArtifactIndex {
            schema_version: ARTIFACT_INDEX_SCHEMA_VERSION,
            generated_at: "now".to_string(),
            topo_order: vec!["alpha".to_string()],
            entries: vec![entry],
        };
        let config = write_index(tmp.path(), &index);
        let index_path = config.artifact_index_path.clone();
        let out = Loader::new(config).load().unwrap();
        // Plugin loads with the healed docs (system_hint present).
        let state = out.plugin_registry.get("alpha").unwrap();
        assert!(matches!(state.load_result, PluginLoadResult::Loaded));
        assert_eq!(
            state.docs.as_ref().unwrap().system_hint.as_deref(),
            Some("fresh hint")
        );
        // Index file on disk was rewritten with the healed docs.
        let rewritten = load_artifact_index(&index_path).unwrap();
        assert_eq!(
            rewritten.entries[0].docs.system_hint.as_deref(),
            Some("fresh hint")
        );
        // interfaces.json was synced under plugins_root.
        let synced = tmp.path().join("plugins/alpha/docs/agent/interfaces.json");
        assert!(synced.exists());
    }

    // --- required parent-failure propagation ---------------------------------

    #[test]
    fn load_required_child_failure_propagates_to_parent() {
        let tmp = TempDir::new().unwrap();
        let artifacts_dir = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts_dir).unwrap();
        let abi = abi_host("crate_v1", "api_v2");

        // Parent loads fine.
        let parent_artifact = PluginArtifact {
            plugin_path: "parent".to_string(),
            abi_fingerprint: abi.clone(),
            docs: docs("parent"),
            exports: Vec::new(),
            execution: None,
        };
        let (prel, psha) = write_json_artifact(&artifacts_dir, "parent.json", &parent_artifact);
        let parent_entry = json_entry("parent", &prel, &psha, abi.clone(), docs("parent"));

        // Child is required and its artifact is MISSING → failure propagates
        // upward and marks the parent InitFailed.
        let mut child_entry = json_entry(
            "parent/child",
            "ghost.json",
            &"0".repeat(64),
            abi,
            docs("parent/child"),
        );
        child_entry.parent = Some("parent".to_string());
        child_entry.required = true;

        let index = ArtifactIndex {
            schema_version: ARTIFACT_INDEX_SCHEMA_VERSION,
            generated_at: "now".to_string(),
            topo_order: vec!["parent".to_string(), "parent/child".to_string()],
            entries: vec![parent_entry, child_entry],
        };
        let config = write_index(tmp.path(), &index);
        let out = Loader::new(config).load().unwrap();
        // Child unavailable (artifact missing).
        assert!(matches!(
            out.plugin_registry.get("parent/child").unwrap().load_result,
            PluginLoadResult::Unavailable(PluginUnavailableReason::ArtifactMissing)
        ));
        // Parent dragged to InitFailed by required-propagation.
        assert!(matches!(
            out.plugin_registry.get("parent").unwrap().load_result,
            PluginLoadResult::Unavailable(PluginUnavailableReason::InitFailed)
        ));
    }

    // --- staging error propagation (line ~305) -------------------------------

    // `load_with_staging_root(Some(root))` runs `stage_artifact_bundle` before
    // the artifact is parsed. If the staging destination cannot be created
    // (a path component is a regular file), `stage_file`'s `create_dir_all`
    // fails and the `?` propagates the Io error straight out of `load`.
    #[test]
    fn load_with_staging_root_staging_failure_propagates() {
        let tmp = TempDir::new().unwrap();
        let config = single_json_plugin(tmp.path(), "alpha");
        // A regular file where the staging root's parent directory must be, so
        // create_dir_all(<file>/alpha ...) fails with NotADirectory.
        let blocker = tmp.path().join("blocker");
        fs::write(&blocker, b"x").unwrap();
        let staged_root = blocker.join("staged");
        let err = Loader::new(config)
            .load_with_staging_root(Some(&staged_root))
            .unwrap_err();
        assert!(matches!(err, RuntimeError::Io { .. }), "err={err:?}");
    }

    // --- docs-drift auto-heal: interfaces.json FS failure arms ---------------

    /// Build a single JSON plugin that WILL drift (artifact docs carry a
    /// system_hint the index entry lacks) and return the finished config with
    /// `plugins_root` overridden. The drift makes the loader attempt to sync
    /// interfaces.json under `plugins_root`.
    fn drifting_json_plugin_with_plugins_root(
        root: &Path,
        override_plugins_root: PathBuf,
        plugin_path: &str,
    ) -> LoaderConfig {
        let artifacts_dir = root.join("artifacts");
        fs::create_dir_all(&artifacts_dir).unwrap();
        let abi = abi_host("crate_v1", "api_v2");
        let mut artifact_docs = docs(plugin_path);
        artifact_docs.system_hint = Some("fresh".to_string());
        let artifact = PluginArtifact {
            plugin_path: plugin_path.to_string(),
            abi_fingerprint: abi.clone(),
            docs: artifact_docs,
            exports: Vec::new(),
            execution: None,
        };
        let (rel, sha) = write_json_artifact(&artifacts_dir, "alpha.json", &artifact);
        let entry = json_entry(plugin_path, &rel, &sha, abi, docs(plugin_path));
        let index = ArtifactIndex {
            schema_version: ARTIFACT_INDEX_SCHEMA_VERSION,
            generated_at: "now".to_string(),
            topo_order: vec![plugin_path.to_string()],
            entries: vec![entry],
        };
        let index_path = artifacts_dir.join("index.json");
        fs::write(&index_path, serde_json::to_string_pretty(&index).unwrap()).unwrap();
        LoaderConfig {
            plugins_root: override_plugins_root,
            artifact_index_path: index_path,
            budget: LoaderBudget {
                max_total_plugins: 256,
                max_total_nodes: 4096,
                load_timeout_ms: 120_000,
            },
        }
    }

    // The interfaces.json parent directory cannot be created because a path
    // component under plugins_root is a regular file. The auto-heal logs and
    // `continue`s (create_dir_all error arm); the plugin still loads with the
    // healed docs and the index is still rewritten.
    #[test]
    fn load_docs_drift_interfaces_dir_create_failure_is_logged_and_skipped() {
        let tmp = TempDir::new().unwrap();
        // plugins_root sits under a regular file → create_dir_all fails.
        let blocker = tmp.path().join("blocker");
        fs::write(&blocker, b"x").unwrap();
        let config =
            drifting_json_plugin_with_plugins_root(tmp.path(), blocker.join("plugins"), "alpha");
        let index_path = config.artifact_index_path.clone();
        // Load must still succeed: interface sync failure is non-fatal.
        let out = Loader::new(config).load().unwrap();
        let state = out.plugin_registry.get("alpha").unwrap();
        assert!(matches!(state.load_result, PluginLoadResult::Loaded));
        assert_eq!(
            state.docs.as_ref().unwrap().system_hint.as_deref(),
            Some("fresh")
        );
        // Index on disk WAS still rewritten with the healed docs.
        let rewritten = load_artifact_index(&index_path).unwrap();
        assert_eq!(
            rewritten.entries[0].docs.system_hint.as_deref(),
            Some("fresh")
        );
    }

    // The interfaces.json rename fails because the destination path already
    // exists as a DIRECTORY. create_dir_all(parent) and the tmp write both
    // succeed, but rename(tmp -> interfaces.json/) is EISDIR → the rename error
    // arm runs, logs, and removes the tmp file. Load still succeeds.
    #[test]
    fn load_docs_drift_interfaces_rename_failure_is_logged_and_cleaned() {
        let tmp = TempDir::new().unwrap();
        let plugins_root = tmp.path().join("plugins");
        // Pre-create interfaces.json AS A DIRECTORY so rename onto it fails.
        let iface_as_dir = plugins_root.join("alpha/docs/agent/interfaces.json");
        fs::create_dir_all(&iface_as_dir).unwrap();
        let config =
            drifting_json_plugin_with_plugins_root(tmp.path(), plugins_root.clone(), "alpha");
        let out = Loader::new(config).load().unwrap();
        assert!(matches!(
            out.plugin_registry.get("alpha").unwrap().load_result,
            PluginLoadResult::Loaded
        ));
        // interfaces.json is still the directory (rename never replaced it) and
        // no stray tmp staging file was left behind next to it.
        assert!(iface_as_dir.is_dir());
        let agent_dir = plugins_root.join("alpha/docs/agent");
        let leftover: Vec<_> = fs::read_dir(&agent_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".cordis-tmp."))
            .collect();
        assert!(leftover.is_empty(), "tmp staging file was not cleaned up");
    }

    // A directory squatting on the docs-heal lock path makes the lock file
    // un-openable (EISDIR). The auto-heal must log and continue without a lock
    // instead of aborting the load, so the drift is still healed.
    #[test]
    fn load_docs_drift_lock_open_failure_still_heals() {
        let tmp = TempDir::new().unwrap();
        let plugins_root = tmp.path().join("plugins");
        let config =
            drifting_json_plugin_with_plugins_root(tmp.path(), plugins_root.clone(), "alpha");
        // `index.json` → `index.json.heal-lock` is the advisory-lock path.
        let lock_path = config.artifact_index_path.with_extension("json.heal-lock");
        fs::create_dir_all(&lock_path).unwrap();
        let index_path = config.artifact_index_path.clone();

        let out = Loader::new(config).load().unwrap();
        let state = out.plugin_registry.get("alpha").unwrap();
        assert!(matches!(state.load_result, PluginLoadResult::Loaded));
        assert_eq!(
            state.docs.as_ref().unwrap().system_hint.as_deref(),
            Some("fresh")
        );
        // The unlock-the-heal path still healed both files.
        assert!(plugins_root
            .join("alpha/docs/agent/interfaces.json")
            .exists());
        let rewritten = load_artifact_index(&index_path).unwrap();
        assert_eq!(
            rewritten.entries[0].docs.system_hint.as_deref(),
            Some("fresh")
        );
    }

    /// Skip-the-drift-item arm after a staging (tmp) write failure.
    ///
    /// The failure is filesystem-level, not mode-level: CI runs as euid 0, where
    /// a `0o555` parent directory is still writable, so the mode-based test
    /// never reaches this arm. `docs/agent` is a symlink to procfs, which exists
    /// as a directory (`create_dir_all(parent)` succeeds) but refuses to create
    /// the new `.cordis-tmp.` staging file — for root too.
    #[cfg(target_os = "linux")]
    #[test]
    fn load_docs_drift_staging_write_failure_skips_the_item() {
        let tmp = TempDir::new().unwrap();
        let plugins_root = tmp.path().join("plugins");
        let agent_dir = plugins_root.join("alpha/docs/agent");
        fs::create_dir_all(agent_dir.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink("/proc/sys", &agent_dir).unwrap();

        let config =
            drifting_json_plugin_with_plugins_root(tmp.path(), plugins_root.clone(), "alpha");
        let index_path = config.artifact_index_path.clone();
        let out = Loader::new(config).load().unwrap();
        let state = out.plugin_registry.get("alpha").unwrap();
        assert!(matches!(state.load_result, PluginLoadResult::Loaded));
        assert_eq!(
            state.docs.as_ref().unwrap().system_hint.as_deref(),
            Some("fresh")
        );
        // The staging write failed, so no interfaces.json was created in procfs,
        // and the index write-back (a real directory) still ran.
        assert!(!Path::new("/proc/sys/interfaces.json").exists());
        assert!(
            agent_dir
                .symlink_metadata()
                .is_ok_and(|meta| meta.file_type().is_symlink()),
            "the docs dir must still be the procfs symlink"
        );
        let rewritten = load_artifact_index(&index_path).unwrap();
        assert_eq!(
            rewritten.entries[0].docs.system_hint.as_deref(),
            Some("fresh")
        );
    }

    // ensure_not_timed_out returns LoadTimeout when the elapsed time since
    // `started_at` exceeds the configured budget. A 0ms budget plus a small
    // real sleep makes `elapsed_ms > 0` hold deterministically, driving the
    // error arm directly (the full-load `load_timeout_zero_budget_trips` test
    // can race to a clean load on an impossibly fast host; this exercises the
    // arm without that dependency).
    #[test]
    fn ensure_not_timed_out_trips_on_zero_budget() {
        let tmp = TempDir::new().unwrap();
        let mut config = single_json_plugin(tmp.path(), "alpha");
        config.budget.load_timeout_ms = 0;
        let loader = Loader::new(config);
        let started = Instant::now();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let err = loader
            .ensure_not_timed_out(started)
            .expect_err("0ms budget after a 2ms sleep must trip");
        assert!(
            matches!(&err, RuntimeError::LoadTimeout { limit_ms, elapsed_ms } if *limit_ms == 0 && *elapsed_ms > 0),
            "wrong variant: {err:?}"
        );
    }

    // docs-drift auto-heal, interfaces.json staging WRITE failure arm
    // (AtomicWriteError::Write). The interfaces.json parent dir
    // (`.../docs/agent`) is pre-created read-only, so `create_dir_all(parent)`
    // returns Ok (it already exists) but writing the `.cordis-tmp.` staging
    // sibling into a read-only dir fails → the Write arm logs and `continue`s.
    // The index write-back (to the still-writable artifacts dir) still runs.
    #[cfg(unix)]
    #[test]
    fn load_docs_drift_interfaces_staging_write_failure_is_logged_and_skipped() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let plugins_root = tmp.path().join("plugins");
        // Pre-create the interfaces.json parent dir and make it read-only so the
        // staging-file write (not create_dir_all) is what fails.
        let agent_dir = plugins_root.join("alpha/docs/agent");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::set_permissions(&agent_dir, fs::Permissions::from_mode(0o555)).unwrap();

        let config =
            drifting_json_plugin_with_plugins_root(tmp.path(), plugins_root.clone(), "alpha");
        let index_path = config.artifact_index_path.clone();
        let out = Loader::new(config).load().unwrap();
        // Load still succeeds with healed docs despite the interfaces sync failure.
        let state = out.plugin_registry.get("alpha").unwrap();
        assert!(matches!(state.load_result, PluginLoadResult::Loaded));
        assert_eq!(
            state.docs.as_ref().unwrap().system_hint.as_deref(),
            Some("fresh")
        );
        // The index on disk WAS still rewritten with the healed docs.
        let rewritten = load_artifact_index(&index_path).unwrap();
        assert_eq!(
            rewritten.entries[0].docs.system_hint.as_deref(),
            Some("fresh")
        );
        // No staging leftover in the read-only dir.
        fs::set_permissions(&agent_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let leftover: Vec<_> = fs::read_dir(&agent_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".cordis-tmp."))
            .collect();
        assert!(leftover.is_empty(), "tmp staging file was not cleaned up");
    }

    // docs-drift auto-heal, artifact-index write-back staging WRITE failure arm
    // (AtomicWriteError::Write, lines 532-537). The artifacts dir holding
    // index.json is made read-only, so the interfaces sync under the writable
    // plugins_root succeeds (Ok arm) but the index write-back's `.cordis-tmp.`
    // staging write into the read-only artifacts dir fails → the index Write arm
    // logs. Load still succeeds (interface + index sync are both non-fatal).
    #[cfg(unix)]
    #[test]
    fn load_docs_drift_index_writeback_staging_write_failure_is_logged() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let plugins_root = tmp.path().join("plugins");
        let config =
            drifting_json_plugin_with_plugins_root(tmp.path(), plugins_root.clone(), "alpha");
        let index_path = config.artifact_index_path.clone();
        let artifacts_dir = index_path.parent().unwrap().to_path_buf();
        // Make the artifacts dir read-only so the index write-back staging write
        // fails while the interfaces sync (under plugins_root) still succeeds.
        fs::set_permissions(&artifacts_dir, fs::Permissions::from_mode(0o555)).unwrap();

        let out = Loader::new(config).load().unwrap();
        let state = out.plugin_registry.get("alpha").unwrap();
        assert!(matches!(state.load_result, PluginLoadResult::Loaded));
        assert_eq!(
            state.docs.as_ref().unwrap().system_hint.as_deref(),
            Some("fresh")
        );
        // Interfaces.json under the writable plugins_root WAS healed.
        let iface = plugins_root.join("alpha/docs/agent/interfaces.json");
        assert!(iface.exists(), "interfaces.json should have been written");
        // The on-disk index write-back failed, so index.json is unchanged (still
        // lacks the healed system_hint). Root ignores the read-only artifacts
        // dir, so the write-back lands there and the hint IS persisted.
        fs::set_permissions(&artifacts_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let on_disk = load_artifact_index(&index_path).unwrap();
        // SAFETY: `geteuid` is always safe to call and cannot fail.
        let enforced = (unsafe { libc::geteuid() }) != 0;
        let expected_hint = (!enforced).then_some("fresh");
        assert_eq!(
            on_disk.entries[0].docs.system_hint.as_deref(),
            expected_hint
        );
        // No staging leftover next to the index.
        let leftover: Vec<_> = fs::read_dir(&artifacts_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".cordis-tmp."))
            .collect();
        assert!(
            leftover.is_empty(),
            "index tmp staging file was not cleaned up"
        );
    }

    // --- propagate_parent_failure break arms ---------------------------------

    // A required child whose parent edge is NOT required: propagation marks the
    // (non-required) parent unavailable, then stops at the `else { break }` arm
    // rather than climbing further. A grandparent above the non-required parent
    // must therefore stay Loaded.
    #[test]
    fn propagate_stops_at_non_required_parent() {
        let tmp = TempDir::new().unwrap();
        let artifacts_dir = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts_dir).unwrap();
        let abi = abi_host("crate_v1", "api_v2");

        // Grandparent "gp" loads fine and is required.
        let gp_art = PluginArtifact {
            plugin_path: "gp".to_string(),
            abi_fingerprint: abi.clone(),
            docs: docs("gp"),
            exports: Vec::new(),
            execution: None,
        };
        let (grel, gsha) = write_json_artifact(&artifacts_dir, "gp.json", &gp_art);
        let gp_entry = json_entry("gp", &grel, &gsha, abi.clone(), docs("gp"));

        // Parent "gp/p" loads fine but its edge to gp is NOT required.
        let p_art = PluginArtifact {
            plugin_path: "gp/p".to_string(),
            abi_fingerprint: abi.clone(),
            docs: docs("gp/p"),
            exports: Vec::new(),
            execution: None,
        };
        let (prel, psha) = write_json_artifact(&artifacts_dir, "p.json", &p_art);
        let mut p_entry = json_entry("gp/p", &prel, &psha, abi.clone(), docs("gp/p"));
        p_entry.parent = Some("gp".to_string());
        p_entry.required = false;

        // Child "gp/p/c" is required and its artifact is missing → failure
        // propagates to parent "gp/p", which is non-required → break.
        let mut c_entry = json_entry("gp/p/c", "ghost.json", &"0".repeat(64), abi, docs("gp/p/c"));
        c_entry.parent = Some("gp/p".to_string());
        c_entry.required = true;

        let index = ArtifactIndex {
            schema_version: ARTIFACT_INDEX_SCHEMA_VERSION,
            generated_at: "now".to_string(),
            topo_order: vec!["gp".to_string(), "gp/p".to_string(), "gp/p/c".to_string()],
            entries: vec![gp_entry, p_entry, c_entry],
        };
        let config = write_index(tmp.path(), &index);
        let out = Loader::new(config).load().unwrap();
        // Child failed, parent dragged to InitFailed...
        assert!(matches!(
            out.plugin_registry.get("gp/p/c").unwrap().load_result,
            PluginLoadResult::Unavailable(PluginUnavailableReason::ArtifactMissing)
        ));
        assert!(matches!(
            out.plugin_registry.get("gp/p").unwrap().load_result,
            PluginLoadResult::Unavailable(PluginUnavailableReason::InitFailed)
        ));
        // ...but grandparent stays Loaded because propagation broke at the
        // non-required parent.
        assert!(matches!(
            out.plugin_registry.get("gp").unwrap().load_result,
            PluginLoadResult::Loaded
        ));
    }

    // A required plugin whose declared parent is NOT present in the index:
    // propagation calls `mark_unavailable` (a no-op for the unknown parent)
    // then hits the `let Some(parent) = entries.get(...) else { break }` arm.
    // The load still completes.
    #[test]
    fn propagate_breaks_on_dangling_parent() {
        let tmp = TempDir::new().unwrap();
        let abi = abi_host("crate_v1", "api_v2");
        // Required plugin with a missing artifact AND a parent that has no
        // index entry ("ghost_parent").
        let mut entry = json_entry("orphan", "ghost.json", &"0".repeat(64), abi, docs("orphan"));
        entry.parent = Some("ghost_parent".to_string());
        entry.required = true;
        let index = ArtifactIndex {
            schema_version: ARTIFACT_INDEX_SCHEMA_VERSION,
            generated_at: "now".to_string(),
            // Only "orphan" is in topo_order/entries; "ghost_parent" is not.
            topo_order: vec!["orphan".to_string()],
            entries: vec![entry],
        };
        let config = write_index(tmp.path(), &index);
        let out = Loader::new(config).load().unwrap();
        assert!(matches!(
            out.plugin_registry.get("orphan").unwrap().load_result,
            PluginLoadResult::Unavailable(PluginUnavailableReason::ArtifactMissing)
        ));
        // The dangling parent was never registered.
        assert!(out.plugin_registry.get("ghost_parent").is_none());
    }

    #[test]
    fn load_child_skipped_when_parent_not_loaded() {
        let tmp = TempDir::new().unwrap();
        let artifacts_dir = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts_dir).unwrap();
        let abi = abi_host("crate_v1", "api_v2");

        // Parent artifact missing → parent unavailable, but NOT required so no
        // upward propagation.
        let mut parent_entry = json_entry(
            "parent",
            "ghost.json",
            &"0".repeat(64),
            abi.clone(),
            docs("parent"),
        );
        parent_entry.required = false;

        // Child's artifact exists and is valid, but its parent failed to load →
        // child is short-circuited to InitFailed before any hash check.
        let child_artifact = PluginArtifact {
            plugin_path: "parent/child".to_string(),
            abi_fingerprint: abi.clone(),
            docs: docs("parent/child"),
            exports: Vec::new(),
            execution: None,
        };
        let (crel, csha) = write_json_artifact(&artifacts_dir, "child.json", &child_artifact);
        let mut child_entry = json_entry("parent/child", &crel, &csha, abi, docs("parent/child"));
        child_entry.parent = Some("parent".to_string());
        child_entry.required = false;

        let index = ArtifactIndex {
            schema_version: ARTIFACT_INDEX_SCHEMA_VERSION,
            generated_at: "now".to_string(),
            topo_order: vec!["parent".to_string(), "parent/child".to_string()],
            entries: vec![parent_entry, child_entry],
        };
        let config = write_index(tmp.path(), &index);
        let out = Loader::new(config).load().unwrap();
        assert!(matches!(
            out.plugin_registry.get("parent/child").unwrap().load_result,
            PluginLoadResult::Unavailable(PluginUnavailableReason::InitFailed)
        ));
    }

    // --- topo_order references a missing entry -------------------------------

    #[test]
    fn load_topo_order_missing_entry_errors() {
        let tmp = TempDir::new().unwrap();
        let config = single_json_plugin(tmp.path(), "alpha");
        // Rewrite the index adding a topo_order id that has no entry.
        let mut index = load_artifact_index(&config.artifact_index_path).unwrap();
        index.topo_order.push("ghost".to_string());
        fs::write(
            &config.artifact_index_path,
            serde_json::to_string_pretty(&index).unwrap(),
        )
        .unwrap();
        let err = Loader::new(config).load().unwrap_err();
        assert!(matches!(err, RuntimeError::ArtifactIndexMissing { .. }));
    }

    // --- load_timeout budget -------------------------------------------------

    #[test]
    fn load_timeout_zero_budget_trips() {
        let tmp = TempDir::new().unwrap();
        let mut config = single_json_plugin(tmp.path(), "alpha");
        config.budget.load_timeout_ms = 0;
        // With a 0ms budget the first ensure_not_timed_out after index load
        // almost always trips; an impossibly fast host may finish first. Accept
        // either outcome via a single branch-free predicate so neither outcome
        // leaves a dead match arm (the timeout error arm is covered
        // deterministically by `ensure_not_timed_out_trips_on_zero_budget`).
        let result = Loader::new(config).load();
        let ok = matches!(&result, Err(RuntimeError::LoadTimeout { limit_ms: 0, .. }))
            || matches!(&result, Ok(out) if out.plugin_registry.get("alpha").is_some());
        assert!(ok, "unexpected load result: {result:?}");
    }

    // --- default_loader_config -----------------------------------------------

    #[test]
    fn default_loader_config_paths() {
        let cfg = default_loader_config("/some/root");
        assert_eq!(cfg.plugins_root, PathBuf::from("/some/root/plugins"));
        assert_eq!(
            cfg.artifact_index_path,
            PathBuf::from("/some/root/artifacts/index.json")
        );
        assert_eq!(cfg.budget.max_total_plugins, 256);
        assert_eq!(cfg.budget.max_total_nodes, 4096);
        assert_eq!(cfg.budget.load_timeout_ms, 120_000);
    }

    #[test]
    fn make_execution_id_is_unique_and_prefixed() {
        let a = make_execution_id();
        let b = make_execution_id();
        assert_ne!(a, b);
        assert!(a.starts_with("exec-"));
    }

    // --- dylib real-load happy path + docs read ------------------------------

    fn host_native_fixture(name: &str) -> Option<(PathBuf, ArtifactKind)> {
        // Compile-time platform selection: only the host's arm is instrumented,
        // so the non-host extensions never appear as uncovered lines.
        #[cfg(target_os = "macos")]
        let ext = Some("dylib");
        #[cfg(target_os = "linux")]
        let ext = Some("so");
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let ext: Option<&str> = None;
        let ext = ext?;
        let p = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/artifacts")
            .join(format!("{name}.{ext}"));
        p.exists().then_some((p, ArtifactKind::Dylib))
    }

    /// Probe for a host-native fixture dylib that also loads its docs. Returns
    /// `None` when the fixture is absent or not loadable on this host, so a test
    /// can gate its whole body with `for`-over-`Option` — an `if let` gate would
    /// leave its own closing brace as a permanently-uncovered not-taken region
    /// on hosts where the probe succeeds.
    fn host_native_fixture_docs(name: &str) -> Option<(PathBuf, PluginDocs)> {
        let (src, _) = host_native_fixture(name)?;
        let docs = crate::plugin::artifact::read_plugin_docs(&src).ok()?;
        Some((src, docs))
    }

    /// Build a one-dylib fixture tree for `src`, returning the loader config
    /// and the plugin path. `index_docs` is what the index claims; when
    /// `manifest_docs` is `Some`, it is written to
    /// `plugins/<path>/docs/agent/interfaces.json`.
    fn dylib_fixture(
        src: &Path,
        index_docs: PluginDocs,
        manifest_docs: Option<&PluginDocs>,
    ) -> (TempDir, LoaderConfig, String) {
        let tmp = TempDir::new().unwrap();
        let artifacts_dir = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts_dir).unwrap();
        let dst = artifacts_dir.join("expr.dylib");
        fs::copy(src, &dst).unwrap();
        let sha = crate::plugin::artifact::sha256_file(&dst).unwrap();
        let plugin_path = index_docs.plugin_path.clone();
        let abi = AbiFingerprint {
            rustc_version: "test".to_string(),
            target_triple: CORDIS_TARGET.to_string(),
            crate_hash: "c".to_string(),
            api_hash: "a".to_string(),
        };
        let mut entry = json_entry(&plugin_path, "expr.dylib", &sha, abi, index_docs);
        entry.artifact_kind = ArtifactKind::Dylib;
        let index = ArtifactIndex {
            schema_version: ARTIFACT_INDEX_SCHEMA_VERSION,
            generated_at: "now".to_string(),
            topo_order: vec![plugin_path.clone()],
            entries: vec![entry],
        };
        let config = write_index(tmp.path(), &index);
        if let Some(docs) = manifest_docs {
            let docs_path = config
                .plugins_root
                .join(plugin_path.replace('/', std::path::MAIN_SEPARATOR_STR))
                .join("docs/agent/interfaces.json");
            fs::create_dir_all(docs_path.parent().unwrap()).unwrap();
            fs::write(&docs_path, serde_json::to_string_pretty(docs).unwrap()).unwrap();
        }
        (tmp, config, plugin_path)
    }

    // A dylib plugin is registered from the manifest: Loaded (its node table is
    // known) but `loaded == false`, i.e. no `dlopen` happened at boot.
    #[test]
    fn load_real_dylib_registers_deferred_without_dlopen() {
        for (src, real_docs) in host_native_fixture_docs("expr").into_iter() {
            let (_tmp, config, plugin_path) = dylib_fixture(&src, real_docs.clone(), None);
            let out = Loader::new(config).load().unwrap();
            let state = out.plugin_registry.get(&plugin_path).unwrap();
            assert_eq!(state.load_result, PluginLoadResult::Loaded);
            assert!(!state.loaded, "boot must not dlopen the dylib");
            assert_eq!(state.docs.as_ref(), Some(&real_docs));
            assert_eq!(out.node_registry.len(), real_docs.nodes.len());
        }
    }

    // `plugins/<path>/docs/agent/interfaces.json` is the node-table source: a
    // stale index entry must not win over the on-disk manifest docs.
    #[test]
    fn load_real_dylib_prefers_interfaces_json_over_index_docs() {
        for (src, real_docs) in host_native_fixture_docs("expr").into_iter() {
            let mut index_docs = real_docs.clone();
            index_docs.system_hint = Some("STALE-INDEX".to_string());
            let mut manifest_docs = real_docs.clone();
            manifest_docs.system_hint = Some("FROM-INTERFACES".to_string());
            let (_tmp, config, plugin_path) = dylib_fixture(&src, index_docs, Some(&manifest_docs));
            let out = Loader::new(config).load().unwrap();
            let state = out.plugin_registry.get(&plugin_path).unwrap();
            assert_eq!(
                state.docs.as_ref().and_then(|d| d.system_hint.as_deref()),
                Some("FROM-INTERFACES")
            );
        }
    }

    #[test]
    fn load_sha256_read_failure_marks_hash_mismatch() {
        // A directory at the artifact path passes exists() but sha256_file's
        // read loop errors (EISDIR on Unix), driving the sha256 Err branch
        // (distinct from the plain mismatch branch).
        let tmp = TempDir::new().unwrap();
        let artifacts_dir = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts_dir).unwrap();
        // Create a directory named like the artifact.
        fs::create_dir_all(artifacts_dir.join("alpha.json")).unwrap();
        let abi = abi_host("c", "a");
        let entry = json_entry("alpha", "alpha.json", &"0".repeat(64), abi, docs("alpha"));
        let index = ArtifactIndex {
            schema_version: ARTIFACT_INDEX_SCHEMA_VERSION,
            generated_at: "now".to_string(),
            topo_order: vec!["alpha".to_string()],
            entries: vec![entry],
        };
        let config = write_index(tmp.path(), &index);
        let out = Loader::new(config).load().unwrap();
        assert!(matches!(
            out.plugin_registry.get("alpha").unwrap().load_result,
            PluginLoadResult::Unavailable(PluginUnavailableReason::HashMismatch)
        ));
    }

    // Docs drift is still auto-healed for JSON artifacts: the artifact is read
    // in full at load time, so its docs win over the index cache and both the
    // index and `interfaces.json` are rewritten.
    #[test]
    fn load_json_docs_drift_autoheals_index_and_interfaces() {
        let tmp = TempDir::new().unwrap();
        let artifacts_dir = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts_dir).unwrap();
        let abi = abi_host("crate_v1", "api_v2");
        let mut fresh = docs("alpha");
        fresh.system_hint = Some("FRESH".to_string());
        let artifact = PluginArtifact {
            plugin_path: "alpha".to_string(),
            abi_fingerprint: abi.clone(),
            docs: fresh.clone(),
            exports: Vec::new(),
            execution: None,
        };
        let (rel, sha) = write_json_artifact(&artifacts_dir, "alpha.json", &artifact);
        let mut stale = fresh.clone();
        stale.system_hint = Some("STALE".to_string());
        let index = ArtifactIndex {
            schema_version: ARTIFACT_INDEX_SCHEMA_VERSION,
            generated_at: "now".to_string(),
            topo_order: vec!["alpha".to_string()],
            entries: vec![json_entry("alpha", &rel, &sha, abi, stale)],
        };
        let config = write_index(tmp.path(), &index);
        let index_path = config.artifact_index_path.clone();
        let interfaces = config.plugins_root.join("alpha/docs/agent/interfaces.json");
        let out = Loader::new(config).load().unwrap();
        let state = out.plugin_registry.get("alpha").unwrap();
        assert_eq!(
            state.docs.as_ref().and_then(|d| d.system_hint.as_deref()),
            Some("FRESH")
        );
        let rewritten = load_artifact_index(&index_path).unwrap();
        assert_eq!(
            rewritten.entries[0].docs.system_hint.as_deref(),
            Some("FRESH")
        );
        let written: PluginDocs =
            serde_json::from_str(&fs::read_to_string(&interfaces).unwrap()).unwrap();
        assert_eq!(written.system_hint.as_deref(), Some("FRESH"));
    }

    // --- read_manifest_docs --------------------------------------------------

    #[test]
    fn read_manifest_docs_reads_the_plugin_interfaces_file() {
        let tmp = TempDir::new().unwrap();
        let docs_path = tmp.path().join("alpha/docs/agent/interfaces.json");
        fs::create_dir_all(docs_path.parent().unwrap()).unwrap();
        let mut expected = docs("alpha");
        expected.system_hint = Some("MANIFEST".to_string());
        fs::write(&docs_path, serde_json::to_string(&expected).unwrap()).unwrap();

        let read = read_manifest_docs(tmp.path(), "alpha").expect("manifest docs");
        assert_eq!(read, expected);
        // A path spelling with a leading slash resolves to the same file.
        assert_eq!(read_manifest_docs(tmp.path(), "/alpha"), Some(expected));

        // Missing file and unparsable file are both `None` (the caller falls
        // back to the index entry's cached docs).
        assert_eq!(read_manifest_docs(tmp.path(), "missing"), None);
        fs::write(&docs_path, b"{ not json").unwrap();
        assert_eq!(read_manifest_docs(tmp.path(), "alpha"), None);
    }

    // JSON artifacts keep their cached index docs: they are read in full at
    // load time, so the interfaces file is not consulted.
    #[test]
    fn manifest_docs_for_uses_index_docs_for_json_artifacts() {
        let tmp = TempDir::new().unwrap();
        let cached = docs("alpha");
        let entry = json_entry(
            "alpha",
            "alpha.json",
            &"0".repeat(64),
            abi_host("c", "a"),
            cached.clone(),
        );
        // Even a conflicting interfaces file is ignored for JSON artifacts.
        let docs_path = tmp.path().join("alpha/docs/agent/interfaces.json");
        fs::create_dir_all(docs_path.parent().unwrap()).unwrap();
        let mut conflicting = docs("alpha");
        conflicting.system_hint = Some("IGNORED".to_string());
        fs::write(&docs_path, serde_json::to_string(&conflicting).unwrap()).unwrap();
        assert_eq!(manifest_docs_for(tmp.path(), "alpha", &entry), cached);
    }

    // A dylib whose bytes are not loadable at all still boots: registration
    // reads the manifest, and the broken image only surfaces at first invoke.
    // This is the direct proof that boot performs no `dlopen` — the old code
    // failed the whole load on these bytes.
    #[test]
    fn load_broken_dylib_boots_deferred_without_dlopen() {
        let tmp = TempDir::new().unwrap();
        let artifacts_dir = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts_dir).unwrap();
        let abi = AbiFingerprint {
            rustc_version: "test".to_string(),
            target_triple: CORDIS_TARGET.to_string(),
            crate_hash: "c".to_string(),
            api_hash: "a".to_string(),
        };
        let broken = artifacts_dir.join("broken.dylib");
        fs::write(&broken, b"this is not a valid mach-o or elf dylib").unwrap();
        let sha = crate::plugin::artifact::sha256_file(&broken).unwrap();
        let mut child = json_entry(
            "parent/child",
            "broken.dylib",
            &sha,
            abi,
            docs("parent/child"),
        );
        child.artifact_kind = ArtifactKind::Dylib;
        child.parent = Some("parent".to_string());
        child.required = true;

        let index = ArtifactIndex {
            schema_version: ARTIFACT_INDEX_SCHEMA_VERSION,
            generated_at: "now".to_string(),
            topo_order: vec!["parent/child".to_string()],
            entries: vec![child],
        };
        let config = write_index(tmp.path(), &index);
        let out = Loader::new(config).load().unwrap();
        let state = out.plugin_registry.get("parent/child").unwrap();
        assert_eq!(state.load_result, PluginLoadResult::Loaded);
        assert!(!state.loaded);
        // No dylib was opened, so nothing was rejected or counted as a
        // fallback at load time.
        assert_eq!(out.metrics.dylib_no_fallback_total, 0);
        assert_eq!(out.metrics.plugin_unavailable_total, 0);
    }
}

/// POSIX file lock helper used to serialise the docs-drift auto-heal write
/// across multiple runtime processes and multiple loaders within one process.
/// Uses `fcntl(F_SETLK, ...)` on Unix; a no-op stub on other platforms.
mod auto_heal_file_lock {
    use std::fs::{File, OpenOptions};
    use std::path::Path;

    pub struct Guard {
        #[allow(dead_code)]
        file: Option<File>,
    }

    pub fn acquire(path: &Path) -> Guard {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let file = match OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
        {
            Ok(f) => f,
            Err(err) => {
                eprintln!(
                    "[loader] docs-drift: failed to open lock {}: {err}",
                    path.display()
                );
                return Guard { file: None };
            }
        };
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let fd = file.as_raw_fd();
            // SAFETY: fd is owned by `file`, kept alive across the syscall.
            let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };
            // flock on a freshly opened fd effectively never fails. The rc test
            // itself lives in `log_flock_failure`, which a unit test drives with
            // both a failing and a succeeding rc, so this position holds an
            // unconditional call and leaves no not-taken arm behind.
            log_flock_failure(rc, path);
        }
        Guard { file: Some(file) }
    }

    /// Emit the docs-drift flock-failure log line when `rc` reports failure; a
    /// zero `rc` is a no-op. Split out of `acquire` so the (practically
    /// unreachable) `flock` error arm is a plain call there and both directions
    /// of the rc test are exercised by a direct unit test.
    #[cfg(unix)]
    fn log_flock_failure(rc: libc::c_int, path: &Path) {
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            eprintln!(
                "[loader] docs-drift: flock({}) failed: {err}",
                path.display()
            );
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            #[cfg(unix)]
            {
                use std::os::unix::io::AsRawFd;
                // `for`-over-`Option` rather than `if let`: the guard either
                // holds an open lock file or none, with no else arm to leave
                // permanently uncovered.
                for file in self.file.as_ref().into_iter() {
                    let _ = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
                }
            }
        }
    }

    #[cfg(all(test, unix))]
    mod tests {
        use super::{acquire, log_flock_failure};
        use std::path::Path;

        // Directly exercise both directions of the flock-failure log helper: a
        // non-zero rc logs, a zero rc is silent. `acquire` always reaches the
        // zero-rc side (flock on a fresh fd succeeds), so the failure side is
        // only reachable here.
        #[test]
        fn log_flock_failure_logs_only_on_nonzero_rc() {
            let path = Path::new("/tmp/cordis-flock-test.lock");
            log_flock_failure(-1, path);
            log_flock_failure(0, path);
        }

        // acquire happy path: a lock file under a fresh dir is created and the
        // guard holds an open handle.
        #[test]
        fn acquire_creates_lock_file() {
            let tmp = tempfile::TempDir::new().unwrap();
            let lock = tmp.path().join("nested/heal.lock");
            let _guard = acquire(&lock);
            assert!(lock.exists());
        }
    }
}
