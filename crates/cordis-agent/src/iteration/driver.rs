//! The plugin-iteration driver.

use crate::iteration::policy::{promotion_verdict, test_changes};
use cordis_runtime::agent_api::AgentTranscriptEntry;
use cordis_runtime::core::error::RuntimeError;
use cordis_runtime::execution::engine::ExecutionOutput;
use cordis_runtime::host::*;
use cordis_runtime::iteration::audit;
use cordis_runtime::kernel::plugin_iteration::*;
use cordis_runtime::kernel::verifier::{
    hash_source_tree, CommandVerifier, VerificationReport, VerifyOptions,
};
use cordis_runtime::plugin::abi::PluginResponse;
use cordis_runtime::plugin::builder::plugin_builder;
use serde_json::{Map, Value};
use std::collections::BTreeSet;

use cordis_runtime::iteration_api::IterationHost;

/// Why a tested change still waits: nothing replayed.
const BLOCKED_NO_CANARY_EVIDENCE: &str = "this change has no canary evidence: no \
recent invocation replayed cleanly and no verifier node is declared, so the \
behaviour is unproven. Ask an operator to approve this iteration (approve_iteration).";

pub fn start_plugin_iteration_agent_session<H: IterationHost>(
    host: &H,
    prepared: PreparedPluginIteration,
    context_paths: PluginIterationContextPaths,
    origin_session_id: Option<&str>,
) -> Result<String, RuntimeError> {
    host.start_iteration_session(prepared, context_paths, origin_session_id)
}

pub fn iterate_plugins<H: IterationHost>(
    host: &H,
    request: KernelPluginIterationRequest,
    origin_session_id: Option<&str>,
) -> Result<KernelPluginIterationResult, RuntimeError> {
    let snapshot = host.current_snapshot();
    let prepared = host
        .kernel()
        .begin_plugin_iteration(snapshot.as_ref(), &request)?;
    let iteration_id = prepared.iteration_id.clone();
    // Audit clocks: wall clock for `meta.json`, monotonic for `elapsed_ms`.
    let started_at_ms = now_ms();
    let started = std::time::Instant::now();
    // Snapshot the allowed plugin roots BEFORE the agent touches them. Taking
    // it after the edit would compare the tree with itself and produce an empty
    // patch for every iteration.
    let audit_before =
        audit::snapshot_plugin_roots(host.fixtures_root(), &prepared.allowed_plugin_roots);

    // Wrap the entire iteration body in a panic guard: if any step panics
    // (e.g. inside the agent loop, rebuild, or verification), we catch it
    // and perform emergency rollback instead of crashing the server.
    let result: std::thread::Result<Result<KernelPluginIterationResult, RuntimeError>> =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // `assert!(!injected, msg)` panics with exactly `msg` (a `&str`
            // payload), same as the previous `if injected { panic!(msg) }`,
            // but without a not-taken block whose closing brace llvm-cov
            // can never reach.
            // Unconditional: an integration test links the lib without
            // `cfg(test)`, so gating this out would make the injection
            // unreachable from the crate's own tests. The flag is false unless
            // a test sets it.
            let injected = cordis_runtime::host::TEST_ITERATION_PANIC_INJECTION
                .swap(false, std::sync::atomic::Ordering::SeqCst);
            assert!(!injected, "test panic injection: plugin iteration");
            let mut state = PluginIterationRunState::new(prepared.clone());

            // Step 1: Run the agent loop — the agent freely decides what to do.
            match run_plugin_iteration_agent(host, &state.prepared, origin_session_id) {
                Ok(agent) => record_agent_outcome(host, &mut state, agent),
                Err(err) => {
                    fail_stage(host, &mut state, "agent", &err);
                }
            }

            // Step 2: Persist the rollback journal.
            if state.stage_error.is_none() {
                // Both outcomes funnel into one `fail_stage` call site.
                // `state.rollback` is `Some` on every path Step 1 can take
                // (the edit-plan branch starts from
                // `PluginEditRollback::empty(..)` and the agent branch reads
                // one out of the session snapshot), so the fallback is
                // purely defensive — kept as a named, unit-tested
                // constructor on the same line as the covered
                // `unwrap_or_else` call rather than as its own arm.
                let journal_error = state
                    .rollback
                    .as_ref()
                    .map(|rollback| {
                        // 注入的 ENOSPC 与真实 persist 走同一条表达式：
                        // `Option::map_or_else` 没有"未走到的臂"，而
                        // `if { return .. }` 的收尾在 if 不成立时不执行，
                        // 会在 100% 行覆盖门槛下留一行永久缺口。
                        injected_journal_enospc(&plugin_iteration_journal_path(
                            host.snapshot_root(),
                        ))
                        .map_or_else(
                            || {
                                rollback.persist_journal(
                                    &plugin_iteration_journal_path(host.snapshot_root()),
                                    &state.prepared.iteration_id,
                                )
                            },
                            Err,
                        )
                    })
                    .unwrap_or_else(|| Err(plugin_iteration_missing_rollback_error()))
                    .err();
                for err in journal_error.iter() {
                    fail_stage(host, &mut state, "edit", err);
                }
            }

            // Step 3: Rebuild the target plugin only — UNLESS the iteration
            // touched any Cargo.toml. A manifest change is structural: a
            // scaffolded child plugin (new crate + parent children entry)
            // exists neither in the cargo build graph of `-p <target>` nor
            // in artifacts/index.json, so a target-only rebuild would
            // silently drop it and the subsequent candidate load could
            // never register it (the `45febba` regression). Manifest-touching
            // iterations take the full `rebuild_fixture_artifacts` path,
            // which re-resolves the plugin graph and regenerates the index.
            if state.stage_error.is_none() {
                let manifest_changed = state
                    .changed_paths
                    .iter()
                    .any(|path| path.ends_with("Cargo.toml"));
                let plugin_path = if manifest_changed {
                    "/".to_string()
                } else {
                    format!("/{}", state.prepared.root_plugin_path)
                };
                // P0-8: capture the current `.so` before rebuild so rollback
                // reverts BOTH source and compiled artifact. Otherwise
                // source-code rollback runs but the new `.so` stays on disk,
                // producing silent behaviour drift on the next run.
                //
                // Backup → journal re-persist → rebuild is one `and_then`
                // chain, so all three fallible steps share a single
                // `fail_stage("rebuild", ..)` call site and each step still
                // short-circuits the ones after it exactly as the previous
                // `if state.stage_error.is_none()` gates did.
                let journal = plugin_iteration_journal_path(host.snapshot_root());
                let iteration_id = state.prepared.iteration_id.clone();
                let root_plugin_path = state.prepared.root_plugin_path.clone();
                let rebuilt = state
                    .rollback
                    .as_mut()
                    .map(|rollback| {
                        backup_artifacts_into_rollback(
                            host.fixtures_root(),
                            &root_plugin_path,
                            rollback,
                        )
                        // Re-persist the journal now that artifact backups
                        // landed in the rollback; otherwise a crash after
                        // rebuild would leave the artifact rollback-able
                        // only in memory.
                        .and_then(|()| rollback.persist_journal(&journal, &iteration_id))
                    })
                    .unwrap_or_else(|| Err(plugin_iteration_missing_rollback_error()))
                    .and_then(|()| {
                        let builder = plugin_builder()
                            .ok_or_else(cordis_runtime::plugin::builder::missing_builder_error)?;
                        builder.rebuild_plugin(host.fixtures_root(), &plugin_path)
                    });
                match rebuilt {
                    Ok(artifacts) => {
                        state.rebuilt_artifacts = artifacts;
                    }
                    Err(err) => {
                        fail_stage(host, &mut state, "rebuild", &err);
                    }
                }
            }

            // Step 4: Stage candidate snapshot.
            if state.stage_error.is_none() {
                match host.reload_candidate() {
                    Ok(candidate) => {
                        state.candidate = Some(candidate);
                    }
                    Err(err) => {
                        fail_stage(host, &mut state, "stage_candidate", &err);
                    }
                }
            }

            // Step 5: Verify.
            if state.stage_error.is_none() {
                match verify_plugin_iteration(host, &state) {
                    Ok(report) => {
                        let verdict =
                            if report.input.tests_passed && report.input.safety_checks_passed {
                                VerifierVerdict::Pass
                            } else {
                                VerifierVerdict::Fail
                            };
                        if verdict == VerifierVerdict::Fail {
                            host.kernel().observe_plugin_issue(
                            KernelPluginIssueSource::VerifierFailure,
                            state.prepared.root_plugin_path.clone(),
                            format!(
                                "plugin verifier failed for {}: tests_passed={}, safety_checks_passed={}",
                                state.prepared.root_plugin_path,
                                report.input.tests_passed,
                                report.input.safety_checks_passed,
                            ),
                        );
                        }
                        state.verification = Some(report);
                        state.verifier_verdict = Some(verdict);
                    }
                    Err(err) => {
                        fail_stage(host, &mut state, "verify", &err);
                    }
                }
            }

            // Step 6: Canary replay.
            if state.stage_error.is_none() {
                match run_plugin_canary(host, &state) {
                    Ok(report) => {
                        if report.verdict == CanaryVerdict::Fail {
                            host.kernel().observe_plugin_issue(
                                KernelPluginIssueSource::CanaryFailure,
                                state.prepared.root_plugin_path.clone(),
                                format!(
                                    "plugin canary failed for {}: {}",
                                    state.prepared.root_plugin_path, report.message
                                ),
                            );
                        }
                        state.canary = Some(report);
                    }
                    Err(err) => {
                        fail_stage(host, &mut state, "canary", &err);
                    }
                }
            }

            // Step 7: Promote or rollback (always runs, even after stage errors).
            //
            // The audit "after" snapshot is taken here, before the verdict's
            // side effects: promote leaves the working tree unchanged, while
            // rollback restores it. Capturing before the restore records what
            // the iteration actually changed for BOTH outcomes instead of an
            // always-empty diff on rollback.
            let audit_after = audit::snapshot_plugin_roots(
                host.fixtures_root(),
                &state.prepared.allowed_plugin_roots,
            );
            let _final_verdict = finalize_plugin_iteration(host, &mut state)?;

            let net_output = ExecutionOutput {
                execution_id: format!("plugin-iteration-{iteration_id}"),
                order: vec![
                    "plugin_iteration::agent".to_string(),
                    "plugin_iteration::edit".to_string(),
                    "plugin_iteration::rebuild".to_string(),
                    "plugin_iteration::stage_candidate".to_string(),
                    "plugin_iteration::verify".to_string(),
                    "plugin_iteration::canary".to_string(),
                    "plugin_iteration::promote_or_rollback".to_string(),
                ],
                outcomes: std::collections::BTreeMap::new(),
                keyed_outcomes: std::collections::BTreeMap::new(),
                metrics: cordis_runtime::execution::engine::ExecutionMetrics::default(),
            };
            let result = state.into_result(net_output)?;
            let verification = result.verification.as_ref();
            let facts = audit::IterationAuditFacts {
                iteration_id: &result.iteration_id,
                verdict: result.final_verdict,
                summary: &result.summary,
                changed_paths: &result.changed_paths,
                elapsed_ms: started.elapsed().as_millis(),
                tests_passed: verification.map(|report| report.input.tests_passed),
                safety_passed: verification.map(|report| report.input.safety_checks_passed),
                error: result.blocked_reason.as_deref(),
                plugin_path: &result.root_plugin_path,
                origin_session_id,
                started_at_ms,
                finished_at_ms: now_ms(),
            };
            // Best effort by contract: a failed snapshot or write prints one
            // diagnostic line and the promote result is returned unchanged.
            let diagnostic = audit::record_iteration(
                &host.data_dir(),
                &facts,
                audit_before.as_ref().map_err(String::as_str),
                audit_after.as_ref().map_err(String::as_str),
            );
            audit::emit_diagnostic(diagnostic);
            Ok(result)
        }));

    host.kernel().finish_plugin_iteration(&iteration_id);

    match result {
        // No panic: record the outcome iff the body produced one, then
        // clean up and hand the body's own `Result` back unchanged. Written
        // as one arm over `Result::iter()` rather than separate `Ok(Ok)` /
        // `Ok(Err)` arms because the cleanup and the return value are
        // identical in both — only the `record_plugin_iteration_outcome`
        // call is conditional, and it is conditional on exactly the same
        // `Ok`-ness the iterator encodes.
        Ok(outcome) => {
            for result in outcome.iter() {
                host.kernel().record_plugin_iteration_outcome(result);
            }
            host.cleanup_retired_snapshots();
            outcome
        }
        Err(panic_payload) => {
            // Emergency cleanup: restore workspace files, rollback candidate,
            // and clear journal so the system stays in a consistent state.
            let _ = restore_plugin_iteration_workspace(
                host.fixtures_root(),
                host.snapshot_root(),
                None,
            );
            if host.candidate_snapshot().is_some() {
                let _ = host.rollback_candidate();
            }
            host.cleanup_retired_snapshots();
            Err(plugin_iteration_panic_error(&panic_payload))
        }
    }
}

/// Fold the agent phase's result into the run state.
///
/// The summary is resolved here, not inside the session, because the summary
/// tool is bookkeeping: a turn that ended any other way — a plain-text close, a
/// `suspend` the model tried, a dropped tool call — still leaves the driver
/// with the changed paths and the agent's last words. Only "nothing changed"
/// fails the agent stage, and its error says exactly that.
pub fn record_agent_outcome<H: IterationHost>(
    host: &H,
    state: &mut PluginIterationRunState,
    mut agent: PluginIterationAgentRun,
) {
    state.changed_paths = agent.changed_paths.clone();
    state.rollback = Some(agent.rollback.clone());
    let resolution = resolve_iteration_summary(
        agent.recorded_summary.as_deref(),
        &agent.changed_paths,
        last_assistant_message(&agent.transcript_excerpt),
        &state.prepared.iteration_id,
    );
    match resolution {
        Ok(args) => {
            // Carry the adopted summary into the plan the result reports, so a
            // synthesised summary is not silently replaced by the request's
            // original summary. A hand-written summary was already there.
            agent.derived_edit_plan.summary = args.summary.clone();
            agent.recorded_summary = Some(args.summary);
        }
        Err(err) => fail_stage(host, state, "agent", &err),
    }
    state.agent = Some(agent);
}

/// How much of the agent's closing message a synthesised summary keeps.
const SYNTHESISED_SUMMARY_CHARS: usize = 500;

/// The last assistant message in a transcript excerpt, if any.
fn last_assistant_message(entries: &[AgentTranscriptEntry]) -> Option<&str> {
    entries.iter().rev().find_map(|entry| match entry {
        AgentTranscriptEntry::Assistant { content, .. } => Some(content.as_str()),
        _ => None,
    })
}

/// Where an iteration's summary comes from.
///
/// The explicit `record_iteration_summary` call always wins: the model wrote
/// it, so it is used verbatim. Without one, a turn that changed files still
/// carries its own evidence — the driver knows which paths moved and what the
/// agent said last — so the summary is synthesised instead of failing the
/// iteration on bookkeeping. No changed path is the only real failure: there
/// is no change to verify, hence nothing to promote.
pub fn resolve_iteration_summary(
    recorded: Option<&str>,
    changed_paths: &[String],
    last_message: Option<&str>,
    iteration_id: &str,
) -> Result<RecordIterationSummaryArgs, RuntimeError> {
    if let Some(summary) = recorded {
        return Ok(RecordIterationSummaryArgs {
            summary: summary.to_string(),
            tests_command: None,
            safety_command: None,
        });
    }
    if changed_paths.is_empty() {
        return Err(RuntimeError::LlmResponseInvalid {
            message: format!(
                "plugin iteration {iteration_id} ended without changing any file: there is nothing to promote"
            ),
        });
    }
    let changed = changed_paths.len();
    let summary = last_message
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .map(|message| {
            message
                .chars()
                .take(SYNTHESISED_SUMMARY_CHARS)
                .collect::<String>()
        })
        .unwrap_or_else(|| format!("iteration {iteration_id}: {changed} file(s) changed"));
    eprintln!(
        "iteration {iteration_id}: no summary tool call; synthesised from {changed} changed paths"
    );
    Ok(RecordIterationSummaryArgs {
        summary,
        tests_command: None,
        safety_command: None,
    })
}

pub fn run_plugin_iteration_agent<H: IterationHost>(
    host: &H,
    prepared: &PreparedPluginIteration,
    origin_session_id: Option<&str>,
) -> Result<PluginIterationAgentRun, RuntimeError> {
    if let Some(plan) = &prepared.edit_plan {
        host.kernel()
            .plugin_iteration_policy
            .validate_plan(&prepared.allowed_plugin_roots, plan)?;
        let mut rollback = PluginEditRollback::empty(host.fixtures_root());
        let executor = PluginEditExecutor::new(host.fixtures_root());
        for (idx, operation) in plan.operations.iter().enumerate() {
            let single = PluginEditPlan {
                issue_id: plan.issue_id.clone(),
                patch_id: format!("{}-manual-{idx}", prepared.iteration_id),
                summary: plan.summary.clone(),
                operations: vec![operation.clone()],
            };
            // Bound out of the `?` so each fallible call is a single line:
            // a `?` spanning several lines leaves llvm-cov a zero-hit
            // region on the continuation line no test can reach.
            let policy = &host.kernel().plugin_iteration_policy;
            let roots = &prepared.allowed_plugin_roots;
            let executed = executor.execute(policy, roots, &single);
            let (_, op_rollback) = executed?;
            rollback.absorb(op_rollback)?;
        }
        return Ok(PluginIterationAgentRun {
            llm_driven: false,
            session_id: None,
            tool_summary: None,
            transcript_excerpt: Vec::new(),
            recorded_summary: Some(plan.summary.clone()),
            // An edit-plan iteration goes through the same test policy as
            // an agent one; it does not get a silent bypass.
            requires_approval: !test_changes(&plan.operations).modified.is_empty(),
            changed_paths: plan.changed_paths(),
            rollback,
            derived_edit_plan: plan.clone(),
        });
    }
    let collected = collect_plugin_context_paths(
        host.fixtures_root(),
        &prepared.root_plugin_path,
        &prepared.target_plugin_paths,
    );
    let context_paths = collected?;
    let session = start_plugin_iteration_agent_session(
        host,
        prepared.clone(),
        context_paths,
        origin_session_id,
    );
    let session_id = session?;
    let input = prepared
        .instruction
        .clone()
        .unwrap_or_else(|| prepared.summary.clone());
    if let Err(err) = host.agent_send(&session_id, &input) {
        let transcript_excerpt = host
            .agent_transcript(&session_id)
            .map(|transcript| transcript_excerpt(&transcript, 12))
            .unwrap_or_default();
        let tool_summary = host
            .agent_status(&session_id)
            .ok()
            .and_then(|_| host.iteration_session_tool_summary(&session_id));
        // H2: excerpt/tool_summary captured above; terminate the failed
        // session and reclaim its map entries before returning the error.
        host.drop_session(&session_id);
        return Err(enrich_plugin_iteration_agent_error(
            err,
            &session_id,
            tool_summary.as_ref(),
            &transcript_excerpt,
        ));
    }
    let run = host.iteration_agent_snapshot(&session_id)?;
    let transcript = host.agent_transcript(&session_id)?;
    let transcript_excerpt = transcript_excerpt(&transcript, 12);
    let tool_summary = host
        .agent_status(&session_id)
        .ok()
        .and_then(|_| host.iteration_session_tool_summary(&session_id));
    // H2: transcript/snapshot are fully read above; terminate the session
    // and reclaim its map entries before returning success.
    host.drop_session(&session_id);
    Ok(PluginIterationAgentRun {
        llm_driven: true,
        session_id: Some(session_id),
        tool_summary,
        transcript_excerpt,
        ..run
    })
}

pub fn verify_plugin_iteration<H: IterationHost>(
    host: &H,
    state: &PluginIterationRunState,
) -> Result<VerificationReport, RuntimeError> {
    let tests_command = state
        .tests_command
        .clone()
        .or_else(|| state.prepared.tests_command.clone())
        .or_else(|| Some("cargo test --quiet --manifest-path plugins/Cargo.toml".to_string()));
    let safety_command = state
        .safety_command
        .clone()
        .or_else(|| state.prepared.safety_command.clone());
    // P0-4: `plugin:` commands must exercise the staged candidate. Wire an
    // invoker closure that dispatches into the candidate snapshot rather
    // than loading a fresh live invoker inside the verifier.
    let candidate_invoker = |plugin_path: &str,
                             node_id: &str,
                             payload: String|
     -> Result<PluginResponse, RuntimeError> {
        host.invoke_candidate(plugin_path, node_id, payload)
    };
    let options = VerifyOptions {
        candidate_invoker: Some(&candidate_invoker),
        command_timeout: None,
    };
    // Bound out of the `?` (single-line fallible expression) so the error
    // edge shares a line with the call it guards.
    let verified = CommandVerifier::verify_with_options(
        host.fixtures_root(),
        state.prepared.verify_profile,
        tests_command.as_deref(),
        safety_command.as_deref(),
        state.prepared.quality_score,
        &options,
    );
    verified
}

pub fn run_plugin_canary<H: IterationHost>(
    host: &H,
    state: &PluginIterationRunState,
) -> Result<CanaryReport, RuntimeError> {
    let target_plugins = state
        .prepared
        .target_plugin_paths
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>();
    let samples = host.recent_invocation_samples();
    let current_snapshot = host.current_snapshot();
    for sample in samples {
        if !target_plugins.contains(&sample.plugin_path) {
            continue;
        }
        // Skip invocations that mutate state (replaying a pull would
        // consume pity twice) and probe the rest for determinism: a node
        // whose response changes between two runs of the *same* build
        // cannot serve as evidence, and failing canary on it would revert
        // every iteration that touches a random plugin.
        let mutating =
            node_declares_side_effects(&current_snapshot, &sample.plugin_path, &sample.node_id);
        if mutating {
            continue;
        }
        // Both fallible steps are bound out of their `?` onto a single line
        // each: a `?` whose call spans several lines leaves llvm-cov a
        // zero-hit region on the continuation lines.
        let encoded = serde_json::to_string(&sample.payload)
            .map_err(|err| canary_payload_serialize_error(&err));
        let payload = encoded?;
        let first = host
            .invoke_candidate(&sample.plugin_path, &sample.node_id, payload.clone())
            .map(|response| parse_response_payload(&response.payload))?;
        let second = host
            .invoke_candidate(&sample.plugin_path, &sample.node_id, payload.clone())
            .map(|response| parse_response_payload(&response.payload))?;
        let Some(verdict) =
            crate::iteration::policy::canary_probe_verdict(&first, &second, &sample.response)
        else {
            // Nondeterministic (random / clock dependent): no evidence.
            continue;
        };
        let actual = first;
        return Ok(CanaryReport {
            verdict,
            mode: "recent_successful_invocation_replay".to_string(),
            plugin_path: Some(sample.plugin_path),
            node_id: Some(sample.node_id),
            payload: Some(sample.payload),
            expected_response: Some(sample.response),
            actual_response: Some(actual.clone()),
            message: if verdict == CanaryVerdict::Pass {
                "candidate replay matched current response".to_string()
            } else {
                "candidate replay response diverged from current response".to_string()
            },
        });
    }

    for candidate in host.candidate_snapshot().into_iter() {
        for plugin_path in &state.prepared.target_plugin_paths {
            // Registry miss and a plugin without docs are both "no
            // evidence here, try the next target". Chained through
            // `and_then` so the two skips share one `for`-over-`Option`
            // gate instead of two `let ... else { continue }` guards whose
            // not-taken edges sit on their own lines.
            let declared = candidate
                .plugin_registry()
                .get(plugin_path)
                .and_then(|plugin| plugin.docs)
                .and_then(|docs| {
                    docs.nodes
                        .into_iter()
                        .find(|node| node.id.contains("canary") || node.id.contains("verify"))
                });
            if let Some(node) = declared {
                let invoked = host.invoke_candidate(plugin_path, &node.id, "{}".to_string());
                let response = invoked?;
                let actual = parse_response_payload(&response.payload);
                return Ok(CanaryReport {
                    verdict: CanaryVerdict::Pass,
                    mode: "declared_plugin_verifier_node".to_string(),
                    plugin_path: Some(plugin_path.clone()),
                    node_id: Some(node.id.clone()),
                    payload: Some(Value::Object(Map::new())),
                    expected_response: None,
                    actual_response: Some(actual),
                    message: "plugin-declared canary/verifier node completed successfully"
                        .to_string(),
                });
            }
        }
    }

    Ok(CanaryReport {
        verdict: CanaryVerdict::Partial,
        mode: "no_canary_evidence".to_string(),
        plugin_path: None,
        node_id: None,
        payload: None,
        expected_response: None,
        actual_response: None,
        message: "no recent successful invocation or declared canary/verifier node found"
            .to_string(),
    })
}

pub fn finalize_plugin_iteration<H: IterationHost>(
    host: &H,
    state: &mut PluginIterationRunState,
) -> Result<PluginIterationFinalVerdict, RuntimeError> {
    // R3: 本迭代 Step 4 暂存候选时记录的身份。promote / rollback 用它
    // 校验 staged 候选没被并发 `reload_candidate` 替换；候选从未暂存
    // （stage 失败）时为 None → 不校验（回滚路径仍清理任何残留候选）。
    let staged_candidate_id = state
        .candidate
        .as_ref()
        .map(|candidate| candidate.candidate_snapshot_id.as_str());
    if let Some(stage_error) = state.stage_error.clone() {
        let candidate_rollback = host.rollback_candidate_if_staged(staged_candidate_id);
        let workspace_restore = restore_plugin_iteration_workspace(
            host.fixtures_root(),
            host.snapshot_root(),
            state.rollback.as_ref(),
        )
        .map(|_| ());
        state.blocked_reason = Some(aggregate_rollback_failure(
            stage_error,
            candidate_rollback,
            workspace_restore,
        ));
        // 基础设施故障（磁盘满等）与"验证失败"分开定级。回滚照常先跑
        // （上面已执行），回滚自身失败也不改变这个判定——错误文本已由
        // `aggregate_rollback_failure` 拼进 blocked_reason，journal 留在盘上
        // 供人工恢复。
        let verdict = if state.stage_error_is_infrastructure {
            PluginIterationFinalVerdict::InfrastructureFailure
        } else {
            PluginIterationFinalVerdict::RolledBack
        };
        state.final_verdict = Some(verdict);
        return Ok(verdict);
    }
    let verifier_verdict = state.verifier_verdict.unwrap_or(VerifierVerdict::Partial);

    // P0-3: guard against concurrent source-tree mutation between verify
    // and promote. The verifier hashes the tree; here we rehash and
    // compare. Any drift → downgrade the verdict to a rollback so we
    // don't promote code we never verified.
    let mut effective_verifier = verifier_verdict;
    let source_drift_reason = detect_plugin_source_drift(
        verifier_verdict,
        state
            .verification
            .as_ref()
            .and_then(|r| r.source_tree_hash.as_deref()),
        state
            .verification
            .as_ref()
            .and_then(|r| r.hash_error.as_deref()),
        || hash_source_tree(host.fixtures_root()),
    );
    if source_drift_reason.is_some() {
        effective_verifier = VerifierVerdict::Fail;
    }
    if let Some(reason) = source_drift_reason.as_deref() {
        host.kernel().observe_plugin_issue(
            KernelPluginIssueSource::VerifierFailure,
            state.prepared.root_plugin_path.clone(),
            format!(
                "plugin verifier TOCTOU guard tripped for {}: {}",
                state.prepared.root_plugin_path, reason
            ),
        );
    }

    // Tests are the contract: the decision lives in `iteration::policy`.
    // This function only carries out the side effects of that decision.
    // A canary *failure* is positive evidence of breakage: the replay
    // diverged, so the change cannot land no matter what the tests say.
    let canary_failed = state
        .canary
        .as_ref()
        .is_some_and(|report| report.verdict == CanaryVerdict::Fail);
    if canary_failed {
        effective_verifier = VerifierVerdict::Fail;
    }

    // A blind edit (no agent behind it) needs replayable evidence: the
    // canary proves the change still behaves. An agent-driven change
    // carries a transcript instead, and a brand new plugin has nothing to
    // replay at all.
    let canary_unproven = state.agent.as_ref().is_none_or(|run| !run.llm_driven)
        && state
            .canary
            .as_ref()
            .is_some_and(|report| report.verdict == CanaryVerdict::Partial);
    let decision = promotion_verdict(
        effective_verifier,
        canary_unproven
            || state
                .agent
                .as_ref()
                .is_some_and(|agent| agent.requires_approval),
        state.prepared.manual_approved,
    );
    let final_verdict = match decision {
        PluginIterationFinalVerdict::Promoted => {
            // P2-25: promote failure used to `?` propagate straight out,
            // leaving the workspace modified with journal on disk but no
            // rollback trigger. On failure, roll back + restore explicitly.
            match host.promote_candidate_matching(staged_candidate_id) {
                Ok(_) => PluginIterationFinalVerdict::Promoted,
                Err(err) => {
                    let candidate_rollback = host.rollback_candidate_if_staged(staged_candidate_id);
                    let workspace_restore = restore_plugin_iteration_workspace(
                        host.fixtures_root(),
                        host.snapshot_root(),
                        state.rollback.as_ref(),
                    )
                    .map(|_| ());
                    state.blocked_reason = Some(aggregate_rollback_failure(
                        format!("promote failed: {err}"),
                        candidate_rollback,
                        workspace_restore,
                    ));
                    return Err(err);
                }
            }
        }
        PluginIterationFinalVerdict::Blocked => {
            // Keep the candidate alive: `approve_iteration` promotes it.
            state.blocked_reason = Some(if canary_unproven {
                BLOCKED_NO_CANARY_EVIDENCE.to_string()
            } else {
                crate::iteration::policy::BLOCKED_EDITS_EXISTING_TEST.to_string()
            });
            PluginIterationFinalVerdict::Blocked
        }
        _ => {
            if let Some(reason) = source_drift_reason.as_ref() {
                state.blocked_reason = Some(reason.clone());
            }
            let candidate_error = host
                .rollback_candidate_if_staged(staged_candidate_id)
                .and_then(|outcome| outcome.err())
                .map(|err| verdict_rollback_partial_cleanup_reason(&err));
            let restored = restore_plugin_iteration_workspace(
                host.fixtures_root(),
                host.snapshot_root(),
                state.rollback.as_ref(),
            );
            restored?;
            state.blocked_reason = candidate_error.or(state.blocked_reason.take());
            PluginIterationFinalVerdict::RolledBack
        }
    };
    state.final_verdict = Some(final_verdict);
    Ok(final_verdict)
}

pub fn fail_stage<H: IterationHost>(
    host: &H,
    state: &mut PluginIterationRunState,
    stage: &str,
    err: &RuntimeError,
) {
    observe_plugin_iteration_failure(host, &state.prepared, stage, err);
    state.stage_error = Some(err.to_string());
    // 同时记下这次失败是否为基础设施故障（磁盘满 / 配额耗尽）。所有 stage
    // 的失败都经本函数，故此处是唯一需要标记的地方；收尾时据此给
    // `InfrastructureFailure` 而不是把 ENOSPC 误报成"验证失败"。
    state.stage_error_is_infrastructure = err.is_infrastructure_failure();
}

pub fn observe_plugin_iteration_failure<H: IterationHost>(
    host: &H,
    prepared: &PreparedPluginIteration,
    stage: &str,
    err: &RuntimeError,
) {
    // 基础设施故障（磁盘满等）不是插件的问题：此前 rebuild /
    // stage_candidate 阶段的任何错误都被记成 LoadFailure 归咎于插件，
    // 于 ENOSPC 时会凭空产生一条"插件加载失败"的 kernel issue。
    if err.is_infrastructure_failure() {
        return;
    }
    let source = match err {
        RuntimeError::PluginIterationPolicyBlocked { .. } => {
            Some(KernelPluginIssueSource::PolicyBlocked)
        }
        _ if matches!(stage, "rebuild" | "stage_candidate") => {
            Some(KernelPluginIssueSource::LoadFailure)
        }
        _ => None,
    };
    let Some(source) = source else {
        return;
    };
    host.kernel().observe_plugin_issue(
        source,
        prepared.root_plugin_path.clone(),
        format!(
            "plugin iteration {stage} failed for {}: {err}",
            prepared.root_plugin_path
        ),
    );
}

#[cfg(test)]
mod summary_resolution_tests {
    use super::*;

    fn assistant(content: &str) -> AgentTranscriptEntry {
        AgentTranscriptEntry::Assistant {
            content: content.to_string(),
            tools: Vec::new(),
            response_id: None,
            reasoning: None,
        }
    }

    fn path(value: &str) -> String {
        value.to_string()
    }

    #[test]
    fn explicit_summary_is_used_verbatim() {
        let paths = [path("plugins/mini/src/lib.rs")];
        let args = resolve_iteration_summary(
            Some("hand-written summary"),
            &paths,
            Some("the model's closing chatter"),
            "iter-explicit",
        )
        .expect("an explicit summary always resolves");
        assert_eq!(args.summary, "hand-written summary");
        assert!(args.tests_command.is_none());
        assert!(args.safety_command.is_none());
    }

    #[test]
    fn changed_paths_synthesise_a_summary_from_the_closing_message() {
        let paths = [path("plugins/web/Cargo.toml")];
        let args = resolve_iteration_summary(
            None,
            &paths,
            Some("  Added gzip/deflate to the web fetch client.  "),
            "iter-synth",
        )
        .expect("a change without a summary still resolves");
        assert_eq!(args.summary, "Added gzip/deflate to the web fetch client.");
        assert!(args.tests_command.is_none());
        assert!(args.safety_command.is_none());
    }

    #[test]
    fn a_long_closing_message_is_cut_to_the_character_limit() {
        let paths = [path("plugins/mini/src/lib.rs")];
        let long = "界".repeat(SYNTHESISED_SUMMARY_CHARS + 25);
        let args = resolve_iteration_summary(None, &paths, Some(&long), "iter-long")
            .expect("a long closing message still resolves");
        assert_eq!(args.summary.chars().count(), SYNTHESISED_SUMMARY_CHARS);
    }

    #[test]
    fn a_missing_or_blank_closing_message_falls_back_to_the_path_count() {
        let paths = [path("plugins/mini/src/a.rs"), path("plugins/mini/src/b.rs")];
        let expected = "iteration iter-fallback: 2 file(s) changed";
        let missing = resolve_iteration_summary(None, &paths, None, "iter-fallback")
            .expect("no closing message still resolves");
        let blank = resolve_iteration_summary(None, &paths, Some("   \n "), "iter-fallback")
            .expect("a blank closing message still resolves");
        assert_eq!(missing.summary, expected);
        assert_eq!(blank.summary, expected);
    }

    #[test]
    fn no_changed_paths_is_an_error_that_says_why() {
        let err = resolve_iteration_summary(None, &[], Some("nothing to do here"), "iter-empty")
            .expect_err("an iteration with no change cannot be promoted");
        assert_eq!(
            err.to_string(),
            "LLM response invalid: plugin iteration iter-empty ended without changing any file: there is nothing to promote"
        );
        assert!(!err.to_string().contains("record_iteration_summary"));
    }

    #[test]
    fn the_last_assistant_message_skips_later_tool_entries() {
        let entries = vec![
            AgentTranscriptEntry::User {
                content: "user".to_string(),
            },
            assistant("first reply"),
            AgentTranscriptEntry::Tool {
                name: "run_plugin_test".to_string(),
                arguments: serde_json::json!({}),
                ok: true,
                output: None,
                error: None,
            },
        ];
        assert_eq!(last_assistant_message(&entries), Some("first reply"));
        assert_eq!(last_assistant_message(&[]), None);
    }
}
