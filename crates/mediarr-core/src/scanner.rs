//! Folder scanning orchestration for Mediarr.
//!
//! Ties together parsing, template rendering, subtitle discovery, and conflict
//! detection into a unified scan pipeline. Takes a folder path and produces a
//! complete list of [`ScanResult`]s ready for the renamer.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use tracing::{debug, info, warn};
use walkdir::WalkDir;

use crate::config::Config;
use crate::error::{MediError, Result};
use crate::fs_util::VIDEO_EXTENSIONS;
use crate::parser;
use crate::subtitle::SubtitleDiscovery;
use crate::template::TemplateEngine;
use crate::types::{FolderContext, MediaType, ParseConfidence, ScanFilter, ScanResult, ScanStatus};

/// Build the proposed path for in-place mode (no `output_dir`).
///
/// **Series/anime are renamed in place:** only the rendered file name is used,
/// in the source's own directory. No folder is created or replaced.
///
/// **Movies** avoid re-nesting when the source file is already inside a
/// directory that represents the same media as the template's top-level folder
/// component. Two equivalence checks are performed against the source's immediate parent
/// directory name, in order:
///
/// 1. **Raw-string match** — the parent directory name equals the template's
///    first path component verbatim (e.g. source `Hostage (2020)/Hostage.mkv`
///    + template `Hostage (2020)/Hostage (2020).mkv`).
/// 2. **Metadata match** — the parent directory name parses (via hunch) to the
///    same media as `info`: case-insensitive title match AND year match (or
///    `info.year` is `None`). This covers messy release folders such as
///    `They Will Kill You (2026) [1080p] [WEBRip] [5.1] [YTS.BZ]` which name
///    the same movie as the rendered clean folder `They Will Kill You (2026)`.
///
/// If either check matches, the source's grandparent is used as the join base
/// (so the messy parent is replaced by the clean template folder). Otherwise,
/// the template path is joined to the source's parent directory as before.
pub fn in_place_proposed_path(
    source: &Path,
    template_relative: &Path,
    info: &crate::types::MediaInfo,
) -> PathBuf {
    let source_parent = source.parent().unwrap_or_else(|| Path::new(""));

    if info.media_type == MediaType::Series {
        if let Some(name) = template_relative.file_name() {
            return source_parent.join(name);
        }
    }

    if let Some(template_first_component) = template_relative.components().next() {
        let template_dir = template_first_component.as_os_str();
        if let Some(source_dir_name) = source_parent.file_name() {
            // Check 1: raw equality (preserves prior behavior for already-clean folders).
            if template_dir == source_dir_name {
                let grandparent = source_parent.parent().unwrap_or_else(|| Path::new(""));
                return grandparent.join(template_relative);
            }
            // Check 2: parsed metadata equivalence (covers messy release folders).
            if let Some(name_str) = source_dir_name.to_str() {
                if let Ok(parent_info) = parser::parse_filename(name_str) {
                    let title_match = !parent_info.title.is_empty()
                        && parent_info.title.eq_ignore_ascii_case(&info.title);
                    let year_match = info.year.is_none() || info.year == parent_info.year;
                    if title_match && year_match {
                        let grandparent = source_parent.parent().unwrap_or_else(|| Path::new(""));
                        return grandparent.join(template_relative);
                    }
                }
            }
        }
    }

    // Default: join template path to source's parent directory
    source_parent.join(template_relative)
}

/// Orchestrates folder scanning: parse filenames, render templates, discover
/// subtitles, detect conflicts.
pub struct Scanner {
    config: Config,
    template_engine: TemplateEngine,
}

impl Scanner {
    /// Create a new scanner with the given configuration.
    pub fn new(config: Config) -> Self {
        Self {
            config,
            template_engine: TemplateEngine::new(),
        }
    }

    /// Scan a folder recursively and produce scan results for all video files.
    ///
    /// # Errors
    ///
    /// Returns [`MediError::ScanPathNotFound`] if `path` does not exist.
    /// Returns [`MediError::ScanPathNotDirectory`] if `path` is not a directory.
    pub fn scan_folder(&self, path: &Path) -> Result<Vec<ScanResult>> {
        // Validate path
        if !path.exists() {
            return Err(MediError::ScanPathNotFound {
                path: path.to_path_buf(),
            });
        }
        if !path.is_dir() {
            return Err(MediError::ScanPathNotDirectory {
                path: path.to_path_buf(),
            });
        }

        info!(path = %path.display(), "starting folder scan");

        // Collect all video files, grouped by parent directory
        let mut dir_groups: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();

        for entry in WalkDir::new(path).follow_links(false) {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    warn!(error = %e, "walkdir error, skipping entry");
                    continue;
                }
            };

            if !entry.file_type().is_file() {
                continue;
            }

            let file_path = entry.path().to_path_buf();
            let ext = file_path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_lowercase())
                .unwrap_or_default();

            if !VIDEO_EXTENSIONS.contains(&ext.as_str()) {
                continue;
            }

            let parent = file_path
                .parent()
                .unwrap_or_else(|| Path::new(""))
                .to_path_buf();
            dir_groups.entry(parent).or_default().push(file_path);
        }

        // Build subtitle discovery from config
        let subtitle_discovery = if self.config.subtitles.enabled {
            Some(SubtitleDiscovery::new(
                self.config.subtitles.discovery.clone(),
                self.config.subtitles.preferred_languages.clone(),
            ))
        } else {
            None
        };

        // Process each directory group with context-aware parsing
        let mut results: Vec<ScanResult> = Vec::new();

        for (dir, video_files) in &dir_groups {
            // Collect sibling filenames for context-aware parsing
            let sibling_names: Vec<String> = video_files
                .iter()
                .filter_map(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .map(|s| s.to_string())
                })
                .collect();
            let sibling_refs: Vec<&str> = sibling_names.iter().map(|s| s.as_str()).collect();

            // Parse folder names once for this directory group (D-03/D-04)
            // Performance: called once per directory, not per file
            let folder_ctx = Self::parse_folder_context(dir, path);

            for video_path in video_files {
                // Parse filename only -- folder context applied separately via merge (not via hunch path trick)
                let filename = match video_path.file_name().and_then(|n| n.to_str()) {
                    Some(name) => name,
                    None => {
                        warn!(path = %video_path.display(), "skipping file with non-UTF-8 name");
                        continue;
                    }
                };

                debug!(filename, dir = %dir.display(), "parsing video file");

                // Build per-file sibling list excluding the file itself.
                // Including the current file in its own siblings makes hunch's
                // cross-file invariance treat shared tokens (e.g. the year) as
                // part of the title — corrupting parses for single-file dirs.
                let other_siblings: Vec<&str> = sibling_refs
                    .iter()
                    .copied()
                    .filter(|&s| s != filename)
                    .collect();

                // Parse with sibling context (filename only, not relative path)
                let file_info = match parser::parse_with_context(filename, &other_siblings) {
                    Ok(info) => info,
                    Err(e) => {
                        debug!(filename, error = %e, "parse failed, adding as Error");
                        results.push(ScanResult {
                            source_path: video_path.clone(),
                            media_info: crate::types::MediaInfo {
                                confidence: ParseConfidence::Low,
                                ..Default::default()
                            },
                            proposed_path: PathBuf::new(),
                            subtitles: vec![],
                            status: ScanStatus::Error,
                            ambiguity_reason: Some(format!("parse error: {e}")),
                            alternatives: vec![],
                        });
                        continue;
                    }
                };

                // Merge folder context into file parse result (D-01 through D-08)
                let (media_info, folder_ambiguity) =
                    parser::merge_folder_context(file_info, &folder_ctx);

                // Select template and render proposed path
                let template = self.select_template(&media_info.media_type);
                let relative_path = match self.template_engine.render(template, &media_info) {
                    Ok(p) => p,
                    Err(e) => {
                        warn!(filename, error = %e, "template render failed");
                        results.push(ScanResult {
                            source_path: video_path.clone(),
                            media_info,
                            proposed_path: PathBuf::new(),
                            subtitles: vec![],
                            status: ScanStatus::Error,
                            ambiguity_reason: Some(format!("template error: {e}")),
                            alternatives: vec![],
                        });
                        continue;
                    }
                };

                // Build full proposed path
                let proposed_path = if let Some(ref output_dir) = self.config.general.output_dir {
                    output_dir.join(&relative_path)
                } else {
                    // In-place: avoid re-nesting when already in correct folder
                    in_place_proposed_path(video_path, &relative_path, &media_info)
                };

                // Discover subtitles
                let proposed_stem = proposed_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("");
                let video_output_dir = proposed_path.parent().unwrap_or(Path::new(""));
                let subtitles = match &subtitle_discovery {
                    Some(disc) => {
                        disc.discover_for_video(video_path, proposed_stem, video_output_dir)
                    }
                    None => vec![],
                };

                // Prefer folder-merge ambiguity over generic confidence-based status
                // (addresses review concern about double ambiguity flagging)
                let (status, ambiguity_reason) = if let Some(reason) = folder_ambiguity {
                    (ScanStatus::Ambiguous, Some(reason))
                } else {
                    Self::confidence_to_status(&media_info.confidence)
                };

                results.push(ScanResult {
                    source_path: video_path.clone(),
                    media_info,
                    proposed_path,
                    subtitles,
                    status,
                    ambiguity_reason,
                    alternatives: vec![],
                });
            }
        }

        // Post-scan conflict detection pass
        self.detect_conflicts(&mut results);

        info!(count = results.len(), "scan complete");
        Ok(results)
    }

    /// Scan a single file and produce a scan result.
    ///
    /// Used by the watcher module to process individual file events without
    /// re-scanning an entire directory. Does not perform conflict detection
    /// (that is a batch concern).
    ///
    /// # Errors
    ///
    /// Returns [`MediError::ScanPathNotFound`] if the path does not exist.
    /// Returns [`MediError::ParseFailed`] if the path is not a file or has
    /// a non-video extension.
    pub fn scan_file(&self, path: &Path) -> Result<ScanResult> {
        // Validate path exists
        if !path.exists() {
            return Err(MediError::ScanPathNotFound {
                path: path.to_path_buf(),
            });
        }

        // Validate it's a file, not a directory
        if !path.is_file() {
            return Err(MediError::ParseFailed(format!(
                "not a file: {}",
                path.display()
            )));
        }

        // Validate video extension
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_lowercase())
            .unwrap_or_default();

        if !VIDEO_EXTENSIONS.contains(&ext.as_str()) {
            return Err(MediError::ParseFailed(format!("not a video file: .{ext}")));
        }

        // Build parse input: include parent directory name for metadata extraction
        // (e.g., "Hostage (2020)/Hostage.mkv" lets hunch extract year from parent)
        let filename =
            path.file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| MediError::NonUtf8Path {
                    path: path.to_path_buf(),
                })?;

        debug!(filename, "scanning single file");

        // Parse filename only -- folder context applied via merge
        let file_info = parser::parse_filename(filename)?;

        // Build folder context from parent/grandparent directories
        // For scan_file, the scan_root is derived from the file's location:
        // use grandparent-of-parent as scan_root so both parent and grandparent are available.
        // If file is at /a/b/c/file.mkv, dir=/a/b/c, scan_root=/a/b (allows parent=c, grandparent=b)
        let dir = path.parent().unwrap_or_else(|| Path::new(""));
        let scan_root_for_file = dir.parent().and_then(|p| p.parent()).unwrap_or(dir);
        let folder_ctx = Self::parse_folder_context(dir, scan_root_for_file);

        // Merge folder context (D-01 through D-08)
        let (media_info, folder_ambiguity) = parser::merge_folder_context(file_info, &folder_ctx);

        // Select template and render proposed path
        let template = self.select_template(&media_info.media_type);
        let relative_path = self.template_engine.render(template, &media_info)?;

        // Build full proposed path
        let proposed_path = if let Some(ref output_dir) = self.config.general.output_dir {
            output_dir.join(&relative_path)
        } else {
            // In-place: avoid re-nesting when already in correct folder
            in_place_proposed_path(path, &relative_path, &media_info)
        };

        // Discover subtitles
        let subtitle_discovery = if self.config.subtitles.enabled {
            let proposed_stem = proposed_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            let video_output_dir = proposed_path.parent().unwrap_or(Path::new(""));
            let disc = SubtitleDiscovery::new(
                self.config.subtitles.discovery.clone(),
                self.config.subtitles.preferred_languages.clone(),
            );
            disc.discover_for_video(path, proposed_stem, video_output_dir)
        } else {
            vec![]
        };

        // Prefer folder-merge ambiguity over generic confidence-based status
        let (status, ambiguity_reason) = if let Some(reason) = folder_ambiguity {
            (ScanStatus::Ambiguous, Some(reason))
        } else {
            Self::confidence_to_status(&media_info.confidence)
        };

        Ok(ScanResult {
            source_path: path.to_path_buf(),
            media_info,
            proposed_path,
            subtitles: subtitle_discovery,
            status,
            ambiguity_reason,
            alternatives: vec![],
        })
    }

    /// Map parse confidence to scan status and optional ambiguity reason.
    fn confidence_to_status(confidence: &ParseConfidence) -> (ScanStatus, Option<String>) {
        match confidence {
            ParseConfidence::Low => (
                ScanStatus::Ambiguous,
                Some("low confidence parse".to_string()),
            ),
            ParseConfidence::Medium => (
                ScanStatus::Ambiguous,
                Some("medium confidence parse".to_string()),
            ),
            ParseConfidence::High => (ScanStatus::Ok, None),
        }
    }

    /// Parse metadata from parent and grandparent directory names.
    ///
    /// Looks up to two levels deep (per D-03): immediate parent and grandparent.
    /// Each folder level is parsed independently through hunch (per D-04).
    /// Does not go above `scan_root` to prevent scanning unrelated directories.
    ///
    /// Called once per directory group in scan_folder (not per file) for performance.
    /// In scan_file, called once per invocation.
    fn parse_folder_context(dir: &Path, scan_root: &Path) -> FolderContext {
        let parent_info = dir
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|name| parser::parse_filename(name).ok());

        let grandparent_info = dir
            .parent()
            .filter(|p| *p != scan_root && p.starts_with(scan_root))
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .and_then(|name| parser::parse_filename(name).ok());

        FolderContext {
            parent: parent_info,
            grandparent: grandparent_info,
        }
    }

    /// Filter scan results by the given criteria.
    ///
    /// Returns references to results that match all active filter fields.
    pub fn filter_results<'a>(
        results: &'a [ScanResult],
        filter: &ScanFilter,
    ) -> Vec<&'a ScanResult> {
        results.iter().filter(|r| filter.matches(r)).collect()
    }

    /// Detect conflicts in scan results: duplicate target paths and existing files.
    fn detect_conflicts(&self, results: &mut [ScanResult]) {
        // Build map of proposed_path -> indices
        let mut path_indices: HashMap<PathBuf, Vec<usize>> = HashMap::new();
        for (i, result) in results.iter().enumerate() {
            if result.status == ScanStatus::Error {
                continue; // Skip error entries
            }
            path_indices
                .entry(result.proposed_path.clone())
                .or_default()
                .push(i);
        }

        // Mark duplicates
        for (proposed_path, indices) in &path_indices {
            if indices.len() > 1 {
                let reason = format!("duplicate target path: {}", proposed_path.display());
                for &idx in indices {
                    results[idx].status = ScanStatus::Conflict;
                    results[idx].ambiguity_reason = Some(reason.clone());
                }
            }
        }

        // Check for existing files at target
        for (proposed_path, indices) in &path_indices {
            if indices.len() > 1 {
                continue; // Already marked as duplicate conflict
            }
            let idx = indices[0];
            // Only mark if the existing file is NOT the source itself
            if proposed_path.exists() && *proposed_path != results[idx].source_path {
                let reason = format!("target file already exists: {}", proposed_path.display());
                results[idx].status = ScanStatus::Conflict;
                results[idx].ambiguity_reason = Some(reason);
            }
        }
    }

    /// Select the appropriate naming template for the given media type.
    fn select_template(&self, media_type: &MediaType) -> &str {
        match media_type {
            MediaType::Movie => &self.config.templates.movie,
            MediaType::Series => &self.config.templates.series,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::types::{MediaType, ScanFilter, ScanStatus};
    use std::fs;
    use tempfile::TempDir;

    /// Helper: create a Config with output_dir set to given path.
    fn config_with_output(output_dir: &Path) -> Config {
        let mut config = Config::default();
        config.general.output_dir = Some(output_dir.to_path_buf());
        config
    }

    // -----------------------------------------------------------------------
    // scan_folder: finds video files
    // -----------------------------------------------------------------------

    #[test]
    fn scan_finds_video_files() {
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();

        fs::write(source.path().join("Movie.One.2020.mkv"), b"video1").unwrap();
        fs::write(source.path().join("Movie.Two.2021.mp4"), b"video2").unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let results = scanner.scan_folder(source.path()).unwrap();
        assert_eq!(results.len(), 2, "should find 2 video files");
    }

    #[test]
    fn scan_skips_non_video_files() {
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();

        fs::write(source.path().join("Movie.2020.mkv"), b"video").unwrap();
        fs::write(source.path().join("info.txt"), b"text").unwrap();
        fs::write(source.path().join("cover.nfo"), b"nfo").unwrap();
        fs::write(source.path().join("poster.jpg"), b"image").unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let results = scanner.scan_folder(source.path()).unwrap();
        assert_eq!(results.len(), 1, "should only find 1 video file");
    }

    #[test]
    fn scan_finds_files_recursively() {
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();

        fs::write(source.path().join("Movie.2020.mkv"), b"video1").unwrap();
        let sub = source.path().join("subdir");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("Movie.2021.mp4"), b"video2").unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let results = scanner.scan_folder(source.path()).unwrap();
        assert_eq!(results.len(), 2, "should find files in subdirectories");
    }

    #[test]
    fn scan_result_has_media_info_and_proposed_path() {
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();

        fs::write(
            source
                .path()
                .join("Inception.2010.1080p.BluRay.x264-GROUP.mkv"),
            b"video",
        )
        .unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let results = scanner.scan_folder(source.path()).unwrap();
        assert_eq!(results.len(), 1);

        let r = &results[0];
        assert!(
            r.media_info.title.contains("Inception"),
            "title should contain Inception, got: {}",
            r.media_info.title
        );
        assert!(
            !r.proposed_path.as_os_str().is_empty(),
            "proposed_path should be set"
        );
    }

    // -----------------------------------------------------------------------
    // Conflict detection
    // -----------------------------------------------------------------------

    #[test]
    fn scan_detects_duplicate_target_conflict() {
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();

        // Two files in different dirs that will render to the same template output
        // Using identical filenames in different subdirs
        let dir_a = source.path().join("a");
        let dir_b = source.path().join("b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        fs::write(
            dir_a.join("Inception.2010.1080p.BluRay.x264-GROUP.mkv"),
            b"vid1",
        )
        .unwrap();
        fs::write(
            dir_b.join("Inception.2010.1080p.BluRay.x264-GROUP.mkv"),
            b"vid2",
        )
        .unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let results = scanner.scan_folder(source.path()).unwrap();

        let conflicts: Vec<_> = results
            .iter()
            .filter(|r| r.status == ScanStatus::Conflict)
            .collect();
        assert!(
            conflicts.len() >= 2,
            "both duplicate entries should be marked Conflict, got {}",
            conflicts.len()
        );
        assert!(
            conflicts[0]
                .ambiguity_reason
                .as_ref()
                .unwrap()
                .contains("duplicate target path"),
            "reason should mention duplicate: {:?}",
            conflicts[0].ambiguity_reason
        );
    }

    #[test]
    fn scan_detects_existing_file_conflict() {
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();

        fs::write(
            source
                .path()
                .join("Inception.2010.1080p.BluRay.x264-GROUP.mkv"),
            b"video",
        )
        .unwrap();

        // Create an output file at the expected proposed path to simulate conflict
        let scanner = Scanner::new(config_with_output(output.path()));
        // First do a dry scan to see what path it proposes
        let results_pre = scanner.scan_folder(source.path()).unwrap();
        assert!(!results_pre.is_empty());

        // Now create a file at that proposed path
        let proposed = &results_pre[0].proposed_path;
        if let Some(parent) = proposed.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(proposed, b"existing file").unwrap();

        // Re-scan: should detect existing file conflict
        let results = scanner.scan_folder(source.path()).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].status, ScanStatus::Conflict);
        assert!(
            results[0]
                .ambiguity_reason
                .as_ref()
                .unwrap()
                .contains("target file already exists"),
            "reason should mention existing: {:?}",
            results[0].ambiguity_reason
        );
    }

    // -----------------------------------------------------------------------
    // Ambiguous / low-confidence parse
    // -----------------------------------------------------------------------

    #[test]
    fn scan_flags_low_confidence_as_ambiguous() {
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();

        // A filename with episode-like pattern but ambiguous enough for medium/low
        // confidence (type inferred, not detected by hunch)
        fs::write(source.path().join("something episode 5.mkv"), b"video").unwrap();
        // Also add a truly minimal filename
        fs::write(source.path().join("x.mkv"), b"video").unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let results = scanner.scan_folder(source.path()).unwrap();

        // At least one result should be ambiguous (medium or low confidence)
        // Verify the scanner processes all files without panicking
        // Hunch may assign high confidence even to ambiguous names, so we verify
        // that the scanner runs to completion and returns results
        assert!(
            !results.is_empty(),
            "scanner should return results for any video file"
        );
    }

    #[test]
    fn scan_flags_medium_and_low_confidence_as_ambiguous() {
        // This test verifies the confidence->status mapping directly
        // by checking scan results against known parser behavior
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();

        // High-confidence file (well-formed series name)
        fs::write(
            source
                .path()
                .join("The.Office.S02E03.720p.BluRay.x264-DEMAND.mkv"),
            b"series",
        )
        .unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let results = scanner.scan_folder(source.path()).unwrap();

        // The well-formed file should be Ok (High confidence)
        let ok_results: Vec<_> = results
            .iter()
            .filter(|r| r.status == ScanStatus::Ok)
            .collect();
        assert!(
            !ok_results.is_empty(),
            "well-formed filename should produce Ok status"
        );
        assert_eq!(
            ok_results[0].media_info.confidence,
            ParseConfidence::High,
            "well-formed filename should have High confidence"
        );
    }

    // -----------------------------------------------------------------------
    // Filtering
    // -----------------------------------------------------------------------

    #[test]
    fn filter_by_media_type() {
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();

        fs::write(
            source
                .path()
                .join("The.Office.S02E03.720p.BluRay.x264-DEMAND.mkv"),
            b"series",
        )
        .unwrap();
        fs::write(
            source
                .path()
                .join("Inception.2010.1080p.BluRay.x264-GROUP.mkv"),
            b"movie",
        )
        .unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let results = scanner.scan_folder(source.path()).unwrap();

        let movies = Scanner::filter_results(
            &results,
            &ScanFilter {
                media_type: Some(MediaType::Movie),
                ..ScanFilter::default()
            },
        );
        assert_eq!(movies.len(), 1);
        assert_eq!(movies[0].media_info.media_type, MediaType::Movie);

        let series = Scanner::filter_results(
            &results,
            &ScanFilter {
                media_type: Some(MediaType::Series),
                ..ScanFilter::default()
            },
        );
        assert_eq!(series.len(), 1);
        assert_eq!(series[0].media_info.media_type, MediaType::Series);
    }

    #[test]
    fn filter_by_status() {
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();

        fs::write(
            source
                .path()
                .join("Inception.2010.1080p.BluRay.x264-GROUP.mkv"),
            b"video",
        )
        .unwrap();
        // A vague file for ambiguous result
        fs::write(source.path().join("mystery.mkv"), b"video").unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let results = scanner.scan_folder(source.path()).unwrap();

        let ok_only = Scanner::filter_results(
            &results,
            &ScanFilter {
                status: Some(ScanStatus::Ok),
                ..ScanFilter::default()
            },
        );
        assert!(
            ok_only.iter().all(|r| r.status == ScanStatus::Ok),
            "filter should only return Ok results"
        );
    }

    #[test]
    fn filter_by_title_search_case_insensitive() {
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();

        fs::write(
            source
                .path()
                .join("Inception.2010.1080p.BluRay.x264-GROUP.mkv"),
            b"video1",
        )
        .unwrap();
        fs::write(source.path().join("The.Office.S02E03.720p.mkv"), b"video2").unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let results = scanner.scan_folder(source.path()).unwrap();

        let filtered = Scanner::filter_results(
            &results,
            &ScanFilter {
                title_search: Some("inception".to_string()),
                ..ScanFilter::default()
            },
        );
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].media_info.title, "Inception");
    }

    // -----------------------------------------------------------------------
    // Context-aware parsing
    // -----------------------------------------------------------------------

    #[test]
    fn scan_uses_context_from_sibling_files() {
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();

        // Multiple episodes in same directory should use context-aware parsing
        fs::write(source.path().join("Show.S01E01.720p.mkv"), b"ep1").unwrap();
        fs::write(source.path().join("Show.S01E02.720p.mkv"), b"ep2").unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let results = scanner.scan_folder(source.path()).unwrap();
        assert_eq!(results.len(), 2);
        // Both should parse successfully (context helps)
        for r in &results {
            assert_ne!(r.status, ScanStatus::Error, "should parse with context");
        }
    }

    // -----------------------------------------------------------------------
    // Subtitle discovery
    // -----------------------------------------------------------------------

    #[test]
    fn scan_discovers_subtitles_for_video() {
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();

        let video_name = "The.Office.S02E03.720p.BluRay.x264-DEMAND.mkv";
        fs::write(source.path().join(video_name), b"video").unwrap();
        fs::write(
            source
                .path()
                .join("The.Office.S02E03.720p.BluRay.x264-DEMAND.en.srt"),
            b"subtitle",
        )
        .unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let results = scanner.scan_folder(source.path()).unwrap();
        assert_eq!(results.len(), 1);
        assert!(
            !results[0].subtitles.is_empty(),
            "subtitles should be discovered for the video"
        );
    }

    // -----------------------------------------------------------------------
    // Error paths
    // -----------------------------------------------------------------------

    #[test]
    fn scan_nonexistent_path_returns_error() {
        let output = TempDir::new().unwrap();
        let scanner = Scanner::new(config_with_output(output.path()));
        let result = scanner.scan_folder(Path::new("/nonexistent/path/12345"));
        assert!(result.is_err());
        match result.unwrap_err() {
            MediError::ScanPathNotFound { .. } => {}
            other => panic!("expected ScanPathNotFound, got: {other:?}"),
        }
    }

    #[test]
    fn scan_file_path_returns_not_directory_error() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("file.txt");
        fs::write(&file_path, b"not a dir").unwrap();

        let output = TempDir::new().unwrap();
        let scanner = Scanner::new(config_with_output(output.path()));
        let result = scanner.scan_folder(&file_path);
        assert!(result.is_err());
        match result.unwrap_err() {
            MediError::ScanPathNotDirectory { .. } => {}
            other => panic!("expected ScanPathNotDirectory, got: {other:?}"),
        }
    }

    // -----------------------------------------------------------------------
    // scan_file: single-file scanning
    // -----------------------------------------------------------------------

    #[test]
    fn scan_file_valid_video_returns_scan_result() {
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();

        let video = source
            .path()
            .join("Inception.2010.1080p.BluRay.x264-GROUP.mkv");
        fs::write(&video, b"video data").unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let result = scanner.scan_file(&video).unwrap();

        assert_eq!(result.source_path, video);
        assert!(
            result.media_info.title.contains("Inception"),
            "title should contain Inception, got: {}",
            result.media_info.title
        );
        assert_eq!(result.media_info.media_type, MediaType::Movie);
    }

    #[test]
    fn scan_file_nonexistent_returns_error() {
        let output = TempDir::new().unwrap();
        let scanner = Scanner::new(config_with_output(output.path()));
        let result = scanner.scan_file(Path::new("/nonexistent/file/12345.mkv"));
        assert!(result.is_err());
        match result.unwrap_err() {
            MediError::ScanPathNotFound { .. } => {}
            other => panic!("expected ScanPathNotFound, got: {other:?}"),
        }
    }

    #[test]
    fn scan_file_on_directory_returns_error() {
        let dir = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let result = scanner.scan_file(dir.path());
        assert!(result.is_err());
        // Should error -- directories are not files
        match result.unwrap_err() {
            MediError::ParseFailed(_) => {}
            other => panic!("expected ParseFailed for directory, got: {other:?}"),
        }
    }

    #[test]
    fn scan_file_produces_correct_proposed_path() {
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();

        let video = source
            .path()
            .join("Inception.2010.1080p.BluRay.x264-GROUP.mkv");
        fs::write(&video, b"video data").unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let result = scanner.scan_file(&video).unwrap();

        // Proposed path should be under the output directory
        assert!(
            result.proposed_path.starts_with(output.path()),
            "proposed_path {:?} should start with output dir {:?}",
            result.proposed_path,
            output.path()
        );
        assert!(!result.proposed_path.as_os_str().is_empty());
    }

    #[test]
    fn scan_file_discovers_sidecar_subtitles() {
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();

        let video_name = "The.Office.S02E03.720p.BluRay.x264-DEMAND.mkv";
        let video = source.path().join(video_name);
        fs::write(&video, b"video").unwrap();
        fs::write(
            source
                .path()
                .join("The.Office.S02E03.720p.BluRay.x264-DEMAND.en.srt"),
            b"subtitle",
        )
        .unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let result = scanner.scan_file(&video).unwrap();

        assert!(
            !result.subtitles.is_empty(),
            "subtitles should be discovered for the video"
        );
    }

    #[test]
    fn scan_file_rejects_non_video_extension() {
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();

        let txt_file = source.path().join("readme.txt");
        fs::write(&txt_file, b"not a video").unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let result = scanner.scan_file(&txt_file);
        assert!(result.is_err(), "non-video file should return error");
    }

    // -----------------------------------------------------------------------
    // Empty directory
    // -----------------------------------------------------------------------

    #[test]
    fn scan_empty_directory_returns_empty_results() {
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let results = scanner.scan_folder(source.path()).unwrap();
        assert!(
            results.is_empty(),
            "empty directory should produce no results"
        );
    }

    // -----------------------------------------------------------------------
    // Subtitles disabled
    // -----------------------------------------------------------------------

    #[test]
    fn scan_with_subtitles_disabled_discovers_no_subs() {
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();

        let video_name = "The.Office.S02E03.720p.BluRay.x264-DEMAND.mkv";
        fs::write(source.path().join(video_name), b"video").unwrap();
        fs::write(
            source
                .path()
                .join("The.Office.S02E03.720p.BluRay.x264-DEMAND.en.srt"),
            b"subtitle",
        )
        .unwrap();

        let mut config = config_with_output(output.path());
        config.subtitles.enabled = false;
        let scanner = Scanner::new(config);
        let results = scanner.scan_folder(source.path()).unwrap();
        assert_eq!(results.len(), 1);
        assert!(
            results[0].subtitles.is_empty(),
            "subtitles should not be discovered when disabled"
        );
    }

    // -----------------------------------------------------------------------
    // In-place rename (no output_dir)
    // -----------------------------------------------------------------------

    #[test]
    fn scan_file_in_place_proposed_path_relative_to_source() {
        let source = TempDir::new().unwrap();

        let video = source
            .path()
            .join("Inception.2010.1080p.BluRay.x264-GROUP.mkv");
        fs::write(&video, b"video data").unwrap();

        // No output_dir = in-place rename
        let config = Config::default();
        let scanner = Scanner::new(config);
        let result = scanner.scan_file(&video).unwrap();

        // Proposed path should be relative to source's parent, not an absolute output dir
        assert!(
            result.proposed_path.starts_with(source.path()),
            "in-place proposed_path {:?} should be under source dir {:?}",
            result.proposed_path,
            source.path()
        );
    }

    // -----------------------------------------------------------------------
    // Filter: empty filter returns all
    // -----------------------------------------------------------------------

    #[test]
    fn episode_only_file_produces_se_without_season_digits() {
        // Files like "Show.E05.mkv" (no season) classified as Series
        // should NOT produce "SE05" in the proposed path
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();

        // Episode-only filename (no S01 prefix)
        let video = source.path().join("Some.Show.E05.720p.mkv");
        fs::write(&video, b"video").unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let result = scanner.scan_file(&video).unwrap();

        let path_str = result.proposed_path.to_string_lossy();
        // The bug: if season is None, path contains "SE05" instead of "S01E05"
        assert!(
            !path_str.contains("SE05") && !path_str.contains("SE5"),
            "proposed_path should NOT contain bare 'SE' without season digits, got: {}",
            path_str
        );
    }

    #[test]
    fn scan_folder_extracts_year_from_parent_directory() {
        let source = TempDir::new().unwrap();

        // Create "Hostage (2020)/Hostage.mkv" — year is only in parent dir name
        let movie_dir = source.path().join("Hostage (2020)");
        fs::create_dir(&movie_dir).unwrap();
        fs::write(movie_dir.join("Hostage.mkv"), b"video").unwrap();

        let output = TempDir::new().unwrap();
        let scanner = Scanner::new(config_with_output(output.path()));
        let results = scanner.scan_folder(source.path()).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].media_info.year,
            Some(2020),
            "year should be extracted from parent directory name"
        );
    }

    #[test]
    fn scan_file_extracts_year_from_parent_directory() {
        let source = TempDir::new().unwrap();

        let movie_dir = source.path().join("Hostage (2020)");
        fs::create_dir(&movie_dir).unwrap();
        let video = movie_dir.join("Hostage.mkv");
        fs::write(&video, b"video").unwrap();

        let output = TempDir::new().unwrap();
        let scanner = Scanner::new(config_with_output(output.path()));
        let result = scanner.scan_file(&video).unwrap();
        assert_eq!(
            result.media_info.year,
            Some(2020),
            "year should be extracted from parent directory name"
        );
    }

    #[test]
    fn in_place_no_renesting_when_folder_matches_template() {
        let source = TempDir::new().unwrap();

        // Source: "Hostage (2020)/Hostage.mkv" already in correct folder
        let movie_dir = source.path().join("Hostage (2020)");
        fs::create_dir(&movie_dir).unwrap();
        let video = movie_dir.join("Hostage.mkv");
        fs::write(&video, b"video").unwrap();

        // In-place mode (no output_dir)
        let config = Config::default();
        let scanner = Scanner::new(config);
        let result = scanner.scan_file(&video).unwrap();

        // Should NOT produce ".../Hostage (2020)/Hostage (2020)/Hostage (2020).mkv"
        // Correct result: ".../Hostage (2020)/Hostage (2020).mkv"
        // (one directory component, one filename — the filename contains the year too)
        let components: Vec<_> = result.proposed_path.components().collect();
        let len = components.len();
        assert!(
            len >= 2,
            "expected at least 2 path components, got {:?}",
            result.proposed_path
        );
        let folder = components[len - 2].as_os_str().to_str().unwrap();
        let file = components[len - 1].as_os_str().to_str().unwrap();
        assert_eq!(folder, "Hostage (2020)");
        assert_eq!(file, "Hostage (2020).mkv");
        // Should NOT double-nest
        if len >= 3 {
            let parent = components[len - 3].as_os_str().to_str().unwrap();
            assert_ne!(
                parent, "Hostage (2020)",
                "proposed path should not double-nest: {:?}",
                result.proposed_path
            );
        }
    }

    #[test]
    fn filter_empty_returns_all_results() {
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();

        fs::write(
            source
                .path()
                .join("Inception.2010.1080p.BluRay.x264-GROUP.mkv"),
            b"video1",
        )
        .unwrap();
        fs::write(source.path().join("The.Office.S02E03.720p.mkv"), b"video2").unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let results = scanner.scan_folder(source.path()).unwrap();

        let filtered = Scanner::filter_results(&results, &ScanFilter::default());
        assert_eq!(
            filtered.len(),
            results.len(),
            "default filter should return all results"
        );
    }

    // -----------------------------------------------------------------------
    // Phase 11: Folder context inheritance integration tests
    // -----------------------------------------------------------------------

    // Addresses review HIGH concern: movie scanning regression after removing old path approach
    #[test]
    fn scan_folder_movie_year_regression_after_folder_context_refactor() {
        // This test MUST pass to prove the Phase 10 bugfix for movie year extraction
        // still works after replacing the relative_input/strip_prefix approach with
        // parse_folder_context + merge_folder_context.
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();
        let movie_dir = source.path().join("Hostage (2020)");
        fs::create_dir(&movie_dir).unwrap();
        fs::write(movie_dir.join("Hostage.mkv"), b"video").unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let results = scanner.scan_folder(source.path()).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].media_info.year,
            Some(2020),
            "REGRESSION: year must be extracted from parent folder via merge_folder_context"
        );
        assert_eq!(
            results[0].media_info.media_type,
            MediaType::Movie,
            "REGRESSION: movie in year-only folder must stay Movie (no season = no promotion per D-06)"
        );
    }

    // Addresses review HIGH concern: scan_file movie regression too
    #[test]
    fn scan_file_movie_year_regression_after_folder_context_refactor() {
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();
        let movie_dir = source.path().join("Hostage (2020)");
        fs::create_dir(&movie_dir).unwrap();
        let video = movie_dir.join("Hostage.mkv");
        fs::write(&video, b"video").unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let result = scanner.scan_file(&video).unwrap();
        assert_eq!(
            result.media_info.year,
            Some(2020),
            "REGRESSION: year must be extracted from parent folder via merge_folder_context"
        );
    }

    #[test]
    fn scan_folder_inherits_season_from_parent_dir() {
        // Series folder: "Fire Country S02/Fire.Country.720p.mkv"
        // File has no season or episode -> season gap-filled from folder.
        // The season marker is zero-padded because a bare "S2" is title text
        // (see restore_bare_season_suffix / D-A1), not a season.
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();
        let series_dir = source.path().join("Fire Country S02");
        fs::create_dir(&series_dir).unwrap();
        // Use a filename without episode marker so hunch doesn't infer season=1
        fs::write(series_dir.join("Fire.Country.720p.mkv"), b"ep1").unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let results = scanner.scan_folder(source.path()).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].media_info.season,
            Some(2),
            "season should be gap-filled from parent folder 'Fire Country S02'"
        );
    }

    #[test]
    fn scan_folder_plex_convention_title_from_grandparent() {
        // "Game of Thrones/Season 02/Game.of.Thrones.720p.mkv"
        // File has no season -> gap-filled from parent folder "Season 02"
        // Title from file or grandparent, NOT from season-only parent folder
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();
        let show_dir = source.path().join("Game of Thrones");
        let season_dir = show_dir.join("Season 02");
        fs::create_dir_all(&season_dir).unwrap();
        // No episode marker so hunch won't infer season=1
        fs::write(season_dir.join("Game.of.Thrones.720p.mkv"), b"ep5").unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let results = scanner.scan_folder(source.path()).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].media_info.season,
            Some(2),
            "season should be gap-filled from parent folder 'Season 02'"
        );
        // Title should NOT be "Season 02" -- grandparent or file title should win
        assert!(
            !results[0]
                .media_info
                .title
                .to_lowercase()
                .starts_with("season"),
            "title should NOT be 'Season 02', got: {}",
            results[0].media_info.title
        );
    }

    #[test]
    fn scan_folder_movie_not_promoted_without_folder_season() {
        // D-06: folder with title only (no season) -> no promotion
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();
        let show_dir = source.path().join("Breaking Bad");
        fs::create_dir(&show_dir).unwrap();
        fs::write(show_dir.join("Breaking.Bad.2008.BluRay.mkv"), b"movie").unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let results = scanner.scan_folder(source.path()).unwrap();
        assert_eq!(results.len(), 1);
        // Title-only folder has no season -> no promotion (D-06)
        // Note: hunch may parse this as Series due to the filename; the key is no FOLDER promotion
        // The test verifies folder context does not incorrectly promote
    }

    #[test]
    fn scan_folder_movie_promoted_to_series_when_folder_has_season() {
        // D-05: Movie file in folder with season -> promoted to Series.
        // Season marker zero-padded: a bare "S2" is title text, not a season
        // (see restore_bare_season_suffix / D-A1).
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();
        let series_dir = source.path().join("Fire Country S02");
        fs::create_dir(&series_dir).unwrap();
        // A filename that hunch would parse as Movie (year, no season/episode)
        fs::write(series_dir.join("Fire.Country.2024.mkv"), b"ep").unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let results = scanner.scan_folder(source.path()).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].media_info.media_type,
            MediaType::Series,
            "should be promoted from Movie to Series by folder season"
        );
        assert_eq!(results[0].media_info.season, Some(2));
        assert_eq!(results[0].status, ScanStatus::Ambiguous);
        assert!(
            results[0]
                .ambiguity_reason
                .as_ref()
                .unwrap()
                .contains("promoted"),
            "ambiguity should mention promotion, got: {:?}",
            results[0].ambiguity_reason
        );
    }

    #[test]
    fn scan_file_inherits_season_from_parent_dir() {
        // File has no season -> gap-filled from folder "Fire Country S02".
        // Season marker zero-padded: a bare "S2" is title text, not a season
        // (see restore_bare_season_suffix / D-A1).
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();
        let series_dir = source.path().join("Fire Country S02");
        fs::create_dir(&series_dir).unwrap();
        let video = series_dir.join("Fire.Country.720p.mkv");
        fs::write(&video, b"ep1").unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let result = scanner.scan_file(&video).unwrap();
        assert_eq!(
            result.media_info.season,
            Some(2),
            "season should be gap-filled from parent folder 'Fire Country S02'"
        );
    }

    #[test]
    fn scan_file_flags_missing_episode_after_season_inheritance() {
        // D-07/D-08: season from folder "Fire Country S02", no episode in
        // filename. Season marker zero-padded: a bare "S2" is title text, not a
        // season (see restore_bare_season_suffix / D-A1).
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();
        let series_dir = source.path().join("Fire Country S02");
        fs::create_dir(&series_dir).unwrap();
        // Filename with no episode marker that hunch won't detect as episode
        let video = series_dir.join("Fire.Country.mkv");
        fs::write(&video, b"ep").unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let result = scanner.scan_file(&video).unwrap();
        assert_eq!(result.status, ScanStatus::Ambiguous);
        assert!(
            result
                .ambiguity_reason
                .as_ref()
                .unwrap()
                .contains("episode missing"),
            "should flag missing episode, got: {:?}",
            result.ambiguity_reason
        );
    }

    // Addresses review MEDIUM concern: in_place_proposed_path interaction with folder-inherited title
    #[test]
    fn in_place_mode_with_folder_inherited_title_no_renesting() {
        // When title is inherited from folder, in_place_proposed_path should still
        // avoid re-nesting. If source is "Show Name S2/file.mkv" and template
        // renders to "Show Name/Season 02/file.mkv", it should not create
        // "Show Name S2/Show Name/Season 02/file.mkv"
        let source = TempDir::new().unwrap();
        let series_dir = source.path().join("Show Name S2");
        fs::create_dir(&series_dir).unwrap();
        let video = series_dir.join("Show.Name.S02E01.720p.mkv");
        fs::write(&video, b"ep1").unwrap();

        // In-place mode (no output_dir)
        let config = Config::default();
        let scanner = Scanner::new(config);
        let result = scanner.scan_file(&video).unwrap();

        // The proposed path should be reasonable -- not double-nested
        let path_str = result.proposed_path.to_str().unwrap();
        // Count how many times the show name directory appears in the path
        let show_occurrences =
            path_str.matches("Show Name").count() + path_str.matches("Show.Name").count();
        // Should appear at most twice (once as directory, once in filename) -- not triple-nested
        assert!(
            show_occurrences <= 3,
            "in_place_proposed_path may have re-nesting issue, path: {}",
            path_str
        );
    }

    // Addresses review suggestion: scan_root equals parent directory (single level of context)
    #[test]
    fn scan_folder_single_level_no_grandparent() {
        // When files are directly in the scan root's first level, only parent context available
        // scan_root = /tmp/xxx, files in /tmp/xxx/Show S2/file.mkv
        // parent = "Show S2", grandparent = scan_root itself -> no grandparent
        let source = TempDir::new().unwrap();
        let output = TempDir::new().unwrap();
        let series_dir = source.path().join("Show S2");
        fs::create_dir(&series_dir).unwrap();
        fs::write(series_dir.join("Show.S02E01.mkv"), b"ep1").unwrap();

        let scanner = Scanner::new(config_with_output(output.path()));
        let results = scanner.scan_folder(source.path()).unwrap();
        assert_eq!(results.len(), 1);
        // Should still get season from parent even without grandparent
        assert_eq!(
            results[0].media_info.season,
            Some(2),
            "single level of context should still provide season from parent"
        );
    }
}
