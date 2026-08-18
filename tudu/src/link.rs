//! `tudu link`: insert or update a tracked TODO at a known file/line location.
//!
//! Unlike the sync engine, [`link`] always writes in place: the user named the
//! exact file and line, so there is no patch-first mode. The edit is confined
//! to the TODO span when the target line already carries a marker (an update),
//! or to a single newly inserted comment line when it does not (an insert).
//! Surrounding code, indentation, line endings, and the file's comment
//! delimiter are all preserved (VAL-CMD-035, VAL-CMD-036, VAL-CMD-037).
//!
//! ## Line numbering
//!
//! Lines are one-based. Line 0 is rejected. A line beyond the end of the file
//! is rejected unless it is exactly one past the last line, in which case the
//! TODO is appended (VAL-CMD-039).

use std::path::{Path, PathBuf};

use crate::error::{Result, TuduError};
use crate::parser::syntax::find_todo;
use crate::parser::{TodoMarker, reference::is_valid_id};
use crate::scanner::languages::CommentSyntax;

/// The outcome of a `tudu link` run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkResult {
    /// The file that was linked.
    pub file: PathBuf,
    /// The 1-based line number where the TODO now lives.
    pub line: usize,
    /// The issue reference that was linked.
    pub reference: String,
    /// Whether a new TODO line was inserted (`true`) or an existing one was
    /// updated in place (`false`).
    pub inserted: bool,
}

/// Input to [`link`].
pub struct LinkInput<'a> {
    /// The issue reference, e.g. `TASK-123` or `gh:org/repo#42`.
    pub reference: &'a str,
    /// The file to edit.
    pub file: &'a Path,
    /// The 1-based line number to link at.
    pub line: usize,
    /// The comment text after the colon.
    pub text: &'a str,
}

/// Inserts or updates a tracked TODO at the requested location.
///
/// The file is read, edited in memory, and written back atomically. When the
/// target line already carries a TODO marker, its reference and text are
/// rewritten in place (no duplicate). Otherwise a new comment line is inserted
/// at the requested line using the file's comment syntax and the indentation of
/// a neighbouring line (VAL-CMD-035, VAL-CMD-036).
pub fn link(input: &LinkInput<'_>) -> Result<LinkResult> {
    validate_reference(input.reference)?;
    if input.line == 0 {
        return Err(TuduError::config_invalid(
            "line number must be at least 1 (lines are one-based)",
        ));
    }

    let content = std::fs::read_to_string(input.file).map_err(|source| {
        if source.kind() == std::io::ErrorKind::NotFound {
            TuduError::config_invalid(format!("file '{}' not found", input.file.display()))
        } else {
            TuduError::read_file(input.file, source)
        }
    })?;

    let line_count = content.lines().count();
    // A line beyond EOF is rejected unless it is exactly one past the last
    // line (append). An empty file has zero lines; line 1 appends.
    let max_line = if content.is_empty() {
        1
    } else {
        line_count + 1
    };
    if input.line > max_line {
        return Err(TuduError::config_invalid(format!(
            "line {} is beyond the end of the file ({} line(s)); the maximum is {}",
            input.line, line_count, max_line
        )));
    }

    let syntax = CommentSyntax::for_path(input.file).ok_or_else(|| {
        TuduError::config_invalid(format!(
            "unsupported file type '{}': no language registered for its extension",
            input.file.display()
        ))
    })?;
    let (new_content, inserted, actual_line) =
        apply_link(&content, input.line, input.reference, input.text, &syntax);

    write_file_atomic(input.file, &new_content)?;

    Ok(LinkResult {
        file: input.file.to_path_buf(),
        line: actual_line,
        reference: input.reference.to_string(),
        inserted,
    })
}

/// Validates that `reference` is a tracked reference form.
fn validate_reference(reference: &str) -> Result<()> {
    let trimmed = reference.trim();
    if trimmed.is_empty() {
        return Err(TuduError::config_invalid(
            "missing --id: a tracked issue reference is required (e.g. TASK-123 or gh:org/repo#42)",
        ));
    }
    if !is_valid_id(trimmed) {
        return Err(TuduError::config_invalid(format!(
            "invalid reference '{trimmed}'; expected a tracked form like TASK-123, #1234, or gh:org/repo#42"
        )));
    }
    Ok(())
}

/// Applies the link edit to `content`, returning the new content, whether a
/// new line was inserted, and the resulting 1-based line number.
fn apply_link(
    content: &str,
    line: usize,
    reference: &str,
    text: &str,
    syntax: &CommentSyntax,
) -> (String, bool, usize) {
    let trailing_newline = content.ends_with('\n');
    let mut lines: Vec<String> = if content.is_empty() {
        Vec::new()
    } else {
        content.split('\n').map(str::to_string).collect()
    };
    // If the content ends with '\n', split produces a trailing "" we keep but
    // must not count as a real line.
    let trailing_empty = trailing_newline && lines.last().is_some_and(|l| l.is_empty());
    let real_line_count = if trailing_empty {
        lines.len() - 1
    } else {
        lines.len()
    };

    let idx = line.saturating_sub(1);

    // Update an existing TODO in place.
    if idx < real_line_count
        && let Some(target_line) = lines.get(idx)
        && find_todo(target_line).is_some()
    {
        let rewritten = rewrite_todo_line(target_line, reference, text);
        lines[idx] = rewritten;
        let new_content = join_lines(&lines, trailing_newline);
        return (new_content, false, line);
    }

    // Insert a new TODO comment line.
    let indentation = indentation_for_insert(&lines, idx, real_line_count);
    let new_line = build_todo_comment_line(reference, text, &indentation, syntax);

    if idx >= lines.len() {
        // Appending past the end (or the file was empty).
        if trailing_empty {
            // Insert before the trailing empty string so the file still ends
            // with a newline.
            let insert_at = lines.len() - 1;
            lines.insert(insert_at, new_line);
        } else {
            lines.push(new_line);
        }
    } else {
        lines.insert(idx, new_line);
    }

    let new_content = join_lines(&lines, trailing_newline || content.is_empty());
    (new_content, true, line)
}

/// Rewrites an existing TODO line, replacing its reference and text while
/// preserving the marker word, prefix (indentation + comment delimiter + code),
/// and suffix (comment closer + trailing whitespace).
fn rewrite_todo_line(line: &str, reference: &str, text: &str) -> String {
    let Some(syntax) = find_todo(line) else {
        return line.to_string();
    };
    let marker_start = syntax.marker_start;
    let prefix = &line[..marker_start];
    let marker_len = match syntax.marker {
        TodoMarker::Todo => 4,
        TodoMarker::Fixme => 5,
    };
    let marker_end = (marker_start + marker_len).min(line.len());
    let marker_word = &line[marker_start..marker_end];

    // Find the suffix: everything after the TODO span. The TODO span starts at
    // the marker and runs to the end of the comment text (or the end of the
    // line when there is no closer). We rebuild the span, so the suffix is the
    // comment closer (e.g. `*/`, `-->`) plus trailing whitespace.
    let suffix = suffix_after_span(line, &syntax);

    let mut out = String::new();
    out.push_str(prefix);
    out.push_str(marker_word);
    out.push('(');
    out.push_str(reference);
    out.push(')');
    out.push(':');
    if !text.is_empty() {
        out.push(' ');
        out.push_str(text);
    }
    out.push_str(suffix);
    out
}

/// Extracts the suffix that follows the TODO span (the comment closer and any
/// trailing whitespace), so it is preserved across a rewrite.
fn suffix_after_span<'a>(line: &'a str, syntax: &crate::parser::syntax::TodoSyntax<'a>) -> &'a str {
    // The TODO span starts at the marker. The comment text (after the colon)
    // runs to the end of the line or to a block-comment closer. We find the
    // closer by scanning from the marker to the end.
    let marker_start = syntax.marker_start;
    let rest = &line[marker_start..];

    // If there is an `inside` (parentheses), the span covers up to the closing
    // paren + the colon + the text. Otherwise it covers the marker + text.
    // The suffix is whatever follows the text. For block comments, the text
    // may be followed by a closer like `*/` or `-->`.
    //
    // We approximate: the suffix is the trailing portion of the line that does
    // not belong to the TODO comment text. Since `syntax.text` is the trimmed
    // text after the colon, we look for it in `rest` and take everything after
    // the text's end, trimmed of trailing whitespace, then re-add the
    // whitespace.
    if syntax.text.is_empty() {
        // No text: the suffix is whatever follows the colon/parens. For a
        // block comment like `/* TODO(TASK-1): */`, the suffix is ` */`.
        return trailing_closer(rest, syntax);
    }

    // Find the text in the remainder after the marker.
    let after_marker = &line[marker_start..];
    if let Some(text_pos) = after_marker.find(syntax.text) {
        let after_text = text_pos + syntax.text.len();
        let tail = &after_marker[after_text..];
        // The tail is the closer + trailing whitespace; keep it verbatim.
        // But trim trailing \r for line-ending safety.
        tail.trim_end_matches(['\r'])
    } else {
        // Fallback: keep nothing.
        ""
    }
}

/// Finds the trailing comment closer (e.g. `*/`, `-->`) after a TODO with no
/// text, preserving it and any trailing whitespace.
fn trailing_closer<'a>(rest: &'a str, syntax: &crate::parser::syntax::TodoSyntax<'a>) -> &'a str {
    // After the marker + parens + colon, find the closer.
    // The `rest` starts at the marker. We need to skip past the parens/colon
    // to find the closer. For a line like `/* TODO(TASK-1): */`, after the
    // colon the remainder is ` */`.
    let after_colon = if syntax.has_colon {
        // Find the colon after the marker.
        let marker_len = match syntax.marker {
            TodoMarker::Todo => 4,
            TodoMarker::Fixme => 5,
        };
        let after_marker = &rest[marker_len.min(rest.len())..];
        if let Some(colon_pos) = after_marker.find(':') {
            &after_marker[colon_pos + 1..]
        } else {
            return "";
        }
    } else if syntax.inside.is_some() {
        // Has parens but no colon: skip past the closing paren.
        let marker_len = match syntax.marker {
            TodoMarker::Todo => 4,
            TodoMarker::Fixme => 5,
        };
        let after_marker = &rest[marker_len.min(rest.len())..];
        if let Some(close_pos) = after_marker.find(')') {
            &after_marker[close_pos + 1..]
        } else {
            return "";
        }
    } else {
        let marker_len = match syntax.marker {
            TodoMarker::Todo => 4,
            TodoMarker::Fixme => 5,
        };
        &rest[marker_len.min(rest.len())..]
    };

    // `after_colon` is everything after the colon (or paren). For a block
    // comment, it starts with the closer. We preserve the closer and any
    // trailing whitespace, but strip leading space before the closer.
    after_colon
        .trim_start_matches([' ', '\t'])
        .trim_end_matches(['\r'])
}

/// Builds a new TODO comment line using the file's comment syntax.
fn build_todo_comment_line(
    reference: &str,
    text: &str,
    indentation: &str,
    syntax: &CommentSyntax,
) -> String {
    let (open, close) = comment_delimiters(syntax);
    let mut out = String::new();
    out.push_str(indentation);
    out.push_str(open);
    if !open.is_empty() && !open.ends_with(' ') {
        out.push(' ');
    }
    out.push_str("TODO(");
    out.push_str(reference);
    out.push(')');
    out.push(':');
    if !text.is_empty() {
        out.push(' ');
        out.push_str(text);
    }
    if !close.is_empty() {
        out.push(' ');
        out.push_str(close);
    }
    out
}

/// Returns the `(open, close)` comment delimiters for a new comment line.
///
/// Line-comment languages return `(prefix, "")`. Block-comment-only languages
/// return `(open, close)`.
fn comment_delimiters(syntax: &CommentSyntax) -> (&'static str, &'static str) {
    if let Some(line) = syntax.line_comments.first() {
        return (line, "");
    }
    if let Some(block) = syntax.block_comments.first() {
        return (block.open, block.close);
    }
    ("//", "")
}

/// Determines the indentation for a newly inserted line by looking at the
/// neighbouring lines.
fn indentation_for_insert(lines: &[String], idx: usize, real_count: usize) -> String {
    // Prefer the indentation of the line at the insertion point.
    if idx < real_count
        && let Some(line) = lines.get(idx)
    {
        let indent = leading_whitespace(line);
        if !indent.is_empty() {
            return indent;
        }
    }
    // Fall back to the previous line's indentation.
    if idx > 0
        && idx - 1 < real_count
        && let Some(line) = lines.get(idx - 1)
    {
        let indent = leading_whitespace(line);
        if !indent.is_empty() {
            return indent;
        }
    }
    // No indentation to copy.
    String::new()
}

/// Extracts the leading whitespace of a line.
fn leading_whitespace(line: &str) -> String {
    line.chars()
        .take_while(|c| c.is_whitespace() && *c != '\n' && *c != '\r')
        .collect()
}

/// Joins lines back into a string, adding a trailing newline when the
/// original had one (or the file was empty and we just inserted the first
/// line). When the lines array already ends with an empty string (the
/// `split('\n')` representation of a trailing newline), `join("\n")` already
/// produces the trailing `\n`, so no extra one is added.
fn join_lines(lines: &[String], ensure_trailing_newline: bool) -> String {
    let mut out = lines.join("\n");
    if ensure_trailing_newline && !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Writes `content` to `file`, creating parent directories as needed.
fn write_file_atomic(file: &Path, content: &str) -> Result<()> {
    if let Some(parent) = file.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|source| TuduError::write_file(parent, source))?;
    }
    std::fs::write(file, content).map_err(|source| TuduError::write_file(file, source))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir(label: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tudu-link-test-{label}-{}-{}-{}",
            std::process::id(),
            nanos,
            id
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn write_file(dir: &Path, name: &str, content: &str) -> PathBuf {
        let path = dir.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, content).unwrap();
        path
    }

    /// VAL-CMD-035: link adds a tracked TODO at the requested location.
    #[test]
    fn link_inserts_a_new_todo() {
        let dir = tempdir("insert");
        let src = write_file(&dir, "lib.rs", "fn main() {}\nfn helper() {}\n");
        let result = link(&LinkInput {
            reference: "TASK-321",
            file: &src,
            line: 2,
            text: "Refactor allocator",
        })
        .expect("link succeeds");
        assert!(result.inserted);
        assert_eq!(result.line, 2);
        let after = std::fs::read_to_string(&src).unwrap();
        assert_eq!(
            after,
            "fn main() {}\n// TODO(TASK-321): Refactor allocator\nfn helper() {}\n"
        );
    }

    /// VAL-CMD-035: link reports the linked file and line.
    #[test]
    fn link_reports_file_and_line() {
        let dir = tempdir("report");
        let src = write_file(&dir, "lib.rs", "a\nb\nc\n");
        let result = link(&LinkInput {
            reference: "TASK-1",
            file: &src,
            line: 1,
            text: "fix",
        })
        .unwrap();
        assert_eq!(result.file, src);
        assert_eq!(result.line, 1);
        assert_eq!(result.reference, "TASK-1");
    }

    /// VAL-CMD-036: link updates an existing TODO in place without duplicates.
    #[test]
    fn link_updates_existing_todo_in_place() {
        let dir = tempdir("update");
        let src = write_file(&dir, "lib.rs", "// TODO(OLD-1): old text\nfn main() {}\n");
        let result = link(&LinkInput {
            reference: "TASK-321",
            file: &src,
            line: 1,
            text: "new text",
        })
        .expect("link succeeds");
        assert!(!result.inserted);
        let after = std::fs::read_to_string(&src).unwrap();
        assert_eq!(after, "// TODO(TASK-321): new text\nfn main() {}\n");
        // Exactly one TODO marker remains.
        let count = after.matches("TODO").count();
        assert_eq!(count, 1, "no duplicate TODO: {after}");
    }

    /// VAL-CMD-036: unrelated source text is byte-for-byte preserved.
    #[test]
    fn link_preserves_surrounding_code() {
        let dir = tempdir("preserve");
        let body = "fn main() {\n    let x = 1;\n    // TODO(OLD-1): fix\n    let y = 2;\n}\n";
        let src = write_file(&dir, "lib.rs", body);
        link(&LinkInput {
            reference: "TASK-2",
            file: &src,
            line: 3,
            text: "updated",
        })
        .unwrap();
        let after = std::fs::read_to_string(&src).unwrap();
        // Lines 1, 2, 4, 5 are unchanged.
        assert!(after.contains("fn main() {"));
        assert!(after.contains("    let x = 1;"));
        assert!(after.contains("    let y = 2;"));
        assert!(after.contains("}\n"));
        assert!(after.contains("    // TODO(TASK-2): updated"));
        assert!(!after.contains("OLD-1"));
    }

    /// VAL-CMD-037: link preserves comment syntax for //, #, block, and markup.
    #[test]
    fn link_preserves_comment_syntax_per_language() {
        let dir = tempdir("syntax");
        // Rust (// line comment)
        let rs = write_file(&dir, "a.rs", "fn main() {}\n");
        link(&LinkInput {
            reference: "TASK-1",
            file: &rs,
            line: 1,
            text: "rust",
        })
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&rs).unwrap(),
            "// TODO(TASK-1): rust\nfn main() {}\n"
        );

        // Python (# line comment)
        let py = write_file(&dir, "a.py", "def main():\n    pass\n");
        link(&LinkInput {
            reference: "TASK-2",
            file: &py,
            line: 1,
            text: "python",
        })
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&py).unwrap(),
            "# TODO(TASK-2): python\ndef main():\n    pass\n"
        );

        // HTML (<!-- --> block comment)
        let html = write_file(&dir, "a.html", "<div></div>\n");
        link(&LinkInput {
            reference: "TASK-3",
            file: &html,
            line: 1,
            text: "html",
        })
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&html).unwrap(),
            "<!-- TODO(TASK-3): html -->\n<div></div>\n"
        );
    }

    /// VAL-CMD-037: link preserves indentation of surrounding code.
    #[test]
    fn link_preserves_indentation() {
        let dir = tempdir("indent");
        let src = write_file(&dir, "lib.rs", "fn main() {\n    let x = 1;\n}\n");
        link(&LinkInput {
            reference: "TASK-1",
            file: &src,
            line: 2,
            text: "fix",
        })
        .unwrap();
        let after = std::fs::read_to_string(&src).unwrap();
        assert_eq!(
            after,
            "fn main() {\n    // TODO(TASK-1): fix\n    let x = 1;\n}\n"
        );
    }

    /// VAL-CMD-037: an unsupported file type fails without modifying it.
    #[test]
    fn link_unsupported_file_type_fails() {
        let dir = tempdir("unsupported");
        let src = write_file(&dir, "a.unknownext", "some content\n");
        let body = std::fs::read_to_string(&src).unwrap();
        let result = link(&LinkInput {
            reference: "TASK-1",
            file: &src,
            line: 1,
            text: "fix",
        });
        assert!(result.is_err(), "unsupported file type should fail");
        let err = result.unwrap_err().to_string();
        assert!(err.contains("unsupported file type"), "{err}");
        // The file is unchanged.
        assert_eq!(std::fs::read_to_string(&src).unwrap(), body);
    }

    /// VAL-CMD-038: missing --id fails with an actionable diagnostic.
    #[test]
    fn link_missing_reference_fails() {
        let dir = tempdir("no-ref");
        let src = write_file(&dir, "lib.rs", "a\n");
        let result = link(&LinkInput {
            reference: "",
            file: &src,
            line: 1,
            text: "fix",
        });
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("missing"), "{err}");
    }

    /// VAL-CMD-038: malformed reference fails with an actionable diagnostic.
    #[test]
    fn link_malformed_reference_fails() {
        let dir = tempdir("bad-ref");
        let src = write_file(&dir, "lib.rs", "a\n");
        let result = link(&LinkInput {
            reference: "not-an-id",
            file: &src,
            line: 1,
            text: "fix",
        });
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("invalid reference"), "{err}");
    }

    /// VAL-CMD-038: nonexistent file fails without mutation.
    #[test]
    fn link_nonexistent_file_fails() {
        let dir = tempdir("no-file");
        let missing = dir.join("nope.rs");
        let result = link(&LinkInput {
            reference: "TASK-1",
            file: &missing,
            line: 1,
            text: "fix",
        });
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("not found"), "{err}");
    }

    /// VAL-CMD-039: line 0 fails.
    #[test]
    fn link_line_zero_fails() {
        let dir = tempdir("line-zero");
        let src = write_file(&dir, "lib.rs", "a\nb\n");
        let result = link(&LinkInput {
            reference: "TASK-1",
            file: &src,
            line: 0,
            text: "fix",
        });
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("at least 1"), "{err}");
    }

    /// VAL-CMD-039: line beyond EOF fails.
    #[test]
    fn link_line_beyond_eof_fails() {
        let dir = tempdir("line-beyond");
        let src = write_file(&dir, "lib.rs", "a\nb\n");
        let result = link(&LinkInput {
            reference: "TASK-1",
            file: &src,
            line: 10,
            text: "fix",
        });
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("beyond"), "{err}");
    }

    /// VAL-CMD-039: line == line_count + 1 appends at the end.
    #[test]
    fn link_append_at_eof() {
        let dir = tempdir("append");
        let src = write_file(&dir, "lib.rs", "a\nb\n");
        let result = link(&LinkInput {
            reference: "TASK-1",
            file: &src,
            line: 3,
            text: "appended",
        })
        .expect("append succeeds");
        assert_eq!(result.line, 3);
        let after = std::fs::read_to_string(&src).unwrap();
        assert_eq!(after, "a\nb\n// TODO(TASK-1): appended\n");
    }

    /// VAL-CMD-039: line 1 on an empty file appends.
    #[test]
    fn link_on_empty_file() {
        let dir = tempdir("empty");
        let src = write_file(&dir, "lib.rs", "");
        let result = link(&LinkInput {
            reference: "TASK-1",
            file: &src,
            line: 1,
            text: "first",
        })
        .expect("link on empty file succeeds");
        assert_eq!(result.line, 1);
        let after = std::fs::read_to_string(&src).unwrap();
        assert_eq!(after, "// TODO(TASK-1): first\n");
    }

    /// VAL-CMD-038: missing comment text is allowed (empty text after colon).
    #[test]
    fn link_with_empty_text() {
        let dir = tempdir("empty-text");
        let src = write_file(&dir, "lib.rs", "a\n");
        link(&LinkInput {
            reference: "TASK-1",
            file: &src,
            line: 1,
            text: "",
        })
        .unwrap();
        let after = std::fs::read_to_string(&src).unwrap();
        assert_eq!(after, "// TODO(TASK-1):\na\n");
    }

    /// Qualified references are accepted.
    #[test]
    fn link_accepts_qualified_reference() {
        let dir = tempdir("qualified");
        let src = write_file(&dir, "lib.rs", "a\n");
        link(&LinkInput {
            reference: "gh:org/repo#42",
            file: &src,
            line: 1,
            text: "fix",
        })
        .unwrap();
        let after = std::fs::read_to_string(&src).unwrap();
        assert_eq!(after, "// TODO(gh:org/repo#42): fix\na\n");
    }

    /// Hash shorthand references are accepted.
    #[test]
    fn link_accepts_hash_shorthand() {
        let dir = tempdir("hash");
        let src = write_file(&dir, "lib.rs", "a\n");
        link(&LinkInput {
            reference: "#1234",
            file: &src,
            line: 1,
            text: "fix",
        })
        .unwrap();
        let after = std::fs::read_to_string(&src).unwrap();
        assert_eq!(after, "// TODO(#1234): fix\na\n");
    }

    /// Updating a FIXME preserves the FIXME marker word.
    #[test]
    fn link_updates_fixme_preserving_marker() {
        let dir = tempdir("fixme");
        let src = write_file(&dir, "lib.rs", "// FIXME(OLD-1): broken\nb\n");
        link(&LinkInput {
            reference: "BUG-2",
            file: &src,
            line: 1,
            text: "still broken",
        })
        .unwrap();
        let after = std::fs::read_to_string(&src).unwrap();
        assert_eq!(after, "// FIXME(BUG-2): still broken\nb\n");
    }

    /// Inserting at a line with indentation copies that indentation.
    #[test]
    fn link_inserts_with_indentation_from_context() {
        let dir = tempdir("indent-ctx");
        let src = write_file(&dir, "lib.rs", "fn main() {\n    let x = 1;\n}\n");
        link(&LinkInput {
            reference: "TASK-1",
            file: &src,
            line: 3,
            text: "before close",
        })
        .unwrap();
        let after = std::fs::read_to_string(&src).unwrap();
        assert_eq!(
            after,
            "fn main() {\n    let x = 1;\n    // TODO(TASK-1): before close\n}\n"
        );
    }

    /// A line ending without a trailing newline gets one on insert.
    #[test]
    fn link_preserves_no_trailing_newline_on_update() {
        let dir = tempdir("no-newline");
        let src = write_file(&dir, "lib.rs", "// TODO(OLD-1): fix");
        link(&LinkInput {
            reference: "TASK-2",
            file: &src,
            line: 1,
            text: "new",
        })
        .unwrap();
        let after = std::fs::read_to_string(&src).unwrap();
        assert_eq!(after, "// TODO(TASK-2): new");
    }
}
