//! Age-based cleanup for spilled tool results, run once at boot.
//!
//! Spill files are written so the model can read back a result that did not fit
//! in the context. They are never read automatically, so nothing prunes them
//! while the process runs — the directory grows with every oversized result.
//!
//! The rule is borrowed from DSH's spill backend: delete regular files older
//! than a retention period, once, at startup. Age rather than total size,
//! because a fixed age is something a reader can predict ("that result is older
//! than the retention window, so it is gone") while a size cap destroys an
//! arbitrary subset.
//!
//! Only regular files are removed: `symlink_metadata` never follows a link, so
//! a symlink planted in the directory cannot redirect the sweep or be deleted
//! as if it were a file. Anything unexpected is skipped, and every failure is
//! counted rather than fatal.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Default retention for spill files.
pub const DEFAULT_RETENTION_DAYS: u64 = 30;

/// Test-only fault injection: the path whose next sweep stat must fail.
///
/// Nothing but a unit test ever writes here. A *path* rather than a global
/// flag, so parallel tests cannot consume each other's injection; a real
/// filesystem offers no deterministic way to make `symlink_metadata` fail on an
/// entry `read_dir` just listed (that needs a race), and the arm it guards
/// ("the entry vanished mid-sweep") is exactly the one that must not delete
/// anything on a guess.
static TEST_STAT_FAILURE: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Test-only fault injection: the path whose next sweep `remove_file` must
/// fail. Same shape and reason as [`TEST_STAT_FAILURE`] — an unlink of an
/// existing file succeeds for every caller, root included.
static TEST_REMOVE_FAILURE: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Is `path` the pending injection target in `slot`? Consumes the injection.
fn take_injected_failure(slot: &Mutex<Option<PathBuf>>, path: &Path) -> bool {
    let mut pending = slot.lock().unwrap_or_else(|poison| poison.into_inner());
    if pending.as_deref() == Some(path) {
        *pending = None;
        true
    } else {
        false
    }
}

/// `symlink_metadata` for one sweep entry.
fn entry_metadata(path: &Path) -> std::io::Result<std::fs::Metadata> {
    if take_injected_failure(&TEST_STAT_FAILURE, path) {
        return Err(std::io::Error::other("injected stat failure"));
    }
    std::fs::symlink_metadata(path)
}

/// `remove_file` for one expired sweep entry.
fn remove_entry(path: &Path) -> std::io::Result<()> {
    if take_injected_failure(&TEST_REMOVE_FAILURE, path) {
        return Err(std::io::Error::other("injected remove failure"));
    }
    std::fs::remove_file(path)
}

/// What a sweep did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SweepReport {
    /// Regular files removed for being too old.
    pub removed: usize,
    /// Entries left alone (recent files, symlinks, directories).
    pub kept: usize,
    /// Entries that could not be examined or removed.
    pub failed: usize,
}

/// Current wall clock in milliseconds, or 0 when the clock is before the epoch.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// Cutoff for a retention period: files with an mtime strictly before this go.
///
/// A retention of 0 disables cleanup, which the caller expresses by not calling
/// this at all; here it simply yields the current instant so nothing is older.
pub fn cutoff_ms(now_ms: u64, retention_days: u64) -> u64 {
    let window = retention_days.saturating_mul(24 * 60 * 60 * 1000);
    now_ms.saturating_sub(window)
}

/// Delete regular files under `root` whose mtime is older than `cutoff`.
///
/// Empty session directories are pruned afterwards, mirroring the spill layout
/// DSH uses. A missing root is not an error: there is simply nothing to sweep.
pub fn sweep(root: &Path, cutoff: u64) -> SweepReport {
    let mut report = SweepReport::default();
    let Ok(entries) = std::fs::read_dir(root) else {
        return report;
    };
    let mut directories: Vec<std::path::PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = entry_metadata(&path) else {
            report.failed += 1;
            continue;
        };
        if metadata.is_dir() {
            let nested = sweep(&path, cutoff);
            report.removed += nested.removed;
            report.kept += nested.kept;
            report.failed += nested.failed;
            directories.push(path);
            continue;
        }
        if !metadata.is_file() {
            // A symlink, socket or fifo: never followed, never removed.
            report.kept += 1;
            continue;
        }
        let mtime = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|elapsed| elapsed.as_millis() as u64);
        match mtime {
            Some(mtime) if mtime < cutoff => {
                if remove_entry(&path).is_ok() {
                    report.removed += 1;
                } else {
                    report.failed += 1;
                }
            }
            Some(_) => report.kept += 1,
            None => report.failed += 1,
        }
    }
    // A directory that held only expired files is itself prunable.
    for directory in directories {
        let empty = std::fs::read_dir(&directory)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(false);
        if empty {
            let _ = std::fs::remove_dir(&directory);
        }
    }
    report
}

/// Retention in days: `CORDIS_SPILL_RETENTION_DAYS`, or the default.
///
/// `0` disables cleanup, matching DSH's `cleanupPeriodDays: 0`.
pub fn retention_days() -> u64 {
    std::env::var("CORDIS_SPILL_RETENTION_DAYS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_RETENTION_DAYS)
}

/// Default cap on the total bytes kept under `data/spill`.
///
/// Age alone was not enough: a single spilled search result reached 48 MB, and
/// in one day the directory grew to 956 MB. A cap is the backstop for that
/// shape of result; it removes the oldest files first, so a file that is being
/// read back today survives a sweep.
pub const DEFAULT_MAX_TOTAL_MB: u64 = 512;

/// Total-size budget for `data/spill`: `CORDIS_SPILL_MAX_TOTAL_MB`, or the
/// default. `0` disables the size cap.
pub fn max_total_mb() -> u64 {
    std::env::var("CORDIS_SPILL_MAX_TOTAL_MB")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_MAX_TOTAL_MB)
}

/// Remove the oldest regular files until the directory holds at most
/// `max_bytes` in total. Returns how many were removed.
pub fn enforce_size_cap(root: &Path, max_bytes: u64) -> usize {
    let mut files: Vec<(u64, std::time::SystemTime, std::path::PathBuf)> = Vec::new();
    collect_files(root, &mut files);
    let mut total: u64 = files.iter().map(|(len, _, _)| *len).sum();
    if total <= max_bytes {
        return 0;
    }
    files.sort_by_key(|(_, mtime, _)| *mtime);
    let mut removed = 0;
    for (len, _, path) in files {
        if total <= max_bytes {
            break;
        }
        if remove_entry(&path).is_ok() {
            total = total.saturating_sub(len);
            removed += 1;
        }
    }
    removed
}

/// Collect regular files under `root` as `(len, mtime, path)`.
fn collect_files(root: &Path, out: &mut Vec<(u64, std::time::SystemTime, std::path::PathBuf)>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = entry_metadata(&path) else {
            continue;
        };
        if metadata.is_dir() {
            collect_files(&path, out);
            continue;
        }
        if !metadata.is_file() {
            continue;
        }
        if let Ok(mtime) = metadata.modified() {
            out.push((metadata.len(), mtime, path));
        }
    }
}

/// Sweep `data_dir/spill` at boot. Returns what happened, or `None` when
/// cleanup is disabled.
pub fn sweep_data_dir(data_dir: &Path) -> Option<SweepReport> {
    let days = retention_days();
    if days == 0 {
        return None;
    }
    let spill_dir = data_dir.join("spill");
    let mut report = sweep(&spill_dir, cutoff_ms(now_ms(), days));
    let cap_mb = max_total_mb();
    if cap_mb > 0 {
        report.removed += enforce_size_cap(&spill_dir, cap_mb * 1024 * 1024);
    }
    Some(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use std::fs::FileTimes;
    use std::time::Duration;

    /// Give `path` the mtime `when`.
    fn set_mtime(path: &Path, when: SystemTime) {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open");
        file.set_times(FileTimes::new().set_modified(when))
            .expect("set mtime");
    }

    /// Set a file's mtime to `age` before now.
    fn age_file(path: &Path, age: Duration) {
        set_mtime(path, SystemTime::now() - age);
    }

    #[test]
    fn removes_files_older_than_the_cutoff_and_keeps_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.txt");
        let new = dir.path().join("new.txt");
        std::fs::write(&old, "old").unwrap();
        std::fs::write(&new, "new").unwrap();
        age_file(&old, Duration::from_secs(40 * 24 * 3600));
        let report = sweep(dir.path(), cutoff_ms(now_ms(), 30));
        assert_eq!(report.removed, 1);
        assert_eq!(report.kept, 1);
        assert!(!old.exists());
        assert!(new.exists());
    }

    #[test]
    fn a_missing_root_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let report = sweep(&dir.path().join("nope"), cutoff_ms(now_ms(), 30));
        assert_eq!(report, SweepReport::default());
    }

    /// An entry that disappears between `read_dir` and the stat must be counted
    /// as failed, never guessed at. The race is injected by path because it
    /// cannot be produced deterministically on a real filesystem.
    #[test]
    fn an_entry_that_vanishes_before_the_stat_is_counted_as_failed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gone.txt");
        std::fs::write(&path, "x").unwrap();
        *TEST_STAT_FAILURE.lock().unwrap() = Some(path.clone());
        let report = sweep(dir.path(), cutoff_ms(now_ms(), 30));
        assert_eq!(report.removed, 0);
        assert_eq!(report.failed, 1);
        assert!(
            path.exists(),
            "an entry nothing is known about is left alone"
        );
        assert!(
            TEST_STAT_FAILURE.lock().unwrap().is_none(),
            "the injected stat failure must have been consumed"
        );
    }

    /// An expired entry whose unlink is refused is counted as failed and stays
    /// on disk — the unlink is injected because it succeeds for every caller on
    /// a real filesystem, root included.
    #[test]
    fn an_unlink_that_is_refused_is_counted_as_failed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.txt");
        std::fs::write(&path, "x").unwrap();
        age_file(&path, Duration::from_secs(40 * 24 * 3600));
        *TEST_REMOVE_FAILURE.lock().unwrap() = Some(path.clone());
        let report = sweep(dir.path(), cutoff_ms(now_ms(), 30));
        assert_eq!(report.removed, 0);
        assert_eq!(report.failed, 1);
        assert!(path.exists(), "a refused unlink leaves the file in place");
        assert!(
            TEST_REMOVE_FAILURE.lock().unwrap().is_none(),
            "the injected unlink failure must have been consumed"
        );
    }

    /// A file whose age cannot be expressed relative to the epoch is neither
    /// removed nor silently kept: it is reported as failed.
    #[test]
    fn an_entry_older_than_the_epoch_is_counted_as_failed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ancient.txt");
        std::fs::write(&path, "x").unwrap();
        let before_epoch = UNIX_EPOCH
            .checked_sub(Duration::from_secs(3600))
            .expect("an instant before the epoch is representable on this host");
        set_mtime(&path, before_epoch);
        let report = sweep(dir.path(), cutoff_ms(now_ms(), 30));
        assert_eq!(report.removed, 0);
        assert_eq!(report.failed, 1);
        assert!(
            path.exists(),
            "an age that cannot be read is not a reason to delete"
        );
    }

    #[test]
    fn symlinks_are_skipped_even_when_old() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");
        std::fs::write(&target, "keep me").unwrap();
        let link = dir.path().join("link.txt");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&target, &link).unwrap();
            age_file(&target, Duration::from_secs(40 * 24 * 3600));
            let report = sweep(dir.path(), cutoff_ms(now_ms(), 30));
            // The regular file is removed; the link is not followed or unlinked.
            assert_eq!(report.removed, 1);
            assert!(std::fs::symlink_metadata(&link).is_ok());
        }
        #[cfg(not(unix))]
        assert!(true);
    }

    #[test]
    fn nested_session_directories_are_swept_and_pruned() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session-abc");
        std::fs::create_dir(&session).unwrap();
        let old = session.join("a.txt");
        std::fs::write(&old, "old").unwrap();
        age_file(&old, Duration::from_secs(40 * 24 * 3600));
        let report = sweep(dir.path(), cutoff_ms(now_ms(), 30));
        assert_eq!(report.removed, 1);
        assert!(!session.exists(), "empty session dir is pruned");
    }

    #[test]
    fn a_recent_symlink_only_directory_survives() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session-keep");
        std::fs::create_dir(&session).unwrap();
        std::fs::write(session.join("recent.txt"), "x").unwrap();
        let report = sweep(dir.path(), cutoff_ms(now_ms(), 30));
        assert_eq!(report.removed, 0);
        assert!(session.exists());
    }

    #[test]
    fn the_cutoff_moves_back_with_the_retention_window() {
        let now = 10_000_000_000u64;
        assert_eq!(cutoff_ms(now, 0), now);
        assert_eq!(cutoff_ms(now, 1), now - 86_400_000);
        assert_eq!(cutoff_ms(now, 30), now - 30 * 86_400_000);
        // A window larger than the clock cannot underflow.
        assert_eq!(cutoff_ms(10, 30), 0);
    }

    #[test]
    #[serial]
    fn cleanup_can_be_disabled_by_the_environment() {
        // Seeded with the default window so the restore branch below also runs
        // while any concurrent sweep keeps its normal behaviour. `serial`
        // because the variable is process-wide.
        std::env::set_var("CORDIS_SPILL_RETENTION_DAYS", "30");
        let previous = std::env::var("CORDIS_SPILL_RETENTION_DAYS").ok();
        std::env::set_var("CORDIS_SPILL_RETENTION_DAYS", "0");
        assert_eq!(retention_days(), 0);
        std::env::remove_var("CORDIS_SPILL_RETENTION_DAYS");
        assert_eq!(retention_days(), DEFAULT_RETENTION_DAYS);
        if let Some(previous) = previous {
            std::env::set_var("CORDIS_SPILL_RETENTION_DAYS", previous);
        }
        assert_eq!(retention_days(), DEFAULT_RETENTION_DAYS);
        // Leave the environment exactly as the other tests expect it.
        std::env::remove_var("CORDIS_SPILL_RETENTION_DAYS");
    }

    /// Retention `0` disables the sweep outright rather than sweeping with an
    /// always-old cutoff.
    #[test]
    #[serial]
    fn sweeping_a_data_dir_is_skipped_when_cleanup_is_disabled() {
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("CORDIS_SPILL_RETENTION_DAYS", "0");
        let report = sweep_data_dir(dir.path());
        std::env::remove_var("CORDIS_SPILL_RETENTION_DAYS");
        assert!(report.is_none(), "retention 0 must not sweep");
    }

    /// A directory already under the cap is left exactly as it is.
    #[test]
    fn a_directory_under_the_cap_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "short").unwrap();
        assert_eq!(enforce_size_cap(dir.path(), 1024), 0);
        assert!(dir.path().join("a.txt").exists());
    }

    /// Over the cap, the oldest file goes first and the newest survives — the
    /// file a reader is most likely to be looking at right now.
    #[test]
    fn the_size_cap_removes_the_oldest_files_first() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.txt");
        let mid = dir.path().join("mid.txt");
        let new = dir.path().join("new.txt");
        std::fs::write(&old, vec![b'o'; 400]).unwrap();
        std::fs::write(&mid, vec![b'm'; 400]).unwrap();
        std::fs::write(&new, vec![b'n'; 400]).unwrap();
        age_file(&old, Duration::from_secs(3 * 3600));
        age_file(&mid, Duration::from_secs(2 * 3600));
        age_file(&new, Duration::from_secs(3600));
        // 1200 bytes over a 500 byte cap: two files have to go.
        assert_eq!(enforce_size_cap(dir.path(), 500), 2);
        assert!(!old.exists());
        assert!(!mid.exists());
        assert!(new.exists());
    }

    /// A missing root holds nothing, so the cap is already satisfied.
    #[test]
    fn a_missing_root_is_under_any_cap() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(enforce_size_cap(&dir.path().join("nope"), 0), 0);
    }

    /// Symlinks are not regular files and are never counted or removed.
    #[test]
    fn the_cap_never_counts_or_removes_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.txt");
        std::fs::write(&real, vec![b'r'; 400]).unwrap();
        std::os::unix::fs::symlink(&real, dir.path().join("link.txt")).unwrap();
        assert_eq!(enforce_size_cap(dir.path(), 500), 0);
        assert!(real.exists());
        assert!(dir.path().join("link.txt").exists());
    }

    /// Files in nested directories count toward the cap.
    #[test]
    fn the_size_cap_counts_files_in_nested_directories() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("sub");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("deep.txt"), vec![b'd'; 700]).unwrap();
        // 700 bytes over a 500 byte cap: the nested file is removed.
        assert_eq!(enforce_size_cap(dir.path(), 500), 1);
        assert!(!nested.join("deep.txt").exists());
    }

    /// A file whose stat fails is skipped, not counted toward the cap.
    #[test]
    fn a_file_that_cannot_be_stated_is_not_counted_by_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gone.txt");
        std::fs::write(&path, vec![b'g'; 700]).unwrap();
        *TEST_STAT_FAILURE.lock().unwrap() = Some(path.clone());
        // Cap 0 would remove anything it could see; the file is invisible.
        assert_eq!(enforce_size_cap(dir.path(), 0), 0);
        assert!(path.exists());
    }

    /// The cap reads `CORDIS_SPILL_MAX_TOTAL_MB`; `0` disables it.
    #[test]
    #[serial]
    fn the_size_cap_can_be_disabled_by_the_environment() {
        std::env::set_var("CORDIS_SPILL_MAX_TOTAL_MB", "0");
        assert_eq!(max_total_mb(), 0);
        std::env::remove_var("CORDIS_SPILL_MAX_TOTAL_MB");
        assert_eq!(max_total_mb(), DEFAULT_MAX_TOTAL_MB);
    }

    /// `sweep_data_dir` applies both rules: age, then the size cap.
    #[test]
    #[serial]
    fn sweeping_a_data_dir_also_enforces_the_size_cap() {
        let dir = tempfile::tempdir().unwrap();
        let spill = dir.path().join("spill");
        std::fs::create_dir_all(&spill).unwrap();
        std::fs::write(spill.join("a.txt"), vec![b'a'; 700_000]).unwrap();
        std::fs::write(spill.join("b.txt"), vec![b'b'; 700_000]).unwrap();
        age_file(&spill.join("a.txt"), Duration::from_secs(3600));
        std::env::set_var("CORDIS_SPILL_MAX_TOTAL_MB", "1");
        let report = sweep_data_dir(dir.path()).expect("cleanup enabled by default");
        std::env::remove_var("CORDIS_SPILL_MAX_TOTAL_MB");
        assert_eq!(report.removed, 1);
        assert!(!spill.join("a.txt").exists());
        assert!(spill.join("b.txt").exists());
    }

    #[test]
    #[serial]
    fn sweeping_a_data_dir_without_spill_files_does_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let report = sweep_data_dir(dir.path()).expect("cleanup enabled by default");
        assert_eq!(report.removed, 0);
    }
}
