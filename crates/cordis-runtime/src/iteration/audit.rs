//! Durable audit record for one plugin iteration.
//!
//! An iteration used to leave no trace beyond its in-memory verdict: the
//! `Promoted` count in `git log` had no per-iteration patch, so "which lines
//! changed" and "how do I roll just this one back" were unanswerable once the
//! process moved on. This module writes that trace next to the workspace:
//!
//! ```text
//! data/iterations/<iteration_id>/
//!   summary.txt   the summary the model/driver settled on
//!   patch.diff    unified diff between the pre-iteration snapshot and the tree
//!                 at promote/rollback time
//!   result.json   verdict, changed paths, elapsed time, test/safety outcome
//!   meta.json     plugin path, origin session, start/finish instants
//! ```
//!
//! The record is **best effort**: a failed snapshot or a failed write must
//! never turn a successful promote into a failure. Every entry point returns a
//! single-line diagnostic (or `None`) and the caller prints it; nothing here
//! panics or propagates an error into the iteration pipeline.

use crate::kernel::plugin_iteration::PluginIterationFinalVerdict;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Directories that are build output, not iteration input. A root-mode
/// iteration's allowed root is all of `plugins/`, which contains a multi-
/// hundred-megabyte `target/`; snapshotting it would be slow and pointless.
const SKIPPED_DIRS: [&str; 2] = ["target", ".git"];

/// How many unchanged lines to keep on each side of a hunk.
const DIFF_CONTEXT: usize = 3;

/// The bytes of every file under the iteration's allowed plugin roots.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginTreeSnapshot {
    files: BTreeMap<String, Vec<u8>>,
}

/// Everything the four audit files need, captured before the iteration's
/// in-memory state is consumed.
pub struct IterationAuditFacts<'a> {
    pub iteration_id: &'a str,
    pub verdict: PluginIterationFinalVerdict,
    pub summary: &'a str,
    pub changed_paths: &'a [String],
    pub elapsed_ms: u128,
    pub tests_passed: Option<bool>,
    pub safety_passed: Option<bool>,
    pub error: Option<&'a str>,
    pub plugin_path: &'a str,
    pub origin_session_id: Option<&'a str>,
    pub started_at_ms: u128,
    pub finished_at_ms: u128,
}

/// Copy every regular file under `allowed_plugin_roots`.
///
/// Paths are relative to `fixtures_root` (e.g. `plugins/mini/src/lib.rs`), the
/// same spelling `changed_paths` uses. A root that does not exist yet — a newly
/// scaffolded plugin — contributes no files rather than failing the snapshot.
pub fn snapshot_plugin_roots(
    fixtures_root: &Path,
    allowed_plugin_roots: &BTreeMap<String, String>,
) -> Result<PluginTreeSnapshot, String> {
    let mut files = BTreeMap::new();
    let roots: BTreeSet<&str> = allowed_plugin_roots.values().map(String::as_str).collect();
    for root in roots {
        collect_root(fixtures_root, root, &mut files)?;
    }
    Ok(PluginTreeSnapshot { files })
}

fn collect_root(
    fixtures_root: &Path,
    root: &str,
    files: &mut BTreeMap<String, Vec<u8>>,
) -> Result<(), String> {
    let dir = fixtures_root.join(root);
    match fs::read_dir(&dir) {
        Ok(entries) => collect_dir(&dir, root, entries, files),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(io_error(&dir, err)),
    }
}

fn collect_dir(
    dir: &Path,
    relative: &str,
    entries: fs::ReadDir,
    files: &mut BTreeMap<String, Vec<u8>>,
) -> Result<(), String> {
    for entry in entries {
        let entry = entry.map_err(|err| io_error(dir, err))?;
        let file_type = entry
            .file_type()
            .map_err(|err| io_error(&entry.path(), err))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if file_type.is_dir() {
            if SKIPPED_DIRS.contains(&name.as_str()) {
                continue;
            }
            let child = join_rel(relative, &name);
            let child_entries =
                fs::read_dir(entry.path()).map_err(|err| io_error(&entry.path(), err))?;
            collect_dir(&entry.path(), &child, child_entries, files)?;
        } else if file_type.is_file() {
            let bytes = fs::read(entry.path()).map_err(|err| io_error(&entry.path(), err))?;
            files.insert(join_rel(relative, &name), bytes);
        }
    }
    Ok(())
}

fn join_rel(parent: &str, name: &str) -> String {
    Path::new(parent)
        .join(name)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Render a unified diff between two snapshots.
///
/// Only `changed_paths`-relevant files differ; identical files produce no
/// output and an all-empty diff is the empty string (a rolled-back iteration
/// whose edits were already restored still gets an empty `patch.diff`).
pub fn render_patch(before: &PluginTreeSnapshot, after: &PluginTreeSnapshot) -> String {
    let paths: BTreeSet<&String> = before.files.keys().chain(after.files.keys()).collect();
    let mut patch = String::new();
    for path in paths {
        let old = before.files.get(path).map(Vec::as_slice);
        let new = after.files.get(path).map(Vec::as_slice);
        if old == new {
            continue;
        }
        push_file_diff(&mut patch, path, old, new);
    }
    patch
}

fn push_file_diff(patch: &mut String, path: &str, old: Option<&[u8]>, new: Option<&[u8]>) {
    patch.push_str(&format!("diff --git a/{path} b/{path}\n"));
    let old_text = old.and_then(|bytes| std::str::from_utf8(bytes).ok());
    let new_text = new.and_then(|bytes| std::str::from_utf8(bytes).ok());
    match (old, new, old_text, new_text) {
        (None, Some(_), _, Some(text)) => {
            let lines = split_lines(text);
            patch.push_str(&format!(
                "--- /dev/null\n+++ b/{path}\n@@ -0,0 +1,{} @@\n",
                lines.len()
            ));
            for line in lines {
                push_diff_line(patch, '+', line);
            }
        }
        (Some(_), None, Some(text), _) => {
            let lines = split_lines(text);
            patch.push_str(&format!(
                "--- a/{path}\n+++ /dev/null\n@@ -1,{} +0,0 @@\n",
                lines.len()
            ));
            for line in lines {
                push_diff_line(patch, '-', line);
            }
        }
        (Some(_), Some(_), Some(old_text), Some(new_text)) => {
            push_modified_file_diff(patch, path, old_text, new_text)
        }
        _ => patch.push_str(&format!(
            "--- a/{path}\n+++ b/{path}\nBinary files differ\n"
        )),
    }
}

fn push_modified_file_diff(patch: &mut String, path: &str, old_text: &str, new_text: &str) {
    let old_lines = split_lines(old_text);
    let new_lines = split_lines(new_text);
    let prefix = common_prefix(&old_lines, &new_lines);
    let suffix = common_suffix(&old_lines, &new_lines, prefix);
    let context_before = prefix.min(DIFF_CONTEXT);
    let context_after = suffix.min(DIFF_CONTEXT);
    let old_start = prefix - context_before;
    let new_start = prefix - context_before;
    let old_end = old_lines.len() - suffix + context_after;
    let old_changed = &old_lines[prefix..old_lines.len() - suffix];
    let new_changed = &new_lines[prefix..new_lines.len() - suffix];
    let old_count = context_before + old_changed.len() + context_after;
    let new_count = context_before + new_changed.len() + context_after;
    patch.push_str(&format!("--- a/{path}\n+++ b/{path}\n"));
    patch.push_str(&format!(
        "@@ -{},{} +{},{} @@\n",
        header_start(old_start, old_count),
        old_count,
        header_start(new_start, new_count),
        new_count
    ));
    for line in &old_lines[old_start..prefix] {
        push_diff_line(patch, ' ', line);
    }
    for line in old_changed {
        push_diff_line(patch, '-', line);
    }
    for line in new_changed {
        push_diff_line(patch, '+', line);
    }
    for line in &old_lines[old_lines.len() - suffix..old_end] {
        push_diff_line(patch, ' ', line);
    }
}

fn header_start(start: usize, count: usize) -> usize {
    start + usize::from(count > 0)
}

fn split_lines(text: &str) -> Vec<&str> {
    text.split_inclusive('\n').collect()
}

fn common_prefix(old: &[&str], new: &[&str]) -> usize {
    let mut prefix = 0;
    while prefix < old.len() && prefix < new.len() && old[prefix] == new[prefix] {
        prefix += 1;
    }
    prefix
}

fn common_suffix(old: &[&str], new: &[&str], prefix: usize) -> usize {
    let mut suffix = 0;
    while suffix < old.len() - prefix
        && suffix < new.len() - prefix
        && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix]
    {
        suffix += 1;
    }
    suffix
}

fn push_diff_line(patch: &mut String, marker: char, line: &str) {
    patch.push(marker);
    patch.push_str(line);
    if !line.ends_with('\n') {
        patch.push_str("\n\\ No newline at end of file\n");
    }
}

/// Write the four audit files for one finished iteration.
///
/// Returns `Some(diagnostic)` when something could not be recorded. A missing
/// snapshot only empties `patch.diff`; the other three files are still written.
/// A write failure returns its own diagnostic and leaves whatever landed.
pub fn record_iteration(
    data_dir: &Path,
    facts: &IterationAuditFacts<'_>,
    before: Result<&PluginTreeSnapshot, &str>,
    after: Result<&PluginTreeSnapshot, &str>,
) -> Option<String> {
    let snapshot_error = before.err().or(after.err());
    match write_record(data_dir, facts, before, after) {
        Err(err) => Some(diagnostic_line(facts.iteration_id, &err)),
        Ok(()) => snapshot_error.map(|err| {
            diagnostic_line(
                facts.iteration_id,
                &format!("patch snapshot unavailable: {err}"),
            )
        }),
    }
}

fn write_record(
    data_dir: &Path,
    facts: &IterationAuditFacts<'_>,
    before: Result<&PluginTreeSnapshot, &str>,
    after: Result<&PluginTreeSnapshot, &str>,
) -> Result<(), String> {
    let iterations = data_dir.join("iterations");
    // Classified before the call so the diagnostic is stable (the OS's
    // `EEXIST`/`ENOTDIR` text differs by platform) and so a plain file parked
    // at the audit path reads as exactly what it is.
    if iterations.exists() && !iterations.is_dir() {
        return Err(format!("audit path is a file: {}", iterations.display()));
    }
    fs::create_dir_all(&iterations).map_err(|err| io_error(&iterations, err))?;
    let dir = iterations.join(facts.iteration_id);
    // `create_dir` (not `create_dir_all`) is the no-overwrite guarantee: an
    // existing directory belongs to an earlier, different iteration id and
    // must not be rewritten.
    if dir.exists() {
        return Err(format!(
            "iteration directory already exists: {}",
            dir.display()
        ));
    }
    fs::create_dir(&dir).map_err(|err| io_error(&dir, err))?;
    write_file(&dir.join("summary.txt"), facts.summary.as_bytes())?;
    let patch = match (before, after) {
        (Ok(before), Ok(after)) => render_patch(before, after),
        _ => String::new(),
    };
    write_file(&dir.join("patch.diff"), patch.as_bytes())?;
    let result = json!({
        "iteration_id": facts.iteration_id,
        "verdict": format!("{:?}", facts.verdict),
        "changed_paths": facts.changed_paths,
        "elapsed_ms": as_u64(facts.elapsed_ms),
        "tests_passed": facts.tests_passed,
        "safety_passed": facts.safety_passed,
        "error": facts.error,
    });
    write_file(&dir.join("result.json"), &encode(&result))?;
    let meta = json!({
        "plugin_path": facts.plugin_path,
        "origin_session_id": facts.origin_session_id,
        "started_at_ms": as_u64(facts.started_at_ms),
        "finished_at_ms": as_u64(facts.finished_at_ms),
    });
    write_file(&dir.join("meta.json"), &encode(&meta))?;
    Ok(())
}

/// Update the verdict of an already-recorded iteration in place.
///
/// The blocked → approve path promotes the same iteration later, in a different
/// call with no snapshot of its own. Rewriting only `result.json` keeps the
/// earlier `patch.diff` (what was staged) and makes the final record say
/// `Promoted` rather than leaving a stale `Blocked`.
pub fn update_iteration_verdict(
    data_dir: &Path,
    iteration_id: &str,
    verdict: PluginIterationFinalVerdict,
) -> Option<String> {
    let path = audit_dir(data_dir, iteration_id).join("result.json");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => return Some(diagnostic_line(iteration_id, &io_error(&path, err))),
    };
    let mut result: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(err) => {
            return Some(diagnostic_line(
                iteration_id,
                &format!("cannot decode {}: {err}", path.display()),
            ))
        }
    };
    result["verdict"] = json!(format!("{verdict:?}"));
    result["error"] = Value::Null;
    write_file(&path, &encode(&result))
        .err()
        .map(|err| diagnostic_line(iteration_id, &err))
}

fn audit_dir(data_dir: &Path, iteration_id: &str) -> PathBuf {
    data_dir.join("iterations").join(iteration_id)
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    fs::write(path, bytes).map_err(|err| io_error(path, err))
}

fn encode(value: &Value) -> Vec<u8> {
    // A `Value` cannot fail to serialize; the empty fallback keeps this
    // infallible path from growing an unreachable error arm.
    serde_json::to_vec_pretty(value).unwrap_or_default()
}

fn as_u64(value: u128) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

/// Print a record failure's single diagnostic line, if there is one.
///
/// Centralized so every caller (the iteration driver, the blocked-iteration
/// approve path) has exactly the same "one line, never an error" behaviour.
pub fn emit_diagnostic(diagnostic: Option<String>) {
    for line in diagnostic.iter() {
        eprintln!("{line}");
    }
}

/// The single stderr line an audit failure is allowed to produce.
pub fn diagnostic_line(iteration_id: &str, reason: &str) -> String {
    format!("[plugin-iteration-audit] {iteration_id}: {reason}")
}

fn io_error(path: &Path, err: std::io::Error) -> String {
    format!("cannot use {}: {err}", path.display())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn snapshot(files: &[(&str, &str)]) -> PluginTreeSnapshot {
        PluginTreeSnapshot {
            files: files
                .iter()
                .map(|(path, body)| ((*path).to_string(), body.as_bytes().to_vec()))
                .collect(),
        }
    }

    fn roots(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    }

    fn facts<'a>(
        iteration_id: &'a str,
        verdict: PluginIterationFinalVerdict,
    ) -> IterationAuditFacts<'a> {
        IterationAuditFacts {
            iteration_id,
            verdict,
            summary: "flip the summary",
            changed_paths: &[],
            elapsed_ms: 7,
            tests_passed: Some(true),
            safety_passed: Some(true),
            error: None,
            plugin_path: "mini",
            origin_session_id: Some("origin-1"),
            started_at_ms: 100,
            finished_at_ms: 107,
        }
    }

    #[test]
    fn snapshot_copies_files_and_skips_build_output() {
        let temp = TempDir::new().expect("tempdir");
        let fixtures = temp.path().join("fixtures");
        let src = fixtures.join("plugins/mini/src");
        fs::create_dir_all(&src).expect("src");
        fs::write(src.join("lib.rs"), "fn a() {}\n").expect("lib");
        fs::create_dir_all(fixtures.join("plugins/mini/target")).expect("target");
        fs::write(fixtures.join("plugins/mini/target/junk"), "junk").expect("junk");
        fs::create_dir_all(fixtures.join("plugins/mini/.git")).expect("git");
        fs::write(fixtures.join("plugins/mini/.git/config"), "git").expect("config");
        #[cfg(unix)]
        std::os::unix::fs::symlink("src/lib.rs", fixtures.join("plugins/mini/link.rs"))
            .expect("symlink");

        let captured = snapshot_plugin_roots(&fixtures, &roots(&[("mini", "plugins/mini")]))
            .expect("snapshot");

        assert_eq!(captured.files.len(), 1);
        assert_eq!(
            captured.files.get("plugins/mini/src/lib.rs"),
            Some(&b"fn a() {}\n".to_vec())
        );
    }

    #[test]
    fn snapshot_of_a_missing_root_is_empty_not_an_error() {
        let temp = TempDir::new().expect("tempdir");
        let fixtures = temp.path().join("fixtures");
        let captured = snapshot_plugin_roots(&fixtures, &roots(&[("fresh", "plugins/fresh")]))
            .expect("a not-yet-created plugin has nothing to snapshot");
        assert!(captured.files.is_empty());
    }

    #[test]
    fn snapshot_of_a_root_that_is_a_file_fails() {
        let temp = TempDir::new().expect("tempdir");
        let fixtures = temp.path().join("fixtures");
        fs::create_dir_all(fixtures.join("plugins")).expect("plugins");
        fs::write(fixtures.join("plugins/mini"), "not a directory").expect("file");
        let err = snapshot_plugin_roots(&fixtures, &roots(&[("mini", "plugins/mini")]))
            .expect_err("a file is not a readable root");
        assert!(err.contains("cannot use"), "err={err}");
    }

    #[test]
    fn patch_renders_an_added_file_with_its_new_line() {
        let before = snapshot(&[]);
        let after = snapshot(&[("plugins/mini/src/lib.rs", "fn a() {}\n// marker\n")]);
        let patch = render_patch(&before, &after);
        assert!(patch.contains("--- /dev/null"), "patch={patch}");
        assert!(
            patch.contains("+++ b/plugins/mini/src/lib.rs"),
            "patch={patch}"
        );
        assert!(patch.contains("+// marker"), "patch={patch}");
    }

    #[test]
    fn patch_renders_a_modified_line_with_context() {
        let before = snapshot(&[("plugins/mini/src/lib.rs", "one\ntwo\nthree\nfour\nfive\n")]);
        let after = snapshot(&[("plugins/mini/src/lib.rs", "one\ntwo\nTHREE\nfour\nfive\n")]);
        let patch = render_patch(&before, &after);
        assert!(
            patch.contains("--- a/plugins/mini/src/lib.rs"),
            "patch={patch}"
        );
        assert!(patch.contains("-three"), "patch={patch}");
        assert!(patch.contains("+THREE"), "patch={patch}");
        assert!(patch.contains(" two"), "patch={patch}");
    }

    #[test]
    fn patch_renders_a_deleted_file() {
        let before = snapshot(&[("plugins/mini/src/lib.rs", "fn a() {}\n")]);
        let after = snapshot(&[]);
        let patch = render_patch(&before, &after);
        assert!(
            patch.contains("--- a/plugins/mini/src/lib.rs"),
            "patch={patch}"
        );
        assert!(patch.contains("+++ /dev/null"), "patch={patch}");
        assert!(patch.contains("-fn a() {}"), "patch={patch}");
    }

    #[test]
    fn patch_marks_binary_files_instead_of_rendering_bytes() {
        let mut before = PluginTreeSnapshot::default();
        before
            .files
            .insert("plugins/mini/blob".to_string(), vec![0xff, 0xfe]);
        let mut after = PluginTreeSnapshot::default();
        after
            .files
            .insert("plugins/mini/blob".to_string(), vec![0xff, 0xfd]);
        let patch = render_patch(&before, &after);
        assert!(patch.contains("Binary files differ"), "patch={patch}");
    }

    #[test]
    fn patch_notes_a_missing_trailing_newline() {
        let before = snapshot(&[("plugins/mini/src/lib.rs", "fn a() {}")]);
        let after = snapshot(&[("plugins/mini/src/lib.rs", "fn a() {}\n// marker")]);
        let patch = render_patch(&before, &after);
        assert!(
            patch.contains("\\ No newline at end of file"),
            "patch={patch}"
        );
    }

    #[test]
    fn identical_snapshots_render_an_empty_patch() {
        let before = snapshot(&[("plugins/mini/src/lib.rs", "fn a() {}\n")]);
        let after = before.clone();
        assert!(render_patch(&before, &after).is_empty());
    }

    #[test]
    fn record_writes_all_four_files_with_the_real_patch() {
        let temp = TempDir::new().expect("tempdir");
        let data = temp.path().join("data");
        let before = snapshot(&[("plugins/mini/src/lib.rs", "fn a() {}\n")]);
        let after = snapshot(&[("plugins/mini/src/lib.rs", "fn a() {}\n// marker\n")]);
        let facts = facts("plugin-iteration-1", PluginIterationFinalVerdict::Promoted);

        let diagnostic = record_iteration(&data, &facts, Ok(&before), Ok(&after));

        assert_eq!(diagnostic, None);
        let dir = data.join("iterations/plugin-iteration-1");
        for name in ["summary.txt", "patch.diff", "result.json", "meta.json"] {
            assert!(dir.join(name).is_file(), "{name} is missing");
        }
        assert_eq!(
            fs::read_to_string(dir.join("summary.txt")).expect("summary"),
            "flip the summary"
        );
        let patch = fs::read_to_string(dir.join("patch.diff")).expect("patch");
        assert!(patch.contains("+// marker"), "patch={patch}");
        let result: Value =
            serde_json::from_slice(&fs::read(dir.join("result.json")).expect("result"))
                .expect("json");
        assert_eq!(result["iteration_id"], "plugin-iteration-1");
        assert_eq!(result["verdict"], "Promoted");
        assert_eq!(result["tests_passed"], true);
        assert_eq!(result["safety_passed"], true);
        assert_eq!(result["elapsed_ms"], 7);
        assert!(result["error"].is_null());
        let meta: Value =
            serde_json::from_slice(&fs::read(dir.join("meta.json")).expect("meta")).expect("json");
        assert_eq!(meta["plugin_path"], "mini");
        assert_eq!(meta["origin_session_id"], "origin-1");
        assert_eq!(meta["started_at_ms"], 100);
        assert_eq!(meta["finished_at_ms"], 107);
    }

    #[test]
    fn record_never_overwrites_an_existing_iteration_directory() {
        let temp = TempDir::new().expect("tempdir");
        let data = temp.path().join("data");
        let before = snapshot(&[]);
        let after = snapshot(&[("plugins/mini/src/lib.rs", "// marker\n")]);
        let first = facts("plugin-iteration-2", PluginIterationFinalVerdict::Promoted);
        assert_eq!(
            record_iteration(&data, &first, Ok(&before), Ok(&after)),
            None
        );

        let mut second = facts(
            "plugin-iteration-2",
            PluginIterationFinalVerdict::RolledBack,
        );
        second.summary = "a different run";
        let diagnostic = record_iteration(&data, &second, Ok(&before), Ok(&after));

        assert_eq!(
            diagnostic,
            Some(diagnostic_line(
                "plugin-iteration-2",
                &format!(
                    "iteration directory already exists: {}",
                    data.join("iterations/plugin-iteration-2").display()
                )
            ))
        );
        assert_eq!(
            fs::read_to_string(data.join("iterations/plugin-iteration-2/summary.txt"))
                .expect("summary"),
            "flip the summary"
        );
    }

    #[test]
    fn record_returns_exactly_one_diagnostic_when_the_directory_is_unusable() {
        let temp = TempDir::new().expect("tempdir");
        let data = temp.path().join("data");
        fs::create_dir_all(&data).expect("data");
        fs::write(data.join("iterations"), "occupied").expect("blocker");
        let before = snapshot(&[]);
        let after = snapshot(&[]);
        let facts = facts("plugin-iteration-3", PluginIterationFinalVerdict::Promoted);

        let diagnostic = record_iteration(&data, &facts, Ok(&before), Ok(&after))
            .expect("writing under a file must produce a diagnostic");

        assert_eq!(
            diagnostic,
            diagnostic_line(
                "plugin-iteration-3",
                &format!(
                    "audit path is a file: {}",
                    data.join("iterations").display()
                )
            )
        );
        assert_eq!(diagnostic.lines().count(), 1);
    }

    #[test]
    fn record_still_writes_the_other_files_when_a_snapshot_is_missing() {
        let temp = TempDir::new().expect("tempdir");
        let data = temp.path().join("data");
        let after = snapshot(&[]);
        let facts = facts(
            "plugin-iteration-4",
            PluginIterationFinalVerdict::RolledBack,
        );

        let diagnostic = record_iteration(&data, &facts, Err("read failed"), Ok(&after))
            .expect("the snapshot failure is reported");

        assert_eq!(
            diagnostic,
            diagnostic_line(
                "plugin-iteration-4",
                "patch snapshot unavailable: read failed"
            )
        );
        let dir = data.join("iterations/plugin-iteration-4");
        assert!(dir.join("result.json").is_file());
        assert_eq!(
            fs::read_to_string(dir.join("patch.diff")).expect("patch"),
            ""
        );
        let result: Value =
            serde_json::from_slice(&fs::read(dir.join("result.json")).expect("result"))
                .expect("json");
        assert_eq!(result["verdict"], "RolledBack");
    }

    #[test]
    fn update_verdict_rewrites_only_an_existing_record() {
        let temp = TempDir::new().expect("tempdir");
        let data = temp.path().join("data");
        let before = snapshot(&[]);
        let after = snapshot(&[("plugins/mini/src/lib.rs", "// marker\n")]);
        let blocked = {
            let mut facts = facts("plugin-iteration-5", PluginIterationFinalVerdict::Blocked);
            facts.error = Some("needs approval");
            facts
        };
        assert_eq!(
            record_iteration(&data, &blocked, Ok(&before), Ok(&after)),
            None
        );

        assert_eq!(
            update_iteration_verdict(
                &data,
                "plugin-iteration-5",
                PluginIterationFinalVerdict::Promoted
            ),
            None
        );
        let result: Value = serde_json::from_slice(
            &fs::read(data.join("iterations/plugin-iteration-5/result.json")).expect("result"),
        )
        .expect("json");
        assert_eq!(result["verdict"], "Promoted");
        assert!(result["error"].is_null());

        assert_eq!(
            update_iteration_verdict(
                &data,
                "plugin-iteration-unknown",
                PluginIterationFinalVerdict::Promoted
            ),
            None
        );
    }

    #[test]
    fn update_verdict_reports_a_corrupt_result_file() {
        let temp = TempDir::new().expect("tempdir");
        let data = temp.path().join("data");
        let dir = data.join("iterations/plugin-iteration-6");
        fs::create_dir_all(&dir).expect("dir");
        fs::write(dir.join("result.json"), "not json").expect("corrupt");

        let diagnostic = update_iteration_verdict(
            &data,
            "plugin-iteration-6",
            PluginIterationFinalVerdict::Promoted,
        )
        .expect("a corrupt record is reported");

        assert!(diagnostic.starts_with("[plugin-iteration-audit] plugin-iteration-6: "));
        assert_eq!(diagnostic.lines().count(), 1);
    }

    #[test]
    fn record_reports_an_after_snapshot_failure_too() {
        let temp = TempDir::new().expect("tempdir");
        let data = temp.path().join("data");
        let before = snapshot(&[("plugins/mini/src/lib.rs", "fn a() {}\n")]);
        let facts = facts("plugin-iteration-7", PluginIterationFinalVerdict::Promoted);

        let diagnostic = record_iteration(&data, &facts, Ok(&before), Err("walk failed"))
            .expect("the snapshot failure is reported");

        assert_eq!(
            diagnostic,
            diagnostic_line(
                "plugin-iteration-7",
                "patch snapshot unavailable: walk failed"
            )
        );
    }

    #[test]
    fn update_verdict_reports_an_unreadable_result_file() {
        let temp = TempDir::new().expect("tempdir");
        let data = temp.path().join("data");
        let dir = data.join("iterations/plugin-iteration-8");
        fs::create_dir_all(dir.join("result.json")).expect("result.json as dir");

        let diagnostic = update_iteration_verdict(
            &data,
            "plugin-iteration-8",
            PluginIterationFinalVerdict::Promoted,
        )
        .expect("an unreadable record is reported");

        assert!(diagnostic.starts_with("[plugin-iteration-audit] plugin-iteration-8: "));
        assert_eq!(diagnostic.lines().count(), 1);
    }

    #[test]
    fn io_error_keeps_the_path_and_the_os_message() {
        let err = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert_eq!(
            io_error(Path::new("/tmp/audit"), err),
            "cannot use /tmp/audit: permission denied"
        );
    }

    #[test]
    fn emit_diagnostic_handles_none_and_a_single_line() {
        emit_diagnostic(None);
        emit_diagnostic(Some(diagnostic_line("iter-1", "boom")));
    }

    #[test]
    fn diagnostic_line_has_no_embedded_newline() {
        assert_eq!(
            diagnostic_line("iter-1", "boom"),
            "[plugin-iteration-audit] iter-1: boom"
        );
        assert_eq!(diagnostic_line("iter-1", "boom").lines().count(), 1);
    }

    #[test]
    fn as_u64_saturates_instead_of_wrapping() {
        assert_eq!(as_u64(7), 7);
        assert_eq!(as_u64(u128::MAX), u64::MAX);
    }
}
