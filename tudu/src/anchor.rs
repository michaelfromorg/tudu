//! Anchor system: deterministic context hashing and relocation heuristics.
//!
//! An [`Anchor`] summarizes the lines surrounding a TODO so the sync engine
//! can find a TODO again after it (or the code around it) moved. The hash is
//! taken over a configurable window of ±N lines around the TODO line, with
//! whitespace normalized so trailing-space and line-ending changes do not
//! invalidate the anchor.
//!
//! Relocation ([`relocate`]) is the heuristic that, given a persisted anchor
//! and the current file contents, finds the TODO's new position. It searches a
//! small nearby window first, then widens to the whole file, then falls back
//! to other files by content hash, and finally reports a lost anchor when no
//! unambiguous match exists.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use xxhash_rust::xxh64;

/// Default number of context lines hashed on each side of a TODO.
///
/// Mirrors `SyncConfig::anchor_context_lines` so callers that do not carry a
/// config still get the documented default.
pub const DEFAULT_CONTEXT_LINES: usize = 3;

/// Default nearby-search radius (lines around the last-known position).
///
/// A TODO that shifted by at most this many lines is resolved by the nearby
/// search before the wider whole-file scan runs.
pub const DEFAULT_NEARBY_RADIUS: usize = 16;

/// A context anchor for a TODO.
///
/// The [`Anchor::context_hash`] is the xxhash64 of the normalized ±N context
/// lines around the TODO (not the TODO line itself), and [`Anchor::window`]
/// records how many before/after lines actually contributed after clamping to
/// the file boundaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Anchor {
    /// xxhash64 of the normalized ±N context lines around the TODO.
    pub context_hash: u64,
    /// `(before, after)` lines included in the hash, after boundary clamping.
    pub window: (u32, u32),
}

impl Anchor {
    /// Computes the anchor for a TODO on the 1-based `line` of `content`.
    ///
    /// The hash covers the `n` lines immediately before and the `n` lines
    /// immediately after `line` (not the TODO line itself), clamped to the
    /// file boundaries. Each line is whitespace-normalized — trailing
    /// whitespace and a trailing `\r` are stripped — before hashing, so a
    /// CRLF→LF change or trailing-space edit does not alter the hash.
    ///
    /// A `line` outside the file is clamped to the nearest valid line, so a
    /// caller that passes a stale line number after edits still gets a defined
    /// anchor instead of a panic.
    pub fn compute(content: &str, line: usize, n: usize) -> Self {
        let lines: Vec<&str> = content.lines().collect();
        let total = lines.len();
        let idx = line.saturating_sub(1).min(total.saturating_sub(1));

        let before_start = idx.saturating_sub(n);
        let before_end = idx; // exclusive
        let after_start = (idx + 1).min(total);
        let after_end = (idx + 1 + n).min(total);

        let before = &lines[before_start..before_end];
        let after = &lines[after_start..after_end];

        let mut joined = String::new();
        for (i, line) in before.iter().enumerate() {
            if i > 0 {
                joined.push('\n');
            }
            joined.push_str(&normalize_line(line));
        }
        if !before.is_empty() && !after.is_empty() {
            joined.push('\n');
        }
        for (i, line) in after.iter().enumerate() {
            if i > 0 {
                joined.push('\n');
            }
            joined.push_str(&normalize_line(line));
        }

        Self {
            context_hash: xxh64::xxh64(joined.as_bytes(), 0),
            window: (before.len() as u32, after.len() as u32),
        }
    }

    /// The configured window size this anchor was computed with (`before +
    /// after`), useful for persistence.
    pub fn requested_window(&self) -> usize {
        (self.window.0.max(self.window.1)) as usize
    }
}

/// Strips the whitespace differences the anchor must ignore.
///
/// Only trailing whitespace (including a leftover `\r` from a `\r\n` ending)
/// is removed; leading indentation is significant, because re-indenting the
/// surrounding code is a real change the anchor should notice.
fn normalize_line(line: &str) -> String {
    line.trim_end().to_string()
}

/// The outcome of relocating a TODO whose position may have changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Relocation {
    /// Found within the nearby radius of the last-known line.
    Nearby {
        /// The file the TODO now lives in.
        file: PathBuf,
        /// The 1-based line the TODO is now on.
        line: usize,
        /// The freshly computed anchor at the new position.
        anchor: Anchor,
    },
    /// Found elsewhere in the same file after the nearby search failed.
    Widened {
        /// The file the TODO now lives in.
        file: PathBuf,
        /// The 1-based line the TODO is now on.
        line: usize,
        /// The freshly computed anchor at the new position.
        anchor: Anchor,
    },
    /// Found in a different file via the filename fallback.
    FilenameFallback {
        /// The file the TODO moved to.
        file: PathBuf,
        /// The 1-based line the TODO is now on.
        line: usize,
        /// The freshly computed anchor at the new position.
        anchor: Anchor,
    },
    /// Could not be relocated unambiguously.
    ///
    /// The caller must not edit any file for this TODO; a human needs to
    /// review where it went.
    LostAnchor,
}

impl Relocation {
    /// The file the relocation resolved to, if any.
    pub fn file(&self) -> Option<&Path> {
        match self {
            Self::Nearby { file, .. }
            | Self::Widened { file, .. }
            | Self::FilenameFallback { file, .. } => Some(file),
            Self::LostAnchor => None,
        }
    }

    /// The line the relocation resolved to, if any.
    pub fn line(&self) -> Option<usize> {
        match self {
            Self::Nearby { line, .. }
            | Self::Widened { line, .. }
            | Self::FilenameFallback { line, .. } => Some(*line),
            Self::LostAnchor => None,
        }
    }

    /// Whether the TODO could not be relocated.
    pub fn is_lost(&self) -> bool {
        matches!(self, Self::LostAnchor)
    }
}

/// Attempts to relocate a TODO given its persisted anchor and the current
/// file contents.
///
/// `old_file` and `old_line` are the last-known position; `old_hash` is the
/// persisted [`Anchor::context_hash`]; `n` is the window size the hash was
/// computed with. `nearby_radius` bounds the first, cheap search around the
/// last-known line. `new_content` is the current contents of `old_file`
/// (`None` when the file was deleted). `fallback_candidates` are the other
/// files to search when the original file yields no match, each with its
/// current contents.
///
/// The search proceeds in three phases:
///
/// 1. **Nearby**: lines within `nearby_radius` of `old_line`. A single match
///    resolves to [`Relocation::Nearby`]; multiple matches are ambiguous and
///    yield [`Relocation::LostAnchor`].
/// 2. **Widened**: the whole original file. A single match resolves to
///    [`Relocation::Widened`]; multiple matches are ambiguous.
/// 3. **Filename fallback**: every fallback candidate. A single match across
///    all candidates resolves to [`Relocation::FilenameFallback`]; zero or
///    multiple matches yield [`Relocation::LostAnchor`].
pub fn relocate(
    old_file: &Path,
    old_line: usize,
    old_hash: u64,
    n: usize,
    nearby_radius: usize,
    new_content: Option<&str>,
    fallback_candidates: &[(PathBuf, String)],
) -> Relocation {
    if let Some(content) = new_content {
        let total = content.lines().count();
        let lo = old_line.saturating_sub(nearby_radius).max(1);
        let hi = (old_line.saturating_add(nearby_radius)).min(total.max(1));

        // Phase 1: nearby.
        let nearby: Vec<usize> = (lo..=hi)
            .filter(|&line| Anchor::compute(content, line, n).context_hash == old_hash)
            .collect();
        match nearby.len() {
            1 => {
                let line = nearby[0];
                let anchor = Anchor::compute(content, line, n);
                return Relocation::Nearby {
                    file: old_file.to_path_buf(),
                    line,
                    anchor,
                };
            }
            0 => {}
            _ => return Relocation::LostAnchor,
        }

        // Phase 2: widened whole-file search.
        let widened: Vec<usize> = (1..=total)
            .filter(|&line| Anchor::compute(content, line, n).context_hash == old_hash)
            .collect();
        match widened.len() {
            1 => {
                let line = widened[0];
                let anchor = Anchor::compute(content, line, n);
                return Relocation::Widened {
                    file: old_file.to_path_buf(),
                    line,
                    anchor,
                };
            }
            0 => {}
            _ => return Relocation::LostAnchor,
        }
    }

    // Phase 3: filename fallback across other files.
    let mut fallback: Vec<(usize, usize)> = Vec::new();
    for (index, (_path, content)) in fallback_candidates.iter().enumerate() {
        for line in matching_lines(content, old_hash, n) {
            fallback.push((index, line));
        }
    }
    match fallback.len() {
        1 => {
            let (index, line) = fallback[0];
            let (file, content) = &fallback_candidates[index];
            let anchor = Anchor::compute(content, line, n);
            Relocation::FilenameFallback {
                file: file.clone(),
                line,
                anchor,
            }
        }
        _ => Relocation::LostAnchor,
    }
}

/// Every 1-based line in `content` whose anchor hash equals `hash`.
fn matching_lines(content: &str, hash: u64, n: usize) -> Vec<usize> {
    let total = content.lines().count();
    (1..=total)
        .filter(|&line| Anchor::compute(content, line, n).context_hash == hash)
        .collect()
}

/// Computes anchors for a set of TODOs given their file contents.
///
/// Each entry of `todos` is `(file, line)`. Files missing from `contents`
/// contribute an empty-string anchor (clamped to a zero window), so a deleted
/// file never panics the loop. Returns `(file, line, anchor)` in input order.
pub fn compute_anchors(
    todos: &[(PathBuf, usize)],
    contents: &BTreeMap<PathBuf, String>,
    n: usize,
) -> Vec<(PathBuf, usize, Anchor)> {
    todos
        .iter()
        .map(|(file, line)| {
            let content = contents.get(file).map(String::as_str).unwrap_or("");
            let anchor = Anchor::compute(content, *line, n);
            (file.clone(), *line, anchor)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// VAL-SYNC-001
    #[test]
    fn context_hash_is_deterministic_for_identical_content() {
        let content = "a\nb\n// TODO(TASK-1): fix\nc\nd\n";
        let first = Anchor::compute(content, 3, 3);
        let second = Anchor::compute(content, 3, 3);
        assert_eq!(first.context_hash, second.context_hash);
        assert_eq!(first.window, second.window);
    }

    /// VAL-SYNC-001: identical input yields the same hash across "processes"
    /// (here, two independent computations).
    #[test]
    fn context_hash_is_stable_across_independent_computations() {
        let content = "line one\nline two\n// TODO: x\nline four\nline five\n";
        let a = Anchor::compute(content, 3, 3);
        let b = Anchor::compute(content, 3, 3);
        assert_eq!(a, b);
    }

    /// VAL-SYNC-002 (a): an edit inside the window changes the hash.
    #[test]
    fn edit_inside_window_changes_hash() {
        let original = "l1\nl2\nl3\n// TODO: x\nl5\nl6\nl7\n";
        let edited = "l1\nl2\nCHANGED\n// TODO: x\nl5\nl6\nl7\n";
        let a = Anchor::compute(original, 4, 3);
        let b = Anchor::compute(edited, 4, 3);
        assert_ne!(a.context_hash, b.context_hash);
    }

    /// VAL-SYNC-002 (b): an edit outside the window leaves the hash unchanged.
    #[test]
    fn edit_outside_window_leaves_hash_unchanged() {
        let original = "l1\nl2\nl3\n// TODO: x\nl5\nl6\nl7\nfar\naway\nlines\n";
        let edited = "l1\nl2\nl3\n// TODO: x\nl5\nl6\nl7\nfar\nCHANGED\nlines\n";
        let a = Anchor::compute(original, 4, 3);
        let b = Anchor::compute(edited, 4, 3);
        assert_eq!(a.context_hash, b.context_hash);
    }

    /// VAL-SYNC-002 (c): N=5 captures 5 lines on each side.
    #[test]
    fn window_size_n_is_captured() {
        // 13 lines; the TODO is on line 6 with 5 lines on each side plus
        // extra lines outside the ±5 window on both ends.
        let content = "a\nb\nc\nd\ne\n// TODO: x\ng\nh\ni\nj\nk\nl\nm\n";
        let anchor = Anchor::compute(content, 6, 5);
        assert_eq!(anchor.window, (5, 5));

        // Editing the 5th line before (line 1) is inside the window: hash
        // changes.
        let within = "CHANGED\nb\nc\nd\ne\n// TODO: x\ng\nh\ni\nj\nk\nl\nm\n";
        assert_ne!(
            Anchor::compute(within, 6, 5).context_hash,
            anchor.context_hash
        );
        // Editing the 6th line after (line 12, "l") is outside the window:
        // hash unchanged.
        let outside = "a\nb\nc\nd\ne\n// TODO: x\ng\nh\ni\nj\nk\nCHANGED\nm\n";
        assert_eq!(
            Anchor::compute(outside, 6, 5).context_hash,
            anchor.context_hash
        );
    }

    /// VAL-SYNC-003: insertions above the TODO keep the hash stable and
    /// relocation finds the new line.
    #[test]
    fn anchor_survives_insertions_above() {
        let original = "l1\nl2\nl3\n// TODO(TASK-1): fix\nl5\nl6\nl7\n";
        let n = 3;
        let anchor = Anchor::compute(original, 4, n);

        // Insert 10 lines above the TODO; it moves from line 4 to line 14.
        let mut shifted = String::new();
        for i in 0..10 {
            shifted.push_str(&format!("inserted-{i}\n"));
        }
        shifted.push_str(original);
        let relocation = relocate(
            Path::new("src/lib.rs"),
            4,
            anchor.context_hash,
            n,
            DEFAULT_NEARBY_RADIUS,
            Some(&shifted),
            &[],
        );
        match relocation {
            Relocation::Nearby {
                line, anchor: a, ..
            } => {
                assert_eq!(line, 14);
                assert_eq!(a.context_hash, anchor.context_hash);
            }
            other => panic!("expected Nearby, got {other:?}"),
        }
    }

    /// VAL-SYNC-004: deletions above the TODO keep the hash stable and
    /// relocation finds the new (lower) line.
    #[test]
    fn anchor_survives_deletions_above() {
        let original =
            "del1\ndel2\ndel3\ndel4\ndel5\nl1\nl2\nl3\n// TODO(TASK-1): fix\nl5\nl6\nl7\n";
        let n = 3;
        // The TODO is on line 9 of `original`.
        let anchor = Anchor::compute(original, 9, n);

        // Delete the 5 leading lines; the TODO moves from line 9 to line 4.
        let shifted: String = original.lines().skip(5).collect::<Vec<_>>().join("\n") + "\n";
        let relocation = relocate(
            Path::new("src/lib.rs"),
            9,
            anchor.context_hash,
            n,
            DEFAULT_NEARBY_RADIUS,
            Some(&shifted),
            &[],
        );
        match relocation {
            Relocation::Nearby {
                line, anchor: a, ..
            } => {
                assert_eq!(line, 4);
                assert_eq!(a.context_hash, anchor.context_hash);
            }
            other => panic!("expected Nearby, got {other:?}"),
        }
    }

    /// VAL-SYNC-005: a renamed file with unchanged content relocates to the
    /// new path via the filename fallback (the old path no longer exists).
    #[test]
    fn anchor_survives_file_rename() {
        let content = "l1\nl2\nl3\n// TODO(TASK-1): fix\nl5\nl6\nl7\n";
        let n = 3;
        let anchor = Anchor::compute(content, 4, n);

        let new_path = PathBuf::from("src/renamed.rs");
        let relocation = relocate(
            Path::new("src/old.rs"),
            4,
            anchor.context_hash,
            n,
            DEFAULT_NEARBY_RADIUS,
            None, // old file is gone
            &[(new_path.clone(), content.to_string())],
        );
        match relocation {
            Relocation::FilenameFallback {
                file,
                line,
                anchor: a,
            } => {
                assert_eq!(file, new_path);
                assert_eq!(line, 4);
                assert_eq!(a.context_hash, anchor.context_hash);
            }
            other => panic!("expected FilenameFallback, got {other:?}"),
        }
    }

    /// VAL-SYNC-006: a small shift resolves via the nearby search.
    #[test]
    fn nearby_search_resolves_small_shift() {
        let original = "l1\nl2\nl3\n// TODO(TASK-1): fix\nl5\nl6\nl7\n";
        let n = 3;
        let anchor = Anchor::compute(original, 4, n);

        // Shift the TODO down by 2 lines (within the default radius).
        let shifted = "x\ny\nl1\nl2\nl3\n// TODO(TASK-1): fix\nl5\nl6\nl7\n";
        let relocation = relocate(
            Path::new("src/lib.rs"),
            4,
            anchor.context_hash,
            n,
            DEFAULT_NEARBY_RADIUS,
            Some(shifted),
            &[],
        );
        assert!(matches!(relocation, Relocation::Nearby { line: 6, .. }));
    }

    /// VAL-SYNC-007: a large shift (beyond the nearby radius) resolves via the
    /// widened search.
    #[test]
    fn widened_search_resolves_large_shift() {
        let original = "l1\nl2\nl3\n// TODO(TASK-1): fix\nl5\nl6\nl7\n";
        let n = 3;
        let anchor = Anchor::compute(original, 4, n);

        // Insert 100 lines above the TODO; nearby radius is 16, so this must
        // widen.
        let mut shifted = String::new();
        for i in 0..100 {
            shifted.push_str(&format!("inserted-{i}\n"));
        }
        shifted.push_str(original);
        let relocation = relocate(
            Path::new("src/lib.rs"),
            4,
            anchor.context_hash,
            n,
            DEFAULT_NEARBY_RADIUS,
            Some(&shifted),
            &[],
        );
        assert!(matches!(relocation, Relocation::Widened { line: 104, .. }));
    }

    /// VAL-SYNC-008: when the original file's context is destroyed, the
    /// filename fallback relocates to a sibling containing the same context.
    #[test]
    fn filename_fallback_relocates_to_sibling() {
        let original = "l1\nl2\nl3\n// TODO(TASK-1): fix\nl5\nl6\nl7\n";
        let n = 3;
        let anchor = Anchor::compute(original, 4, n);

        // The original file is heavily edited: its context no longer matches.
        let destroyed =
            "totally\ndifferent\ncontent\n// TODO(TASK-1): fix\nnow\nsurrounded\ndifferently\n";
        let sibling = PathBuf::from("src/sibling.rs");
        let relocation = relocate(
            Path::new("src/lib.rs"),
            4,
            anchor.context_hash,
            n,
            DEFAULT_NEARBY_RADIUS,
            Some(destroyed),
            &[(sibling.clone(), original.to_string())],
        );
        match relocation {
            Relocation::FilenameFallback { file, line, .. } => {
                assert_eq!(file, sibling);
                assert_eq!(line, 4);
            }
            other => panic!("expected FilenameFallback, got {other:?}"),
        }
    }

    /// VAL-SYNC-009: destroyed context with no fallback yields LostAnchor.
    #[test]
    fn lost_anchor_when_unrelocatable() {
        let original = "l1\nl2\nl3\n// TODO(TASK-1): fix\nl5\nl6\nl7\n";
        let n = 3;
        let anchor = Anchor::compute(original, 4, n);

        let destroyed =
            "totally\ndifferent\ncontent\n// TODO(TASK-1): fix\nnow\nsurrounded\ndifferently\n";
        let relocation = relocate(
            Path::new("src/lib.rs"),
            4,
            anchor.context_hash,
            n,
            DEFAULT_NEARBY_RADIUS,
            Some(destroyed),
            &[],
        );
        assert!(relocation.is_lost());
    }

    /// VAL-SYNC-010: multiple equally-plausible fallback candidates yield
    /// LostAnchor instead of guessing.
    #[test]
    fn lost_anchor_is_ambiguous_match_safe() {
        let content = "l1\nl2\nl3\n// TODO(TASK-1): fix\nl5\nl6\nl7\n";
        let n = 3;
        let anchor = Anchor::compute(content, 4, n);

        let a = PathBuf::from("src/a.rs");
        let b = PathBuf::from("src/b.rs");
        // Both siblings contain the identical context, so the hash matches in
        // both: ambiguous.
        let relocation = relocate(
            Path::new("src/lib.rs"),
            4,
            anchor.context_hash,
            n,
            DEFAULT_NEARBY_RADIUS,
            None,
            &[
                (a.clone(), content.to_string()),
                (b.clone(), content.to_string()),
            ],
        );
        assert!(relocation.is_lost());
    }

    /// VAL-SYNC-010 (within-file): multiple matches in the same file are also
    /// treated as a lost anchor.
    #[test]
    fn lost_anchor_on_multiple_within_file_matches() {
        // Two TODOs, each surrounded by 3 identical `ctx` lines on both sides
        // and separated so their windows do not overlap, produce the same
        // context hash. The engine must refuse to guess.
        let content = "ctx\nctx\nctx\n// TODO(A): one\nctx\nctx\nctx\nctx\nctx\nctx\nctx\nctx\n// TODO(B): two\nctx\nctx\nctx\n";
        let n = 3;
        let anchor = Anchor::compute(content, 4, n);
        // The same context appears around line 13.
        assert_eq!(
            Anchor::compute(content, 13, n).context_hash,
            anchor.context_hash
        );
        let relocation = relocate(
            Path::new("src/lib.rs"),
            4,
            anchor.context_hash,
            n,
            DEFAULT_NEARBY_RADIUS,
            Some(content),
            &[],
        );
        assert!(relocation.is_lost());
    }

    /// VAL-SYNC-011: whitespace-only diffs (CRLF vs LF, trailing spaces) do
    /// not change the hash.
    #[test]
    fn whitespace_only_diffs_keep_hash_stable() {
        let lf = "l1\nl2\nl3\n// TODO: x\nl5\nl6\nl7\n";
        let crlf = "l1\r\nl2\r\nl3\r\n// TODO: x\r\nl5\r\nl6\r\nl7\r\n";
        let trailing = "l1   \nl2 \nl3\n// TODO: x\nl5\nl6  \nl7\n";
        let a = Anchor::compute(lf, 4, 3);
        let b = Anchor::compute(crlf, 4, 3);
        let c = Anchor::compute(trailing, 4, 3);
        assert_eq!(a.context_hash, b.context_hash);
        assert_eq!(a.context_hash, c.context_hash);
    }

    /// VAL-SYNC-012: a TODO on line 1 yields 0 before-lines; on the last line
    /// 0 after-lines; neither panics.
    #[test]
    fn window_clamps_at_file_boundaries() {
        let content = "only\na\nfew\nlines\n";
        let first = Anchor::compute(content, 1, 3);
        assert_eq!(first.window, (0, 3));
        let last = Anchor::compute(content, 4, 3);
        assert_eq!(last.window, (3, 0));

        // A short file clamps both sides.
        let tiny = "a\nb\n";
        let anchor = Anchor::compute(tiny, 1, 3);
        assert_eq!(anchor.window, (0, 1));
        let anchor = Anchor::compute(tiny, 2, 3);
        assert_eq!(anchor.window, (1, 0));
    }

    /// VAL-SYNC-012: a single-line file produces a valid (empty) anchor.
    #[test]
    fn single_line_file_yields_empty_window() {
        let anchor = Anchor::compute("only line\n", 1, 3);
        assert_eq!(anchor.window, (0, 0));
        // Deterministic nonetheless.
        assert_eq!(
            anchor.context_hash,
            Anchor::compute("only line\n", 1, 3).context_hash
        );
    }

    /// VAL-SYNC-070: the window size is honored from the supplied config
    /// value (default 3, override 5).
    #[test]
    fn window_size_honored_from_config() {
        let content = "a\nb\nc\nd\ne\n// TODO: x\ng\nh\ni\nj\nk\n";
        let default = Anchor::compute(content, 6, DEFAULT_CONTEXT_LINES);
        let configured = Anchor::compute(content, 6, 5);
        assert_eq!(default.window, (3, 3));
        assert_eq!(configured.window, (5, 5));
        assert_ne!(default.context_hash, configured.context_hash);
    }

    /// A stale out-of-range line number is clamped rather than panicking.
    #[test]
    fn out_of_range_line_is_clamped() {
        let content = "a\nb\nc\n";
        let anchor = Anchor::compute(content, 99, 3);
        // Clamps to the last line (line 3): 2 before, 0 after.
        assert_eq!(anchor.window, (2, 0));
    }

    #[test]
    fn compute_anchors_skips_missing_files_gracefully() {
        let mut contents = BTreeMap::new();
        contents.insert(PathBuf::from("a.rs"), "x\n// TODO: y\nz\n".to_string());
        let todos = vec![(PathBuf::from("a.rs"), 2), (PathBuf::from("gone.rs"), 1)];
        let anchors = compute_anchors(&todos, &contents, 3);
        assert_eq!(anchors.len(), 2);
        assert_eq!(anchors[0].1, 2);
        // Missing file: empty content -> clamped empty window, no panic.
        assert_eq!(anchors[1].2.window, (0, 0));
    }
}
