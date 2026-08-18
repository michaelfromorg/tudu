//! Phase one of comment extraction: locating comment spans in a file.
//!
//! The extractor walks a file line by line, keeping track of open block
//! comments and of string literals, and emits one [`CommentSpan`] per comment
//! region. Finding TODO markers inside those spans is phase two; see
//! [`crate::scanner::markers`].

use crate::scanner::languages::{BlockComment, CommentSyntax, StringLiteral};

/// One line of a comment, with its delimiters stripped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentLine {
    /// 1-based line number in the source file.
    pub line_number: usize,
    /// Byte offset in the source line where [`Self::text`] starts.
    pub column: usize,
    /// Leading whitespace of the source line.
    pub indentation: String,
    /// Delimiter that opened the comment on this line; empty on the
    /// continuation lines of a block comment.
    pub opener: String,
    /// The comment text on this line, without any comment delimiters.
    pub text: String,
}

/// A single comment region: one line comment, or one block comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentSpan {
    /// 1-based line the comment starts on.
    pub start_line: usize,
    /// 1-based line the comment ends on.
    pub end_line: usize,
    /// Whether the comment came from a block delimiter pair.
    pub block: bool,
    /// Whether a block comment reached end of file without being closed.
    pub unterminated: bool,
    /// The comment text, line by line.
    pub lines: Vec<CommentLine>,
}

/// Extracts every comment region in `contents`.
///
/// A block comment that is never closed is reported as a span that ends at the
/// last line of the file and is flagged [`CommentSpan::unterminated`], so a
/// missing delimiter can be diagnosed without losing the comment.
pub fn extract_comment_spans(contents: &str, syntax: &CommentSyntax) -> Vec<CommentSpan> {
    let mut extractor = Extractor {
        syntax,
        spans: Vec::new(),
        open: None,
    };

    let mut last_line = 0;
    for (index, source) in contents.lines().enumerate() {
        last_line = index + 1;
        extractor.scan_line(last_line, source);
    }
    extractor.finish(last_line);

    extractor.spans
}

/// A block comment that is still open at the end of a line.
struct OpenBlock {
    block: BlockComment,
    start_line: usize,
    lines: Vec<CommentLine>,
}

struct Extractor<'a> {
    syntax: &'a CommentSyntax,
    spans: Vec<CommentSpan>,
    open: Option<OpenBlock>,
}

impl Extractor<'_> {
    /// Scans one source line, continuing an open block comment if there is one.
    fn scan_line(&mut self, line_number: usize, source: &str) {
        let mut start = 0;

        if let Some(mut open) = self.open.take() {
            let block = open.block;
            match find_delimiter(source, block.close, 0, |column| {
                block.closes_at(source, column)
            }) {
                Some(close_at) => {
                    open.lines
                        .push(comment_line(line_number, source, 0, close_at, ""));
                    self.spans.push(CommentSpan {
                        start_line: open.start_line,
                        end_line: line_number,
                        block: true,
                        unterminated: false,
                        lines: open.lines,
                    });
                    start = close_at + block.close.len();
                }
                None => {
                    open.lines
                        .push(comment_line(line_number, source, 0, source.len(), ""));
                    self.open = Some(open);
                    return;
                }
            }
        }

        self.scan_code(line_number, source, start);
    }

    /// Scans the non-comment part of a line, starting at byte offset `from`.
    fn scan_code(&mut self, line_number: usize, source: &str, from: usize) {
        let mut position = from;

        while position < source.len() {
            let rest = &source[position..];

            if let Some(prefix) = self
                .syntax
                .escape_prefixes
                .iter()
                .find(|prefix| rest.starts_with(**prefix))
            {
                position += prefix.len();
                position += char_len(&source[position..]);
                continue;
            }

            let block = self
                .syntax
                .block_comments
                .iter()
                .find(|block| rest.starts_with(block.open) && block.opens_at(source, position));
            let line_comment = self
                .syntax
                .line_comments
                .iter()
                .find(|prefix| rest.starts_with(**prefix));

            let block_len = block.map_or(0, |block| block.open.len());
            let line_len = line_comment.map_or(0, |prefix| prefix.len());

            if block_len > 0 && block_len >= line_len {
                let block = *block.expect("block matched");
                position = self.open_block(line_number, source, position, block);
                if self.open.is_some() {
                    return;
                }
                continue;
            }

            if let Some(prefix) = line_comment {
                let text_start = position + prefix.len();
                self.spans.push(CommentSpan {
                    start_line: line_number,
                    end_line: line_number,
                    block: false,
                    unterminated: false,
                    lines: vec![comment_line(
                        line_number,
                        source,
                        text_start,
                        source.len(),
                        prefix,
                    )],
                });
                return;
            }

            if let Some(literal) = self
                .syntax
                .strings
                .iter()
                .find(|literal| rest.starts_with(literal.delimiter))
            {
                match string_end(source, position, literal) {
                    Some(end) => {
                        position = end;
                        continue;
                    }
                    None if literal.char_literal => {
                        position += char_len(rest);
                        continue;
                    }
                    // An unterminated string swallows the rest of the line.
                    None => return,
                }
            }

            if self.syntax.regex_literals
                && rest.starts_with('/')
                && starts_regex_literal(source, position)
                && let Some(end) = regex_end(source, position)
            {
                position = end;
                continue;
            }

            position += char_len(rest);
        }
    }

    /// Handles a block comment opening at `position`, returning the offset to
    /// continue scanning from. Leaves `self.open` set when the block stays open.
    fn open_block(
        &mut self,
        line_number: usize,
        source: &str,
        position: usize,
        block: BlockComment,
    ) -> usize {
        let text_start = position + block.open.len();
        match find_delimiter(source, block.close, text_start, |column| {
            block.closes_at(source, column)
        }) {
            Some(close_at) => {
                self.spans.push(CommentSpan {
                    start_line: line_number,
                    end_line: line_number,
                    block: true,
                    unterminated: false,
                    lines: vec![comment_line(
                        line_number,
                        source,
                        text_start,
                        close_at,
                        block.open,
                    )],
                });
                close_at + block.close.len()
            }
            None => {
                self.open = Some(OpenBlock {
                    block,
                    start_line: line_number,
                    lines: vec![comment_line(
                        line_number,
                        source,
                        text_start,
                        source.len(),
                        block.open,
                    )],
                });
                source.len()
            }
        }
    }

    /// Closes a block comment that ran to the end of the file.
    fn finish(&mut self, last_line: usize) {
        if let Some(open) = self.open.take() {
            self.spans.push(CommentSpan {
                start_line: open.start_line,
                end_line: last_line.max(open.start_line),
                block: true,
                unterminated: true,
                lines: open.lines,
            });
        }
    }
}

fn comment_line(
    line_number: usize,
    source: &str,
    text_start: usize,
    text_end: usize,
    opener: &str,
) -> CommentLine {
    CommentLine {
        line_number,
        column: text_start,
        indentation: indentation(source),
        opener: opener.to_string(),
        text: source[text_start..text_end].to_string(),
    }
}

fn indentation(source: &str) -> String {
    source
        .chars()
        .take_while(|character| character.is_whitespace())
        .collect()
}

fn char_len(rest: &str) -> usize {
    rest.chars().next().map_or(1, char::len_utf8)
}

/// Finds `delimiter` at or after `from`, at a position `accept`s.
fn find_delimiter(
    source: &str,
    delimiter: &str,
    from: usize,
    accept: impl Fn(usize) -> bool,
) -> Option<usize> {
    let mut search = from;
    while search <= source.len() {
        let found = source[search..].find(delimiter)? + search;
        if accept(found) {
            return Some(found);
        }
        search = found + delimiter.len();
    }
    None
}

/// The offset just past the closing delimiter of the literal starting at `at`.
///
/// Returns `None` when the literal is not closed on this line, or when a
/// character literal delimiter does not enclose exactly one character (which is
/// how Rust lifetimes and English apostrophes are told apart from `'x'`).
fn string_end(source: &str, at: usize, literal: &StringLiteral) -> Option<usize> {
    let body = at + literal.delimiter.len();
    let mut position = body;

    while position < source.len() {
        let rest = &source[position..];
        if literal.escape && rest.starts_with('\\') {
            position += 1;
            position += char_len(&source[position..]);
            continue;
        }
        if rest.starts_with(literal.delimiter) {
            let end = position + literal.delimiter.len();
            if literal.char_literal && !is_character_literal(&source[body..position]) {
                return None;
            }
            return Some(end);
        }
        position += char_len(rest);
    }

    None
}

/// Whether `body` is the inside of a character literal such as `x` or `\n`.
fn is_character_literal(body: &str) -> bool {
    let mut characters = body.chars();
    match characters.next() {
        Some('\\') => body.len() <= 10,
        Some(_) => characters.next().is_none(),
        None => false,
    }
}

/// Whether a `/` at `at` opens a regular expression literal rather than being a
/// division operator.
fn starts_regex_literal(source: &str, at: usize) -> bool {
    let previous = source[..at]
        .chars()
        .rev()
        .find(|character| !character.is_whitespace());
    match previous {
        None => true,
        Some(character) => {
            !(character.is_alphanumeric()
                || character == '_'
                || character == ')'
                || character == ']'
                || character == '"'
                || character == '\''
                || character == '`')
        }
    }
}

/// The offset just past the closing `/` of a regular expression literal.
fn regex_end(source: &str, at: usize) -> Option<usize> {
    let mut position = at + 1;
    let mut in_class = false;

    while position < source.len() {
        let rest = &source[position..];
        if rest.starts_with('\\') {
            position += 1;
            position += char_len(&source[position..]);
            continue;
        }
        if rest.starts_with('[') {
            in_class = true;
        } else if rest.starts_with(']') {
            in_class = false;
        } else if rest.starts_with('/') && !in_class {
            return Some(position + 1);
        }
        position += char_len(rest);
    }

    None
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn spans_for(path: &str, contents: &str) -> Vec<CommentSpan> {
        let syntax = CommentSyntax::for_path(Path::new(path))
            .unwrap_or_else(|| panic!("{path} is a supported path"));
        extract_comment_spans(contents, &syntax)
    }

    fn texts(spans: &[CommentSpan]) -> Vec<String> {
        spans
            .iter()
            .flat_map(|span| span.lines.iter())
            .map(|line| line.text.trim().to_string())
            .collect()
    }

    /// VAL-SCAN-023
    #[test]
    fn extracts_an_inline_comment_after_code() {
        let spans = spans_for("src/lib.rs", "let x = 1; // TODO: fix\n");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].start_line, 1);
        assert_eq!(spans[0].end_line, 1);
        assert_eq!(spans[0].lines[0].opener, "//");
        assert_eq!(spans[0].lines[0].text, " TODO: fix");
        assert_eq!(spans[0].lines[0].column, 13);
    }

    /// VAL-SCAN-024
    #[test]
    fn extracts_single_line_block_comments() {
        for (path, contents, expected) in [
            ("a.rs", "/* TODO: fix */", " TODO: fix "),
            ("a.hs", "{- TODO: fix -}", " TODO: fix "),
            ("a.ml", "(* TODO: fix *)", " TODO: fix "),
            ("a.html", "<!-- TODO: fix -->", " TODO: fix "),
            ("a.lua", "--[[ TODO: fix ]]", " TODO: fix "),
        ] {
            let spans = spans_for(path, contents);
            assert_eq!(spans.len(), 1, "{path}");
            assert!(spans[0].block, "{path}");
            assert_eq!(spans[0].lines.len(), 1, "{path}");
            assert_eq!(spans[0].lines[0].text, expected, "{path}");
        }
    }

    /// VAL-SCAN-025
    #[test]
    fn extracts_multiline_block_comments() {
        let contents = "/*\n * TODO: first\n * FIXME: second\n */\ncode();\n";
        let spans = spans_for("src/lib.rs", contents);

        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].start_line, 1);
        assert_eq!(spans[0].end_line, 4);
        assert!(!spans[0].unterminated);
        assert_eq!(spans[0].lines.len(), 4);
        assert_eq!(texts(&spans), ["", "* TODO: first", "* FIXME: second", ""]);
    }

    /// VAL-SCAN-026
    #[test]
    fn extracts_multiple_comments_from_one_line() {
        let spans = spans_for(
            "src/lib.rs",
            "/* TODO: a */ code(); /* TODO: b */ // TODO: c\n",
        );
        assert_eq!(texts(&spans), ["TODO: a", "TODO: b", "TODO: c"]);
        let starts: Vec<usize> = spans.iter().map(|span| span.lines[0].column).collect();
        let mut sorted = starts.clone();
        sorted.sort_unstable();
        assert_eq!(starts, sorted, "spans follow source order");
    }

    /// VAL-SCAN-027
    #[test]
    fn ignores_comment_delimiters_inside_strings() {
        assert!(spans_for("a.rs", "let s = \"// TODO: nope\";\n").is_empty());
        assert!(spans_for("a.rs", "let s = \"/* TODO: nope */\";\n").is_empty());
        assert!(spans_for("a.py", "s = '# TODO: nope'\n").is_empty());
        assert!(spans_for("a.js", "const s = `// TODO: nope`;\n").is_empty());
        assert!(spans_for("a.html", "<p>&lt;!-- TODO: nope --&gt;</p>\n").is_empty());
        assert!(spans_for("a.lisp", "(print \"; TODO: nope\")\n").is_empty());
        assert!(spans_for("a.erl", "io:format(\"100% TODO: nope\").\n").is_empty());
    }

    /// VAL-SCAN-027
    #[test]
    fn ignores_comment_delimiters_inside_character_literals() {
        assert!(spans_for("a.c", "char slash = '/';\n").is_empty());
        assert!(spans_for("a.lisp", "(char= c #\\;)\n").is_empty());
        assert!(spans_for("a.tex", "100\\% of the work\n").is_empty());
    }

    /// VAL-SCAN-027
    #[test]
    fn rust_lifetimes_do_not_hide_comments() {
        let spans = spans_for("a.rs", "fn f<'a>(x: &'a str) { // TODO: fix\n");
        assert_eq!(texts(&spans), [String::from("TODO: fix")]);
    }

    /// VAL-SCAN-027
    #[test]
    fn regular_expression_literals_are_not_comments() {
        assert!(spans_for("a.js", "const re = /\\/\\/ TODO: nope/;\n").is_empty());
        let spans = spans_for("a.js", "const ratio = total / count; // TODO: fix\n");
        assert_eq!(texts(&spans), [String::from("TODO: fix")]);
    }

    #[test]
    fn line_comments_win_over_shorter_block_openers() {
        let spans = spans_for("a.lua", "-- TODO: line\n--[[ TODO: block ]]\n");
        assert_eq!(texts(&spans), ["TODO: line", "TODO: block"]);
        assert!(!spans[0].block);
        assert!(spans[1].block);
    }

    /// VAL-SCAN-014
    #[test]
    fn python_docstrings_are_block_comments_but_strings_are_not() {
        let spans = spans_for("a.py", "\"\"\"\nTODO: document\n\"\"\"\n");
        assert_eq!(spans.len(), 1);
        assert_eq!((spans[0].start_line, spans[0].end_line), (1, 3));

        assert!(spans_for("a.py", "sql = \"\"\"SELECT 1 -- TODO: nope\"\"\"\n").is_empty());
    }

    /// VAL-SCAN-016
    #[test]
    fn equals_delimited_blocks_require_column_zero() {
        let spans = spans_for("a.rb", "=begin\nTODO: inside\n=end\nputs 1\n");
        assert_eq!(spans.len(), 1);
        assert_eq!((spans[0].start_line, spans[0].end_line), (1, 3));

        assert!(spans_for("a.rb", "  =begin\n  TODO: indented\n  =end\n").is_empty());

        let spans = spans_for("a.pl", "=pod\nTODO: inside\n=cut\n");
        assert_eq!(spans.len(), 1);
    }

    /// VAL-SCAN-015
    #[test]
    fn apostrophes_inside_strings_do_not_start_comments() {
        let spans = spans_for("a.vb", "Dim s As String = \"it's fine\" ' TODO: fix\n");
        assert_eq!(texts(&spans), [String::from("TODO: fix")]);
    }

    /// VAL-SCAN-033
    #[test]
    fn unterminated_block_comments_end_at_the_last_line() {
        let spans = spans_for("a.rs", "/* TODO: never closed\nstill inside\n");
        assert_eq!(spans.len(), 1);
        assert_eq!((spans[0].start_line, spans[0].end_line), (1, 2));
        assert!(spans[0].unterminated);
    }

    #[test]
    fn code_after_a_closed_block_is_scanned_again() {
        let spans = spans_for("a.rs", "/*\nblock\n*/ let x = 1; // TODO: fix\n");
        assert_eq!(spans.len(), 2);
        assert_eq!((spans[0].start_line, spans[0].end_line), (1, 3));
        assert_eq!(spans[1].lines[0].text, " TODO: fix");
    }

    #[test]
    fn indentation_is_recorded_for_each_comment_line() {
        let spans = spans_for("a.rs", "    // TODO: fix\n");
        assert_eq!(spans[0].lines[0].indentation, "    ");
    }

    #[test]
    fn files_without_comments_produce_no_spans() {
        assert!(spans_for("a.rs", "").is_empty());
        assert!(spans_for("a.rs", "fn main() {}\n").is_empty());
    }

    #[test]
    fn generic_syntax_covers_unregistered_files() {
        let syntax = CommentSyntax::generic();
        let spans = extract_comment_spans("// TODO: a\n# TODO: b\n<!-- TODO: c -->\n", &syntax);
        assert_eq!(spans.len(), 3);
    }

    #[test]
    fn multibyte_characters_do_not_split_lines() {
        let spans = spans_for("a.rs", "let s = \"日本語\"; // TODO: ünïcode\n");
        assert_eq!(texts(&spans), [String::from("TODO: ünïcode")]);
    }
}
