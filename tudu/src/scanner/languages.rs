//! Language registry: file extensions and names mapped to comment syntax.
//!
//! Every language `tudu` can read is described by its line comment prefixes,
//! its block comment delimiter pairs, and the string literal forms that must be
//! skipped so that a `TODO` inside a string is never mistaken for a comment.
//!
//! An extension may be registered by more than one language (`.m` is
//! Objective-C, MATLAB and Mathematica; `.pl` is Perl and Prolog). Lookups that
//! return a single [`Language`] return the first registration, while comment
//! extraction uses [`CommentSyntax::for_path`], which merges the syntax of every
//! language registered for the path.

use std::cmp::Reverse;
use std::path::Path;

/// Where a comment delimiter may appear on a line to count as a delimiter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// Recognized at any offset in the line.
    Anywhere,
    /// Recognized only as the first non-whitespace token of the line, which is
    /// how documentation blocks such as Python docstrings are written.
    LineStart,
    /// Recognized only at column zero, which is what Ruby `=begin` and Perl
    /// `=pod` require.
    ColumnZero,
}

/// A block comment delimiter pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockComment {
    /// Delimiter that opens the block.
    pub open: &'static str,
    /// Delimiter that closes the block.
    pub close: &'static str,
    /// Where the opening delimiter is allowed to appear.
    pub placement: Placement,
}

impl BlockComment {
    /// A block comment whose delimiters may appear anywhere on a line.
    pub const fn new(open: &'static str, close: &'static str) -> Self {
        Self {
            open,
            close,
            placement: Placement::Anywhere,
        }
    }

    /// A block comment that only opens at the start of a line.
    pub const fn at_line_start(open: &'static str, close: &'static str) -> Self {
        Self {
            open,
            close,
            placement: Placement::LineStart,
        }
    }

    /// A block comment whose delimiters must sit at column zero.
    pub const fn at_column_zero(open: &'static str, close: &'static str) -> Self {
        Self {
            open,
            close,
            placement: Placement::ColumnZero,
        }
    }

    /// Whether an opening delimiter at byte offset `column` of `line` counts.
    pub fn opens_at(&self, line: &str, column: usize) -> bool {
        match self.placement {
            Placement::Anywhere => true,
            Placement::LineStart => line[..column].chars().all(char::is_whitespace),
            Placement::ColumnZero => column == 0,
        }
    }

    /// Whether a closing delimiter at byte offset `column` of `line` counts.
    pub fn closes_at(&self, _line: &str, column: usize) -> bool {
        match self.placement {
            Placement::ColumnZero => column == 0,
            _ => true,
        }
    }
}

/// A string (or character) literal form whose contents are not comments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StringLiteral {
    /// Delimiter that both opens and closes the literal.
    pub delimiter: &'static str,
    /// Whether a backslash escapes the next character inside the literal.
    pub escape: bool,
    /// Whether the literal holds a single character, as in C `'x'`. Such a
    /// delimiter is only treated as a literal when it really encloses one
    /// character, so Rust lifetimes (`&'a str`) are left alone.
    pub char_literal: bool,
}

impl StringLiteral {
    /// A string literal with backslash escapes.
    pub const fn quoted(delimiter: &'static str) -> Self {
        Self {
            delimiter,
            escape: true,
            char_literal: false,
        }
    }

    /// A string literal without backslash escapes, as in SQL or Visual Basic
    /// where the delimiter is escaped by doubling it.
    pub const fn verbatim(delimiter: &'static str) -> Self {
        Self {
            delimiter,
            escape: false,
            char_literal: false,
        }
    }

    /// A character literal such as C `'x'`.
    pub const fn character(delimiter: &'static str) -> Self {
        Self {
            delimiter,
            escape: true,
            char_literal: true,
        }
    }
}

/// Comment syntax for one language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Language {
    /// Human-readable language name.
    pub name: &'static str,
    /// Extensions (without the leading dot) that select this language.
    pub extensions: &'static [&'static str],
    /// Whole file names that select this language, for extensionless files.
    pub filenames: &'static [&'static str],
    /// Prefixes that start a comment running to the end of the line.
    pub line_comments: &'static [&'static str],
    /// Delimiter pairs that open and close a block comment.
    pub block_comments: &'static [BlockComment],
    /// String literal forms whose contents must be ignored.
    pub strings: &'static [StringLiteral],
    /// Prefixes that escape the character that follows them outside strings,
    /// such as `\` in LaTeX or `#\` in Lisp character literals.
    pub escape_prefixes: &'static [&'static str],
    /// Whether `/`-delimited regular expression literals appear in expressions.
    pub regex_literals: bool,
}

impl Language {
    /// Registers a language with the given comment and string syntax.
    const fn new(
        name: &'static str,
        extensions: &'static [&'static str],
        line_comments: &'static [&'static str],
        block_comments: &'static [BlockComment],
        strings: &'static [StringLiteral],
    ) -> Self {
        Self {
            name,
            extensions,
            filenames: &[],
            line_comments,
            block_comments,
            strings,
            escape_prefixes: &[],
            regex_literals: false,
        }
    }

    /// Adds whole file names that select this language.
    const fn with_filenames(mut self, filenames: &'static [&'static str]) -> Self {
        self.filenames = filenames;
        self
    }

    /// Adds prefixes that escape the following character outside strings.
    const fn with_escape_prefixes(mut self, prefixes: &'static [&'static str]) -> Self {
        self.escape_prefixes = prefixes;
        self
    }

    /// Marks the language as having regular expression literals.
    const fn with_regex_literals(mut self) -> Self {
        self.regex_literals = true;
        self
    }

    /// Whether `extension` selects this language.
    pub fn has_extension(&self, extension: &str) -> bool {
        self.extensions.contains(&extension)
    }

    /// Whether `filename` selects this language.
    pub fn has_filename(&self, filename: &str) -> bool {
        self.filenames.contains(&filename)
    }

    /// Whether `extension` selects this language under the given case policy.
    pub fn matches_extension(&self, extension: &str, case_insensitive: bool) -> bool {
        if case_insensitive {
            self.extensions
                .iter()
                .any(|registered| registered.eq_ignore_ascii_case(extension))
        } else {
            self.has_extension(extension)
        }
    }

    /// Whether `filename` selects this language under the given case policy.
    pub fn matches_filename(&self, filename: &str, case_insensitive: bool) -> bool {
        if case_insensitive {
            self.filenames
                .iter()
                .any(|registered| registered.eq_ignore_ascii_case(filename))
        } else {
            self.has_filename(filename)
        }
    }
}

const SLASH_LINE: &[&str] = &["//"];
const HASH_LINE: &[&str] = &["#"];
const DASH_LINE: &[&str] = &["--"];
const SEMICOLON_LINE: &[&str] = &[";"];
const PERCENT_LINE: &[&str] = &["%"];
const BANG_LINE: &[&str] = &["!"];
const APOSTROPHE_LINE: &[&str] = &["'"];
const NO_LINE: &[&str] = &[];

const C_BLOCK: &[BlockComment] = &[BlockComment::new("/*", "*/")];
const HTML_BLOCK: &[BlockComment] = &[BlockComment::new("<!--", "-->")];
const CURLY_DASH_BLOCK: &[BlockComment] = &[BlockComment::new("{-", "-}")];
const PAREN_STAR_BLOCK: &[BlockComment] = &[BlockComment::new("(*", "*)")];
const HASH_PIPE_BLOCK: &[BlockComment] = &[BlockComment::new("#|", "|#")];
const NO_BLOCK: &[BlockComment] = &[];

const C_STRINGS: &[StringLiteral] = &[StringLiteral::quoted("\""), StringLiteral::character("'")];
const SCRIPT_STRINGS: &[StringLiteral] = &[StringLiteral::quoted("\""), StringLiteral::quoted("'")];
const JS_STRINGS: &[StringLiteral] = &[
    StringLiteral::quoted("\""),
    StringLiteral::quoted("'"),
    StringLiteral::quoted("`"),
];
const DOUBLE_QUOTE_STRINGS: &[StringLiteral] = &[StringLiteral::quoted("\"")];
const DOUBLED_QUOTE_STRINGS: &[StringLiteral] =
    &[StringLiteral::verbatim("\""), StringLiteral::verbatim("'")];
const NO_STRINGS: &[StringLiteral] = &[];

/// Every language `tudu` knows how to read comments from.
pub static LANGUAGES: &[Language] = &[
    // `//` line comments with `/* */` blocks.
    Language::new("Rust", &["rs"], SLASH_LINE, C_BLOCK, C_STRINGS),
    Language::new("C", &["c", "h"], SLASH_LINE, C_BLOCK, C_STRINGS),
    Language::new(
        "C++",
        &["cpp", "cxx", "cc", "hpp", "hxx", "hh", "ipp"],
        SLASH_LINE,
        C_BLOCK,
        C_STRINGS,
    ),
    Language::new("Objective-C", &["m", "mm"], SLASH_LINE, C_BLOCK, C_STRINGS),
    Language::new("C#", &["cs"], SLASH_LINE, C_BLOCK, C_STRINGS),
    Language::new("Java", &["java"], SLASH_LINE, C_BLOCK, C_STRINGS),
    Language::new("Kotlin", &["kt", "kts"], SLASH_LINE, C_BLOCK, C_STRINGS),
    Language::new("Scala", &["scala", "sc"], SLASH_LINE, C_BLOCK, C_STRINGS),
    Language::new(
        "Groovy",
        &["groovy", "gradle"],
        SLASH_LINE,
        C_BLOCK,
        SCRIPT_STRINGS,
    ),
    Language::new(
        "JavaScript",
        &["js", "mjs", "cjs", "jsx"],
        SLASH_LINE,
        C_BLOCK,
        JS_STRINGS,
    )
    .with_regex_literals(),
    Language::new(
        "TypeScript",
        &["ts", "tsx", "mts", "cts"],
        SLASH_LINE,
        C_BLOCK,
        JS_STRINGS,
    )
    .with_regex_literals(),
    Language::new("Go", &["go"], SLASH_LINE, C_BLOCK, JS_STRINGS),
    Language::new("Swift", &["swift"], SLASH_LINE, C_BLOCK, C_STRINGS),
    Language::new("Dart", &["dart"], SLASH_LINE, C_BLOCK, SCRIPT_STRINGS),
    Language::new("D", &["d"], SLASH_LINE, C_BLOCK, C_STRINGS),
    Language::new("Zig", &["zig"], SLASH_LINE, C_BLOCK, C_STRINGS),
    Language::new("Odin", &["odin"], SLASH_LINE, C_BLOCK, C_STRINGS),
    Language::new(
        "Verilog",
        &["v", "sv", "svh", "vh"],
        SLASH_LINE,
        C_BLOCK,
        DOUBLE_QUOTE_STRINGS,
    ),
    Language::new("V", &["v", "vsh"], SLASH_LINE, C_BLOCK, C_STRINGS),
    Language::new("Solidity", &["sol"], SLASH_LINE, C_BLOCK, C_STRINGS),
    Language::new(
        "Protobuf",
        &["proto"],
        SLASH_LINE,
        C_BLOCK,
        DOUBLE_QUOTE_STRINGS,
    ),
    Language::new(
        "GraphQL",
        &["graphql", "gql"],
        &["#", "//"],
        C_BLOCK,
        DOUBLE_QUOTE_STRINGS,
    ),
    Language::new("PHP", &["php"], &["//", "#"], C_BLOCK, SCRIPT_STRINGS),
    Language::new("CSS", &["css"], NO_LINE, C_BLOCK, SCRIPT_STRINGS),
    Language::new(
        "SCSS",
        &["scss", "sass"],
        SLASH_LINE,
        C_BLOCK,
        SCRIPT_STRINGS,
    ),
    Language::new("Less", &["less"], SLASH_LINE, C_BLOCK, SCRIPT_STRINGS),
    Language::new(
        "JSON with comments",
        &["jsonc", "json5"],
        SLASH_LINE,
        C_BLOCK,
        DOUBLE_QUOTE_STRINGS,
    ),
    // `#` line comments.
    Language::new(
        "Python",
        &["py", "pyi", "pyw"],
        HASH_LINE,
        &[
            BlockComment::at_line_start("\"\"\"", "\"\"\""),
            BlockComment::at_line_start("'''", "'''"),
        ],
        SCRIPT_STRINGS,
    ),
    Language::new(
        "Ruby",
        &["rb", "rake", "gemspec"],
        HASH_LINE,
        &[BlockComment::at_column_zero("=begin", "=end")],
        SCRIPT_STRINGS,
    )
    .with_filenames(&["Rakefile", "Gemfile", "Vagrantfile", "Guardfile"]),
    Language::new(
        "Perl",
        &["pl", "pm", "t", "pod"],
        HASH_LINE,
        &[
            BlockComment::at_column_zero("=pod", "=cut"),
            BlockComment::at_column_zero("=head1", "=cut"),
        ],
        SCRIPT_STRINGS,
    ),
    Language::new(
        "Shell",
        &["sh", "bash", "zsh", "ksh", "fish"],
        HASH_LINE,
        NO_BLOCK,
        SCRIPT_STRINGS,
    )
    .with_filenames(&[".bashrc", ".zshrc", ".profile", ".bash_profile"]),
    Language::new(
        "PowerShell",
        &["ps1", "psm1", "psd1"],
        HASH_LINE,
        &[BlockComment::new("<#", "#>")],
        SCRIPT_STRINGS,
    ),
    Language::new(
        "YAML",
        &["yaml", "yml"],
        HASH_LINE,
        NO_BLOCK,
        SCRIPT_STRINGS,
    ),
    Language::new("TOML", &["toml"], HASH_LINE, NO_BLOCK, SCRIPT_STRINGS),
    Language::new(
        "INI",
        &["ini", "cfg"],
        &[";", "#"],
        NO_BLOCK,
        SCRIPT_STRINGS,
    ),
    Language::new(
        "Makefile",
        &["mk", "make"],
        HASH_LINE,
        NO_BLOCK,
        SCRIPT_STRINGS,
    )
    .with_filenames(&["Makefile", "makefile", "GNUmakefile"]),
    Language::new(
        "Dockerfile",
        &["dockerfile"],
        HASH_LINE,
        NO_BLOCK,
        SCRIPT_STRINGS,
    )
    .with_filenames(&["Dockerfile", "Containerfile"]),
    Language::new(
        "Terraform",
        &["tf", "tfvars", "hcl"],
        &["#", "//"],
        C_BLOCK,
        DOUBLE_QUOTE_STRINGS,
    ),
    Language::new("Nix", &["nix"], HASH_LINE, C_BLOCK, DOUBLE_QUOTE_STRINGS),
    Language::new("R", &["r"], HASH_LINE, NO_BLOCK, SCRIPT_STRINGS),
    Language::new(
        "Julia",
        &["jl"],
        HASH_LINE,
        &[BlockComment::new("#=", "=#")],
        DOUBLE_QUOTE_STRINGS,
    ),
    Language::new(
        "Nim",
        &["nim", "nims", "nimble"],
        HASH_LINE,
        &[BlockComment::new("#[", "]#")],
        DOUBLE_QUOTE_STRINGS,
    ),
    Language::new("Crystal", &["cr"], HASH_LINE, NO_BLOCK, SCRIPT_STRINGS),
    Language::new(
        "Elixir",
        &["ex", "exs"],
        HASH_LINE,
        NO_BLOCK,
        DOUBLE_QUOTE_STRINGS,
    ),
    Language::new("GDScript", &["gd"], HASH_LINE, NO_BLOCK, SCRIPT_STRINGS),
    Language::new("Tcl", &["tcl"], HASH_LINE, NO_BLOCK, SCRIPT_STRINGS),
    Language::new("Awk", &["awk"], HASH_LINE, NO_BLOCK, SCRIPT_STRINGS),
    Language::new(
        "CoffeeScript",
        &["coffee"],
        HASH_LINE,
        &[BlockComment::new("###", "###")],
        SCRIPT_STRINGS,
    ),
    // `%` line comments.
    Language::new(
        "Erlang",
        &["erl", "hrl"],
        PERCENT_LINE,
        NO_BLOCK,
        DOUBLE_QUOTE_STRINGS,
    ),
    Language::new(
        "LaTeX",
        &["tex", "sty", "cls", "bib"],
        PERCENT_LINE,
        NO_BLOCK,
        NO_STRINGS,
    )
    .with_escape_prefixes(&["\\"]),
    Language::new(
        "MATLAB",
        &["m", "mlx"],
        PERCENT_LINE,
        &[BlockComment::at_line_start("%{", "%}")],
        SCRIPT_STRINGS,
    ),
    Language::new(
        "Prolog",
        &["pl", "pro", "prolog"],
        PERCENT_LINE,
        C_BLOCK,
        SCRIPT_STRINGS,
    ),
    // `--` line comments.
    Language::new(
        "Haskell",
        &["hs", "lhs"],
        DASH_LINE,
        CURLY_DASH_BLOCK,
        DOUBLE_QUOTE_STRINGS,
    ),
    Language::new(
        "Elm",
        &["elm"],
        DASH_LINE,
        CURLY_DASH_BLOCK,
        DOUBLE_QUOTE_STRINGS,
    ),
    Language::new(
        "PureScript",
        &["purs"],
        DASH_LINE,
        CURLY_DASH_BLOCK,
        DOUBLE_QUOTE_STRINGS,
    ),
    Language::new(
        "SQL",
        &["sql"],
        DASH_LINE,
        &[BlockComment::new("/*", "*/"), BlockComment::new("{-", "-}")],
        DOUBLED_QUOTE_STRINGS,
    ),
    Language::new(
        "Lua",
        &["lua"],
        DASH_LINE,
        &[
            BlockComment::new("--[[", "]]"),
            BlockComment::new("{-", "-}"),
        ],
        SCRIPT_STRINGS,
    ),
    Language::new(
        "Ada",
        &["adb", "ads", "ada"],
        DASH_LINE,
        CURLY_DASH_BLOCK,
        DOUBLE_QUOTE_STRINGS,
    ),
    Language::new(
        "VHDL",
        &["vhd", "vhdl"],
        DASH_LINE,
        NO_BLOCK,
        DOUBLE_QUOTE_STRINGS,
    ),
    // `(* *)` block comments.
    Language::new(
        "OCaml",
        &["ml", "mli"],
        NO_LINE,
        PAREN_STAR_BLOCK,
        DOUBLE_QUOTE_STRINGS,
    ),
    Language::new(
        "Standard ML",
        &["sml"],
        NO_LINE,
        PAREN_STAR_BLOCK,
        DOUBLE_QUOTE_STRINGS,
    ),
    Language::new(
        "F#",
        &["fs", "fsi", "fsx"],
        SLASH_LINE,
        PAREN_STAR_BLOCK,
        DOUBLE_QUOTE_STRINGS,
    ),
    Language::new(
        "Pascal",
        &["pas", "pp", "dpr"],
        SLASH_LINE,
        &[BlockComment::new("(*", "*)"), BlockComment::new("{", "}")],
        DOUBLED_QUOTE_STRINGS,
    ),
    // Mathematica shares `.m` with Objective-C and MATLAB, so its delimiter is
    // only honoured at the start of a line; that keeps a C pointer dereference
    // such as `(*ptr)` from opening a comment.
    Language::new(
        "Mathematica",
        &["wl", "wls", "nb", "m"],
        NO_LINE,
        &[BlockComment::at_line_start("(*", "*)")],
        DOUBLE_QUOTE_STRINGS,
    ),
    Language::new(
        "AppleScript",
        &["applescript", "scpt"],
        &["--", "#"],
        PAREN_STAR_BLOCK,
        DOUBLE_QUOTE_STRINGS,
    ),
    // `;` line comments.
    Language::new(
        "Lisp",
        &["lisp", "lsp", "cl", "asd"],
        SEMICOLON_LINE,
        HASH_PIPE_BLOCK,
        DOUBLE_QUOTE_STRINGS,
    )
    .with_escape_prefixes(&["#\\"]),
    Language::new(
        "Scheme",
        &["scm", "ss", "sld"],
        SEMICOLON_LINE,
        HASH_PIPE_BLOCK,
        DOUBLE_QUOTE_STRINGS,
    )
    .with_escape_prefixes(&["#\\"]),
    Language::new(
        "Racket",
        &["rkt"],
        SEMICOLON_LINE,
        HASH_PIPE_BLOCK,
        DOUBLE_QUOTE_STRINGS,
    )
    .with_escape_prefixes(&["#\\"]),
    Language::new(
        "Clojure",
        &["clj", "cljs", "cljc", "edn"],
        SEMICOLON_LINE,
        NO_BLOCK,
        DOUBLE_QUOTE_STRINGS,
    )
    .with_escape_prefixes(&["\\"]),
    Language::new(
        "Emacs Lisp",
        &["el"],
        SEMICOLON_LINE,
        NO_BLOCK,
        DOUBLE_QUOTE_STRINGS,
    )
    .with_escape_prefixes(&["?\\"]),
    Language::new(
        "Assembly",
        &["asm", "s", "nasm"],
        &[";", "#", "//"],
        C_BLOCK,
        DOUBLE_QUOTE_STRINGS,
    ),
    // Other line comment styles.
    Language::new(
        "Fortran",
        &["f", "f77", "f90", "f95", "f03", "f08", "for"],
        BANG_LINE,
        NO_BLOCK,
        DOUBLED_QUOTE_STRINGS,
    ),
    Language::new(
        "Visual Basic",
        &["vb", "vbs", "bas", "frm"],
        APOSTROPHE_LINE,
        NO_BLOCK,
        &[StringLiteral::verbatim("\"")],
    ),
    Language::new(
        "Batch",
        &["bat", "cmd"],
        &["::", "REM ", "rem "],
        NO_BLOCK,
        NO_STRINGS,
    ),
    Language::new("Vim script", &["vim"], &["\""], NO_BLOCK, NO_STRINGS)
        .with_filenames(&["vimrc", ".vimrc"]),
    // Markup: `<!-- -->` blocks.
    Language::new(
        "HTML",
        &["html", "htm", "xhtml"],
        NO_LINE,
        HTML_BLOCK,
        NO_STRINGS,
    ),
    Language::new(
        "XML",
        &["xml", "xsl", "xslt", "xsd", "svg", "plist"],
        NO_LINE,
        HTML_BLOCK,
        NO_STRINGS,
    ),
    Language::new(
        "Markdown",
        &["md", "markdown", "mdx"],
        NO_LINE,
        HTML_BLOCK,
        NO_STRINGS,
    ),
    Language::new(
        "Vue",
        &["vue"],
        SLASH_LINE,
        &[
            BlockComment::new("<!--", "-->"),
            BlockComment::new("/*", "*/"),
        ],
        JS_STRINGS,
    ),
    Language::new(
        "Svelte",
        &["svelte"],
        SLASH_LINE,
        &[
            BlockComment::new("<!--", "-->"),
            BlockComment::new("/*", "*/"),
        ],
        JS_STRINGS,
    ),
    Language::new(
        "Twig",
        &["twig"],
        NO_LINE,
        &[
            BlockComment::new("<!--", "-->"),
            BlockComment::new("{#", "#}"),
        ],
        NO_STRINGS,
    ),
];

/// The comment and string syntax to use when reading one file.
///
/// Built by merging every [`Language`] registered for a path so that files with
/// an ambiguous extension (`.m`, `.pl`, `.v`) are read with all of the comment
/// styles their languages use.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommentSyntax {
    /// Line comment prefixes, longest first.
    pub line_comments: Vec<&'static str>,
    /// Block comment delimiter pairs.
    pub block_comments: Vec<BlockComment>,
    /// String literal forms whose contents are not comments.
    pub strings: Vec<StringLiteral>,
    /// Prefixes that escape the character that follows them.
    pub escape_prefixes: Vec<&'static str>,
    /// Whether `/`-delimited regular expression literals appear in expressions.
    pub regex_literals: bool,
}

impl CommentSyntax {
    /// The syntax of a single language.
    pub fn for_language(language: &Language) -> Self {
        Self::merged(&[language])
    }

    /// The merged syntax of several languages.
    pub fn merged(languages: &[&Language]) -> Self {
        let mut syntax = Self::default();
        for language in languages {
            extend_unique(&mut syntax.line_comments, language.line_comments);
            extend_unique(&mut syntax.block_comments, language.block_comments);
            extend_unique(&mut syntax.strings, language.strings);
            extend_unique(&mut syntax.escape_prefixes, language.escape_prefixes);
            syntax.regex_literals |= language.regex_literals;
        }

        // Longest first so that `--[[` wins over `--` and `#|` over `#`. The
        // sorts are stable, so languages keep their registration order.
        syntax
            .line_comments
            .sort_by_key(|prefix| Reverse(prefix.len()));
        syntax
            .block_comments
            .sort_by_key(|block| Reverse(block.open.len()));
        syntax
            .strings
            .sort_by_key(|literal| Reverse(literal.delimiter.len()));
        syntax
            .escape_prefixes
            .sort_by_key(|prefix| Reverse(prefix.len()));
        syntax
    }

    /// The syntax for a path, or `None` when no language claims it.
    pub fn for_path(path: &Path) -> Option<Self> {
        Self::for_path_with_case(path, false)
    }

    /// The syntax for a path under the given extension case policy.
    pub fn for_path_with_case(path: &Path, case_insensitive: bool) -> Option<Self> {
        let languages = languages_for_path_with_case(path, case_insensitive);
        if languages.is_empty() {
            return None;
        }
        Some(Self::merged(&languages))
    }

    /// A permissive syntax used for files no language claims.
    ///
    /// It covers the comment styles that are unambiguous across languages, so
    /// that an explicitly named file of an unknown type still yields TODOs.
    pub fn generic() -> Self {
        Self {
            line_comments: vec!["//", "--", "#", ";", "%"],
            block_comments: vec![
                BlockComment::new("<!--", "-->"),
                BlockComment::new("/*", "*/"),
                BlockComment::new("{-", "-}"),
            ],
            strings: vec![StringLiteral::quoted("\"")],
            escape_prefixes: Vec::new(),
            regex_literals: false,
        }
    }
}

fn extend_unique<T: PartialEq + Copy>(target: &mut Vec<T>, extra: &[T]) {
    for item in extra {
        if !target.contains(item) {
            target.push(*item);
        }
    }
}

/// Every language registered for a file extension (without the leading dot).
pub fn languages_for_extension(extension: &str) -> Vec<&'static Language> {
    LANGUAGES
        .iter()
        .filter(|language| language.has_extension(extension))
        .collect()
}

/// Looks up a language by file extension (without the leading dot).
///
/// When several languages share an extension the first registration wins; use
/// [`languages_for_extension`] to see all of them.
pub fn language_for_extension(extension: &str) -> Option<&'static Language> {
    LANGUAGES
        .iter()
        .find(|language| language.has_extension(extension))
}

/// Looks up a language by whole file name, for extensionless files.
pub fn language_for_filename(filename: &str) -> Option<&'static Language> {
    LANGUAGES
        .iter()
        .find(|language| language.has_filename(filename))
}

/// Every language registered for a path, by file name and then by extension.
pub fn languages_for_path(path: &Path) -> Vec<&'static Language> {
    languages_for_path_with_case(path, false)
}

/// Every language registered for a path under the given case policy.
///
/// With `case_insensitive` set, `main.RS` is read as Rust and `makefile` as a
/// Makefile; otherwise only the registered spelling is recognized, which is
/// what `scan.match_case_insensitive: false` asks for. A file name or extension
/// that is not valid UTF-8 selects no language, so such a file is skipped
/// instead of guessed at.
pub fn languages_for_path_with_case(path: &Path, case_insensitive: bool) -> Vec<&'static Language> {
    if let Some(filename) = path.file_name().and_then(|name| name.to_str()) {
        let by_name: Vec<&'static Language> = LANGUAGES
            .iter()
            .filter(|language| language.matches_filename(filename, case_insensitive))
            .collect();
        if !by_name.is_empty() {
            return by_name;
        }
    }

    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| {
            LANGUAGES
                .iter()
                .filter(|language| language.matches_extension(extension, case_insensitive))
                .collect()
        })
        .unwrap_or_default()
}

/// Looks up the language of a path by file name, then by extension.
pub fn language_for_path(path: &Path) -> Option<&'static Language> {
    languages_for_path(path).first().copied()
}

/// Whether `path` is written in a language `tudu` can scan.
pub fn is_supported_path(path: &Path) -> bool {
    !languages_for_path(path).is_empty()
}

/// Whether `path` is scannable under the given case policy.
pub fn is_supported_path_with_case(path: &Path, case_insensitive: bool) -> bool {
    !languages_for_path_with_case(path, case_insensitive).is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_extensions_to_languages() {
        assert_eq!(language_for_extension("rs").unwrap().name, "Rust");
        assert_eq!(language_for_extension("py").unwrap().name, "Python");
        assert_eq!(language_for_extension("h").unwrap().name, "C");
        assert_eq!(language_for_extension("yml").unwrap().name, "YAML");
        assert!(language_for_extension("unknownext").is_none());
    }

    /// VAL-SCAN-007, VAL-SCAN-008, VAL-SCAN-009, VAL-SCAN-010, VAL-SCAN-011,
    /// VAL-SCAN-012, VAL-SCAN-013, VAL-SCAN-014, VAL-SCAN-015, VAL-SCAN-016
    #[test]
    fn registers_more_than_fifty_languages() {
        assert!(
            LANGUAGES.len() >= 50,
            "expected 50+ languages, found {}",
            LANGUAGES.len()
        );
    }

    #[test]
    fn every_language_has_a_way_to_start_a_comment() {
        for language in LANGUAGES {
            assert!(
                !language.line_comments.is_empty() || !language.block_comments.is_empty(),
                "{} has no comment syntax",
                language.name
            );
            assert!(
                !language.extensions.is_empty() || !language.filenames.is_empty(),
                "{} cannot be selected",
                language.name
            );
        }
    }

    /// VAL-SCAN-007
    #[test]
    fn slash_comment_languages_are_registered() {
        for extension in [
            "rs", "c", "cpp", "cs", "java", "js", "ts", "go", "swift", "kt", "scala", "d", "dart",
            "m", "mm", "zig", "odin", "v", "sol", "proto", "graphql",
        ] {
            let syntax = CommentSyntax::merged(&languages_for_extension(extension));
            assert!(
                syntax.line_comments.contains(&"//"),
                "{extension} is missing // line comments"
            );
            assert!(
                syntax
                    .block_comments
                    .iter()
                    .any(|block| block.open == "/*" && block.close == "*/"),
                "{extension} is missing /* */ block comments"
            );
        }
    }

    /// VAL-SCAN-008
    #[test]
    fn hash_comment_languages_are_registered() {
        for extension in [
            "py",
            "rb",
            "sh",
            "bash",
            "zsh",
            "yaml",
            "toml",
            "pl",
            "r",
            "mk",
            "dockerfile",
            "tf",
            "nim",
            "cr",
        ] {
            let syntax = CommentSyntax::merged(&languages_for_extension(extension));
            assert!(
                syntax.line_comments.contains(&"#"),
                "{extension} is missing # line comments"
            );
        }

        for filename in ["Makefile", "Dockerfile"] {
            let language = language_for_filename(filename).expect(filename);
            assert!(language.line_comments.contains(&"#"), "{filename}");
        }
    }

    /// VAL-SCAN-009
    #[test]
    fn dash_comment_languages_are_registered() {
        for extension in ["hs", "sql", "lua", "adb"] {
            let syntax = CommentSyntax::merged(&languages_for_extension(extension));
            assert!(
                syntax.line_comments.contains(&"--"),
                "{extension} is missing -- line comments"
            );
            assert!(
                !syntax.block_comments.is_empty(),
                "{extension} is missing block comments"
            );
        }
    }

    /// VAL-SCAN-010
    #[test]
    fn parenthesized_block_comment_languages_are_registered() {
        for extension in ["ml", "pas", "wl", "applescript"] {
            let syntax = CommentSyntax::merged(&languages_for_extension(extension));
            assert!(
                syntax
                    .block_comments
                    .iter()
                    .any(|block| block.open == "(*" && block.close == "*)"),
                "{extension} is missing (* *) block comments"
            );
        }
    }

    /// VAL-SCAN-011
    #[test]
    fn semicolon_comment_languages_are_registered() {
        for extension in ["lisp", "scm", "clj", "el", "asm"] {
            let syntax = CommentSyntax::merged(&languages_for_extension(extension));
            assert!(
                syntax.line_comments.contains(&";"),
                "{extension} is missing ; line comments"
            );
        }
    }

    /// VAL-SCAN-012
    #[test]
    fn percent_comment_languages_are_registered() {
        for extension in ["erl", "tex", "pl", "m"] {
            let syntax = CommentSyntax::merged(&languages_for_extension(extension));
            assert!(
                syntax.line_comments.contains(&"%"),
                "{extension} is missing % line comments"
            );
        }
    }

    /// VAL-SCAN-013
    #[test]
    fn markup_languages_are_registered() {
        for extension in ["html", "xml", "md", "twig", "vue", "svelte"] {
            let syntax = CommentSyntax::merged(&languages_for_extension(extension));
            assert!(
                syntax
                    .block_comments
                    .iter()
                    .any(|block| block.open == "<!--" && block.close == "-->"),
                "{extension} is missing <!-- --> block comments"
            );
        }
    }

    /// VAL-SCAN-014
    #[test]
    fn docstring_block_comments_are_registered() {
        let python = language_for_extension("py").unwrap();
        assert!(python.block_comments.iter().any(|block| {
            block.open == "\"\"\""
                && block.close == "\"\"\""
                && block.placement == Placement::LineStart
        }));
    }

    /// VAL-SCAN-015
    #[test]
    fn apostrophe_comment_languages_are_registered() {
        for extension in ["vb", "vbs", "bas"] {
            let language = language_for_extension(extension).expect(extension);
            assert_eq!(language.line_comments, ["'"]);
            assert!(
                !language
                    .strings
                    .iter()
                    .any(|string| string.delimiter == "'"),
                "an apostrophe cannot be both a comment and a string in {extension}"
            );
        }
    }

    /// VAL-SCAN-016
    #[test]
    fn equals_delimited_block_comments_are_registered() {
        let ruby = language_for_extension("rb").unwrap();
        assert!(ruby.block_comments.iter().any(|block| {
            block.open == "=begin"
                && block.close == "=end"
                && block.placement == Placement::ColumnZero
        }));

        let perl = language_for_extension("pl").unwrap();
        assert!(perl.block_comments.iter().any(|block| {
            block.open == "=pod"
                && block.close == "=cut"
                && block.placement == Placement::ColumnZero
        }));
    }

    #[test]
    fn ambiguous_extensions_merge_every_registered_language() {
        let syntax = CommentSyntax::for_path(Path::new("model.m")).expect("supported");
        assert!(syntax.line_comments.contains(&"//"), "Objective-C");
        assert!(syntax.line_comments.contains(&"%"), "MATLAB");
        assert!(
            syntax.block_comments.iter().any(|block| block.open == "(*"),
            "Mathematica"
        );

        let syntax = CommentSyntax::for_path(Path::new("solve.pl")).expect("supported");
        assert!(syntax.line_comments.contains(&"#"), "Perl");
        assert!(syntax.line_comments.contains(&"%"), "Prolog");
    }

    #[test]
    fn line_comment_prefixes_are_ordered_longest_first() {
        let syntax = CommentSyntax::for_path(Path::new("build.bat")).expect("supported");
        let lengths: Vec<usize> = syntax
            .line_comments
            .iter()
            .map(|prefix| prefix.len())
            .collect();
        let mut sorted = lengths.clone();
        sorted.sort_by(|left, right| right.cmp(left));
        assert_eq!(lengths, sorted);
    }

    #[test]
    fn recognizes_supported_paths() {
        assert!(is_supported_path(Path::new("src/main.rs")));
        assert!(is_supported_path(Path::new("scripts/setup.sh")));
        assert!(is_supported_path(Path::new("build/Makefile")));
        assert!(is_supported_path(Path::new("docker/Dockerfile")));
        assert!(!is_supported_path(Path::new("LICENSE")));
        assert!(!is_supported_path(Path::new("image.png")));
    }

    #[test]
    fn extensionless_names_win_over_extensions() {
        assert_eq!(
            language_for_path(Path::new("project/Makefile"))
                .unwrap()
                .name,
            "Makefile"
        );
        assert_eq!(
            language_for_path(Path::new("project/Rakefile"))
                .unwrap()
                .name,
            "Ruby"
        );
    }

    #[test]
    fn placement_rules_describe_where_delimiters_are_allowed() {
        let anywhere = BlockComment::new("/*", "*/");
        assert!(anywhere.opens_at("let x = 1; /* c */", 11));

        let line_start = BlockComment::at_line_start("\"\"\"", "\"\"\"");
        assert!(line_start.opens_at("    \"\"\"doc\"\"\"", 4));
        assert!(!line_start.opens_at("x = \"\"\"doc\"\"\"", 4));

        let column_zero = BlockComment::at_column_zero("=begin", "=end");
        assert!(column_zero.opens_at("=begin", 0));
        assert!(!column_zero.opens_at("  =begin", 2));
        assert!(!column_zero.closes_at("  =end", 2));
    }
}
