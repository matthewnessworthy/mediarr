//! Rename execution engine for Mediarr.
//!
//! Takes a rename plan (list of source->dest pairs) and executes it safely.
//! Supports dry-run mode and three conflict resolution strategies. A move
//! batch runs up to 8 independent renames at once; copy and dry-run are
//! sequential. Entries that depend on each other, or whose target exists,
//! run afterwards in plan order. After a failure no new entry starts, and
//! results come back in plan order. Uses shared `safe_move` from `fs_util`
//! for cross-filesystem EXDEV handling.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use tracing::{debug, info, warn};

use crate::config::GeneralConfig;
use crate::error::{MediError, Result};
use crate::types::{ConflictStrategy, RenameOperation, RenameResult};

/// Fixed number of worker threads for independent moves (D-04).
const MOVE_WORKERS: usize = 8;

/// What a move worker did with one claimed entry.
enum WorkerOutcome {
    /// The move was attempted; the result records success or failure.
    Done(RenameResult),
    /// The target already exists; left for the sequential conflict code.
    Deferred,
}

/// A single entry in a rename plan: source -> dest.
#[derive(Debug, Clone)]
pub struct RenamePlanEntry {
    /// Original file path.
    pub source_path: PathBuf,
    /// Proposed destination path.
    pub dest_path: PathBuf,
}

/// A collection of rename operations to execute.
#[derive(Debug, Clone)]
pub struct RenamePlan {
    /// Ordered list of rename entries.
    pub entries: Vec<RenamePlanEntry>,
}

/// Rename execution engine.
///
/// Configurable with operation type (move/copy), conflict strategy, and
/// directory creation. Provides both dry-run (validation only) and execute
/// (actually rename files) modes.
pub struct Renamer {
    /// Whether to move or copy files.
    pub operation: RenameOperation,
    /// How to handle target path conflicts.
    pub conflict_strategy: ConflictStrategy,
    /// Whether to create target directories that don't exist.
    pub create_directories: bool,
}

impl Renamer {
    /// Create a new Renamer with explicit settings.
    pub fn new(
        operation: RenameOperation,
        conflict_strategy: ConflictStrategy,
        create_directories: bool,
    ) -> Self {
        Self {
            operation,
            conflict_strategy,
            create_directories,
        }
    }

    /// Create a Renamer from the general config section.
    pub fn from_config(config: &GeneralConfig) -> Self {
        Self::new(
            config.operation,
            config.conflict_strategy,
            config.create_directories,
        )
    }

    /// Validate a rename plan without touching the filesystem.
    ///
    /// Checks for conflicts (existing targets, duplicate destinations within
    /// the plan) and applies the configured conflict strategy to each entry.
    /// Returns a `RenameResult` for each entry showing what *would* happen.
    pub fn dry_run(&self, plan: &RenamePlan) -> Vec<RenameResult> {
        let mut results = Vec::with_capacity(plan.entries.len());
        let mut seen_dests: HashSet<String> = HashSet::new();
        let mut pending_sources = pending_source_counts(plan.entries.iter());

        for entry in &plan.entries {
            release_pending(&mut pending_sources, entry);
            if let Some(noop) = noop_result(entry) {
                seen_dests.insert(fold_key(&entry.dest_path));
                results.push(noop);
                continue;
            }
            match resolve_conflict(
                self.operation,
                self.conflict_strategy,
                entry,
                &seen_dests,
                &pending_sources,
            ) {
                ConflictResolution::Skip { error } => {
                    debug!(
                        source = %entry.source_path.display(),
                        dest = %entry.dest_path.display(),
                        "dry_run: {error}"
                    );
                    results.push(RenameResult {
                        source_path: entry.source_path.clone(),
                        dest_path: entry.dest_path.clone(),
                        success: false,
                        error: Some(error),
                    });
                }
                ConflictResolution::Proceed {
                    effective_dest,
                    overwrite,
                } => {
                    debug!(
                        source = %entry.source_path.display(),
                        dest = %effective_dest.display(),
                        overwrite,
                        "dry_run: would proceed"
                    );
                    seen_dests.insert(fold_key(&effective_dest));
                    results.push(RenameResult {
                        source_path: entry.source_path.clone(),
                        dest_path: effective_dest,
                        success: true,
                        error: None,
                    });
                }
            }
        }

        info!(entries = plan.entries.len(), "dry_run complete");
        results
    }

    /// Execute a rename plan, moving or copying files.
    ///
    /// A move runs up to `MOVE_WORKERS` (8) independent renames at once. A copy
    /// runs fully in plan order, like `dry_run`. Entries that depend on each
    /// other (one's target is another's source, or targets collide, compared
    /// case-insensitively), and entries whose target already exists, run
    /// afterwards in plan order through the conflict strategy.
    ///
    /// After a failure no new entry starts, entries already in flight finish,
    /// and the dependent group does not run. Results are in plan order;
    /// entries that never started are absent (RENM-05).
    pub fn execute(&self, plan: &RenamePlan) -> Vec<RenameResult> {
        let mut results: Vec<Option<RenameResult>> = plan.entries.iter().map(|_| None).collect();
        let mut seen_dests: HashSet<String> = HashSet::new();

        if self.operation == RenameOperation::Copy {
            let all: Vec<usize> = (0..plan.entries.len()).collect();
            self.execute_sequential(
                plan,
                &all,
                &mut seen_dests,
                &mut HashSet::new(),
                &mut results,
            );
        } else {
            self.execute_moves(plan, &mut seen_dests, &mut results);
        }

        let results: Vec<RenameResult> = results.into_iter().flatten().collect();
        info!(
            total = plan.entries.len(),
            completed = results.len(),
            "execute complete"
        );
        results
    }

    /// Move phase: partition in memory, run independent moves on worker
    /// threads, then run dependent and deferred entries in plan order.
    fn execute_moves(
        &self,
        plan: &RenamePlan,
        seen_dests: &mut HashSet<String>,
        results: &mut [Option<RenameResult>],
    ) {
        let keys: Vec<(String, String)> = plan
            .entries
            .iter()
            .map(|e| (fold_key(&e.source_path), fold_key(&e.dest_path)))
            .collect();
        let mut source_counts: HashMap<&str, usize> = HashMap::new();
        let mut dest_counts: HashMap<&str, usize> = HashMap::new();
        for (source, dest) in &keys {
            *source_counts.entry(source).or_insert(0) += 1;
            *dest_counts.entry(dest).or_insert(0) += 1;
        }
        let count = |map: &HashMap<&str, usize>, key: &str| map.get(key).copied().unwrap_or(0);

        let mut safe = Vec::new();
        let mut sequential = Vec::new();
        for (i, entry) in plan.entries.iter().enumerate() {
            if let Some(noop) = noop_result(entry) {
                seen_dests.insert(keys[i].1.clone());
                results[i] = Some(noop);
                continue;
            }
            let (source, dest) = (keys[i].0.as_str(), keys[i].1.as_str());
            // A case-only rename is its own source and dest; don't count it twice.
            let own = usize::from(source == dest);
            let independent = count(&dest_counts, dest) == 1
                && count(&source_counts, source) == 1
                && count(&source_counts, dest) - own == 0
                && count(&dest_counts, source) - own == 0;
            if independent {
                safe.push(i);
            } else {
                sequential.push(i);
            }
        }

        let next = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let ensured = Mutex::new(HashSet::new());
        let workers = MOVE_WORKERS.min(safe.len());
        let mut failed = false;
        let outcomes = if workers <= 1 {
            self.move_worker(plan, &safe, &next, &stop, &ensured)
        } else {
            std::thread::scope(|scope| {
                let handles: Vec<_> = (0..workers)
                    .map(|_| scope.spawn(|| self.move_worker(plan, &safe, &next, &stop, &ensured)))
                    .collect();
                let mut all = Vec::new();
                for handle in handles {
                    match handle.join() {
                        Ok(outcomes) => all.extend(outcomes),
                        Err(_) => {
                            warn!("move worker panicked");
                            stop.store(true, Ordering::Relaxed);
                            failed = true;
                        }
                    }
                }
                all
            })
        };

        for (i, outcome) in outcomes {
            match outcome {
                WorkerOutcome::Done(result) => {
                    if result.success {
                        seen_dests.insert(fold_key(&result.dest_path));
                    } else {
                        failed = true;
                    }
                    results[i] = Some(result);
                }
                WorkerOutcome::Deferred => sequential.push(i),
            }
        }
        if failed {
            return;
        }

        sequential.sort_unstable();
        let mut ensured_dirs = ensured.into_inner().unwrap_or_else(PoisonError::into_inner);
        self.execute_sequential(plan, &sequential, seen_dests, &mut ensured_dirs, results);
    }

    /// Worker loop for independent moves. Claims entries until none are left
    /// or another worker failed. An entry whose target already exists is
    /// deferred untouched to the sequential conflict code.
    fn move_worker(
        &self,
        plan: &RenamePlan,
        safe: &[usize],
        next: &AtomicUsize,
        stop: &AtomicBool,
        ensured: &Mutex<HashSet<PathBuf>>,
    ) -> Vec<(usize, WorkerOutcome)> {
        let mut outcomes = Vec::new();
        loop {
            let Some(&i) = safe.get(next.fetch_add(1, Ordering::Relaxed)) else {
                return outcomes;
            };
            if stop.load(Ordering::Relaxed) {
                return outcomes;
            }
            let entry = &plan.entries[i];
            if entry.dest_path.exists() {
                outcomes.push((i, WorkerOutcome::Deferred));
                continue;
            }
            let failure = |error: String| RenameResult {
                source_path: entry.source_path.clone(),
                dest_path: entry.dest_path.clone(),
                success: false,
                error: Some(error),
            };

            if self.create_directories {
                if let Some(parent) = entry.dest_path.parent() {
                    let already_exists = parent.as_os_str().is_empty()
                        || entry.source_path.parent() == Some(parent)
                        || ensured
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .contains(parent);
                    if !already_exists {
                        if let Err(e) = std::fs::create_dir_all(parent) {
                            let error = format!("failed to create directory: {e}");
                            outcomes.push((i, WorkerOutcome::Done(failure(error))));
                            stop.store(true, Ordering::Relaxed);
                            return outcomes;
                        }
                        ensured
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .insert(parent.to_path_buf());
                    }
                }
            }

            match crate::fs_util::safe_move(&entry.source_path, &entry.dest_path) {
                Ok(()) => {
                    info!(
                        source = %entry.source_path.display(),
                        dest = %entry.dest_path.display(),
                        "moved file successfully"
                    );
                    outcomes.push((
                        i,
                        WorkerOutcome::Done(RenameResult {
                            source_path: entry.source_path.clone(),
                            dest_path: entry.dest_path.clone(),
                            success: true,
                            error: None,
                        }),
                    ));
                }
                Err(e) => {
                    warn!(
                        source = %entry.source_path.display(),
                        dest = %entry.dest_path.display(),
                        error = %e,
                        "move failed"
                    );
                    outcomes.push((i, WorkerOutcome::Done(failure(format!("{e}")))));
                    stop.store(true, Ordering::Relaxed);
                    return outcomes;
                }
            }
        }
    }

    /// Run the given entries one at a time in the given order, resolving
    /// conflicts with the configured strategy. Stops at the first failure.
    fn execute_sequential(
        &self,
        plan: &RenamePlan,
        indices: &[usize],
        seen_dests: &mut HashSet<String>,
        ensured_dirs: &mut HashSet<PathBuf>,
        results: &mut [Option<RenameResult>],
    ) {
        let mut pending_sources = pending_source_counts(indices.iter().map(|&i| &plan.entries[i]));

        for &i in indices {
            let entry = &plan.entries[i];
            release_pending(&mut pending_sources, entry);
            if let Some(noop) = noop_result(entry) {
                seen_dests.insert(fold_key(&entry.dest_path));
                results[i] = Some(noop);
                continue;
            }

            // Determine effective destination via shared conflict-resolution logic.
            let (effective_dest, overwrite) = match resolve_conflict(
                self.operation,
                self.conflict_strategy,
                entry,
                seen_dests,
                &pending_sources,
            ) {
                ConflictResolution::Skip { error } => {
                    info!(
                        source = %entry.source_path.display(),
                        dest = %entry.dest_path.display(),
                        "{error}"
                    );
                    results[i] = Some(RenameResult {
                        source_path: entry.source_path.clone(),
                        dest_path: entry.dest_path.clone(),
                        success: false,
                        error: Some(error),
                    });
                    continue;
                }
                ConflictResolution::Proceed {
                    effective_dest,
                    overwrite,
                } => (effective_dest, overwrite),
            };

            // Overwrite strategy may need to remove the existing file before move/copy.
            if overwrite && effective_dest.exists() {
                debug!(
                    dest = %effective_dest.display(),
                    "overwriting existing target"
                );
                if let Err(e) = std::fs::remove_file(&effective_dest) {
                    warn!(
                        dest = %effective_dest.display(),
                        error = %e,
                        "failed to remove existing target for overwrite"
                    );
                    results[i] = Some(RenameResult {
                        source_path: entry.source_path.clone(),
                        dest_path: effective_dest,
                        success: false,
                        error: Some(format!("overwrite failed: {e}")),
                    });
                    break;
                }
            }

            // Create target directories if configured
            if self.create_directories {
                if let Some(parent) = effective_dest.parent() {
                    // Each skipped mkdir saves one network round-trip (~22 ms on SMB).
                    let already_exists = parent.as_os_str().is_empty()
                        || entry.source_path.parent() == Some(parent)
                        || ensured_dirs.contains(parent);
                    if !already_exists {
                        if let Err(e) = std::fs::create_dir_all(parent) {
                            results[i] = Some(RenameResult {
                                source_path: entry.source_path.clone(),
                                dest_path: effective_dest,
                                success: false,
                                error: Some(format!("failed to create directory: {e}")),
                            });
                            break;
                        }
                        ensured_dirs.insert(parent.to_path_buf());
                    }
                }
            }

            // Perform the operation
            match self.operation {
                RenameOperation::Move => {
                    match crate::fs_util::safe_move(&entry.source_path, &effective_dest) {
                        Ok(()) => {
                            info!(
                                source = %entry.source_path.display(),
                                dest = %effective_dest.display(),
                                "moved file successfully"
                            );
                            seen_dests.insert(fold_key(&effective_dest));
                            results[i] = Some(RenameResult {
                                source_path: entry.source_path.clone(),
                                dest_path: effective_dest,
                                success: true,
                                error: None,
                            });
                        }
                        Err(e) => {
                            warn!(
                                source = %entry.source_path.display(),
                                dest = %effective_dest.display(),
                                error = %e,
                                "move failed"
                            );
                            results[i] = Some(RenameResult {
                                source_path: entry.source_path.clone(),
                                dest_path: effective_dest,
                                success: false,
                                error: Some(format!("{e}")),
                            });
                            break; // Stop on first failure (RENM-05)
                        }
                    }
                }
                RenameOperation::Copy => {
                    match std::fs::copy(&entry.source_path, &effective_dest) {
                        Ok(_) => {
                            if let Err(error_msg) = verify_copy(&entry.source_path, &effective_dest)
                            {
                                results[i] = Some(RenameResult {
                                    source_path: entry.source_path.clone(),
                                    dest_path: effective_dest,
                                    success: false,
                                    error: Some(error_msg),
                                });
                                break;
                            }
                            info!(
                                source = %entry.source_path.display(),
                                dest = %effective_dest.display(),
                                "copied file successfully"
                            );
                            seen_dests.insert(fold_key(&effective_dest));
                            results[i] = Some(RenameResult {
                                source_path: entry.source_path.clone(),
                                dest_path: effective_dest,
                                success: true,
                                error: None,
                            });
                        }
                        Err(e) => {
                            warn!(
                                source = %entry.source_path.display(),
                                dest = %effective_dest.display(),
                                error = %e,
                                "copy failed"
                            );
                            results[i] = Some(RenameResult {
                                source_path: entry.source_path.clone(),
                                dest_path: effective_dest,
                                success: false,
                                error: Some(format!("{e}")),
                            });
                            break; // Stop on first failure (RENM-05)
                        }
                    }
                }
            }
        }
    }
}

/// Verify a completed copy by comparing source and destination sizes.
///
/// Returns `Ok(())` on a clean copy. Returns an `Err(String)` describing the
/// failure if either file's metadata is unreadable or the sizes differ. On
/// size mismatch, the partial destination is removed (best-effort) so the
/// caller does not have to clean up.
fn verify_copy(src: &Path, dest: &Path) -> std::result::Result<(), String> {
    let src_size = std::fs::metadata(src)
        .map_err(|e| format!("copy verify failed: {e}"))?
        .len();
    let dest_size = std::fs::metadata(dest)
        .map_err(|e| format!("copy verify failed: {e}"))?
        .len();
    if src_size != dest_size {
        let _ = std::fs::remove_file(dest);
        return Err("copy verification failed: size mismatch".into());
    }
    Ok(())
}

/// A plan entry whose destination is exactly its source is a successful no-op:
/// no filesystem call is made, so no strategy can touch the file.
fn noop_result(entry: &RenamePlanEntry) -> Option<RenameResult> {
    (entry.dest_path == entry.source_path).then(|| RenameResult {
        source_path: entry.source_path.clone(),
        dest_path: entry.source_path.clone(),
        success: true,
        error: None,
    })
}

/// Case-folded path key; macOS and SMB shares are case-insensitive.
fn fold_key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

/// Count the folded source paths of the entries a run will still process.
fn pending_source_counts<'a>(
    entries: impl Iterator<Item = &'a RenamePlanEntry>,
) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    for entry in entries {
        *counts.entry(fold_key(&entry.source_path)).or_insert(0) += 1;
    }
    counts
}

/// Remove an entry's own source from the pending counts as it is processed.
fn release_pending(pending: &mut HashMap<String, usize>, entry: &RenamePlanEntry) {
    if let Some(count) = pending.get_mut(&fold_key(&entry.source_path)) {
        *count = count.saturating_sub(1);
    }
}

/// Outcome of conflict resolution for a single rename entry.
///
/// Centralizes the decision tree shared between `dry_run` and `execute` so
/// the two paths can never silently diverge.
enum ConflictResolution {
    /// Proceed with the rename. `overwrite` indicates the target exists on
    /// disk and must be removed before move/copy (only set under
    /// `ConflictStrategy::Overwrite`).
    Proceed {
        effective_dest: PathBuf,
        overwrite: bool,
    },
    /// Skip this entry; record the given error message in the result.
    Skip { error: String },
}

/// Decide how to handle a potential conflict for one entry, given the
/// configured strategy, the case-folded destinations already claimed in this
/// batch, and the case-folded sources of entries not yet processed.
///
/// A destination that exists but is the source file itself (a case-only rename
/// on a case-insensitive filesystem) is never a conflict for a move, so
/// `Overwrite` can never remove the source. A copy onto itself would truncate
/// the file, so it is skipped.
///
/// `Overwrite` never removes a file this batch placed (a claimed destination,
/// compared case-insensitively) or a file another pending entry still has to
/// rename; both are skipped instead.
fn resolve_conflict(
    operation: RenameOperation,
    strategy: ConflictStrategy,
    entry: &RenamePlanEntry,
    seen_dests: &HashSet<String>,
    pending_sources: &HashMap<String, usize>,
) -> ConflictResolution {
    let dest_key = fold_key(&entry.dest_path);
    let dest_exists = entry.dest_path.exists();
    let claimed = seen_dests.contains(&dest_key);

    if dest_exists
        && !claimed
        && same_file::is_same_file(&entry.source_path, &entry.dest_path).unwrap_or(false)
    {
        return match operation {
            RenameOperation::Move => ConflictResolution::Proceed {
                effective_dest: entry.dest_path.clone(),
                overwrite: false,
            },
            RenameOperation::Copy => ConflictResolution::Skip {
                error: "skipped: destination is the source file".into(),
            },
        };
    }

    let conflict = dest_exists || claimed;

    if !conflict {
        return ConflictResolution::Proceed {
            effective_dest: entry.dest_path.clone(),
            overwrite: false,
        };
    }

    match strategy {
        ConflictStrategy::Skip => ConflictResolution::Skip {
            error: "skipped: target already exists".into(),
        },
        ConflictStrategy::Overwrite if claimed => ConflictResolution::Skip {
            error: "skipped: another file in this batch already uses this name".into(),
        },
        ConflictStrategy::Overwrite if pending_sources.get(&dest_key).is_some_and(|&n| n > 0) => {
            ConflictResolution::Skip {
                error: "skipped: target is still waiting to be renamed in this batch".into(),
            }
        }
        ConflictStrategy::Overwrite => ConflictResolution::Proceed {
            effective_dest: entry.dest_path.clone(),
            overwrite: true,
        },
        ConflictStrategy::NumericSuffix => {
            match resolve_numeric_suffix(&entry.dest_path, seen_dests) {
                Ok(suffixed) => ConflictResolution::Proceed {
                    effective_dest: suffixed,
                    overwrite: false,
                },
                Err(e) => ConflictResolution::Skip {
                    error: e.to_string(),
                },
            }
        }
    }
}

/// Find the next available numeric-suffixed path to avoid conflicts.
///
/// Given a path like `/dest/Movie.mkv`, tries `/dest/Movie (1).mkv`,
/// `/dest/Movie (2).mkv`, etc. up to 99. Returns the first non-existing path.
///
/// Returns `MediError::ConflictResolutionExhausted` if all 99 suffixes are taken.
fn resolve_numeric_suffix(dest: &Path, seen: &HashSet<String>) -> Result<PathBuf> {
    let parent = dest.parent().unwrap_or_else(|| Path::new(""));
    let stem = dest.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = dest.extension().and_then(|e| e.to_str());

    for i in 1..=99 {
        let filename = match ext {
            Some(e) => format!("{stem} ({i}).{e}"),
            None => format!("{stem} ({i})"),
        };
        let candidate = parent.join(&filename);
        if !candidate.exists() && !seen.contains(&fold_key(&candidate)) {
            return Ok(candidate);
        }
    }

    // Exhausted all 99 suffixes -- return error instead of silent overwrite
    Err(MediError::ConflictResolutionExhausted {
        path: dest.to_path_buf(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn dir_entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    // -----------------------------------------------------------------------
    // Source-is-destination guards (D-06)
    // -----------------------------------------------------------------------

    #[test]
    fn execute_source_equals_dest_is_noop_for_every_strategy() {
        for strategy in [
            ConflictStrategy::Skip,
            ConflictStrategy::Overwrite,
            ConflictStrategy::NumericSuffix,
        ] {
            let dir = TempDir::new().unwrap();
            let file = dir.path().join("Show - S01E01.mkv");
            std::fs::write(&file, b"episode").unwrap();

            let plan = RenamePlan {
                entries: vec![RenamePlanEntry {
                    source_path: file.clone(),
                    dest_path: file.clone(),
                }],
            };
            let results = Renamer::new(RenameOperation::Move, strategy, true).execute(&plan);

            assert_eq!(results.len(), 1);
            assert!(results[0].success, "{strategy:?}: {:?}", results[0].error);
            assert_eq!(results[0].dest_path, file);
            assert_eq!(std::fs::read(&file).unwrap(), b"episode", "{strategy:?}");
            assert_eq!(dir_entries(dir.path()), vec!["Show - S01E01.mkv"]);
        }
    }

    #[test]
    fn dry_run_source_equals_dest_is_noop_success() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("Show - S01E01.mkv");
        std::fs::write(&file, b"episode").unwrap();

        let plan = RenamePlan {
            entries: vec![RenamePlanEntry {
                source_path: file.clone(),
                dest_path: file.clone(),
            }],
        };
        let results =
            Renamer::new(RenameOperation::Move, ConflictStrategy::Skip, true).dry_run(&plan);

        assert_eq!(results.len(), 1);
        assert!(results[0].success);
        assert_eq!(results[0].dest_path, file);
    }

    #[test]
    fn overwrite_case_only_rename_never_deletes_source() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("the son - s01e01.mkv");
        std::fs::write(&src, b"original bytes").unwrap();
        let dest = dir.path().join("The Son - S01E01.mkv");

        let plan = RenamePlan {
            entries: vec![RenamePlanEntry {
                source_path: src,
                dest_path: dest.clone(),
            }],
        };
        let results =
            Renamer::new(RenameOperation::Move, ConflictStrategy::Overwrite, true).execute(&plan);

        assert!(results[0].success, "{:?}", results[0].error);
        assert_eq!(dir_entries(dir.path()), vec!["The Son - S01E01.mkv"]);
        assert_eq!(std::fs::read(&dest).unwrap(), b"original bytes");
    }

    #[test]
    fn copy_onto_same_file_is_skipped_and_source_untouched() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("a.mkv");
        std::fs::write(&src, b"original bytes").unwrap();
        // A hard link is the same file under another name on every filesystem.
        let dest = dir.path().join("b.mkv");
        std::fs::hard_link(&src, &dest).unwrap();

        let plan = RenamePlan {
            entries: vec![RenamePlanEntry {
                source_path: src.clone(),
                dest_path: dest,
            }],
        };
        let results =
            Renamer::new(RenameOperation::Copy, ConflictStrategy::Overwrite, true).execute(&plan);

        assert!(!results[0].success);
        assert_eq!(std::fs::read(&src).unwrap(), b"original bytes");
    }

    // -----------------------------------------------------------------------
    // Directory creation short-circuit (D-05)
    // -----------------------------------------------------------------------

    #[test]
    fn execute_same_dir_rename_with_create_directories_succeeds() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("a.mkv");
        std::fs::write(&src, b"a").unwrap();
        let dest = dir.path().join("B.mkv");

        let plan = RenamePlan {
            entries: vec![RenamePlanEntry {
                source_path: src.clone(),
                dest_path: dest.clone(),
            }],
        };
        let results =
            Renamer::new(RenameOperation::Move, ConflictStrategy::Skip, true).execute(&plan);

        assert!(results[0].success);
        assert!(dest.exists());
        assert!(!src.exists());
        assert_eq!(dir_entries(dir.path()), vec!["B.mkv"]);
    }

    #[test]
    fn execute_batch_into_same_new_dir_moves_all() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("new").join("Show");
        let entries = (1..=3)
            .map(|i| {
                let src = dir.path().join(format!("src{i}.mkv"));
                std::fs::write(&src, b"x").unwrap();
                RenamePlanEntry {
                    source_path: src,
                    dest_path: target.join(format!("x{i}.mkv")),
                }
            })
            .collect();
        let plan = RenamePlan { entries };

        let results =
            Renamer::new(RenameOperation::Move, ConflictStrategy::Skip, true).execute(&plan);

        assert_eq!(results.len(), 3);
        assert!(results.iter().all(|r| r.success));
        for i in 1..=3 {
            assert!(target.join(format!("x{i}.mkv")).exists());
        }
    }

    #[test]
    fn execute_create_directories_false_same_dir_rename_succeeds() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("a.mkv");
        std::fs::write(&src, b"a").unwrap();
        let dest = dir.path().join("B.mkv");

        let plan = RenamePlan {
            entries: vec![RenamePlanEntry {
                source_path: src,
                dest_path: dest.clone(),
            }],
        };
        let results =
            Renamer::new(RenameOperation::Move, ConflictStrategy::Skip, false).execute(&plan);

        assert!(results[0].success);
        assert!(dest.exists());
    }

    // -----------------------------------------------------------------------
    // Dry-run tests
    // -----------------------------------------------------------------------

    #[test]
    fn dry_run_valid_plan_returns_ok_without_creating_files() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("movie.mkv");
        std::fs::write(&src, b"video content").unwrap();

        let dest = dir.path().join("output").join("Movie.mkv");

        let renamer = Renamer::new(RenameOperation::Move, ConflictStrategy::Skip, true);

        let plan = RenamePlan {
            entries: vec![RenamePlanEntry {
                source_path: src,
                dest_path: dest.clone(),
            }],
        };

        let results = renamer.dry_run(&plan);
        assert_eq!(results.len(), 1);
        assert!(results[0].success);
        // Dry run must NOT create the output directory or file
        assert!(!dest.exists());
        assert!(!dest.parent().unwrap().exists());
    }

    #[test]
    fn dry_run_detects_conflict_when_target_exists() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("movie.mkv");
        std::fs::write(&src, b"source").unwrap();
        let dest = dir.path().join("existing.mkv");
        std::fs::write(&dest, b"existing").unwrap();

        let renamer = Renamer::new(RenameOperation::Move, ConflictStrategy::Skip, true);

        let plan = RenamePlan {
            entries: vec![RenamePlanEntry {
                source_path: src,
                dest_path: dest,
            }],
        };

        let results = renamer.dry_run(&plan);
        assert_eq!(results.len(), 1);
        assert!(!results[0].success);
        assert!(results[0].error.as_ref().unwrap().contains("skipped"));
    }

    #[test]
    fn dry_run_detects_duplicate_targets_in_plan() {
        let dir = TempDir::new().unwrap();
        let src1 = dir.path().join("movie1.mkv");
        let src2 = dir.path().join("movie2.mkv");
        std::fs::write(&src1, b"vid1").unwrap();
        std::fs::write(&src2, b"vid2").unwrap();

        let shared_dest = dir.path().join("output.mkv");

        let renamer = Renamer::new(RenameOperation::Move, ConflictStrategy::Skip, true);

        let plan = RenamePlan {
            entries: vec![
                RenamePlanEntry {
                    source_path: src1,
                    dest_path: shared_dest.clone(),
                },
                RenamePlanEntry {
                    source_path: src2,
                    dest_path: shared_dest,
                },
            ],
        };

        let results = renamer.dry_run(&plan);
        assert_eq!(results.len(), 2);
        // First should succeed, second should be skipped (duplicate)
        assert!(results[0].success);
        assert!(!results[1].success);
        assert!(results[1].error.as_ref().unwrap().contains("skipped"));
    }

    #[test]
    fn dry_run_with_numeric_suffix_computes_suffixed_path() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("movie.mkv");
        std::fs::write(&src, b"source").unwrap();
        let dest = dir.path().join("existing.mkv");
        std::fs::write(&dest, b"existing").unwrap();

        let renamer = Renamer::new(RenameOperation::Move, ConflictStrategy::NumericSuffix, true);

        let plan = RenamePlan {
            entries: vec![RenamePlanEntry {
                source_path: src,
                dest_path: dest.clone(),
            }],
        };

        let results = renamer.dry_run(&plan);
        assert_eq!(results.len(), 1);
        assert!(results[0].success);
        // Should have resolved to "existing (1).mkv"
        let expected_suffix = dir.path().join("existing (1).mkv");
        assert_eq!(results[0].dest_path, expected_suffix);
    }

    // -----------------------------------------------------------------------
    // Execute - Move tests
    // -----------------------------------------------------------------------

    #[test]
    fn execute_moves_file_to_destination() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("movie.mkv");
        std::fs::write(&src, b"video data").unwrap();
        let dest = dir.path().join("renamed-movie.mkv");

        let renamer = Renamer::new(RenameOperation::Move, ConflictStrategy::Skip, true);

        let plan = RenamePlan {
            entries: vec![RenamePlanEntry {
                source_path: src.clone(),
                dest_path: dest.clone(),
            }],
        };

        let results = renamer.execute(&plan);
        assert_eq!(results.len(), 1);
        assert!(results[0].success);
        assert!(!src.exists(), "source should no longer exist after Move");
        assert!(dest.exists(), "dest should exist after Move");
        assert_eq!(std::fs::read(&dest).unwrap(), b"video data");
    }

    #[test]
    fn execute_creates_target_directory() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("movie.mkv");
        std::fs::write(&src, b"content").unwrap();
        let dest = dir.path().join("nested").join("deep").join("Movie.mkv");

        let renamer = Renamer::new(RenameOperation::Move, ConflictStrategy::Skip, true);

        let plan = RenamePlan {
            entries: vec![RenamePlanEntry {
                source_path: src,
                dest_path: dest.clone(),
            }],
        };

        let results = renamer.execute(&plan);
        assert_eq!(results.len(), 1);
        assert!(results[0].success);
        assert!(dest.exists());
    }

    #[test]
    fn execute_source_gone_after_move() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("source.mkv");
        std::fs::write(&src, b"data").unwrap();
        let dest = dir.path().join("dest.mkv");

        let renamer = Renamer::new(RenameOperation::Move, ConflictStrategy::Skip, true);

        let plan = RenamePlan {
            entries: vec![RenamePlanEntry {
                source_path: src.clone(),
                dest_path: dest,
            }],
        };

        renamer.execute(&plan);
        assert!(!src.exists(), "source file must not exist after move");
    }

    // -----------------------------------------------------------------------
    // Execute - Copy tests
    // -----------------------------------------------------------------------

    #[test]
    fn execute_copy_leaves_source_in_place() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("movie.mkv");
        std::fs::write(&src, b"video data").unwrap();
        let dest = dir.path().join("Copy.mkv");

        let renamer = Renamer::new(RenameOperation::Copy, ConflictStrategy::Skip, true);

        let plan = RenamePlan {
            entries: vec![RenamePlanEntry {
                source_path: src.clone(),
                dest_path: dest.clone(),
            }],
        };

        let results = renamer.execute(&plan);
        assert_eq!(results.len(), 1);
        assert!(results[0].success);
        assert!(src.exists(), "source must still exist after Copy");
        assert!(dest.exists(), "dest must exist after Copy");
        assert_eq!(std::fs::read(&dest).unwrap(), b"video data");
    }

    #[test]
    fn execute_copy_verifies_file_sizes_match() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("movie.mkv");
        std::fs::write(&src, b"video data for size check").unwrap();
        let dest = dir.path().join("Copied.mkv");

        let renamer = Renamer::new(RenameOperation::Copy, ConflictStrategy::Skip, true);

        let plan = RenamePlan {
            entries: vec![RenamePlanEntry {
                source_path: src.clone(),
                dest_path: dest.clone(),
            }],
        };

        let results = renamer.execute(&plan);
        assert!(results[0].success);
        // Verify sizes match
        let src_size = std::fs::metadata(&src).unwrap().len();
        let dest_size = std::fs::metadata(&dest).unwrap().len();
        assert_eq!(src_size, dest_size);
    }

    // -----------------------------------------------------------------------
    // Conflict resolution tests
    // -----------------------------------------------------------------------

    #[test]
    fn conflict_skip_leaves_existing_file_untouched() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("movie.mkv");
        std::fs::write(&src, b"new content").unwrap();
        let dest = dir.path().join("existing.mkv");
        std::fs::write(&dest, b"original content").unwrap();

        let renamer = Renamer::new(RenameOperation::Move, ConflictStrategy::Skip, true);

        let plan = RenamePlan {
            entries: vec![RenamePlanEntry {
                source_path: src.clone(),
                dest_path: dest.clone(),
            }],
        };

        let results = renamer.execute(&plan);
        assert_eq!(results.len(), 1);
        assert!(!results[0].success);
        assert!(results[0].error.as_ref().unwrap().contains("skipped"));
        // Existing file content unchanged
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "original content");
        // Source still exists (was not moved)
        assert!(src.exists());
    }

    #[test]
    fn conflict_overwrite_replaces_existing_file() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("movie.mkv");
        std::fs::write(&src, b"new content").unwrap();
        let dest = dir.path().join("existing.mkv");
        std::fs::write(&dest, b"old content").unwrap();

        let renamer = Renamer::new(RenameOperation::Move, ConflictStrategy::Overwrite, true);

        let plan = RenamePlan {
            entries: vec![RenamePlanEntry {
                source_path: src,
                dest_path: dest.clone(),
            }],
        };

        let results = renamer.execute(&plan);
        assert_eq!(results.len(), 1);
        assert!(results[0].success);
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "new content");
    }

    #[test]
    fn conflict_numeric_suffix_appends_number() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("new-movie.mkv");
        std::fs::write(&src, b"new data").unwrap();
        let dest = dir.path().join("target.mkv");
        std::fs::write(&dest, b"existing data").unwrap();

        let renamer = Renamer::new(RenameOperation::Move, ConflictStrategy::NumericSuffix, true);

        let plan = RenamePlan {
            entries: vec![RenamePlanEntry {
                source_path: src,
                dest_path: dest.clone(),
            }],
        };

        let results = renamer.execute(&plan);
        assert_eq!(results.len(), 1);
        assert!(results[0].success);
        // Original still intact
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "existing data");
        // New file at suffixed path
        let suffixed = dir.path().join("target (1).mkv");
        assert!(suffixed.exists());
        assert_eq!(std::fs::read_to_string(&suffixed).unwrap(), "new data");
        assert_eq!(results[0].dest_path, suffixed);
    }

    #[test]
    fn conflict_numeric_suffix_increments_past_existing() {
        let dir = TempDir::new().unwrap();
        // Distinct name: "movie.mkv" and "Movie.mkv" are one file on case-insensitive filesystems.
        let src = dir.path().join("source.mkv");
        std::fs::write(&src, b"data").unwrap();
        let dest = dir.path().join("Movie.mkv");
        std::fs::write(&dest, b"original").unwrap();
        // Also create (1) so it has to go to (2)
        let suffix1 = dir.path().join("Movie (1).mkv");
        std::fs::write(&suffix1, b"first copy").unwrap();

        let renamer = Renamer::new(RenameOperation::Move, ConflictStrategy::NumericSuffix, true);

        let plan = RenamePlan {
            entries: vec![RenamePlanEntry {
                source_path: src,
                dest_path: dest,
            }],
        };

        let results = renamer.execute(&plan);
        assert!(results[0].success);
        let suffix2 = dir.path().join("Movie (2).mkv");
        assert!(suffix2.exists());
        assert_eq!(results[0].dest_path, suffix2);
    }

    // -----------------------------------------------------------------------
    // Copy + conflict strategy tests
    // -----------------------------------------------------------------------

    #[test]
    fn copy_overwrite_preserves_source_and_replaces_dest() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("movie.mkv");
        std::fs::write(&src, b"new content").unwrap();
        let dest = dir.path().join("existing.mkv");
        std::fs::write(&dest, b"old content").unwrap();

        let renamer = Renamer::new(RenameOperation::Copy, ConflictStrategy::Overwrite, true);

        let plan = RenamePlan {
            entries: vec![RenamePlanEntry {
                source_path: src.clone(),
                dest_path: dest.clone(),
            }],
        };

        let results = renamer.execute(&plan);
        assert_eq!(results.len(), 1);
        assert!(results[0].success);
        assert!(src.exists(), "source must still exist after Copy+Overwrite");
        assert_eq!(std::fs::read(&src).unwrap(), b"new content");
        assert_eq!(std::fs::read(&dest).unwrap(), b"new content");
    }

    #[test]
    fn copy_numeric_suffix_preserves_source_and_creates_suffixed_copy() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("movie.mkv");
        std::fs::write(&src, b"source data").unwrap();
        let dest = dir.path().join("target.mkv");
        std::fs::write(&dest, b"existing data").unwrap();

        let renamer = Renamer::new(RenameOperation::Copy, ConflictStrategy::NumericSuffix, true);

        let plan = RenamePlan {
            entries: vec![RenamePlanEntry {
                source_path: src.clone(),
                dest_path: dest.clone(),
            }],
        };

        let results = renamer.execute(&plan);
        assert_eq!(results.len(), 1);
        assert!(results[0].success);
        assert!(
            src.exists(),
            "source must still exist after Copy+NumericSuffix"
        );
        assert_eq!(std::fs::read(&src).unwrap(), b"source data");
        // Original dest untouched
        assert_eq!(std::fs::read(&dest).unwrap(), b"existing data");
        // Suffixed copy created
        let suffixed = dir.path().join("target (1).mkv");
        assert!(suffixed.exists());
        assert_eq!(std::fs::read(&suffixed).unwrap(), b"source data");
        assert_eq!(results[0].dest_path, suffixed);
    }

    // -----------------------------------------------------------------------
    // Batch tests
    // -----------------------------------------------------------------------

    #[test]
    fn move_failure_reports_entry_and_skips_sequential_group() {
        let dir = TempDir::new().unwrap();
        let p = |name: &str| dir.path().join(name);
        std::fs::write(p("file1.mkv"), b"data1").unwrap();
        std::fs::write(p("file3.mkv"), b"data3").unwrap();
        std::fs::write(p("C.mkv"), b"bytes C").unwrap();
        std::fs::write(p("D.mkv"), b"bytes D").unwrap();
        let plan = RenamePlan {
            entries: vec![
                entry(&p("file1.mkv"), &p("dest1.mkv")),
                entry(&p("nonexistent.mkv"), &p("dest2.mkv")),
                entry(&p("file3.mkv"), &p("dest3.mkv")),
                entry(&p("C.mkv"), &p("D.mkv")),
                entry(&p("D.mkv"), &p("E.mkv")),
            ],
        };

        let results =
            Renamer::new(RenameOperation::Move, ConflictStrategy::Skip, true).execute(&plan);

        let missing = results
            .iter()
            .find(|r| r.source_path == p("nonexistent.mkv"))
            .expect("failed entry is reported");
        assert!(!missing.success);
        assert!(!results
            .iter()
            .any(|r| r.source_path == p("C.mkv") || r.source_path == p("D.mkv")));
        assert_eq!(std::fs::read(p("C.mkv")).unwrap(), b"bytes C");
        assert_eq!(std::fs::read(p("D.mkv")).unwrap(), b"bytes D");
        assert!(!p("E.mkv").exists());
        for r in results.iter().filter(|r| r.success) {
            assert!(r.dest_path.exists());
            assert!(!r.source_path.exists());
        }
        for e in &plan.entries {
            if !results.iter().any(|r| r.source_path == e.source_path) {
                assert!(e.source_path.exists() || e.source_path == p("nonexistent.mkv"));
            }
        }
        let indices: Vec<usize> = results
            .iter()
            .map(|r| {
                plan.entries
                    .iter()
                    .position(|e| e.source_path == r.source_path)
                    .unwrap()
            })
            .collect();
        assert!(indices.windows(2).all(|w| w[0] < w[1]), "{indices:?}");
    }

    #[test]
    fn copy_batch_stops_at_first_failure_like_before() {
        let dir = TempDir::new().unwrap();
        let src1 = dir.path().join("file1.mkv");
        let src3 = dir.path().join("file3.mkv");
        std::fs::write(&src1, b"data1").unwrap();
        std::fs::write(&src3, b"data3").unwrap();
        let plan = RenamePlan {
            entries: vec![
                entry(&src1, &dir.path().join("dest1.mkv")),
                entry(
                    &dir.path().join("nonexistent.mkv"),
                    &dir.path().join("dest2.mkv"),
                ),
                entry(&src3, &dir.path().join("dest3.mkv")),
            ],
        };

        let results =
            Renamer::new(RenameOperation::Copy, ConflictStrategy::Skip, true).execute(&plan);

        assert_eq!(results.len(), 2);
        assert!(results[0].success);
        assert!(!results[1].success);
        assert!(!dir.path().join("dest3.mkv").exists());
        assert!(src1.exists());
        assert!(src3.exists());
    }

    #[test]
    fn source_files_never_deleted_only_moved() {
        // This test verifies Move uses rename/safe_move semantics, not delete
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("original-movie.mkv");
        let content = b"important video data";
        std::fs::write(&src, content).unwrap();
        let dest = dir.path().join("renamed-movie.mkv");

        let renamer = Renamer::new(RenameOperation::Move, ConflictStrategy::Skip, true);

        let plan = RenamePlan {
            entries: vec![RenamePlanEntry {
                source_path: src.clone(),
                dest_path: dest.clone(),
            }],
        };

        let results = renamer.execute(&plan);
        assert!(results[0].success);
        // Data preserved at destination
        assert_eq!(std::fs::read(&dest).unwrap(), content);
        // Source is gone (moved, not deleted)
        assert!(!src.exists());
    }

    // -----------------------------------------------------------------------
    // resolve_numeric_suffix tests
    // -----------------------------------------------------------------------

    #[test]
    fn resolve_suffix_returns_first_available() {
        let dir = TempDir::new().unwrap();
        let dest = dir.path().join("Movie.mkv");
        std::fs::write(&dest, b"existing").unwrap();

        let resolved = resolve_numeric_suffix(&dest, &HashSet::new()).unwrap();
        assert_eq!(resolved, dir.path().join("Movie (1).mkv"));
    }

    #[test]
    fn resolve_suffix_skips_existing_suffixes() {
        let dir = TempDir::new().unwrap();
        let dest = dir.path().join("Movie.mkv");
        std::fs::write(&dest, b"existing").unwrap();
        std::fs::write(dir.path().join("Movie (1).mkv"), b"copy1").unwrap();
        std::fs::write(dir.path().join("Movie (2).mkv"), b"copy2").unwrap();

        let resolved = resolve_numeric_suffix(&dest, &HashSet::new()).unwrap();
        assert_eq!(resolved, dir.path().join("Movie (3).mkv"));
    }

    #[test]
    fn resolve_numeric_suffix_errors_when_exhausted() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().join("Movie.mkv");
        std::fs::write(&base, b"base").unwrap();

        // Create all 99 suffix files
        for i in 1..=99 {
            let suffixed = dir.path().join(format!("Movie ({i}).mkv"));
            std::fs::write(&suffixed, b"taken").unwrap();
        }

        let result = resolve_numeric_suffix(&base, &HashSet::new());
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("exhausted"),
            "Error should mention exhaustion: {err}"
        );
    }

    // -----------------------------------------------------------------------
    // from_config test
    // -----------------------------------------------------------------------

    #[test]
    fn from_config_reads_settings() {
        let config = GeneralConfig {
            output_dir: None,
            operation: RenameOperation::Copy,
            conflict_strategy: ConflictStrategy::NumericSuffix,
            create_directories: false,
        };

        let renamer = Renamer::from_config(&config);
        assert_eq!(renamer.operation, RenameOperation::Copy);
        assert_eq!(renamer.conflict_strategy, ConflictStrategy::NumericSuffix);
        assert!(!renamer.create_directories);
    }

    // -----------------------------------------------------------------------
    // Empty plan
    // -----------------------------------------------------------------------

    #[test]
    fn dry_run_empty_plan_returns_empty() {
        let renamer = Renamer::new(RenameOperation::Move, ConflictStrategy::Skip, true);
        let plan = RenamePlan { entries: vec![] };
        let results = renamer.dry_run(&plan);
        assert!(results.is_empty());
    }

    #[test]
    fn execute_empty_plan_returns_empty() {
        let renamer = Renamer::new(RenameOperation::Move, ConflictStrategy::Skip, true);
        let plan = RenamePlan { entries: vec![] };
        let results = renamer.execute(&plan);
        assert!(results.is_empty());
    }

    // -----------------------------------------------------------------------
    // create_directories = false
    // -----------------------------------------------------------------------

    #[test]
    fn execute_create_directories_false_fails_when_parent_missing() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("movie.mkv");
        std::fs::write(&src, b"content").unwrap();
        let dest = dir
            .path()
            .join("nonexistent")
            .join("deep")
            .join("Movie.mkv");

        let renamer = Renamer::new(RenameOperation::Move, ConflictStrategy::Skip, false);

        let plan = RenamePlan {
            entries: vec![RenamePlanEntry {
                source_path: src.clone(),
                dest_path: dest.clone(),
            }],
        };

        let results = renamer.execute(&plan);
        assert_eq!(results.len(), 1);
        assert!(
            !results[0].success,
            "should fail when parent dir doesn't exist and create_directories is false"
        );
        assert!(src.exists(), "source should still exist after failed move");
    }

    // -----------------------------------------------------------------------
    // Dry-run with overwrite strategy
    // -----------------------------------------------------------------------

    #[test]
    fn dry_run_overwrite_strategy_marks_success() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("movie.mkv");
        std::fs::write(&src, b"source").unwrap();
        let dest = dir.path().join("existing.mkv");
        std::fs::write(&dest, b"existing").unwrap();

        let renamer = Renamer::new(RenameOperation::Move, ConflictStrategy::Overwrite, true);

        let plan = RenamePlan {
            entries: vec![RenamePlanEntry {
                source_path: src,
                dest_path: dest.clone(),
            }],
        };

        let results = renamer.dry_run(&plan);
        assert_eq!(results.len(), 1);
        assert!(
            results[0].success,
            "overwrite should report success in dry run"
        );
        // Dry run should NOT modify the existing file
        assert_eq!(
            std::fs::read_to_string(&dest).unwrap(),
            "existing",
            "dry run must not touch filesystem"
        );
    }

    // -----------------------------------------------------------------------
    // resolve_numeric_suffix: no extension
    // -----------------------------------------------------------------------

    #[test]
    fn resolve_suffix_works_without_extension() {
        let dir = TempDir::new().unwrap();
        let dest = dir.path().join("Movie");
        std::fs::write(&dest, b"existing").unwrap();

        let resolved = resolve_numeric_suffix(&dest, &HashSet::new()).unwrap();
        assert_eq!(resolved, dir.path().join("Movie (1)"));
    }

    // -----------------------------------------------------------------------
    // R002: dry_run numeric suffix collision regression tests
    // -----------------------------------------------------------------------

    #[test]
    fn dry_run_numeric_suffix_two_files_same_nonexistent_dest_get_distinct_suffixes() {
        let dir = TempDir::new().unwrap();
        let src1 = dir.path().join("movie1.mkv");
        let src2 = dir.path().join("movie2.mkv");
        std::fs::write(&src1, b"vid1").unwrap();
        std::fs::write(&src2, b"vid2").unwrap();

        // Both target the same non-existent dest
        let shared_dest = dir.path().join("Movie.mkv");

        let renamer = Renamer::new(RenameOperation::Move, ConflictStrategy::NumericSuffix, true);

        let plan = RenamePlan {
            entries: vec![
                RenamePlanEntry {
                    source_path: src1,
                    dest_path: shared_dest.clone(),
                },
                RenamePlanEntry {
                    source_path: src2,
                    dest_path: shared_dest,
                },
            ],
        };

        let results = renamer.dry_run(&plan);
        assert_eq!(results.len(), 2);
        // First gets the base path, second gets a suffix
        assert!(results[0].success);
        assert!(results[1].success);
        // They must have distinct dest_paths
        assert_ne!(
            results[0].dest_path, results[1].dest_path,
            "two files targeting same dest must get distinct paths in dry_run"
        );
    }

    #[test]
    fn dry_run_numeric_suffix_three_files_same_dest_all_distinct() {
        let dir = TempDir::new().unwrap();
        let src1 = dir.path().join("a.mkv");
        let src2 = dir.path().join("b.mkv");
        let src3 = dir.path().join("c.mkv");
        std::fs::write(&src1, b"1").unwrap();
        std::fs::write(&src2, b"2").unwrap();
        std::fs::write(&src3, b"3").unwrap();

        // All target same existing dest
        let dest = dir.path().join("Movie.mkv");
        std::fs::write(&dest, b"existing").unwrap();

        let renamer = Renamer::new(RenameOperation::Move, ConflictStrategy::NumericSuffix, true);

        let plan = RenamePlan {
            entries: vec![
                RenamePlanEntry {
                    source_path: src1,
                    dest_path: dest.clone(),
                },
                RenamePlanEntry {
                    source_path: src2,
                    dest_path: dest.clone(),
                },
                RenamePlanEntry {
                    source_path: src3,
                    dest_path: dest,
                },
            ],
        };

        let results = renamer.dry_run(&plan);
        assert_eq!(results.len(), 3);
        assert!(results.iter().all(|r| r.success));
        // All dest paths must be unique
        let dest_set: HashSet<&PathBuf> = results.iter().map(|r| &r.dest_path).collect();
        assert_eq!(dest_set.len(), 3, "all three must have distinct dest paths");
    }

    #[test]
    fn execute_numeric_suffix_two_files_same_dest_get_distinct_paths() {
        let dir = TempDir::new().unwrap();
        let src1 = dir.path().join("movie1.mkv");
        let src2 = dir.path().join("movie2.mkv");
        std::fs::write(&src1, b"vid1").unwrap();
        std::fs::write(&src2, b"vid2").unwrap();

        // Existing file at the target
        let dest = dir.path().join("Movie.mkv");
        std::fs::write(&dest, b"existing").unwrap();

        let renamer = Renamer::new(RenameOperation::Copy, ConflictStrategy::NumericSuffix, true);

        let plan = RenamePlan {
            entries: vec![
                RenamePlanEntry {
                    source_path: src1,
                    dest_path: dest.clone(),
                },
                RenamePlanEntry {
                    source_path: src2,
                    dest_path: dest,
                },
            ],
        };

        let results = renamer.execute(&plan);
        assert_eq!(results.len(), 2);
        assert!(results[0].success);
        assert!(results[1].success);
        assert_ne!(
            results[0].dest_path, results[1].dest_path,
            "execute must assign distinct suffixed paths"
        );
        // Both dest files must exist
        assert!(results[0].dest_path.exists());
        assert!(results[1].dest_path.exists());
    }

    #[test]
    fn resolve_suffix_respects_seen_set() {
        let dir = TempDir::new().unwrap();
        let dest = dir.path().join("Movie.mkv");
        // No file on disk, but (1) is in the seen set
        let mut seen = HashSet::new();
        seen.insert(fold_key(&dir.path().join("Movie (1).mkv")));

        let resolved = resolve_numeric_suffix(&dest, &seen).unwrap();
        assert_eq!(resolved, dir.path().join("Movie (2).mkv"));
    }

    // -----------------------------------------------------------------------
    // In-batch overwrite safety (D-07, D-09)
    // -----------------------------------------------------------------------

    fn entry(source: &Path, dest: &Path) -> RenamePlanEntry {
        RenamePlanEntry {
            source_path: source.to_path_buf(),
            dest_path: dest.to_path_buf(),
        }
    }

    fn dir_contents(dir: &Path) -> Vec<Vec<u8>> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| std::fs::read(e.unwrap().path()).unwrap())
            .collect()
    }

    #[test]
    fn overwrite_never_replaces_a_file_this_batch_placed() {
        let dir = TempDir::new().unwrap();
        let src0 = dir.path().join("a.mkv");
        let src1 = dir.path().join("b.mkv");
        std::fs::write(&src0, b"first").unwrap();
        std::fs::write(&src1, b"second").unwrap();
        let dest = dir.path().join("Show - S01E01.mkv");
        let plan = RenamePlan {
            entries: vec![entry(&src0, &dest), entry(&src1, &dest)],
        };
        let renamer = Renamer::new(RenameOperation::Move, ConflictStrategy::Overwrite, true);

        let preview = renamer.dry_run(&plan.clone());
        assert!(preview[0].success);
        assert!(!preview[1].success);
        assert!(preview[1]
            .error
            .as_ref()
            .unwrap()
            .contains("another file in this batch already uses this name"));

        let results = renamer.execute(&plan);
        assert!(results[0].success, "{:?}", results[0].error);
        assert!(!results[1].success);
        assert!(results[1]
            .error
            .as_ref()
            .unwrap()
            .contains("another file in this batch already uses this name"));
        assert_eq!(std::fs::read(&dest).unwrap(), b"first");
        assert_eq!(std::fs::read(&src1).unwrap(), b"second");
    }

    #[test]
    fn case_colliding_dests_keep_both_files_for_every_strategy() {
        for strategy in [
            ConflictStrategy::Skip,
            ConflictStrategy::Overwrite,
            ConflictStrategy::NumericSuffix,
        ] {
            let dir = TempDir::new().unwrap();
            let src0 = dir.path().join("a.mkv");
            let src1 = dir.path().join("b.mkv");
            std::fs::write(&src0, b"first").unwrap();
            std::fs::write(&src1, b"second").unwrap();
            let plan = RenamePlan {
                entries: vec![
                    entry(&src0, &dir.path().join("Show.mkv")),
                    entry(&src1, &dir.path().join("show.mkv")),
                ],
            };

            Renamer::new(RenameOperation::Move, strategy, true).execute(&plan);

            let contents = dir_contents(dir.path());
            for bytes in [&b"first"[..], &b"second"[..]] {
                assert!(
                    contents.iter().any(|c| c == bytes),
                    "{strategy:?}: lost {:?}",
                    String::from_utf8_lossy(bytes)
                );
            }
        }
    }

    #[test]
    fn overwrite_chain_never_deletes_a_pending_source() {
        let dir = TempDir::new().unwrap();
        let a = dir.path().join("A.mkv");
        let b = dir.path().join("B.mkv");
        let c = dir.path().join("C.mkv");
        std::fs::write(&a, b"bytes A").unwrap();
        std::fs::write(&b, b"bytes B").unwrap();
        let plan = RenamePlan {
            entries: vec![entry(&a, &b), entry(&b, &c)],
        };
        let renamer = Renamer::new(RenameOperation::Move, ConflictStrategy::Overwrite, true);

        let preview = renamer.dry_run(&plan.clone());
        assert!(!preview[0].success);
        assert!(preview[0]
            .error
            .as_ref()
            .unwrap()
            .contains("still waiting to be renamed in this batch"));

        let results = renamer.execute(&plan);
        assert!(!results[0].success);
        assert!(results[0]
            .error
            .as_ref()
            .unwrap()
            .contains("still waiting to be renamed in this batch"));
        assert_eq!(std::fs::read(&a).unwrap(), b"bytes A");
        assert!(results[1].success, "{:?}", results[1].error);
        assert_eq!(std::fs::read(&c).unwrap(), b"bytes B");

        // Reverse order: B moves out of the way first, so both succeed.
        let dir = TempDir::new().unwrap();
        let a = dir.path().join("A.mkv");
        let b = dir.path().join("B.mkv");
        let c = dir.path().join("C.mkv");
        std::fs::write(&a, b"bytes A").unwrap();
        std::fs::write(&b, b"bytes B").unwrap();
        let plan = RenamePlan {
            entries: vec![entry(&b, &c), entry(&a, &b)],
        };
        let results = renamer.execute(&plan);
        assert!(results.iter().all(|r| r.success), "{results:?}");
        assert_eq!(std::fs::read(&c).unwrap(), b"bytes B");
        assert_eq!(std::fs::read(&b).unwrap(), b"bytes A");
    }

    // -----------------------------------------------------------------------
    // Parallel moves (D-02..D-06, D-08)
    // -----------------------------------------------------------------------

    #[test]
    fn parallel_move_batch_of_60_in_place_succeeds_in_plan_order() {
        let dir = TempDir::new().unwrap();
        let entries: Vec<RenamePlanEntry> = (0..60)
            .map(|i| {
                let src = dir.path().join(format!("src{i}.mkv"));
                std::fs::write(&src, format!("bytes {i}")).unwrap();
                entry(&src, &dir.path().join(format!("Show - E{i:02}.mkv")))
            })
            .collect();
        let plan = RenamePlan { entries };

        let results =
            Renamer::new(RenameOperation::Move, ConflictStrategy::Skip, true).execute(&plan);

        assert_eq!(results.len(), 60);
        for (i, (r, e)) in results.iter().zip(&plan.entries).enumerate() {
            assert!(r.success, "{i}: {:?}", r.error);
            assert_eq!(r.source_path, e.source_path);
            assert_eq!(r.dest_path, e.dest_path);
            assert_eq!(
                std::fs::read(&e.dest_path).unwrap(),
                format!("bytes {i}").as_bytes()
            );
            assert!(!e.source_path.exists());
        }
    }

    /// 10 independent in-place renames with the chain A->B, B->C in the middle.
    fn chain_plan(dir: &Path) -> RenamePlan {
        let mut entries: Vec<RenamePlanEntry> = (0..10)
            .map(|i| {
                let src = dir.join(format!("ind{i}.mkv"));
                std::fs::write(&src, format!("ind {i}")).unwrap();
                entry(&src, &dir.join(format!("Ind - E{i:02}.mkv")))
            })
            .collect();
        std::fs::write(dir.join("A.mkv"), b"bytes A").unwrap();
        std::fs::write(dir.join("B.mkv"), b"bytes B").unwrap();
        let chain = [
            entry(&dir.join("A.mkv"), &dir.join("B.mkv")),
            entry(&dir.join("B.mkv"), &dir.join("C.mkv")),
        ];
        entries.splice(5..5, chain);
        RenamePlan { entries }
    }

    #[test]
    fn chain_behaves_like_sequential_code() {
        for strategy in [ConflictStrategy::Skip, ConflictStrategy::NumericSuffix] {
            let dir = TempDir::new().unwrap();
            let d = dir.path();
            let plan = chain_plan(d);

            let results = Renamer::new(RenameOperation::Move, strategy, true).execute(&plan);

            assert_eq!(results.len(), 12, "{strategy:?}");
            let a_to_b = &results[5];
            let b_to_c = &results[6];
            assert_eq!(a_to_b.source_path, d.join("A.mkv"));
            assert!(b_to_c.success, "{strategy:?}: {:?}", b_to_c.error);
            assert_eq!(std::fs::read(d.join("C.mkv")).unwrap(), b"bytes B");
            match strategy {
                ConflictStrategy::Skip => {
                    assert!(!a_to_b.success);
                    assert!(a_to_b
                        .error
                        .as_ref()
                        .unwrap()
                        .contains("skipped: target already exists"));
                    assert_eq!(std::fs::read(d.join("A.mkv")).unwrap(), b"bytes A");
                }
                _ => {
                    assert!(a_to_b.success, "{:?}", a_to_b.error);
                    assert_eq!(a_to_b.dest_path, d.join("B (1).mkv"));
                    assert_eq!(std::fs::read(d.join("B (1).mkv")).unwrap(), b"bytes A");
                }
            }
            for (i, r) in results
                .iter()
                .enumerate()
                .filter(|(i, _)| ![5, 6].contains(i))
            {
                assert!(r.success, "{strategy:?} {i}: {:?}", r.error);
            }
        }
    }

    #[test]
    fn preexisting_dest_is_resolved_per_strategy() {
        for strategy in [
            ConflictStrategy::Skip,
            ConflictStrategy::Overwrite,
            ConflictStrategy::NumericSuffix,
        ] {
            let dir = TempDir::new().unwrap();
            let d = dir.path();
            let mut entries: Vec<RenamePlanEntry> = (0..5)
                .map(|i| {
                    let src = d.join(format!("ind{i}.mkv"));
                    std::fs::write(&src, format!("ind {i}")).unwrap();
                    entry(&src, &d.join(format!("Ind - E{i:02}.mkv")))
                })
                .collect();
            let x = d.join("X.mkv");
            let taken = d.join("Taken.mkv");
            std::fs::write(&x, b"bytes X").unwrap();
            std::fs::write(&taken, b"existing").unwrap();
            entries.push(entry(&x, &taken));
            let plan = RenamePlan { entries };

            let results = Renamer::new(RenameOperation::Move, strategy, true).execute(&plan);

            assert_eq!(results.len(), 6, "{strategy:?}");
            assert!(results[..5].iter().all(|r| r.success), "{strategy:?}");
            let last = &results[5];
            match strategy {
                ConflictStrategy::Skip => {
                    assert!(!last.success);
                    assert!(last
                        .error
                        .as_ref()
                        .unwrap()
                        .contains("skipped: target already exists"));
                    assert_eq!(std::fs::read(&taken).unwrap(), b"existing");
                    assert!(x.exists());
                }
                ConflictStrategy::Overwrite => {
                    assert!(last.success, "{:?}", last.error);
                    assert_eq!(std::fs::read(&taken).unwrap(), b"bytes X");
                    assert!(!x.exists());
                }
                ConflictStrategy::NumericSuffix => {
                    assert!(last.success, "{:?}", last.error);
                    assert_eq!(last.dest_path, d.join("Taken (1).mkv"));
                    assert_eq!(std::fs::read(d.join("Taken (1).mkv")).unwrap(), b"bytes X");
                    assert_eq!(std::fs::read(&taken).unwrap(), b"existing");
                }
            }
        }
    }
}
