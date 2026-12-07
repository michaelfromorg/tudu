//! Writer: apply file-side edits as unified diffs or in-place rewrites.
//!
//! The writer consumes [`FileEdit`]s produced by the reconciler (and the
//! `RewriteRef` edits the sync engine emits after a provider creates an
//! issue). It never touches a line that does not carry a TODO marker, so code
//! outside a matched TODO span is never modified (VAL-SYNC-038, VAL-SYNC-048).
//!
//! ## Modes
//!
//! - **Patch-first** (default, `apply = false`): for each file with edits, a
//!   unified diff is generated with the [`similar`] crate and written to
//!   `<patch_dir>/<sanitized-path>.diff`. Source files are left untouched
//!   (VAL-SYNC-041, VAL-SYNC-064).
//! - **In-place** (`apply = true`): the new file content is written directly
//!   to the source file (VAL-SYNC-042).
//!
//! ## Idempotency
//!
//! Applying the same edits to an already-converged file produces no diff, so a
//! second run writes no patch and makes no edit (VAL-SYNC-043, VAL-SYNC-044).
//! Patch filenames are derived from the file path, so repeated runs overwrite
//! rather than accumulate (VAL-SYNC-047).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use similar::TextDiff;

use crate::error::{Result, TuduError};
use crate::parser::syntax::find_todo;
use crate::parser::{ParseOptions, TodoMarker, TodoReference, parse_reference};

/// One file-side edit applied to a single TODO line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEdit {
    /// Repository-relative file path.
    pub file: PathBuf,
    /// 1-based line number of the TODO.
    pub line: usize,
    /// The delimiter-stripped comment text (as the scanner recorded it), used
    /// to locate the TODO span within the source line so the comment closer
    /// (`*/`, `-->`, …) is preserved.
    pub comment_text: String,
    /// The edit to apply.
    pub kind: EditKind,
}

/// The kind of edit applied to a TODO span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditKind {
    /// Replace the text after the colon (issue → comment rewrite).
    RewriteText {
        /// The new text after the colon.
        new_text: String,
    },
    /// Insert a `closed` flag into the reference (closed-issue annotation).
    AnnotateClosed,
    /// Delete the TODO line from the file.
    Remove,
    /// Replace the reference with `new_ref` (after `tudu file` creates an issue).
    RewriteRef {
        /// The new issue reference, e.g. `TASK-1`.
        new_ref: String,
    },
}

/// A generated patch file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchFile {
    /// Path the patch was written to (`<patch_dir>/<name>.diff`).
    pub path: PathBuf,
    /// The source file the patch applies to.
    pub target: PathBuf,
    /// The unified diff body.
    pub diff: String,
}

/// The outcome of a write run.
#[derive(Debug, Clone, Default)]
pub struct WriteResult {
    /// Patch files written (patch mode).
    pub patches: Vec<PatchFile>,
    /// Source files edited in place (apply mode).
    pub applied: Vec<PathBuf>,
    /// Edits that were skipped because the target line no longer carries a
    /// TODO marker (lost anchor). VAL-SYNC-066.
    pub skipped: Vec<FileEdit>,
}

/// Input to [`write_edits`].
pub struct WriteInput<'a> {
    /// The edits to apply.
    pub edits: &'a [FileEdit],
    /// `file path -> current content` for every file with an edit.
    pub contents: &'a BTreeMap<PathBuf, String>,
    /// Directory to write `.diff` files to (patch mode).
    pub patch_dir: &'a Path,
    /// Whether to edit files in place (`true`) or write patches (`false`).
    pub apply: bool,
}

/// Applies edits: writes patches or edits files in place.
///
/// Edits are grouped by file and applied in descending line order so earlier
/// line numbers stay valid as later lines are removed. A line that no longer
/// carries a TODO marker is skipped (lost anchor) rather than edited.
pub fn write_edits(input: &WriteInput) -> Result<WriteResult> {
    let mut result = WriteResult::default();
    if input.edits.is_empty() {
        return Ok(result);
    }

    let by_file = group_by_file(input.edits);
    for (file, edits) in by_file {
        let Some(content) = input.contents.get(&file) else {
            // No content available: skip all edits for this file.
            for edit in edits {
                result.skipped.push(edit);
            }
            continue;
        };

        let (new_content, _applied, skipped) = apply_edits_to_content(content, &edits);
        result.skipped.extend(skipped);

        if new_content == *content {
            // No net change (e.g. all edits were no-ops or skipped).
            continue;
        }

        if input.apply {
            write_file(&file, &new_content)?;
            result.applied.push(file);
        } else {
            let patch = write_patch_file(&file, content, &new_content, input.patch_dir)?;
            result.patches.push(patch);
        }
    }

    Ok(result)
}

/// Generates the unified diff for `file` without writing it.
///
/// Used by tests and the dry-run reporter to inspect the patch body.
pub fn diff_for(file: &Path, old: &str, new: &str) -> String {
    unified_diff(file, old, new)
}

/// Groups edits by file, preserving per-file line order (descending so line
/// numbers stay valid as lines are removed).
fn group_by_file(edits: &[FileEdit]) -> Vec<(PathBuf, Vec<FileEdit>)> {
    let mut map: BTreeMap<PathBuf, Vec<FileEdit>> = BTreeMap::new();
    for edit in edits {
        map.entry(edit.file.clone()).or_default().push(edit.clone());
    }
    let mut out: Vec<(PathBuf, Vec<FileEdit>)> = map.into_iter().collect();
    for (_, edits) in &mut out {
        edits.sort_by_key(|e| std::cmp::Reverse(e.line));
    }
    out
}

/// The outcome of applying one edit to a source line.
#[derive(Debug)]
enum LineOutcome {
    /// The line carries no TODO marker (lost anchor); skip the edit.
    Skip,
    /// Drop the line from the file.
    Remove,
    /// Replace the line with `new_line`.
    Replace(String),
}

/// Applies a file's edits to its content, returning the new content and the
/// lists of applied vs. skipped edits.
fn apply_edits_to_content(
    content: &str,
    edits: &[FileEdit],
) -> (String, Vec<FileEdit>, Vec<FileEdit>) {
    let trailing_newline = content.ends_with('\n');
    let mut lines: Vec<String> = content.split('\n').map(str::to_string).collect();
    // If the content ends with '\n', split produces a trailing "" we keep but
    // must not edit; remember to drop it before rejoining.
    let trailing_empty = trailing_newline && lines.last().is_some_and(|l| l.is_empty());
    let mut editable_len = if trailing_empty {
        lines.len() - 1
    } else {
        lines.len()
    };

    let mut applied = Vec::new();
    let mut skipped = Vec::new();

    for edit in edits {
        let idx = edit.line.saturating_sub(1);
        if idx >= editable_len {
            skipped.push(edit.clone());
            continue;
        }
        let line = lines[idx].clone();
        match apply_edit_to_line(&line, &edit.comment_text, &edit.kind) {
            LineOutcome::Skip => skipped.push(edit.clone()),
            LineOutcome::Remove => {
                lines.remove(idx);
                editable_len = editable_len.saturating_sub(1);
                applied.push(edit.clone());
            }
            LineOutcome::Replace(new_line) => {
                if new_line == line {
                    // No net change for this line (e.g. already annotated).
                    skipped.push(edit.clone());
                } else {
                    lines[idx] = new_line;
                    applied.push(edit.clone());
                }
            }
        }
    }

    let new_content = lines.join("\n");
    (new_content, applied, skipped)
}

/// Applies an [`EditKind`] to a single source line.
///
/// The prefix before the marker (indentation, comment opener, and any code
/// before an inline comment) and the suffix after the comment text (a block
/// closer like `*/` or `-->`, plus trailing whitespace) are preserved verbatim;
/// only the TODO span is rewritten (VAL-SYNC-038, VAL-SYNC-039).
fn apply_edit_to_line(line: &str, comment_text: &str, kind: &EditKind) -> LineOutcome {
    // Guard: only edit lines that carry a TODO marker (lost-anchor safety,
    // VAL-SYNC-066 / VAL-SYNC-048).
    let syntax = match find_todo(line) {
        Some(s) => s,
        None => return LineOutcome::Skip,
    };
    if matches!(kind, EditKind::Remove) {
        return LineOutcome::Remove;
    }

    let marker_start = syntax.marker_start;
    let prefix = &line[..marker_start];
    // The comment text (delimiter-stripped) starts at the marker. If it lines
    // up with the source line, everything after it is the comment closer +
    // trailing whitespace, which we preserve.
    let ct_end = marker_start + comment_text.len();
    let (ct_span, suffix) = if ct_end <= line.len() && line[marker_start..ct_end] == *comment_text {
        (comment_text, &line[ct_end..])
    } else {
        // Fallback: the whole marker-to-end span, with only `\r` trimmed.
        let span = &line[marker_start..];
        let trimmed = span.trim_end_matches(['\r']);
        (trimmed, &span[trimmed.len()..])
    };

    let new_ct = match kind {
        EditKind::RewriteText { new_text } => rewrite_text(ct_span, new_text),
        EditKind::AnnotateClosed => annotate_closed(ct_span),
        EditKind::RewriteRef { new_ref } => rewrite_ref(ct_span, new_ref),
        EditKind::Remove => unreachable!("Remove handled above"),
    };
    LineOutcome::Replace(format!("{prefix}{new_ct}{suffix}"))
}

/// Replaces the text after the colon with `new_text`, preserving the marker
/// word, reference, and colon.
fn rewrite_text(span: &str, new_text: &str) -> String {
    let Some(syntax) = find_todo(span) else {
        return span.to_string();
    };
    let marker_word = marker_word(span, &syntax);
    let inside = syntax.inside.map(|s| s.trim()).unwrap_or("");
    let legacy = syntax.legacy.map(|s| s.trim()).unwrap_or("");
    let has_colon = syntax.has_colon;

    let mut out = String::new();
    out.push_str(marker_word);
    if syntax.inside.is_some() {
        out.push('(');
        out.push_str(inside);
        out.push(')');
    } else if syntax.legacy.is_some() {
        out.push(' ');
        out.push_str(legacy);
    }
    if has_colon {
        out.push(':');
        if !new_text.is_empty() {
            out.push(' ');
            out.push_str(new_text);
        }
    } else if !new_text.is_empty() {
        out.push(' ');
        out.push_str(new_text);
    }
    out
}

/// Inserts a `closed` flag into the reference, preserving the marker word and
/// text. Converts legacy/untracked forms to a parenthesized reference so the
/// annotation is detectable on the next run. Idempotent: a span already
/// carrying `closed` is returned unchanged.
fn annotate_closed(span: &str) -> String {
    let Some(syntax) = find_todo(span) else {
        return span.to_string();
    };
    let marker_word = marker_word(span, &syntax);
    let inside = syntax.inside.map(|s| s.trim()).unwrap_or("");
    let legacy = syntax.legacy.map(|s| s.trim()).unwrap_or("");
    let text = syntax.text;
    let has_colon = syntax.has_colon;

    // Idempotent: nothing to do if `closed` is already present as a flag.
    let already = syntax
        .inside
        .is_some_and(|s| s.split(',').any(|part| part.trim() == "closed"));
    if already {
        return span.to_string();
    }

    let new_inside = if syntax.inside.is_some() {
        if inside.is_empty() {
            "closed".to_string()
        } else {
            format!("{inside}, closed")
        }
    } else if syntax.legacy.is_some() {
        format!("{legacy}, closed")
    } else {
        "closed".to_string()
    };

    let mut out = String::new();
    out.push_str(marker_word);
    out.push('(');
    out.push_str(&new_inside);
    out.push(')');
    if has_colon {
        out.push(':');
        if !text.is_empty() {
            out.push(' ');
            out.push_str(text);
        }
    } else if !text.is_empty() {
        out.push(' ');
        out.push_str(text);
    }
    out
}

/// Replaces the reference with `new_ref`, preserving the marker word and text.
/// Used by `tudu file` to rewrite `TODO: <text>` → `TODO(NEW_ID): <text>`.
///
/// Anything the old reference slot held that was not itself a reference is kept
/// as the first attribute, so an owner survives filing:
/// `TODO(benkraft): x` → `TODO(TASK-1, benkraft): x`. The `new` keyword and an
/// already-tracked id are consumed instead, since `new_ref` replaces them.
/// Attributes that already followed the reference are preserved in order.
fn rewrite_ref(span: &str, new_ref: &str) -> String {
    let Some(syntax) = find_todo(span) else {
        return span.to_string();
    };
    let marker_word = marker_word(span, &syntax);
    let text = syntax.text;
    let has_colon = syntax.has_colon;

    let mut carried: Vec<&str> = Vec::new();
    if let Some(old_ref) = syntax.reference().map(str::trim)
        && !old_ref.is_empty()
        && matches!(
            parse_reference(old_ref, &ParseOptions::default()),
            TodoReference::Untracked
        )
    {
        carried.push(old_ref);
    }
    if let Some(attributes) = syntax.attributes().map(str::trim)
        && !attributes.is_empty()
    {
        carried.push(attributes);
    }

    let mut out = String::new();
    out.push_str(marker_word);
    out.push('(');
    out.push_str(new_ref);
    for segment in &carried {
        out.push_str(", ");
        out.push_str(segment);
    }
    out.push(')');
    if has_colon {
        out.push(':');
        if !text.is_empty() {
            out.push(' ');
            out.push_str(text);
        }
    } else if !text.is_empty() {
        out.push(' ');
        out.push_str(text);
    }
    out
}

/// Extracts the marker word with its original casing from `span`.
fn marker_word<'a>(span: &'a str, syntax: &crate::parser::syntax::TodoSyntax<'a>) -> &'a str {
    let len = match syntax.marker {
        TodoMarker::Todo => 4,
        TodoMarker::Fixme => 5,
    };
    let end = (syntax.marker_start + len).min(span.len());
    &span[syntax.marker_start..end]
}

/// Builds a unified diff string for `file` from `old` to `new`.
fn unified_diff(file: &Path, old: &str, new: &str) -> String {
    let display = file.display().to_string();
    let a = format!("a/{display}");
    let b = format!("b/{display}");
    TextDiff::from_lines(old, new)
        .unified_diff()
        .context_radius(3)
        .header(&a, &b)
        .to_string()
}

/// Writes a patch file for `file` to `patch_dir`.
fn write_patch_file(file: &Path, old: &str, new: &str, patch_dir: &Path) -> Result<PatchFile> {
    let diff = unified_diff(file, old, new);
    fs::create_dir_all(patch_dir).map_err(|source| TuduError::write_file(patch_dir, source))?;
    let name = patch_filename(file);
    let path = patch_dir.join(name);
    fs::write(&path, &diff).map_err(|source| TuduError::write_file(&path, source))?;
    Ok(PatchFile {
        path,
        target: file.to_path_buf(),
        diff,
    })
}

/// Writes `content` to `file`, creating parent directories as needed.
fn write_file(file: &Path, content: &str) -> Result<()> {
    if let Some(parent) = file.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|source| TuduError::write_file(parent, source))?;
    }
    fs::write(file, content).map_err(|source| TuduError::write_file(file, source))?;
    Ok(())
}

/// Derives a deterministic patch filename from a source path so repeated runs
/// overwrite the same file (VAL-SYNC-047).
fn patch_filename(file: &Path) -> String {
    let sanitized: String = file
        .display()
        .to_string()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{sanitized}.diff")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn edit(file: &str, line: usize, comment_text: &str, kind: EditKind) -> FileEdit {
        FileEdit {
            file: PathBuf::from(file),
            line,
            comment_text: comment_text.to_string(),
            kind,
        }
    }

    fn tempdir(label: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tudu-writer-test-{label}-{}-{}-{}",
            std::process::id(),
            nanos,
            id
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    /// VAL-SYNC-037: unified diff format for patches.
    #[test]
    fn unified_diff_format_for_patches() {
        let file = "src/lib.rs";
        let old = "line1\n// TODO(TASK-1): old\nline3\n";
        let new = "line1\n// TODO(TASK-1): new\nline3\n";
        let diff = diff_for(Path::new(file), old, new);
        assert!(diff.contains("--- a/src/lib.rs"), "{diff}");
        assert!(diff.contains("+++ b/src/lib.rs"), "{diff}");
        assert!(diff.contains("@@"), "{diff}");
        assert!(diff.contains("-// TODO(TASK-1): old"), "{diff}");
        assert!(diff.contains("+// TODO(TASK-1): new"), "{diff}");
    }

    /// VAL-SYNC-038: writer edits only TODO spans.
    #[test]
    fn edits_only_todo_spans() {
        let old = "fn main() {\n    let x = 1; // TODO(TASK-1): old\n    println!(x);\n}\n";
        let new = apply_edits_to_content(
            old,
            &[edit(
                "src/lib.rs",
                2,
                "TODO(TASK-1): old",
                EditKind::RewriteText {
                    new_text: "new".into(),
                },
            )],
        )
        .0;
        let diff = diff_for(Path::new("src/lib.rs"), old, &new);
        // Only the TODO line appears as a change.
        for line in diff.lines() {
            if line.starts_with('-') && !line.starts_with("---") {
                assert!(line.contains("TODO"), "{line}");
            }
            if line.starts_with('+') && !line.starts_with("+++") {
                assert!(line.contains("TODO"), "{line}");
            }
        }
    }

    /// VAL-SYNC-039: writer preserves comment style and indentation.
    #[test]
    fn preserves_comment_style_and_indentation() {
        for (line, comment_text, new_text, expected) in [
            (
                "    // TODO(TASK-1): old",
                "TODO(TASK-1): old",
                "new",
                "    // TODO(TASK-1): new",
            ),
            (
                "# TODO(TASK-1): old",
                "TODO(TASK-1): old",
                "new",
                "# TODO(TASK-1): new",
            ),
            (
                "        <!-- TODO(TASK-1): old -->",
                "TODO(TASK-1): old",
                "new",
                "        <!-- TODO(TASK-1): new -->",
            ),
            (
                "x = 1; // TODO(TASK-1): old",
                "TODO(TASK-1): old",
                "new",
                "x = 1; // TODO(TASK-1): new",
            ),
        ] {
            let new = match apply_edit_to_line(
                line,
                comment_text,
                &EditKind::RewriteText {
                    new_text: new_text.into(),
                },
            ) {
                LineOutcome::Replace(s) => s,
                other => panic!("expected Replace, got {other:?} for line={line}"),
            };
            assert_eq!(new, expected, "line={line}");
        }
    }

    /// VAL-SYNC-040: TODO rewrite for filing (TODO: → TODO(NEW_ID):).
    #[test]
    fn rewrite_for_filing() {
        let new = match apply_edit_to_line(
            "// TODO: implement X",
            "TODO: implement X",
            &EditKind::RewriteRef {
                new_ref: "TASK-1".into(),
            },
        ) {
            LineOutcome::Replace(s) => s,
            other => panic!("expected Replace, got {other:?}"),
        };
        assert_eq!(new, "// TODO(TASK-1): implement X");
    }

    /// An owner in the reference slot survives filing as the first attribute,
    /// so `TODO(benkraft):` does not lose its owner to the new id.
    #[test]
    fn rewrite_for_filing_keeps_owner() {
        let new = match apply_edit_to_line(
            "// TODO(benkraft): Skip this whole stage",
            "TODO(benkraft): Skip this whole stage",
            &EditKind::RewriteRef {
                new_ref: "TUDU-7".into(),
            },
        ) {
            LineOutcome::Replace(s) => s,
            other => panic!("expected Replace, got {other:?}"),
        };
        assert_eq!(new, "// TODO(TUDU-7, benkraft): Skip this whole stage");
    }

    /// Several owners in the reference slot are all carried over.
    #[test]
    fn rewrite_for_filing_keeps_every_owner() {
        let new = match apply_edit_to_line(
            "# TODO(karn, look): revisit",
            "TODO(karn, look): revisit",
            &EditKind::RewriteRef {
                new_ref: "TUDU-8".into(),
            },
        ) {
            LineOutcome::Replace(s) => s,
            other => panic!("expected Replace, got {other:?}"),
        };
        assert_eq!(new, "# TODO(TUDU-8, karn, look): revisit");
    }

    /// The `new` keyword asked for the issue that `new_ref` now names, so it is
    /// consumed rather than carried over.
    #[test]
    fn rewrite_for_filing_consumes_new_keyword() {
        let new = match apply_edit_to_line(
            "// TODO(new): implement X",
            "TODO(new): implement X",
            &EditKind::RewriteRef {
                new_ref: "TUDU-9".into(),
            },
        ) {
            LineOutcome::Replace(s) => s,
            other => panic!("expected Replace, got {other:?}"),
        };
        assert_eq!(new, "// TODO(TUDU-9): implement X");
    }

    /// An empty reference slot does not become a dangling comma.
    #[test]
    fn rewrite_for_filing_ignores_empty_parens() {
        let new = match apply_edit_to_line(
            "// TODO(): implement X",
            "TODO(): implement X",
            &EditKind::RewriteRef {
                new_ref: "TUDU-10".into(),
            },
        ) {
            LineOutcome::Replace(s) => s,
            other => panic!("expected Replace, got {other:?}"),
        };
        assert_eq!(new, "// TODO(TUDU-10): implement X");
    }

    /// A block comment keeps its closer, and the owner still moves across.
    #[test]
    fn rewrite_for_filing_keeps_owner_and_block_closer() {
        let new = match apply_edit_to_line(
            "/* TODO(leon): tidy up */",
            "TODO(leon): tidy up */",
            &EditKind::RewriteRef {
                new_ref: "TUDU-11".into(),
            },
        ) {
            LineOutcome::Replace(s) => s,
            other => panic!("expected Replace, got {other:?}"),
        };
        assert_eq!(new, "/* TODO(TUDU-11, leon): tidy up */");
    }

    /// VAL-SYNC-041 / VAL-SYNC-064: patch-only run leaves source untouched.
    #[test]
    fn patch_only_leaves_source_untouched() {
        let dir = tempdir("patch-only");
        let patch_dir = dir.join(".tudu/patches");
        let src = dir.join("src/lib.rs");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        let body = "line1\n// TODO(TASK-1): old\nline3\n";
        fs::write(&src, body).unwrap();
        // The edit targets the same relative path the contents map is keyed by.
        let mut map = BTreeMap::new();
        map.insert(PathBuf::from("src/lib.rs"), body.to_string());
        let input = WriteInput {
            edits: &[edit(
                "src/lib.rs",
                2,
                "TODO(TASK-1): old",
                EditKind::RewriteText {
                    new_text: "new".into(),
                },
            )],
            contents: &map,
            patch_dir: &patch_dir,
            apply: false,
        };
        let result = write_edits(&input).expect("write succeeds");
        assert_eq!(result.patches.len(), 1);
        assert!(result.patches[0].diff.contains("+// TODO(TASK-1): new"));
        // Source file unchanged (it was never written in patch mode).
        assert_eq!(fs::read_to_string(&src).unwrap(), body);
    }

    /// VAL-SYNC-042: in-place editing only with --apply.
    #[test]
    fn in_place_edit_only_with_apply() {
        let dir = tempdir("in-place");
        let src = dir.join("src/lib.rs");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        let body = "line1\n// TODO(TASK-1): old\nline3\n";
        fs::write(&src, body).unwrap();

        // Patch mode: source unchanged.
        let patch_dir = dir.join("patches1");
        let mut map = BTreeMap::new();
        map.insert(src.clone(), body.to_string());
        let input = WriteInput {
            edits: &[FileEdit {
                file: src.clone(),
                line: 2,
                comment_text: "TODO(TASK-1): old".to_string(),
                kind: EditKind::RewriteText {
                    new_text: "new".into(),
                },
            }],
            contents: &map,
            patch_dir: &patch_dir,
            apply: false,
        };
        write_edits(&input).unwrap();
        assert_eq!(fs::read_to_string(&src).unwrap(), body);

        // Apply mode: source changed.
        let map2 = map.clone();
        let input = WriteInput {
            edits: &[FileEdit {
                file: src.clone(),
                line: 2,
                comment_text: "TODO(TASK-1): old".to_string(),
                kind: EditKind::RewriteText {
                    new_text: "new".into(),
                },
            }],
            contents: &map2,
            patch_dir: &patch_dir,
            apply: true,
        };
        write_edits(&input).unwrap();
        assert_eq!(
            fs::read_to_string(&src).unwrap(),
            "line1\n// TODO(TASK-1): new\nline3\n"
        );
    }

    /// VAL-SYNC-043: writer is idempotent (second run → no patches).
    #[test]
    fn idempotent_single_run() {
        let dir = tempdir("idempotent");
        let patch_dir = dir.join(".tudu/patches");
        let body = "line1\n// TODO(TASK-1): old\nline3\n";
        let mut map = BTreeMap::new();
        map.insert(PathBuf::from("src/lib.rs"), body.to_string());
        let edits = vec![edit(
            "src/lib.rs",
            2,
            "TODO(TASK-1): old",
            EditKind::RewriteText {
                new_text: "new".into(),
            },
        )];

        let r1 = write_edits(&WriteInput {
            edits: &edits,
            contents: &map,
            patch_dir: &patch_dir,
            apply: false,
        })
        .unwrap();
        assert_eq!(r1.patches.len(), 1);

        // After applying the edit to the content, a second run produces no patch.
        let mut map2 = BTreeMap::new();
        map2.insert(
            PathBuf::from("src/lib.rs"),
            "line1\n// TODO(TASK-1): new\nline3\n".to_string(),
        );
        let r2 = write_edits(&WriteInput {
            edits: &edits,
            contents: &map2,
            patch_dir: &patch_dir,
            apply: false,
        })
        .unwrap();
        assert!(r2.patches.is_empty(), "{:?}", r2.patches);
    }

    /// VAL-SYNC-045: writer handles multi-line block-comment TODOs.
    #[test]
    fn handles_multiline_block_comment_todos() {
        let old = "/*\n * leading\n * TODO(TASK-1): old\n * trailing\n */\n";
        let new = apply_edits_to_content(
            old,
            &[edit(
                "src/lib.rs",
                3,
                "TODO(TASK-1): old",
                EditKind::RewriteText {
                    new_text: "new".into(),
                },
            )],
        )
        .0;
        assert!(new.contains("/*"), "block opener preserved: {new}");
        assert!(new.contains("*/"), "block closer preserved: {new}");
        assert!(new.contains(" * TODO(TASK-1): new"), "{new}");
        assert!(!new.contains(" * TODO(TASK-1): old"), "{new}");
    }

    /// VAL-SYNC-046: empty plan produces no patch files.
    #[test]
    fn empty_plan_produces_no_patches() {
        let dir = tempdir("empty");
        let patch_dir = dir.join(".tudu/patches");
        let map = BTreeMap::new();
        let input = WriteInput {
            edits: &[],
            contents: &map,
            patch_dir: &patch_dir,
            apply: false,
        };
        let result = write_edits(&input).unwrap();
        assert!(result.patches.is_empty());
        assert!(!patch_dir.exists() || fs::read_dir(&patch_dir).unwrap().next().is_none());
    }

    /// VAL-SYNC-047: patch filenames are stable/deterministic.
    #[test]
    fn patch_filenames_are_deterministic() {
        assert_eq!(patch_filename(Path::new("src/lib.rs")), "src_lib.rs.diff");
        assert_eq!(
            patch_filename(Path::new("src/lib.rs")),
            patch_filename(Path::new("src/lib.rs"))
        );
        let dir = tempdir("names");
        let patch_dir = dir.join(".tudu/patches");
        let body = "line1\n// TODO(TASK-1): old\nline3\n";
        let mut map = BTreeMap::new();
        map.insert(PathBuf::from("src/lib.rs"), body.to_string());
        let edits = vec![edit(
            "src/lib.rs",
            2,
            "TODO(TASK-1): old",
            EditKind::RewriteText {
                new_text: "new".into(),
            },
        )];
        let r1 = write_edits(&WriteInput {
            edits: &edits,
            contents: &map,
            patch_dir: &patch_dir,
            apply: false,
        })
        .unwrap();
        let r2 = write_edits(&WriteInput {
            edits: &edits,
            contents: &map,
            patch_dir: &patch_dir,
            apply: false,
        })
        .unwrap();
        assert_eq!(r1.patches[0].path, r2.patches[0].path);
        assert_eq!(r1.patches.len(), 1);
        assert_eq!(r2.patches.len(), 1);
    }

    /// VAL-SYNC-048: writer never edits code outside matched TODO spans.
    #[test]
    fn never_edits_code_outside_todo_spans() {
        let old = "fn main() {\n    let x = 1;\n    // TODO(TASK-1): old\n}\n";
        let new = apply_edits_to_content(
            old,
            &[edit(
                "src/lib.rs",
                3,
                "TODO(TASK-1): old",
                EditKind::RewriteText {
                    new_text: "new".into(),
                },
            )],
        )
        .0;
        let diff = diff_for(Path::new("src/lib.rs"), old, &new);
        for line in diff.lines() {
            if line.starts_with('-') && !line.starts_with("---") {
                assert!(line.contains("TODO"), "non-TODO line removed: {line}");
            }
            if line.starts_with('+') && !line.starts_with("+++") {
                assert!(line.contains("TODO"), "non-TODO line added: {line}");
            }
        }
    }

    /// VAL-SYNC-066: lost anchor blocks writes for that TODO only.
    #[test]
    fn lost_anchor_blocks_only_that_todo() {
        let old = "line1\n// TODO(TASK-1): old\n// TODO(TASK-2): old\nline4\n";
        // TASK-1 edit targets a line with no TODO (lost); TASK-2 is valid.
        let edits = vec![
            FileEdit {
                file: PathBuf::from("src/lib.rs"),
                line: 1,
                comment_text: "TODO(TASK-1): old".to_string(),
                kind: EditKind::RewriteText {
                    new_text: "lost".into(),
                },
            },
            FileEdit {
                file: PathBuf::from("src/lib.rs"),
                line: 3,
                comment_text: "TODO(TASK-2): old".to_string(),
                kind: EditKind::RewriteText {
                    new_text: "new".into(),
                },
            },
        ];
        let (new, applied, skipped) = apply_edits_to_content(old, &edits);
        assert!(applied.iter().any(|e| e.line == 3), "{applied:?}");
        assert!(skipped.iter().any(|e| e.line == 1), "{skipped:?}");
        assert!(new.contains("// TODO(TASK-2): new"), "{new}");
        assert!(new.contains("// TODO(TASK-1): old"), "{new}");
    }

    /// Annotate inserts a `closed` flag and is idempotent.
    #[test]
    fn annotate_inserts_closed_flag() {
        let new = match apply_edit_to_line(
            "    // TODO(TASK-1): fix this",
            "TODO(TASK-1): fix this",
            &EditKind::AnnotateClosed,
        ) {
            LineOutcome::Replace(s) => s,
            other => panic!("expected Replace, got {other:?}"),
        };
        assert_eq!(new, "    // TODO(TASK-1, closed): fix this");
        // Re-annotating is a no-op (idempotent).
        let again = match apply_edit_to_line(
            &new,
            "TODO(TASK-1, closed): fix this",
            &EditKind::AnnotateClosed,
        ) {
            LineOutcome::Replace(s) => s,
            other => panic!("expected Replace, got {other:?}"),
        };
        assert_eq!(again, new);
    }

    /// Remove deletes the line.
    #[test]
    fn remove_deletes_the_line() {
        let old = "a\n// TODO(TASK-1): fix\nb\n";
        let (new, _, _) = apply_edits_to_content(
            old,
            &[edit("src/lib.rs", 2, "TODO(TASK-1): fix", EditKind::Remove)],
        );
        assert_eq!(new, "a\nb\n");
    }
}
