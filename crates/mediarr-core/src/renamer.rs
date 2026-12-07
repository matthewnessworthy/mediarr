//! Rename execution engine for Mediarr.
//!
//! Takes a rename plan (list of source->dest pairs) and executes it safely.
//! Supports dry-run mode, three conflict resolution strategies, and batch
//! execution that stops on first failure. Uses shared `safe_move` from
//! `fs_util` for cross-filesystem EXDEV handling.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use tracing::{debug, info, warn};

use crate::config::GeneralConfig;
use crate::error::{MediError, Result};
use crate::types::{ConflictStrategy, RenameOperation, RenameResult};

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
        let mut seen_dests: HashSet<PathBuf> = HashSet::new();

        for entry in &plan.entries {
            if let Some(noop) = noop_result(entry) {
                seen_dests.insert(entry.dest_path.clone());
                results.push(noop);
                continue;
            }
            match resolve_conflict(self.operation, self.conflict_strategy, entry, &seen_dests) {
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
                    seen_dests.insert(effective_dest.clone());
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
    /// Processes entries in order. On failure, stops immediately and returns
    /// results for all completed entries plus the failed one. Remaining entries
    /// are not attempted (RENM-05: stop on failure).
    pub fn execute(&self, plan: &RenamePlan) -> Vec<RenameResult> {
        let mut results = Vec::with_capacity(plan.entries.len());
        let mut seen_dests: HashSet<PathBuf> = HashSet::new();
        let mut ensured_dirs: HashSet<PathBuf> = HashSet::new();

        for entry in &plan.entries {
            if let Some(noop) = noop_result(entry) {
                seen_dests.insert(entry.dest_path.clone());
                results.push(noop);
                continue;
            }

            // Determine effective destination via shared conflict-resolution logic.
            let (effective_dest, overwrite) = match resolve_conflict(
                self.operation,
                self.conflict_strategy,
                entry,
                &seen_dests,
            ) {
                ConflictResolution::Skip { error } => {
                    info!(
                        source = %entry.source_path.display(),
                        dest = %entry.dest_path.display(),
                        "{error}"
                    );
                    results.push(RenameResult {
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
                    results.push(RenameResult {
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
                            results.push(RenameResult {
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
                            seen_dests.insert(effective_dest.clone());
                            results.push(RenameResult {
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
                            results.push(RenameResult {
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
                                results.push(RenameResult {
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
                            seen_dests.insert(effective_dest.clone());
                            results.push(RenameResult {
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
                            results.push(RenameResult {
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

        info!(
            total = plan.entries.len(),
            completed = results.len(),
            "execute complete"
        );
        results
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
/// configured strategy and the set of destinations already claimed in this
/// batch.
///
/// A destination that exists but is the source file itself (a case-only rename
/// on a case-insensitive filesystem) is never a conflict for a move, so
/// `Overwrite` can never remove the source. A copy onto itself would truncate
/// the file, so it is skipped.
fn resolve_conflict(
    operation: RenameOperation,
    strategy: ConflictStrategy,
    entry: &RenamePlanEntry,
    seen_dests: &HashSet<PathBuf>,
) -> ConflictResolution {
    let dest_exists = entry.dest_path.exists();
    let claimed = seen_dests.contains(&entry.dest_path);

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
fn resolve_numeric_suffix(dest: &Path, seen: &HashSet<PathBuf>) -> Result<PathBuf> {
    let parent = dest.parent().unwrap_or_else(|| Path::new(""));
    let stem = dest.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = dest.extension().and_then(|e| e.to_str());

    for i in 1..=99 {
        let filename = match ext {
            Some(e) => format!("{stem} ({i}).{e}"),
            None => format!("{stem} ({i})"),
        };
        let candidate = parent.join(&filename);
        if !candidate.exists() && !seen.contains(&candidate) {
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
    fn batch_stops_on_first_failure() {
        let dir = TempDir::new().unwrap();
        let src1 = dir.path().join("file1.mkv");
        std::fs::write(&src1, b"data1").unwrap();
        // src2 does not exist -> will cause failure
        let src2 = dir.path().join("nonexistent.mkv");
        let src3 = dir.path().join("file3.mkv");
        std::fs::write(&src3, b"data3").unwrap();

        let renamer = Renamer::new(RenameOperation::Move, ConflictStrategy::Skip, true);

        let plan = RenamePlan {
            entries: vec![
                RenamePlanEntry {
                    source_path: src1,
                    dest_path: dir.path().join("dest1.mkv"),
                },
                RenamePlanEntry {
                    source_path: src2,
                    dest_path: dir.path().join("dest2.mkv"),
                },
                RenamePlanEntry {
                    source_path: src3,
                    dest_path: dir.path().join("dest3.mkv"),
                },
            ],
        };

        let results = renamer.execute(&plan);
        // Should have 2 results: first success, second failure. Third not attempted.
        assert_eq!(results.len(), 2);
        assert!(results[0].success);
        assert!(!results[1].success);
        // Third file should not have been moved
        assert!(!dir.path().join("dest3.mkv").exists());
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
        seen.insert(dir.path().join("Movie (1).mkv"));

        let resolved = resolve_numeric_suffix(&dest, &seen).unwrap();
        assert_eq!(resolved, dir.path().join("Movie (2).mkv"));
    }
}
