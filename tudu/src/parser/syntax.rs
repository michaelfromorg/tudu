//! Locating the TODO marker in a line and splitting it into its parts.
//!
//! Every reference form of the grammar is introduced by a marker word, so both
//! [`crate::parser::reference`] and [`crate::parser::attributes`] start here
//! instead of searching for parentheses on their own. Doing the split once is
//! what makes `// (note) TODO(TASK-1): fix` and
//! `// TODO(TASK-1, status="In Progress (Review)"): set` parse correctly: the
//! parentheses that matter are the ones that follow the marker, and the closing
//! one is found by balancing depth while respecting quotes.

use std::sync::LazyLock;

use regex::{Match, Regex};

use super::types::TodoMarker;

/// Matches marker words regardless of case.
static MARKER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(todo|fixme)\b").expect("marker pattern is a valid regex"));

/// Matches a legacy reference and its colon, as in `TODO TASK-1: text`.
///
/// The reference itself is captured; whether it names a real issue is
/// [`super::reference`]'s decision.
static LEGACY_REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^[ \t]+(?<reference>#[0-9]+|[A-Za-z][^\s:,()]*[-#/][^\s:,()]*|[A-Za-z]+:[^\s,()]+)[ \t]*:",
    )
    .expect("legacy reference pattern is a valid regex")
});

/// The structural parts of one TODO marker in a line of source.
///
/// Borrowed from the line it was parsed from, so no allocation happens while
/// classifying a comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TodoSyntax<'a> {
    /// Which marker word introduced the TODO.
    pub marker: TodoMarker,
    /// Byte offset of the marker word in the line.
    pub marker_start: usize,
    /// Raw content between the parentheses of `TODO(...)`, when present.
    pub inside: Option<&'a str>,
    /// Reference written without parentheses, as in `TODO TASK-1:`.
    pub legacy: Option<&'a str>,
    /// Comment text after the colon, or after the parentheses when the colon is
    /// missing. Empty when the TODO carries no text.
    pub text: &'a str,
    /// Whether the marker is followed by a colon.
    pub has_colon: bool,
    /// Whether an opening parenthesis after the marker is never closed.
    pub unclosed: bool,
}

impl<'a> TodoSyntax<'a> {
    /// The reference part: the first segment inside the parentheses, or the
    /// legacy reference when the TODO has none.
    ///
    /// Returns `None` for a marker that carries no reference at all, such as
    /// `TODO:`.
    pub fn reference(&self) -> Option<&'a str> {
        if let Some(legacy) = self.legacy {
            return Some(legacy);
        }
        let inside = self.inside?;
        if starts_with_attribute(inside) {
            return None;
        }
        Some(split_inside(inside).0)
    }

    /// The attribute list that follows the reference, when the TODO declares
    /// one. An empty string is returned for a trailing comma (`TODO(TASK-1, )`).
    /// An untracked TODO may start straight with attributes
    /// (`TODO(labels=perf): ...`), so they are kept when it is filed.
    pub fn attributes(&self) -> Option<&'a str> {
        let inside = self.inside?;
        if starts_with_attribute(inside) {
            return Some(inside.trim());
        }
        split_inside(inside).1
    }

    /// Whether the marker is followed by TODO syntax rather than plain prose.
    fn is_structured(&self) -> bool {
        self.inside.is_some() || self.legacy.is_some() || self.has_colon || self.unclosed
    }
}

/// Finds the TODO marker of `line` and splits it into its parts.
///
/// Returns `None` when the line holds no marker word. When several markers are
/// present, the first one that is followed by TODO syntax wins, so a mention in
/// prose (`// see the TODO list, TODO(TASK-1): fix`) does not shadow the real
/// one. The scanner normally hands over one marker per call; see
/// [`crate::scanner::markers`].
pub fn find_todo(line: &str) -> Option<TodoSyntax<'_>> {
    let mut prose: Option<TodoSyntax<'_>> = None;

    for found in MARKER.find_iter(line) {
        let candidate = split_at_marker(line, &found);
        if candidate.is_structured() {
            return Some(candidate);
        }
        prose.get_or_insert(candidate);
    }

    prose
}

/// Splits the part of `line` that follows the marker matched by `found`.
fn split_at_marker<'a>(line: &'a str, found: &Match<'a>) -> TodoSyntax<'a> {
    let marker = if found.as_str().eq_ignore_ascii_case("fixme") {
        TodoMarker::Fixme
    } else {
        TodoMarker::Todo
    };
    let mut syntax = TodoSyntax {
        marker,
        marker_start: found.start(),
        inside: None,
        legacy: None,
        text: "",
        has_colon: false,
        unclosed: false,
    };
    let tail = &line[found.end()..];

    if let Some(after_open) = tail.strip_prefix('(') {
        match closing_paren(after_open) {
            Some(close) => {
                syntax.inside = Some(&after_open[..close]);
                syntax.set_text(&after_open[close + 1..]);
            }
            None => syntax.unclosed = true,
        }
        return syntax;
    }

    if let Some(captures) = LEGACY_REFERENCE.captures(tail) {
        let reference = captures.name("reference").expect("named group is present");
        syntax.legacy = Some(reference.as_str());
        syntax.set_text(&tail[captures.get(0).expect("whole match").end() - 1..]);
        return syntax;
    }

    syntax.set_text(tail);
    syntax
}

impl<'a> TodoSyntax<'a> {
    /// Records the comment text that follows the reference, dropping the colon
    /// that separates the two.
    fn set_text(&mut self, rest: &'a str) {
        let rest = rest.trim_start_matches([' ', '\t']);
        match rest.strip_prefix(':') {
            Some(text) => {
                self.has_colon = true;
                self.text = text.trim();
            }
            None => self.text = rest.trim(),
        }
    }
}

/// Splits `TODO(...)` content into its reference and its attribute list.
/// Whether the parentheses open with a `key=value` attribute rather than a
/// reference. No reference contains `=` except `new="title"`.
fn starts_with_attribute(inside: &str) -> bool {
    let first = split_inside(inside).0;
    first.contains('=') && !first.starts_with("new")
}

fn split_inside(inside: &str) -> (&str, Option<&str>) {
    match top_level_comma(inside) {
        Some(comma) => (
            inside[..comma].trim(),
            Some(inside[comma + 1..].trim_start()),
        ),
        None => (inside.trim(), None),
    }
}

/// The offset of the parenthesis that closes the group `text` starts inside.
///
/// Quotes protect their content, so `new="a (b)"` closes after the quoted value.
fn closing_paren(text: &str) -> Option<usize> {
    top_level(text, ')')
}

/// The offset of the comma that separates the reference from the attributes.
fn top_level_comma(text: &str) -> Option<usize> {
    top_level(text, ',')
}

/// The outcome of looking for a delimiter at the top level of a reference.
struct TopLevel {
    /// The byte offsets the delimiter was found at, in reading order.
    offsets: Vec<usize>,
    /// Whether a quote was opened and never closed, so the scan proved nothing.
    open_quote: bool,
}

/// The offset of the first `needle` that is neither nested in parentheses nor
/// inside a quoted value.
///
/// The scan stops at that offset, so a stray apostrophe in the comment text
/// behind it cannot change the answer.
fn top_level(text: &str, needle: char) -> Option<usize> {
    scan(text, needle, true).first().copied()
}

/// Every offset of `needle` that is neither nested in parentheses nor inside a
/// quoted value.
///
/// Shared with [`super::attributes`] so that the reference/attribute split and
/// the attribute list use the same notion of "top level".
pub(super) fn top_level_offsets(text: &str, needle: char) -> Vec<usize> {
    scan(text, needle, false)
}

/// Runs the top-level scan, retrying without quote handling when a quote was
/// left open.
fn scan(text: &str, needle: char, first_only: bool) -> Vec<usize> {
    let quoted = scan_top_level(text, needle, true, first_only);
    if !quoted.open_quote || !quoted.offsets.is_empty() {
        return quoted.offsets;
    }
    // An unterminated quote is an apostrophe in prose (`note=it's fine`) rather
    // than a delimiter, so the text is read again as unquoted.
    scan_top_level(text, needle, false, first_only).offsets
}

fn scan_top_level(text: &str, needle: char, respect_quotes: bool, first_only: bool) -> TopLevel {
    let mut offsets = Vec::new();
    let mut depth = 0usize;
    let mut quote: Option<char> = None;

    for (offset, character) in text.char_indices() {
        if let Some(open) = quote {
            if character == open {
                quote = None;
            }
            continue;
        }

        if character == needle && depth == 0 {
            offsets.push(offset);
            if first_only {
                return TopLevel {
                    offsets,
                    open_quote: false,
                };
            }
            continue;
        }

        match character {
            '"' | '\'' if respect_quotes => quote = Some(character),
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }

    TopLevel {
        offsets,
        open_quote: quote.is_some(),
    }
}

/// Whether `tail`, the text right after a marker word, opens a legacy reference.
///
/// The scanner uses this to decide that `TODO TASK-1:` in the middle of a
/// sentence is a marker, so acceptance and parsing agree on the same grammar.
pub fn has_legacy_reference(tail: &str) -> bool {
    LEGACY_REFERENCE.is_match(tail)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn syntax(line: &str) -> TodoSyntax<'_> {
        find_todo(line).expect("a marker is present")
    }

    #[test]
    fn splits_a_canonical_todo() {
        let parsed = syntax("    // TODO(TASK-1, bidir): wire this up");
        assert_eq!(parsed.marker, TodoMarker::Todo);
        assert_eq!(parsed.inside, Some("TASK-1, bidir"));
        assert_eq!(parsed.reference(), Some("TASK-1"));
        assert_eq!(parsed.attributes(), Some("bidir"));
        assert_eq!(parsed.text, "wire this up");
        assert!(parsed.has_colon);
        assert!(!parsed.unclosed);
    }

    #[test]
    fn splits_a_marker_without_a_reference() {
        let parsed = syntax("// FIXME: broken");
        assert_eq!(parsed.marker, TodoMarker::Fixme);
        assert_eq!(parsed.inside, None);
        assert_eq!(parsed.reference(), None);
        assert_eq!(parsed.attributes(), None);
        assert_eq!(parsed.text, "broken");
    }

    #[test]
    fn splits_a_legacy_reference() {
        let parsed = syntax("// TODO TASK-9: legacy");
        assert_eq!(parsed.legacy, Some("TASK-9"));
        assert_eq!(parsed.reference(), Some("TASK-9"));
        assert_eq!(parsed.attributes(), None);
        assert_eq!(parsed.text, "legacy");
    }

    #[test]
    fn skips_parens_that_belong_to_prose() {
        let parsed = syntax("// (note) TODO(TASK-1): fix this");
        assert_eq!(parsed.inside, Some("TASK-1"));
        assert_eq!(parsed.text, "fix this");
    }

    #[test]
    fn prefers_the_marker_that_carries_syntax() {
        let parsed = syntax("// see the TODO list, TODO(TASK-1): fix this");
        assert_eq!(parsed.inside, Some("TASK-1"));
    }

    #[test]
    fn quotes_protect_parens_and_commas() {
        let parsed = syntax("// TODO(new=\"Fix (null ptr), really\", bidir): text");
        assert_eq!(parsed.reference(), Some("new=\"Fix (null ptr), really\""));
        assert_eq!(parsed.attributes(), Some("bidir"));
        assert_eq!(parsed.text, "text");
    }

    #[test]
    fn nested_parens_are_balanced() {
        let parsed = syntax("// TODO(TASK-1, note=(a (b))): text");
        assert_eq!(parsed.inside, Some("TASK-1, note=(a (b))"));
        assert_eq!(parsed.text, "text");
    }

    #[test]
    fn an_apostrophe_does_not_swallow_the_rest_of_the_line() {
        let parsed = syntax("// TODO(TASK-1, note=it's fine): text");
        assert_eq!(parsed.inside, Some("TASK-1, note=it's fine"));
        assert_eq!(parsed.text, "text");
    }

    #[test]
    fn an_unclosed_paren_is_reported_as_such() {
        let parsed = syntax("// TODO(TASK-1: missing close paren");
        assert!(parsed.unclosed);
        assert_eq!(parsed.inside, None);
        assert_eq!(parsed.reference(), None);
    }

    #[test]
    fn a_missing_colon_still_yields_the_reference() {
        let parsed = syntax("// TODO(TASK-1) no colon here");
        assert_eq!(parsed.reference(), Some("TASK-1"));
        assert!(!parsed.has_colon);
        assert_eq!(parsed.text, "no colon here");
    }

    #[test]
    fn a_trailing_comma_yields_an_empty_attribute_list() {
        let parsed = syntax("// TODO(TASK-1, ): text");
        assert_eq!(parsed.reference(), Some("TASK-1"));
        assert_eq!(parsed.attributes(), Some(""));
    }

    #[test]
    fn lines_without_a_marker_are_rejected() {
        for line in ["// nothing here", "let TODO_COUNT = 1;", "// TODOS: nope"] {
            assert_eq!(find_todo(line), None, "{line}");
        }
    }

    #[test]
    fn multibyte_text_is_split_on_character_boundaries() {
        let parsed = syntax("// TODO(TASK-1): café ☕ — done");
        assert_eq!(parsed.reference(), Some("TASK-1"));
        assert_eq!(parsed.text, "café ☕ — done");
    }
}
