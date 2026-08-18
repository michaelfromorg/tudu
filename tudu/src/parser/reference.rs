//! Parsing of the reference portion of a TODO comment.
//!
//! Four reference forms are recognized, in all of `TODO(<ref>):`,
//! `FIXME(<ref>):` and the legacy `TODO <ref>:` spellings:
//!
//! | Form | Example | Result |
//! |---|---|---|
//! | Shorthand | `TASK-123`, `#1234` | [`TodoReference::Tracked`] |
//! | Qualified | `gh:org/repo#1`, `gl:group/proj#1`, `jira:PROJ-1`, `nt:PAGE_ID`, `lin:LIN-1` | [`TodoReference::Tracked`] |
//! | New | `new`, `new="title"` | [`TodoReference::New`] |
//! | Anything else | `TODO:`, `TODO(alice)`, `TODO()` | [`TodoReference::Untracked`] |
//!
//! Malformed syntax never fails the scan: an unclosed parenthesis, reversed
//! parentheses, or a missing reference all report
//! [`TodoReference::Untracked`] so the TODO is still listed as an unsynced one.

use std::sync::LazyLock;

use regex::Regex;

use super::syntax::{TodoSyntax, find_todo};
use super::types::{ParseOptions, TodoReference};

/// Matches shorthand issue IDs such as `TASK-123`.
static SHORTHAND_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Z]+-\d+$").expect("shorthand issue ID pattern is a valid regex")
});

/// Matches shorthand issue IDs written in any case, as allowed by
/// `scan.match_case_insensitive`.
static ANY_CASE_SHORTHAND_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?i)[A-Z]+-\d+$").expect("shorthand issue ID pattern is a valid regex")
});

/// Matches the project-local `#1234` shorthand.
static HASH_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^#\d+$").expect("hash ID pattern is a valid regex"));

/// Matches the `owner/repo#123` part of a GitHub or GitLab reference; GitLab
/// projects may sit in nested groups.
static REPOSITORY_ISSUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Za-z0-9._-]+(/[A-Za-z0-9._-]+)+#\d+$")
        .expect("repository issue pattern is a valid regex")
});

/// Matches a tracker issue key such as `PROJ-456` or `LIN-123`.
static ISSUE_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Z][A-Z0-9]*-\d+$").expect("issue key pattern is a valid regex")
});

/// Matches an issue key written in any case.
static ANY_CASE_ISSUE_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?i)[A-Z][A-Z0-9]*-\d+$").expect("issue key pattern is a valid regex")
});

/// Matches a Notion page ID, which carries no structure of its own.
static PAGE_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]+$").expect("page ID pattern is a valid regex"));

/// The `new` keyword that asks for an issue to be created.
const NEW_KEYWORD: &str = "new";

/// Parses the reference of a TODO comment line with the default options.
///
/// Returns `None` when the line carries no TODO/FIXME marker at all.
pub fn parse_todo_reference(line: &str) -> Option<TodoReference> {
    parse_todo_reference_with(line, &ParseOptions::default())
}

/// Parses the reference of a TODO comment line.
///
/// With [`ParseOptions::case_insensitive`] set, lower-case issue IDs are
/// accepted as tracked and kept in their original spelling.
pub fn parse_todo_reference_with(line: &str, options: &ParseOptions) -> Option<TodoReference> {
    Some(reference_of(&find_todo(line)?, options))
}

/// The reference described by an already-split TODO comment.
pub fn reference_of(syntax: &TodoSyntax<'_>, options: &ParseOptions) -> TodoReference {
    match syntax.reference() {
        Some(reference) => parse_reference(reference, options),
        None => TodoReference::Untracked,
    }
}

/// Classifies the reference part of a TODO, e.g. `TASK-1` or `new="title"`.
pub fn parse_reference(reference: &str, options: &ParseOptions) -> TodoReference {
    let reference = reference.trim();

    if let Some(title) = parse_new_reference(reference) {
        return TodoReference::New { title };
    }
    if is_valid_id_with(reference, options) {
        return TodoReference::Tracked(reference.to_string());
    }
    TodoReference::Untracked
}

/// Whether `value` is a reference the parser recognizes as tracked.
pub fn is_valid_id(value: &str) -> bool {
    is_valid_id_with(value, &ParseOptions::default())
}

/// Whether `value` is a reference the parser recognizes as tracked, honouring
/// the case policy of `options`.
pub fn is_valid_id_with(value: &str, options: &ParseOptions) -> bool {
    if value.is_empty() {
        return false;
    }

    match value.split_once(':') {
        Some((prefix, rest)) => is_valid_qualified_id(prefix, rest, options),
        None => HASH_ID.is_match(value) || shorthand_pattern(options).is_match(value),
    }
}

/// Whether `rest` is a well-formed reference for the provider named by `prefix`.
fn is_valid_qualified_id(prefix: &str, rest: &str, options: &ParseOptions) -> bool {
    match prefix.to_ascii_lowercase().as_str() {
        "gh" | "gl" => REPOSITORY_ISSUE.is_match(rest),
        "jira" | "lin" => issue_key_pattern(options).is_match(rest),
        "nt" => PAGE_ID.is_match(rest),
        _ => false,
    }
}

/// The title of a `new` reference, when `reference` is one.
///
/// `new` on its own and an empty title (`new=""`) both report `None` for the
/// title: the comment text is used instead when the issue is created.
fn parse_new_reference(reference: &str) -> Option<Option<String>> {
    let rest = reference.get(..NEW_KEYWORD.len())?;
    if !rest.eq_ignore_ascii_case(NEW_KEYWORD) {
        return None;
    }

    let rest = reference[NEW_KEYWORD.len()..].trim_start();
    if rest.is_empty() {
        return Some(None);
    }

    let title = unquote(rest.strip_prefix('=')?.trim());
    if title.is_empty() {
        return Some(None);
    }
    Some(Some(title.to_string()))
}

/// Strips one layer of matching quotes from `value`.
fn unquote(value: &str) -> &str {
    for quote in ['"', '\''] {
        if let Some(inner) = value.strip_prefix(quote)
            && let Some(inner) = inner.strip_suffix(quote)
        {
            return inner;
        }
    }
    value
}

fn shorthand_pattern(options: &ParseOptions) -> &'static Regex {
    if options.case_insensitive {
        &ANY_CASE_SHORTHAND_ID
    } else {
        &SHORTHAND_ID
    }
}

fn issue_key_pattern(options: &ParseOptions) -> &'static Regex {
    if options.case_insensitive {
        &ANY_CASE_ISSUE_KEY
    } else {
        &ISSUE_KEY
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracked(id: &str) -> Option<TodoReference> {
        Some(TodoReference::Tracked(id.to_string()))
    }

    fn untracked() -> Option<TodoReference> {
        Some(TodoReference::Untracked)
    }

    fn new_ref(title: Option<&str>) -> Option<TodoReference> {
        Some(TodoReference::New {
            title: title.map(str::to_string),
        })
    }

    /// VAL-PARSE-001, VAL-PARSE-004, VAL-PARSE-005, VAL-PARSE-006,
    /// VAL-PARSE-050, VAL-PARSE-051, VAL-PARSE-052, VAL-PARSE-203,
    /// VAL-PARSE-204
    #[test]
    fn parses_canonical_shorthand_references() {
        for (line, id) in [
            ("// TODO(TASK-123): some text", "TASK-123"),
            (
                "// TODO(FEATURE-789): add support for multiple file uploads",
                "FEATURE-789",
            ),
            ("// TODO(TASK-4567): migrate database", "TASK-4567"),
            ("// TODO(TASK-1): my first task", "TASK-1"),
            ("// TODO(BUG-456): fix race condition", "BUG-456"),
            (
                "// TODO(VERYLONGPREFIX-42): do something",
                "VERYLONGPREFIX-42",
            ),
            ("// TODO(X-1): minimal prefix", "X-1"),
            (
                "// TODO(TASK-999999999999): very large number",
                "TASK-999999999999",
            ),
        ] {
            assert_eq!(parse_todo_reference(line), tracked(id), "{line}");
        }
    }

    /// VAL-PARSE-007, VAL-PARSE-130, VAL-PARSE-131, VAL-PARSE-133
    #[test]
    fn a_todo_without_trailing_text_keeps_its_reference() {
        assert_eq!(
            parse_todo_reference("// TODO(TASK-123):"),
            tracked("TASK-123")
        );
        assert_eq!(parse_todo_reference("// TODO:"), untracked());
        assert_eq!(
            parse_todo_reference("// TODO(TASK-100, bidir, labels=urgent):"),
            tracked("TASK-100")
        );
    }

    /// VAL-PARSE-002, VAL-PARSE-003
    #[test]
    fn attributes_do_not_disturb_the_reference() {
        assert_eq!(
            parse_todo_reference("// TODO(TASK-100, bidir): implement two-way sync"),
            tracked("TASK-100")
        );
        assert_eq!(
            parse_todo_reference(
                "// TODO(TASK-1000, bidir, labels=api,rest,graphql, assignee=charlie, due=2025-12-31, close_on_delete=true): full attribute test"
            ),
            tracked("TASK-1000")
        );
    }

    /// VAL-PARSE-150, VAL-PARSE-152, VAL-PARSE-153, VAL-PARSE-154,
    /// VAL-PARSE-158
    #[test]
    fn parses_references_in_every_comment_style() {
        for (line, id) in [
            ("// TODO(TASK-111): C++ style comment", "TASK-111"),
            (
                "/* TODO(BUG-901): transaction rollback not working */",
                "BUG-901",
            ),
            ("<!-- TODO(TASK-333): HTML style comment -->", "TASK-333"),
            ("# TODO(TASK-222): Python/shell style comment", "TASK-222"),
            (" * TODO(TASK-777): multi-line block comment", "TASK-777"),
            ("-- TODO(TASK-444): SQL style comment", "TASK-444"),
            ("; TODO(TASK-555): Lisp style comment", "TASK-555"),
        ] {
            assert_eq!(parse_todo_reference(line), tracked(id), "{line}");
        }
    }

    /// VAL-PARSE-010, VAL-PARSE-011, VAL-PARSE-012
    #[test]
    fn parses_legacy_references_without_parentheses() {
        for (line, id) in [
            (
                "// TODO TASK-567: old style without parentheses",
                "TASK-567",
            ),
            ("// FIXME BUG-890: another legacy format", "BUG-890"),
            ("# TODO PROJ-456: fix the scheduler", "PROJ-456"),
            ("// TODO gh:org/repo#7: legacy qualified", "gh:org/repo#7"),
            ("// TODO\tTASK-9:\tlegacy with tabs", "TASK-9"),
        ] {
            assert_eq!(parse_todo_reference(line), tracked(id), "{line}");
        }
    }

    /// VAL-PARSE-013
    #[test]
    fn a_legacy_reference_without_a_colon_is_untracked() {
        assert_eq!(
            parse_todo_reference("// TODO TASK-567 something without colon"),
            untracked()
        );
    }

    /// VAL-PARSE-020, VAL-PARSE-021, VAL-PARSE-022, VAL-PARSE-023,
    /// VAL-PARSE-024, VAL-PARSE-025, VAL-PARSE-026, VAL-PARSE-032,
    /// VAL-PARSE-053, VAL-PARSE-121
    #[test]
    fn parses_untracked_todos() {
        for line in [
            "// TODO: implement user authentication",
            "// TODO(alice): Review this",
            "// TODO(not-an-id): lowercase should be untracked",
            "// TODO(): empty parentheses should be untracked",
            "// TODO(backend-team): review the API design",
            "// FIXME: memory leak when processing large files",
            "/* FIXME: memory leak here */",
            "// TODO(task-123): lowercase should be untracked",
            "// TODO fix this later",
        ] {
            assert_eq!(parse_todo_reference(line), untracked(), "{line}");
        }
    }

    /// VAL-PARSE-030, VAL-PARSE-132, VAL-PARSE-161
    #[test]
    fn fixme_carries_references_like_todo() {
        for (line, id) in [
            (
                "// FIXME(BUG-456): fix race condition in async handler",
                "BUG-456",
            ),
            ("// FIXME(BUG-456):", "BUG-456"),
            ("// fixme(BUG-456): lowercase fixme", "BUG-456"),
            (
                "// FIXME(ISSUE-321, labels=critical,urgent): remove deprecated API calls",
                "ISSUE-321",
            ),
        ] {
            assert_eq!(parse_todo_reference(line), tracked(id), "{line}");
        }
    }

    /// VAL-PARSE-033
    #[test]
    fn fixme_supports_the_new_reference() {
        assert_eq!(
            parse_todo_reference(
                "// FIXME(new=\"Fix crash on startup\"): handle null pointer dereference"
            ),
            new_ref(Some("Fix crash on startup"))
        );
    }

    /// VAL-PARSE-029 parity check across every reference form.
    #[test]
    fn every_form_parses_identically_for_todo_and_fixme() {
        for template in [
            "// {}: untracked",
            "// {}(TASK-1): tracked",
            "// {} TASK-1: legacy",
            "// {}(gh:org/repo#1): qualified",
            "// {}(new=\"a title\"): new",
            "// {}(alice): person",
        ] {
            let todo = parse_todo_reference(&template.replace("{}", "TODO"));
            let fixme = parse_todo_reference(&template.replace("{}", "FIXME"));
            assert_eq!(todo, fixme, "{template}");
        }
    }

    /// VAL-PARSE-040, VAL-PARSE-041, VAL-PARSE-042, VAL-PARSE-043,
    /// VAL-PARSE-044, VAL-PARSE-045, VAL-PARSE-046, VAL-PARSE-047
    #[test]
    fn parses_qualified_and_shorthand_references() {
        for (line, id) in [
            (
                "// TODO(gh:org/repo#1234): implement feature",
                "gh:org/repo#1234",
            ),
            (
                "// TODO(gl:group/proj#77): update CI pipeline",
                "gl:group/proj#77",
            ),
            (
                "// TODO(gl:group/sub/proj#78): nested group",
                "gl:group/sub/proj#78",
            ),
            ("// TODO(jira:PROJ-456): fix the bug", "jira:PROJ-456"),
            ("// TODO(nt:PAGE_ID): link to Notion page", "nt:PAGE_ID"),
            ("// TODO(lin:LIN-123): implement the feature", "lin:LIN-123"),
            (
                "// TODO(gh:org/repo#999, bidir, labels=backend): implement feature",
                "gh:org/repo#999",
            ),
            ("// TODO(#1234): implement feature", "#1234"),
            ("// TODO(PROJ-456): fix the bug", "PROJ-456"),
        ] {
            assert_eq!(parse_todo_reference(line), tracked(id), "{line}");
        }
    }

    /// VAL-PARSE-040, VAL-PARSE-046: qualified references that are not
    /// well-formed stay untracked instead of being reported as issues.
    #[test]
    fn malformed_qualified_references_are_untracked() {
        for line in [
            "// TODO(gh:org/repo): no issue number",
            "// TODO(gh:repo#12): no owner",
            "// TODO(gl:proj#12): no group",
            "// TODO(jira:proj-1): lowercase key",
            "// TODO(lin:LIN): no number",
            "// TODO(nt:): empty page id",
            "// TODO(svn:TASK-1): unknown provider",
            "// TODO(#): no number",
            "// TODO(#abc): not a number",
        ] {
            assert_eq!(parse_todo_reference(line), untracked(), "{line}");
        }
    }

    /// VAL-PARSE-060, VAL-PARSE-061, VAL-PARSE-062, VAL-PARSE-063,
    /// VAL-PARSE-064
    #[test]
    fn parses_new_references() {
        for (line, title) in [
            (
                "// TODO(new=\"Create user service\"): implement the user service",
                Some("Create user service"),
            ),
            ("// TODO(new): implement something", None),
            ("// TODO(new=\"\"): implement something", None),
            (
                "// TODO(new=\"Fix bug\", labels=urgent, db=tasks): fix the login bug",
                Some("Fix bug"),
            ),
            (
                "// TODO(new=\"Fix crash on startup (null ptr)\"): handle the case",
                Some("Fix crash on startup (null ptr)"),
            ),
            (
                "// TODO(new='single quoted title'): quotes are stripped",
                Some("single quoted title"),
            ),
            (
                "// TODO(new=\"A title, with a comma\"): commas stay in the title",
                Some("A title, with a comma"),
            ),
            ("// TODO( new ): padded", None),
        ] {
            assert_eq!(parse_todo_reference(line), new_ref(title), "{line}");
        }
    }

    /// VAL-PARSE-160, VAL-PARSE-162, VAL-PARSE-163
    #[test]
    fn markers_are_case_insensitive_but_ids_are_not() {
        assert_eq!(
            parse_todo_reference("// todo(TASK-123): lowercase todo marker"),
            tracked("TASK-123")
        );
        assert_eq!(
            parse_todo_reference("// Todo(TASK-123): mixed case"),
            tracked("TASK-123")
        );
        assert_eq!(
            parse_todo_reference("// todo(task-123): both lowercase"),
            untracked()
        );
    }

    /// VAL-PARSE-170, VAL-PARSE-172, VAL-PARSE-200, VAL-PARSE-201
    #[test]
    fn whitespace_and_stray_parens_do_not_confuse_the_reference() {
        for (line, id) in [
            ("// TODO( TASK-123 ): spaces around ID", "TASK-123"),
            ("// TODO(TASK-100 , bidir): space before comma", "TASK-100"),
            ("//    TODO(TASK-123): extra spaces before TODO", "TASK-123"),
            ("//\tTODO(TASK-123): tab before TODO", "TASK-123"),
            (
                "// TODO(TASK-123): see function (foo) for details",
                "TASK-123",
            ),
            ("// (note) TODO(TASK-123): fix this", "TASK-123"),
            ("// (see below) TODO TASK-9: legacy after parens", "TASK-9"),
            ("// TODO(TASK-123) no colon here", "TASK-123"),
        ] {
            assert_eq!(parse_todo_reference(line), tracked(id), "{line}");
        }
    }

    /// VAL-PARSE-202: the reference survives nested parentheses inside a quoted
    /// attribute value.
    #[test]
    fn nested_parens_in_a_quoted_value_do_not_truncate_the_reference() {
        assert_eq!(
            parse_todo_reference("// TODO(TASK-100, status=\"In Progress (Review)\"): set status"),
            tracked("TASK-100")
        );
    }

    /// VAL-PARSE-122, VAL-PARSE-123, VAL-PARSE-125: malformed references are
    /// reported as untracked rather than panicking.
    #[test]
    fn malformed_references_are_untracked() {
        for line in [
            "// TODO(TASK-123: missing close paren",
            "// TODO)TASK-123(: reversed parens",
            "// TODO(, bidir): no ID before comma",
            "// TODO(",
            "// TODO((TASK-1)): doubled parens",
        ] {
            assert_eq!(parse_todo_reference(line), untracked(), "{line}");
        }
    }

    /// VAL-PARSE-156: a line without a marker word has no reference at all.
    #[test]
    fn lines_without_a_marker_have_no_reference() {
        for line in [
            "// just a comment",
            "let TODO_COUNT: usize = 1;",
            "// TODOS are tracked elsewhere",
        ] {
            assert_eq!(parse_todo_reference(line), None, "{line}");
        }
    }

    /// VAL-PARSE-122: pathological input never panics.
    #[test]
    fn pathological_lines_do_not_panic() {
        for line in [
            "// TODO(",
            "// TODO()",
            "// TODO((((",
            "// TODO(\"",
            "// TODO(new=\"unterminated",
            "// TODO(TASK-1, status=\"a(b\"",
            "// TODO(TÁSK-1): café ☕",
            "// TODO(それ): 日本語",
            "// TODO(TASK-1, note=it's fine): apostrophe",
            "//TODO:",
            "TODO",
            "FIXME(",
        ] {
            let _ = parse_todo_reference(line);
        }
    }

    /// VAL-PARSE-059: `scan.match_case_insensitive` relaxes the case of issue
    /// IDs, which keep the spelling they have in the source.
    #[test]
    fn the_case_policy_can_relax_id_matching() {
        let relaxed = ParseOptions {
            case_insensitive: true,
        };

        assert_eq!(
            parse_todo_reference_with("// TODO(task-123): lowercase ID", &relaxed),
            tracked("task-123")
        );
        assert_eq!(
            parse_todo_reference_with("// todo Task-9: legacy lowercase", &relaxed),
            tracked("Task-9")
        );
        assert_eq!(
            parse_todo_reference_with("// TODO(jira:proj-1): lowercase key", &relaxed),
            tracked("jira:proj-1")
        );
        assert!(is_valid_id_with("task-123", &relaxed));

        // A relaxed case policy does not turn prose into a reference.
        assert_eq!(
            parse_todo_reference_with("// TODO(not-an-id): still prose", &relaxed),
            untracked()
        );
        assert_eq!(
            parse_todo_reference_with("// TODO(alice): still a person", &relaxed),
            untracked()
        );
    }

    /// VAL-PARSE-046, VAL-PARSE-047, VAL-PARSE-052, VAL-PARSE-203,
    /// VAL-PARSE-204
    #[test]
    fn accepts_every_valid_reference_spelling() {
        for id in [
            "TASK-1",
            "BUG-123",
            "FEATURE-4567",
            "VERYLONGPREFIX-42",
            "X-1",
            "PROJ-456",
            "TASK-999999999999",
            "#1234",
            "gh:org/repo#1234",
            "gl:group/proj#77",
            "gl:group/sub/proj#77",
            "jira:PROJ-456",
            "nt:PAGE_ID",
            "lin:LIN-123",
        ] {
            assert!(is_valid_id(id), "expected '{id}' to be valid");
        }
    }

    /// VAL-PARSE-053, VAL-PARSE-054, VAL-PARSE-055, VAL-PARSE-056,
    /// VAL-PARSE-057, VAL-PARSE-058
    #[test]
    fn rejects_invalid_reference_spellings() {
        for id in [
            "",
            "task-123",
            "BUG123",
            "BUG-",
            "123-ABC",
            "FEATURE_456",
            "not-an-id",
            "alice",
            "new",
            "#",
            "#abc",
            "TASK-1 BUG-2",
            "gh:org/repo",
            "gh:repo#1",
            "jira:proj-1",
            "lin:LIN",
            "nt:",
            "svn:TASK-1",
        ] {
            assert!(!is_valid_id(id), "expected '{id}' to be invalid");
        }
    }
}
