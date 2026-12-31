//! Subtitle discovery, language/type detection, and path generation.
//!
//! Subtitles are dependents of video files. This module discovers them using
//! four strategies (sidecar, subfolder, nested language folder, VobSub pairs),
//! detects language and type, and generates output paths following the video's
//! renamed path with language/type suffixes. The subfolder strategy also covers
//! folders named after the video; its finds are filtered by preferred language.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use tracing::debug;

use crate::fs_util::is_video_file;
use crate::parser::parse_filename;
use crate::types::{DiscoveryMethod, DiscoveryToggles, SubtitleMatch, SubtitleType};

/// Known subtitle file extensions.
const SUBTITLE_EXTENSIONS: &[&str] = &["srt", "ass", "ssa", "sub", "idx", "sup", "vtt"];

/// Standard subfolder names that may contain subtitle files.
const SUBS_FOLDER_NAMES: &[&str] = &["subs", "subtitles", "sub"];

/// Mapping of filename indicators to subtitle types.
const TYPE_INDICATORS: &[(&str, SubtitleType)] = &[
    ("forced", SubtitleType::Forced),
    ("sdh", SubtitleType::Sdh),
    ("hi", SubtitleType::Hi),
    ("hearing.impaired", SubtitleType::Hi),
    ("commentary", SubtitleType::Commentary),
];

/// Language code used when a subtitle's language cannot be determined.
const UNDETERMINED: &str = "und";

/// ISO 639-2 (bibliographic, terminology) pairs that differ. For every other
/// language the ISO 639-2/B code equals isolang's `to_639_3()`.
const BIBLIOGRAPHIC_CODES: &[(&str, &str)] = &[
    ("alb", "sqi"),
    ("arm", "hye"),
    ("baq", "eus"),
    ("bur", "mya"),
    ("chi", "zho"),
    ("cze", "ces"),
    ("dut", "nld"),
    ("fre", "fra"),
    ("geo", "kat"),
    ("ger", "deu"),
    ("gre", "ell"),
    ("ice", "isl"),
    ("mac", "mkd"),
    ("mao", "mri"),
    ("may", "msa"),
    ("per", "fas"),
    ("rum", "ron"),
    ("slo", "slk"),
    ("tib", "bod"),
    ("wel", "cym"),
];

/// Intermediate representation before enrichment with language/type/path.
struct RawSubtitle {
    /// Path to the discovered subtitle file.
    source_path: PathBuf,
    /// How it was discovered.
    discovery_method: DiscoveryMethod,
    /// Pre-detected language (e.g. from folder name), if any.
    pre_language: Option<String>,
}

/// Discovers, classifies, and generates rename paths for subtitle files
/// associated with video files.
pub struct SubtitleDiscovery {
    toggles: DiscoveryToggles,
    preferred_languages: Vec<String>,
}

impl SubtitleDiscovery {
    /// Returns the preferred languages for this discovery instance.
    pub fn preferred_languages(&self) -> &[String] {
        &self.preferred_languages
    }

    /// Create a new subtitle discovery instance.
    ///
    /// `toggles` controls which discovery methods are active.
    /// `preferred_languages` lists the languages taken from subtitle folders,
    /// as ISO 639 codes or English names. Empty means all languages. Subtitles
    /// found by the other methods are not filtered.
    pub fn new(toggles: DiscoveryToggles, preferred_languages: Vec<String>) -> Self {
        Self {
            toggles,
            preferred_languages,
        }
    }

    /// Discover all subtitle files for a given video file.
    ///
    /// `video_path` is the original video file path on disk.
    /// `video_proposed_stem` is the proposed output stem (without extension)
    /// that subtitles should follow.
    /// `video_output_dir` is the directory component of the video's proposed path;
    /// subtitle proposed paths are placed under this directory.
    ///
    /// Returns a list of `SubtitleMatch` entries with proposed paths generated
    /// from the video's proposed stem.
    pub fn discover_for_video(
        &self,
        video_path: &Path,
        video_proposed_stem: &str,
        video_output_dir: &Path,
    ) -> Vec<SubtitleMatch> {
        let mut raw: Vec<RawSubtitle> = Vec::new();

        if self.toggles.sidecar {
            raw.extend(self.discover_sidecar(video_path));
        }
        if self.toggles.subs_subfolder {
            raw.extend(self.discover_subfolder(video_path));
        }
        if self.toggles.nested_language_folders {
            raw.extend(self.discover_nested_language(video_path));
        }
        if self.toggles.vobsub_pairs {
            raw.extend(self.discover_vobsub(video_path));
        }

        let video_stem = video_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");

        let matches = raw
            .into_iter()
            .map(|r| self.enrich(r, video_stem, video_proposed_stem, video_output_dir))
            .collect();
        self.select(matches)
    }

    /// Keep every match from the other methods and add the folder finds worth
    /// taking: preferred languages, no commentary, SDH/HI only when that
    /// language has no plain subtitle, undetermined only when nothing else was
    /// selected, and never two subtitles for one target.
    fn select(&self, matches: Vec<SubtitleMatch>) -> Vec<SubtitleMatch> {
        let plain_languages: HashSet<String> = matches
            .iter()
            .filter(|m| m.subtitle_type.is_none())
            .map(|m| m.language.clone())
            .collect();
        let preferred: Vec<String> = self
            .preferred_languages
            .iter()
            .filter_map(|l| detect_language_from_string(l))
            .collect();

        let total = matches.len();
        let (finds, mut selected): (Vec<_>, Vec<_>) = matches
            .into_iter()
            .partition(|m| m.discovery_method == DiscoveryMethod::SubsSubfolder);
        let (undetermined, known): (Vec<_>, Vec<_>) = finds
            .into_iter()
            .filter(|m| match m.subtitle_type {
                Some(SubtitleType::Commentary) => false,
                Some(SubtitleType::Sdh | SubtitleType::Hi) => {
                    !plain_languages.contains(&m.language)
                }
                _ => true,
            })
            .partition(|m| m.language == UNDETERMINED);

        for find in known {
            // Test the configured list: only unknown values must not mean "all".
            let wanted = self.preferred_languages.is_empty() || preferred.contains(&find.language);
            if wanted && !selected.iter().any(|m| clashes(m, &find)) {
                selected.push(find);
            }
        }
        // Decided once for the group, so an undetermined .idx keeps its .sub.
        if selected.is_empty() {
            for find in undetermined {
                if !selected.iter().any(|m| clashes(m, &find)) {
                    selected.push(find);
                }
            }
        }

        debug!(
            left_in_place = total - selected.len(),
            "selected folder subtitles"
        );
        selected
    }

    /// Enrich a raw subtitle with language, type, and proposed path.
    ///
    /// `video_stem` is the video's original file stem, used to isolate the
    /// subtitle filename's tail for language detection.
    fn enrich(
        &self,
        raw: RawSubtitle,
        video_stem: &str,
        video_proposed_stem: &str,
        video_output_dir: &Path,
    ) -> SubtitleMatch {
        let filename = raw
            .source_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");

        // Use pre-detected language (from folder discovery) or detect from the filename tail
        let language = raw
            .pre_language
            .unwrap_or_else(|| detect_language(filename, video_stem));

        let subtitle_type = detect_subtitle_type(filename, video_stem);

        let extension = raw
            .source_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("srt");

        let proposed_path = generate_proposed_path(
            video_output_dir,
            video_proposed_stem,
            &language,
            subtitle_type.as_ref(),
            extension,
        );

        // Determine companion path for VobSub pairs
        let companion_path = if raw.discovery_method == DiscoveryMethod::VobSub {
            let ext = raw
                .source_path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("");
            let companion_ext = if ext == "idx" { "sub" } else { "idx" };
            Some(raw.source_path.with_extension(companion_ext))
        } else {
            None
        };

        SubtitleMatch {
            source_path: raw.source_path,
            proposed_path,
            language,
            subtitle_type,
            discovery_method: raw.discovery_method,
            is_vobsub_pair: raw.discovery_method == DiscoveryMethod::VobSub,
            companion_path,
        }
    }

    /// Discover sidecar subtitles in the same directory as the video.
    fn discover_sidecar(&self, video_path: &Path) -> Vec<RawSubtitle> {
        let video_dir = match video_path.parent() {
            Some(d) => d,
            None => return Vec::new(),
        };
        let video_stem = match video_path.file_stem().and_then(|s| s.to_str()) {
            Some(s) => s,
            None => return Vec::new(),
        };

        debug!(video_stem, dir = %video_dir.display(), "scanning sidecar subtitles");

        list_subtitle_files(video_dir)
            .into_iter()
            .filter(|path| {
                let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                // Must start with video stem followed by a dot
                fname.starts_with(video_stem)
                    && fname.as_bytes().get(video_stem.len()) == Some(&b'.')
            })
            // Exclude VobSub files from sidecar -- they are handled by discover_vobsub
            .filter(|path| {
                let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
                ext != "idx" && ext != "sub"
            })
            .map(|path| RawSubtitle {
                source_path: path,
                discovery_method: DiscoveryMethod::Sidecar,
                pre_language: None,
            })
            .collect()
    }

    /// Discover subtitles in a folder named after the video, beside it or inside
    /// Subs/, Subtitles/ or Sub/, and loose files in those Subs folders.
    ///
    /// A loose file not named after the video is taken only when the video is
    /// the only one in its directory and the file names no other episode.
    fn discover_subfolder(&self, video_path: &Path) -> Vec<RawSubtitle> {
        let video_dir = match video_path.parent() {
            Some(d) => d,
            None => return Vec::new(),
        };
        let video_stem = match video_path.file_stem().and_then(|s| s.to_str()) {
            Some(s) => s,
            None => return Vec::new(),
        };

        debug!(video_stem, dir = %video_dir.display(), "scanning subfolder subtitles");

        let mut paths = list_subtitle_files(&video_dir.join(video_stem));

        let entries = match fs::read_dir(video_dir) {
            Ok(e) => e,
            Err(_) => return Vec::new(),
        };

        let mut video_count = 0;
        let mut subs_dirs = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                if is_video_file(&path) {
                    video_count += 1;
                }
                continue;
            }
            let dir_name = entry.file_name().to_string_lossy().to_lowercase();
            if SUBS_FOLDER_NAMES.contains(&dir_name.as_str()) {
                subs_dirs.push(path);
            }
        }

        let video_name = video_path.file_name().and_then(|n| n.to_str());
        for subs_dir in subs_dirs {
            paths.extend(list_subtitle_files(&subs_dir.join(video_stem)));
            paths.extend(list_subtitle_files(&subs_dir).into_iter().filter(|path| {
                let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                let named_after_video = fname.starts_with(video_stem)
                    && fname.as_bytes().get(video_stem.len()) == Some(&b'.');
                named_after_video
                    || (video_count == 1
                        && episode_in_name(fname)
                            .is_none_or(|e| Some(e) == video_name.and_then(episode_in_name)))
            }));
        }

        // read_dir order is arbitrary, and the first of two clashing files wins.
        paths.sort_by(|a, b| a.file_name().cmp(&b.file_name()).then_with(|| a.cmp(b)));

        paths
            .into_iter()
            .map(|source_path| RawSubtitle {
                source_path,
                discovery_method: DiscoveryMethod::SubsSubfolder,
                pre_language: None,
            })
            .collect()
    }

    /// Discover subtitles in language-named subdirectories.
    fn discover_nested_language(&self, video_path: &Path) -> Vec<RawSubtitle> {
        let video_dir = match video_path.parent() {
            Some(d) => d,
            None => return Vec::new(),
        };
        let video_stem = match video_path.file_stem().and_then(|s| s.to_str()) {
            Some(s) => s,
            None => return Vec::new(),
        };

        debug!(video_stem, dir = %video_dir.display(), "scanning nested language folders");

        let mut results = Vec::new();

        let entries = match fs::read_dir(video_dir) {
            Ok(e) => e,
            Err(_) => return results,
        };

        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let dir_name = match path.file_name().and_then(|n| n.to_str()) {
                Some(n) => n,
                None => continue,
            };

            // Skip standard subs folders and the folder named after the video --
            // those are handled by discover_subfolder
            let dir_lower = dir_name.to_lowercase();
            if SUBS_FOLDER_NAMES.contains(&dir_lower.as_str()) || dir_name == video_stem {
                continue;
            }

            // Try to detect language from the directory name
            let lang = match detect_language_from_string(dir_name) {
                Some(l) => l,
                None => continue,
            };

            // Search for subtitle files in this language folder
            for sub_path in list_subtitle_files(&path) {
                let fname = sub_path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if fname.starts_with(video_stem) {
                    results.push(RawSubtitle {
                        source_path: sub_path,
                        discovery_method: DiscoveryMethod::NestedLanguage,
                        pre_language: Some(lang.clone()),
                    });
                }
            }
        }

        results
    }

    /// Discover VobSub pairs (.idx + .sub) in the same directory.
    fn discover_vobsub(&self, video_path: &Path) -> Vec<RawSubtitle> {
        let video_dir = match video_path.parent() {
            Some(d) => d,
            None => return Vec::new(),
        };
        let video_stem = match video_path.file_stem().and_then(|s| s.to_str()) {
            Some(s) => s,
            None => return Vec::new(),
        };

        debug!(video_stem, dir = %video_dir.display(), "scanning VobSub pairs");

        let mut results = Vec::new();

        // Find .idx files matching the video stem
        let entries = match fs::read_dir(video_dir) {
            Ok(e) => e,
            Err(_) => return results,
        };

        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
            if ext != "idx" {
                continue;
            }
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            if !stem.starts_with(video_stem) {
                continue;
            }

            // Check that the companion .sub file exists
            let sub_path = path.with_extension("sub");
            if !sub_path.exists() {
                debug!(idx = %path.display(), "skipping orphaned .idx (no .sub companion)");
                continue;
            }

            // Return the .idx file; the .sub companion is tracked in companion_path
            results.push(RawSubtitle {
                source_path: path,
                discovery_method: DiscoveryMethod::VobSub,
                pre_language: None,
            });
        }

        results
    }
}

/// Whether two subtitles of one video must not both be renamed: they share a
/// target (ignoring case), or they would combine an `.idx` and a `.sub` from
/// different sources.
fn clashes(a: &SubtitleMatch, b: &SubtitleMatch) -> bool {
    let lower = |p: &Path| p.to_string_lossy().to_lowercase();
    let is_vobsub = |m: &SubtitleMatch| {
        m.source_path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("idx") || e.eq_ignore_ascii_case("sub"))
    };

    lower(&a.proposed_path) == lower(&b.proposed_path)
        || (is_vobsub(a)
            && is_vobsub(b)
            && lower(&a.proposed_path.with_extension(""))
                == lower(&b.proposed_path.with_extension(""))
            && a.source_path.with_extension("") != b.source_path.with_extension(""))
}

/// Season and episodes named in a file name, or `None` without a season.
fn episode_in_name(filename: &str) -> Option<(u16, Vec<u16>)> {
    // Parsing fails without a title, so give names like "S01E04.eng.srt" one.
    let info = parse_filename(&format!("Title.{filename}")).ok()?;
    Some((info.season?, info.episodes))
}

/// List all files with subtitle extensions in a directory (non-recursive).
///
/// Skips `._` files, which macOS writes next to real ones on network shares.
fn list_subtitle_files(dir: &Path) -> Vec<PathBuf> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };

    entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_file() || entry.file_name().to_string_lossy().starts_with("._") {
                return None;
            }
            let ext = path.extension()?.to_str()?.to_lowercase();
            if SUBTITLE_EXTENSIONS.contains(&ext.as_str()) {
                Some(path)
            } else {
                None
            }
        })
        .collect()
}

/// Convert a language to its ISO 639-2/B code.
fn to_639_2b(lang: isolang::Language) -> String {
    let t = lang.to_639_3();
    BIBLIOGRAPHIC_CODES
        .iter()
        .find(|(_, term)| *term == t)
        .map_or(t, |(bib, _)| bib)
        .to_string()
}

/// Match a single alphabetic token as a language and return its ISO 639-2/B code.
///
/// Accepts a 2-letter ISO 639-1 code, a 3-letter ISO 639-2/B or 639-3 code, or
/// an English language name. 3-letter codes and names only match languages that
/// also have an ISO 639-1 code, which rejects words such as "the", "and", "day".
fn match_language_token(token: &str) -> Option<String> {
    let lower = token.to_lowercase();
    let lang = match lower.len() {
        2 => isolang::Language::from_639_1(&lower),
        3 => {
            let term = BIBLIOGRAPHIC_CODES
                .iter()
                .find(|(bib, _)| *bib == lower)
                .map_or(lower.as_str(), |(_, term)| term);
            isolang::Language::from_639_3(term).filter(|l| l.to_639_1().is_some())
        }
        _ => isolang::Language::from_name_lowercase(&lower).filter(|l| l.to_639_1().is_some()),
    }?;
    Some(to_639_2b(lang))
}

/// The subtitle's file name without its extension and leading `video_stem`.
fn subtitle_tail<'a>(filename: &'a str, video_stem: &str) -> &'a str {
    let name = filename.rsplit_once('.').map_or(filename, |(stem, _)| stem);
    name.strip_prefix(video_stem).unwrap_or(name)
}

/// Detect a subtitle's language from the tail of its filename.
///
/// If the subtitle name starts with `video_stem` only the remainder is
/// examined. Dot-segments are walked from the end, skipping empty segments,
/// segments without letters, and type indicators (`forced`, `sdh`, ...). The
/// first remaining segment is the only candidate. Returns an ISO 639-2/B code,
/// or "und" when undetermined.
fn detect_language(filename: &str, video_stem: &str) -> String {
    let candidate = subtitle_tail(filename, video_stem)
        .split('.')
        .rev()
        .find(|segment| {
            let lower = segment.to_lowercase();
            segment.chars().any(char::is_alphabetic)
                && !TYPE_INDICATORS
                    .iter()
                    .any(|(ind, _)| ind.split('.').any(|word| word == lower))
        });

    candidate
        .and_then(detect_language_from_string)
        .unwrap_or_else(|| UNDETERMINED.to_string())
}

/// Try to detect a language from an arbitrary string (folder name, etc.).
///
/// Splits on non-alphabetic characters and returns the ISO 639-2/B code of the
/// first token, left to right, that matches a language (see
/// [`match_language_token`]).
fn detect_language_from_string(s: &str) -> Option<String> {
    s.split(|c: char| !c.is_alphabetic())
        .filter(|t| !t.is_empty())
        .find_map(match_language_token)
}

/// Detect subtitle type from the words after `video_stem` in the filename.
///
/// Only whole words count, so "Machinist" and "chi" are not `hi`. The first
/// match in [`TYPE_INDICATORS`] order wins, so a track marked both SDH and
/// forced is forced.
fn detect_subtitle_type(filename: &str, video_stem: &str) -> Option<SubtitleType> {
    let tail = subtitle_tail(filename, video_stem).to_lowercase();
    let words: Vec<&str> = tail
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();

    TYPE_INDICATORS
        .iter()
        .find(|(indicator, _)| {
            let wanted: Vec<&str> = indicator.split('.').collect();
            words.windows(wanted.len()).any(|w| w == wanted)
        })
        .map(|(_, sub_type)| *sub_type)
}

/// Generate a proposed subtitle path from video output directory, stem, language, type, and extension.
///
/// Format: `{video_output_dir}/{video_proposed_stem}.{lang}[.{type}].{ext}`, where
/// `lang` is the ISO 639-2/B code. The language segment is omitted when it is "und".
/// Collapses adjacent dots to prevent ".." in output.
/// An empty `video_output_dir` produces a bare filename (no leading separator).
fn generate_proposed_path(
    video_output_dir: &Path,
    video_proposed_stem: &str,
    language: &str,
    sub_type: Option<&SubtitleType>,
    extension: &str,
) -> PathBuf {
    let mut name = video_proposed_stem.to_string();
    if language != UNDETERMINED {
        name.push('.');
        name.push_str(language);
    }

    if let Some(st) = sub_type {
        name.push('.');
        name.push_str(&st.to_string());
    }

    name.push('.');
    name.push_str(extension);

    // Collapse any ".." to "." as a safety measure
    while name.contains("..") {
        name = name.replace("..", ".");
    }

    video_output_dir.join(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// Helper: create a file at the given path with empty content.
    fn touch(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, "").unwrap();
    }

    /// Helper: create a SubtitleDiscovery with all toggles enabled.
    fn discovery_all_enabled() -> SubtitleDiscovery {
        SubtitleDiscovery::new(DiscoveryToggles::default(), vec!["en".into()])
    }

    // -----------------------------------------------------------------------
    // Discovery: Sidecar
    // -----------------------------------------------------------------------

    #[test]
    fn sidecar_finds_subtitle_with_language_suffix() {
        let dir = TempDir::new().unwrap();
        touch(&dir.path().join("Movie.mkv"));
        touch(&dir.path().join("Movie.en.srt"));

        let disc = discovery_all_enabled();
        let results =
            disc.discover_for_video(&dir.path().join("Movie.mkv"), "Movie", Path::new(""));

        let sidecar: Vec<_> = results
            .iter()
            .filter(|s| s.discovery_method == DiscoveryMethod::Sidecar)
            .collect();
        assert!(!sidecar.is_empty(), "should find sidecar subtitle");
        assert_eq!(sidecar[0].language, "eng");
    }

    #[test]
    fn sidecar_finds_subtitle_without_language() {
        // Use a named subdirectory so the parent folder name is deterministic
        // and won't accidentally match an ISO 639-3 language code from the
        // random tempdir name.
        let dir = TempDir::new().unwrap();
        let media_dir = dir.path().join("media");
        touch(&media_dir.join("Movie.mkv"));
        touch(&media_dir.join("Movie.srt"));

        let disc = discovery_all_enabled();
        let results = disc.discover_for_video(&media_dir.join("Movie.mkv"), "Movie", Path::new(""));

        let sidecar: Vec<_> = results
            .iter()
            .filter(|s| s.discovery_method == DiscoveryMethod::Sidecar)
            .collect();
        assert!(
            !sidecar.is_empty(),
            "should find sidecar subtitle without lang"
        );
        assert_eq!(sidecar[0].proposed_path, PathBuf::from("Movie.srt"));
        assert_eq!(sidecar[0].language, "und");
    }

    // -----------------------------------------------------------------------
    // Discovery: Subfolder
    // -----------------------------------------------------------------------

    #[test]
    fn subfolder_finds_subtitle_in_subs_dir() {
        let dir = TempDir::new().unwrap();
        touch(&dir.path().join("Movie.mkv"));
        let subs_dir = dir.path().join("Subs");
        touch(&subs_dir.join("Movie.en.srt"));

        let disc = discovery_all_enabled();
        let results =
            disc.discover_for_video(&dir.path().join("Movie.mkv"), "Movie", Path::new(""));

        let subfolder: Vec<_> = results
            .iter()
            .filter(|s| s.discovery_method == DiscoveryMethod::SubsSubfolder)
            .collect();
        assert!(
            !subfolder.is_empty(),
            "should find subtitle in Subs/ folder"
        );
    }

    #[test]
    fn subfolder_checks_case_insensitive_names() {
        let dir = TempDir::new().unwrap();
        touch(&dir.path().join("Movie.mkv"));

        // Create subtitles in "subtitles" (lowercase)
        let sub_dir = dir.path().join("subtitles");
        touch(&sub_dir.join("Movie.en.srt"));

        let disc = discovery_all_enabled();
        let results =
            disc.discover_for_video(&dir.path().join("Movie.mkv"), "Movie", Path::new(""));

        let subfolder: Vec<_> = results
            .iter()
            .filter(|s| s.discovery_method == DiscoveryMethod::SubsSubfolder)
            .collect();
        assert!(
            !subfolder.is_empty(),
            "should find subtitle in case-insensitive subfolder"
        );
    }

    // -----------------------------------------------------------------------
    // Discovery: Nested Language Folders
    // -----------------------------------------------------------------------

    #[test]
    fn nested_language_finds_subtitle_in_english_folder() {
        let dir = TempDir::new().unwrap();
        touch(&dir.path().join("Movie.mkv"));
        let eng_dir = dir.path().join("English");
        touch(&eng_dir.join("Movie.srt"));

        let disc = discovery_all_enabled();
        let results =
            disc.discover_for_video(&dir.path().join("Movie.mkv"), "Movie", Path::new(""));

        let nested: Vec<_> = results
            .iter()
            .filter(|s| s.discovery_method == DiscoveryMethod::NestedLanguage)
            .collect();
        assert!(
            !nested.is_empty(),
            "should find subtitle in English/ folder"
        );
        assert_eq!(nested[0].language, "eng");
    }

    #[test]
    fn nested_language_finds_subtitle_in_iso_code_folder() {
        let dir = TempDir::new().unwrap();
        touch(&dir.path().join("Movie.mkv"));
        let en_dir = dir.path().join("en");
        touch(&en_dir.join("Movie.srt"));

        let disc = discovery_all_enabled();
        let results =
            disc.discover_for_video(&dir.path().join("Movie.mkv"), "Movie", Path::new(""));

        let nested: Vec<_> = results
            .iter()
            .filter(|s| s.discovery_method == DiscoveryMethod::NestedLanguage)
            .collect();
        assert!(!nested.is_empty(), "should find subtitle in en/ folder");
        assert_eq!(nested[0].language, "eng");
    }

    // -----------------------------------------------------------------------
    // Discovery: VobSub
    // -----------------------------------------------------------------------

    #[test]
    fn vobsub_finds_paired_idx_and_sub() {
        let dir = TempDir::new().unwrap();
        touch(&dir.path().join("Movie.mkv"));
        touch(&dir.path().join("Movie.idx"));
        touch(&dir.path().join("Movie.sub"));

        let disc = discovery_all_enabled();
        let results =
            disc.discover_for_video(&dir.path().join("Movie.mkv"), "Movie", Path::new(""));

        let vobsub: Vec<_> = results
            .iter()
            .filter(|s| s.discovery_method == DiscoveryMethod::VobSub)
            .collect();
        assert!(!vobsub.is_empty(), "should find VobSub pair");
        assert!(vobsub.iter().all(|s| s.is_vobsub_pair));
    }

    #[test]
    fn vobsub_ignores_orphaned_idx_without_sub() {
        let dir = TempDir::new().unwrap();
        touch(&dir.path().join("Movie.mkv"));
        touch(&dir.path().join("Movie.idx"));
        // No .sub file

        let disc = discovery_all_enabled();
        let results =
            disc.discover_for_video(&dir.path().join("Movie.mkv"), "Movie", Path::new(""));

        let vobsub: Vec<_> = results
            .iter()
            .filter(|s| s.discovery_method == DiscoveryMethod::VobSub)
            .collect();
        assert!(vobsub.is_empty(), "should not find orphaned .idx");
    }

    // -----------------------------------------------------------------------
    // Discovery: Toggle Control
    // -----------------------------------------------------------------------

    #[test]
    fn disabled_toggle_skips_method() {
        let dir = TempDir::new().unwrap();
        touch(&dir.path().join("Movie.mkv"));
        touch(&dir.path().join("Movie.en.srt"));

        let toggles = DiscoveryToggles {
            sidecar: false,
            subs_subfolder: true,
            nested_language_folders: true,
            vobsub_pairs: true,
        };
        let disc = SubtitleDiscovery::new(toggles, vec!["en".into()]);
        let results =
            disc.discover_for_video(&dir.path().join("Movie.mkv"), "Movie", Path::new(""));

        let sidecar: Vec<_> = results
            .iter()
            .filter(|s| s.discovery_method == DiscoveryMethod::Sidecar)
            .collect();
        assert!(sidecar.is_empty(), "sidecar should be disabled");
    }

    // -----------------------------------------------------------------------
    // Language Detection
    // -----------------------------------------------------------------------

    #[test]
    fn language_from_639_1_suffix() {
        assert_eq!(detect_language("Movie.2020.en.srt", "Movie.2020"), "eng");
    }

    #[test]
    fn language_from_639_2_suffix() {
        assert_eq!(detect_language("Movie.2020.eng.srt", "Movie.2020"), "eng");
    }

    #[test]
    fn language_before_type_indicator() {
        assert_eq!(
            detect_language("Movie.2020.eng.forced.srt", "Movie.2020"),
            "eng"
        );
        assert_eq!(
            detect_language("Movie.en.hearing.impaired.srt", "Movie"),
            "eng"
        );
    }

    #[test]
    fn language_maps_to_bibliographic_codes() {
        for (code, want) in [
            ("fr", "fre"),
            ("fra", "fre"),
            ("fre", "fre"),
            ("French", "fre"),
            ("de", "ger"),
            ("deu", "ger"),
            ("ger", "ger"),
            ("zh", "chi"),
            ("zho", "chi"),
            ("chi", "chi"),
            ("ja", "jpn"),
            ("jpn", "jpn"),
            ("pt-BR", "por"),
        ] {
            let filename = format!("Movie.2020.{code}.srt");
            assert_eq!(detect_language(&filename, "Movie.2020"), want, "{code}");
        }
    }

    #[test]
    fn language_skips_numeric_segment() {
        assert_eq!(detect_language("Movie.eng.2.srt", "Movie"), "eng");
    }

    #[test]
    fn language_from_non_prefixed_name_tokenized() {
        assert_eq!(detect_language("2_English.srt", "Movie"), "eng");
    }

    #[test]
    fn language_rejects_title_words() {
        for stem in [
            "Way.Of.The.Warrior.Kid.2026.1080p.WEBRip.x264.AAC5.1-[YTS.GG - YTS.BZ]",
            "Sense.And.Sensibility.2026.1080p.WEBRip.x264.AAC5.1-[YTS.GG - YTS.BZ]",
        ] {
            assert_eq!(detect_language(&format!("{stem}.srt"), stem), "und");
        }
        for word in ["the", "and", "any", "kid"] {
            let filename = format!("Movie.{word}.srt");
            assert_eq!(detect_language(&filename, "Movie"), "und", "{word}");
        }
    }

    #[test]
    fn language_fallback_to_und() {
        assert_eq!(detect_language("Movie.srt", "Movie"), "und");
    }

    #[test]
    fn language_from_string_case_insensitive_names() {
        for s in ["English", "english", "ENGLISH"] {
            assert_eq!(detect_language_from_string(s), Some("eng".to_string()));
        }
    }

    #[test]
    fn language_from_string_rejects_non_language_words() {
        assert_eq!(detect_language_from_string("Behind The Scenes"), None);
    }

    #[test]
    fn language_from_string_strips_non_alpha() {
        // "Subtitles-English" should try segments, find "English"
        let result = detect_language_from_string("Subtitles-English");
        assert_eq!(result, Some("eng".to_string()));
    }

    // -----------------------------------------------------------------------
    // Type Detection
    // -----------------------------------------------------------------------

    #[test]
    fn type_detects_forced() {
        let t = detect_subtitle_type("Movie.en.forced.srt", "Movie");
        assert_eq!(t, Some(SubtitleType::Forced));
    }

    #[test]
    fn type_detects_sdh() {
        let t = detect_subtitle_type("Movie.en.sdh.srt", "Movie");
        assert_eq!(t, Some(SubtitleType::Sdh));
    }

    #[test]
    fn type_detects_hi() {
        let t = detect_subtitle_type("Movie.en.hi.srt", "Movie");
        assert_eq!(t, Some(SubtitleType::Hi));
    }

    #[test]
    fn type_detects_commentary() {
        let t = detect_subtitle_type("Movie.en.commentary.srt", "Movie");
        assert_eq!(t, Some(SubtitleType::Commentary));
    }

    #[test]
    fn type_none_when_absent() {
        let t = detect_subtitle_type("Movie.en.srt", "Movie");
        assert_eq!(t, None);
    }

    // -----------------------------------------------------------------------
    // Path Generation
    // -----------------------------------------------------------------------

    #[test]
    fn path_without_type() {
        let path = generate_proposed_path(Path::new(""), "Movie", "eng", None, "srt");
        assert_eq!(path, PathBuf::from("Movie.eng.srt"));
    }

    #[test]
    fn path_with_type() {
        let path = generate_proposed_path(
            Path::new(""),
            "Movie",
            "eng",
            Some(&SubtitleType::Forced),
            "srt",
        );
        assert_eq!(path, PathBuf::from("Movie.eng.forced.srt"));
    }

    #[test]
    fn hi_sidecar_is_renamed_with_sdh_suffix() {
        let dir = TempDir::new().unwrap();
        touch(&dir.path().join("Movie.mkv"));
        touch(&dir.path().join("Movie.en.hi.srt"));

        let results = discovery_all_enabled().discover_for_video(
            &dir.path().join("Movie.mkv"),
            "Movie",
            Path::new(""),
        );

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].proposed_path, PathBuf::from("Movie.eng.sdh.srt"));
    }

    #[test]
    fn path_uses_iso_639_2b_code() {
        let path = generate_proposed_path(Path::new(""), "Movie", "eng", None, "srt");
        // Should use 2-letter code
        assert!(path.to_str().unwrap().contains(".eng."));
    }

    #[test]
    fn path_collapses_empty_type_dots() {
        // Simulate a case where type would be empty string
        let result = generate_proposed_path(Path::new(""), "Movie", "eng", None, "srt");
        let s = result.to_str().unwrap();
        assert!(!s.contains(".."), "should not have double dots");
    }

    // -----------------------------------------------------------------------
    // Language Detection: edge cases
    // -----------------------------------------------------------------------

    #[test]
    fn language_from_string_returns_none_for_gibberish() {
        let result = detect_language_from_string("xyzzy");
        // "xyzzy" is not a valid ISO code or language name
        assert!(
            result.is_none(),
            "gibberish should not match any language, got: {:?}",
            result
        );
    }

    #[test]
    fn language_from_string_returns_none_for_empty() {
        let result = detect_language_from_string("");
        assert!(result.is_none());
    }

    #[test]
    fn language_from_string_returns_none_for_numbers_only() {
        let result = detect_language_from_string("12345");
        assert!(result.is_none());
    }

    #[test]
    fn language_from_string_iso_639_1_code() {
        let result = detect_language_from_string("en");
        assert_eq!(result, Some("eng".to_string()));
    }

    #[test]
    fn language_from_string_iso_639_3_code() {
        let result = detect_language_from_string("eng");
        assert_eq!(result, Some("eng".to_string()));
    }

    #[test]
    fn language_from_string_full_name() {
        let result = detect_language_from_string("Japanese");
        assert_eq!(result, Some("jpn".to_string()));
    }

    #[test]
    fn language_skips_type_indicators_in_filename() {
        // "forced" and "sdh" should not be treated as language codes
        assert_eq!(detect_language("Movie.forced.srt", "Movie"), "und");
        assert_eq!(detect_language("Movie.sdh.srt", "Movie"), "und");
    }

    // -----------------------------------------------------------------------
    // Type Detection: edge cases
    // -----------------------------------------------------------------------

    #[test]
    fn type_detects_hearing_impaired_multi_segment() {
        let t = detect_subtitle_type("Movie.en.hearing.impaired.srt", "Movie");
        assert_eq!(t, Some(SubtitleType::Hi));
    }

    #[test]
    fn type_detection_is_case_insensitive() {
        let t = detect_subtitle_type("Movie.en.FORCED.srt", "Movie");
        assert_eq!(t, Some(SubtitleType::Forced));
    }

    #[test]
    fn type_none_for_plain_language_only() {
        let t = detect_subtitle_type("Movie.en.srt", "Movie");
        assert_eq!(t, None);
    }

    #[test]
    fn type_matches_whole_words_only() {
        for (filename, video_stem, want) in [
            ("The.Machinist.en.srt", "The.Machinist", None),
            ("Forced.Entry.en.srt", "Forced.Entry", None),
            ("4_chi.srt", "Movie", None),
            ("2_eng.srt", "Movie", None),
            (
                "2_eng,English [CC][SDH].srt",
                "Movie",
                Some(SubtitleType::Sdh),
            ),
            ("3_eng,SDH.srt", "Movie", Some(SubtitleType::Sdh)),
            (
                "Movie.en.hearing.impaired.srt",
                "Movie",
                Some(SubtitleType::Hi),
            ),
            (
                "Movie.en.sdh.forced.srt",
                "Movie",
                Some(SubtitleType::Forced),
            ),
        ] {
            assert_eq!(
                detect_subtitle_type(filename, video_stem),
                want,
                "{filename}"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Path Generation: edge cases
    // -----------------------------------------------------------------------

    #[test]
    fn path_with_639_3_language_code() {
        let path = generate_proposed_path(Path::new(""), "Movie", "jpn", None, "srt");
        assert_eq!(path, PathBuf::from("Movie.jpn.srt"));
    }

    #[test]
    fn path_with_und_language_omits_segment() {
        let path = generate_proposed_path(Path::new(""), "Movie", "und", None, "srt");
        assert_eq!(path, PathBuf::from("Movie.srt"));
        let path = generate_proposed_path(
            Path::new(""),
            "Movie",
            "und",
            Some(&SubtitleType::Forced),
            "srt",
        );
        assert_eq!(path, PathBuf::from("Movie.forced.srt"));
    }

    #[test]
    fn path_with_commentary_type() {
        let path = generate_proposed_path(
            Path::new(""),
            "Movie",
            "eng",
            Some(&SubtitleType::Commentary),
            "srt",
        );
        assert_eq!(path, PathBuf::from("Movie.eng.commentary.srt"));
    }

    // -----------------------------------------------------------------------
    // Discovery: deterministic parent folder tests
    // -----------------------------------------------------------------------

    #[test]
    fn sidecar_ignores_vobsub_files() {
        let dir = TempDir::new().unwrap();
        let media_dir = dir.path().join("media");
        touch(&media_dir.join("Movie.mkv"));
        touch(&media_dir.join("Movie.idx"));
        touch(&media_dir.join("Movie.sub"));
        touch(&media_dir.join("Movie.en.srt"));

        let disc = discovery_all_enabled();
        let results = disc.discover_for_video(&media_dir.join("Movie.mkv"), "Movie", Path::new(""));

        let sidecar: Vec<_> = results
            .iter()
            .filter(|s| s.discovery_method == DiscoveryMethod::Sidecar)
            .collect();
        // Should only find the .srt, not the .idx or .sub
        assert_eq!(sidecar.len(), 1, "sidecar should exclude VobSub files");
        assert!(
            sidecar[0]
                .source_path
                .extension()
                .unwrap()
                .to_str()
                .unwrap()
                == "srt"
        );
    }

    #[test]
    fn nested_language_skips_subs_folder_names() {
        let dir = TempDir::new().unwrap();
        let media_dir = dir.path().join("media");
        touch(&media_dir.join("Movie.mkv"));

        // "Subs" folder should be handled by subfolder discovery, not nested language
        let subs_dir = media_dir.join("Subs");
        touch(&subs_dir.join("Movie.srt"));

        let disc = SubtitleDiscovery::new(
            DiscoveryToggles {
                sidecar: false,
                subs_subfolder: false,
                nested_language_folders: true,
                vobsub_pairs: false,
            },
            vec!["en".into()],
        );
        let results = disc.discover_for_video(&media_dir.join("Movie.mkv"), "Movie", Path::new(""));

        let nested: Vec<_> = results
            .iter()
            .filter(|s| s.discovery_method == DiscoveryMethod::NestedLanguage)
            .collect();
        assert!(
            nested.is_empty(),
            "Subs/ folder should not be treated as a language folder"
        );
    }

    #[test]
    fn no_subtitles_discovered_in_empty_dir() {
        let dir = TempDir::new().unwrap();
        let media_dir = dir.path().join("media");
        touch(&media_dir.join("Movie.mkv"));
        // No subtitle files at all

        let disc = discovery_all_enabled();
        let results = disc.discover_for_video(&media_dir.join("Movie.mkv"), "Movie", Path::new(""));
        assert!(results.is_empty(), "should find no subtitles in empty dir");
    }

    // -----------------------------------------------------------------------
    // Regression: subtitle proposed_path includes video output directory (R001)
    // -----------------------------------------------------------------------

    #[test]
    fn path_includes_video_output_dir() {
        let output_dir = Path::new("Movies/Title (2024)");
        let path = generate_proposed_path(output_dir, "Title (2024)", "eng", None, "srt");
        assert_eq!(
            path,
            PathBuf::from("Movies/Title (2024)/Title (2024).eng.srt")
        );
        assert_eq!(path.parent().unwrap(), output_dir);
    }

    #[test]
    fn path_empty_output_dir_produces_bare_filename() {
        let path = generate_proposed_path(Path::new(""), "Movie", "eng", None, "srt");
        assert_eq!(path, PathBuf::from("Movie.eng.srt"));
    }

    #[test]
    fn path_with_output_dir_and_type() {
        let output_dir = Path::new("output/TV");
        let path = generate_proposed_path(
            output_dir,
            "Show S01E01",
            "eng",
            Some(&SubtitleType::Forced),
            "srt",
        );
        assert_eq!(path, PathBuf::from("output/TV/Show S01E01.eng.forced.srt"));
    }

    #[test]
    fn path_special_chars_in_stem_with_output_dir() {
        let output_dir = Path::new("output");
        let path = generate_proposed_path(output_dir, "Movie [2024] (1080p)", "eng", None, "srt");
        assert_eq!(path, PathBuf::from("output/Movie [2024] (1080p).eng.srt"));
    }

    #[test]
    fn discover_for_video_proposed_path_includes_output_dir() {
        let dir = TempDir::new().unwrap();
        let media_dir = dir.path().join("media");
        touch(&media_dir.join("Movie.mkv"));
        touch(&media_dir.join("Movie.en.srt"));

        let disc = discovery_all_enabled();
        let output_dir = Path::new("Movies/Movie (2024)");
        let results =
            disc.discover_for_video(&media_dir.join("Movie.mkv"), "Movie (2024)", output_dir);

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].proposed_path.parent().unwrap(), output_dir);
    }

    #[test]
    fn sidecar_in_language_like_folder_stays_und() {
        // No folder fallback: "No" must not be read as Norwegian.
        let dir = TempDir::new().unwrap();
        let media_dir = dir.path().join("No Time To Die (2021)");
        touch(&media_dir.join("Movie.mkv"));
        touch(&media_dir.join("Movie.srt"));

        let results = discovery_all_enabled().discover_for_video(
            &media_dir.join("Movie.mkv"),
            "Movie",
            Path::new(""),
        );
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].language, "und");
    }

    #[test]
    fn same_stem_sidecar_gets_no_language_segment() {
        let stem = "Way.Of.The.Warrior.Kid.2026.1080p.WEBRip.x264.AAC5.1-[YTS.GG - YTS.BZ]";
        let dir = TempDir::new().unwrap();
        let media_dir = dir.path().join("media");
        touch(&media_dir.join(format!("{stem}.mp4")));
        touch(&media_dir.join(format!("{stem}.srt")));

        let out = Path::new("out");
        let results = discovery_all_enabled().discover_for_video(
            &media_dir.join(format!("{stem}.mp4")),
            "Way Of The Warrior Kid (2026)",
            out,
        );
        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].proposed_path,
            out.join("Way Of The Warrior Kid (2026).srt")
        );
    }

    // -----------------------------------------------------------------------
    // Folder finds: video-named folders, loose files, selection
    // -----------------------------------------------------------------------

    /// Helper: create `files` in a fresh directory, discover for `video` with
    /// proposed stem "Out", and return sorted (source file name, proposed path).
    fn found(disc: &SubtitleDiscovery, video: &str, files: &[&str]) -> Vec<(String, String)> {
        let dir = TempDir::new().unwrap();
        let media_dir = dir.path().join("media");
        touch(&media_dir.join(video));
        for file in files {
            touch(&media_dir.join(file));
        }
        let mut pairs: Vec<_> = disc
            .discover_for_video(&media_dir.join(video), "Out", Path::new(""))
            .into_iter()
            .map(|m| {
                (
                    m.source_path
                        .file_name()
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .to_string(),
                    m.proposed_path.to_str().unwrap().to_string(),
                )
            })
            .collect();
        pairs.sort();
        pairs
    }

    /// Helper: owned (source file name, proposed path) pairs.
    fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
        expected
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    fn discovery_preferring(languages: &[&str]) -> SubtitleDiscovery {
        SubtitleDiscovery::new(
            DiscoveryToggles::default(),
            languages.iter().map(|l| l.to_string()).collect(),
        )
    }

    #[test]
    fn video_named_folder_layouts() {
        let disc = discovery_all_enabled();
        assert_eq!(
            found(&disc, "V.mkv", &["V/2_eng,English [CC][SDH].srt"]),
            pairs(&[("2_eng,English [CC][SDH].srt", "Out.eng.sdh.srt")])
        );
        assert_eq!(
            found(&disc, "V.mkv", &["V/2_eng.srt", "V/3_eng,SDH.srt"]),
            pairs(&[("2_eng.srt", "Out.eng.srt")])
        );
        assert_eq!(
            found(
                &disc,
                "V.mkv",
                &["Subs/V/2_eng.srt", "Subs/V/3_eng,SDH.srt"]
            ),
            pairs(&[("2_eng.srt", "Out.eng.srt")])
        );
    }

    #[test]
    fn folder_forced_kept_commentary_dropped() {
        assert_eq!(
            found(
                &discovery_all_enabled(),
                "V.mkv",
                &[
                    "V/2_eng.srt",
                    "V/3_eng,Forced.srt",
                    "V/4_eng,Commentary.srt"
                ]
            ),
            pairs(&[
                ("2_eng.srt", "Out.eng.srt"),
                ("3_eng,Forced.srt", "Out.eng.forced.srt")
            ])
        );
    }

    #[test]
    fn folder_non_preferred_language_dropped() {
        assert_eq!(
            found(
                &discovery_all_enabled(),
                "V.mkv",
                &["V/2_eng.srt", "V/3_fre.srt", "V.fr.srt"]
            ),
            pairs(&[("2_eng.srt", "Out.eng.srt"), ("V.fr.srt", "Out.fre.srt")])
        );
    }

    #[test]
    fn folder_empty_preferred_list_keeps_all_languages() {
        assert_eq!(
            found(
                &discovery_preferring(&[]),
                "V.mkv",
                &["V/2_eng.srt", "V/3_fre.srt"]
            ),
            pairs(&[("2_eng.srt", "Out.eng.srt"), ("3_fre.srt", "Out.fre.srt")])
        );
    }

    #[test]
    fn folder_preferred_language_forms() {
        for form in ["en", "eng", "English"] {
            assert_eq!(
                found(&discovery_preferring(&[form]), "V.mkv", &["V/2_eng.srt"]),
                pairs(&[("2_eng.srt", "Out.eng.srt")]),
                "{form}"
            );
        }
        assert_eq!(
            found(&discovery_preferring(&["xx"]), "V.mkv", &["V/2_eng.srt"]),
            pairs(&[])
        );
    }

    #[test]
    fn folder_undetermined_only_as_last_resort() {
        let disc = discovery_all_enabled();
        assert_eq!(
            found(&disc, "V.mkv", &["V/2.srt"]),
            pairs(&[("2.srt", "Out.srt")])
        );
        assert_eq!(
            found(&disc, "V.mkv", &["V/2.srt", "V/3_eng.srt"]),
            pairs(&[("3_eng.srt", "Out.eng.srt")])
        );
    }

    #[test]
    fn loose_subs_file_needs_sole_video() {
        let disc = discovery_all_enabled();
        assert_eq!(
            found(&disc, "V.mkv", &["Subs/2_English.srt"]),
            pairs(&[("2_English.srt", "Out.eng.srt")])
        );
        assert_eq!(
            found(&disc, "V.mkv", &["W.mp4", "Subs/2_English.srt"]),
            pairs(&[])
        );
    }

    #[test]
    fn loose_subs_file_for_another_episode_is_skipped() {
        let disc = discovery_all_enabled();
        let video = "Show.S01E05.1080p.mkv";
        for other in ["Subs/Show.S01E04.eng.srt", "Subs/S01E04.eng.srt"] {
            assert_eq!(found(&disc, video, &[other]), pairs(&[]), "{other}");
        }
        for same in ["Show.S01E05.eng.srt", "S01E05.eng.srt"] {
            assert_eq!(
                found(&disc, video, &[&format!("Subs/{same}")]),
                pairs(&[(same, "Out.eng.srt")])
            );
        }
    }

    #[test]
    fn appledouble_files_are_ignored() {
        assert_eq!(
            found(
                &discovery_all_enabled(),
                "V.mkv",
                &["V/._2_eng.srt", "V/2_eng.srt"]
            ),
            pairs(&[("2_eng.srt", "Out.eng.srt")])
        );
    }

    #[test]
    fn existing_methods_beat_folder_on_same_target() {
        let disc = discovery_all_enabled();
        assert_eq!(
            found(&disc, "V.mkv", &["V.en.srt", "V/2_eng.SRT"]),
            pairs(&[("V.en.srt", "Out.eng.srt")])
        );
        assert_eq!(
            found(&disc, "V.mkv", &["English/V.srt", "Subs/2_eng.srt"]),
            pairs(&[("V.srt", "Out.eng.srt")])
        );
    }

    #[test]
    fn folder_idx_sub_pairs_stay_together() {
        let disc = discovery_all_enabled();
        assert_eq!(
            found(
                &disc,
                "V.mkv",
                &["V/2_eng.idx", "V/2_eng.sub", "V/3_eng.idx", "V/3_eng.sub"]
            ),
            pairs(&[("2_eng.idx", "Out.eng.idx"), ("2_eng.sub", "Out.eng.sub")])
        );
        assert_eq!(
            found(&disc, "V.mkv", &["Subs/V.idx", "Subs/V.sub"]),
            pairs(&[("V.idx", "Out.idx"), ("V.sub", "Out.sub")])
        );
        assert_eq!(
            found(&disc, "V.mkv", &["V.en.idx", "V.en.sub", "V/2_eng.sub"]),
            pairs(&[("V.en.idx", "Out.eng.idx")])
        );
    }

    #[test]
    fn video_named_folder_is_not_a_language_folder() {
        let dir = TempDir::new().unwrap();
        let media_dir = dir.path().join("media");
        touch(&media_dir.join("It.mkv"));
        touch(&media_dir.join("It/It.srt"));

        let results = discovery_all_enabled().discover_for_video(
            &media_dir.join("It.mkv"),
            "It",
            Path::new(""),
        );
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].discovery_method, DiscoveryMethod::SubsSubfolder);
        assert_eq!(results[0].language, "und");
    }
}
