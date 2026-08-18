//! Language registry: file extensions mapped to comment syntax.

use std::path::Path;

/// Comment syntax for one language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Language {
    /// Human-readable language name.
    pub name: &'static str,
    /// Extensions (without the leading dot) that select this language.
    pub extensions: &'static [&'static str],
    /// Prefixes that start a comment running to the end of the line.
    pub line_comments: &'static [&'static str],
    /// Delimiter pairs that open and close a block comment.
    pub block_comments: &'static [(&'static str, &'static str)],
}

const C_LINE: &[&str] = &["//"];
const HASH_LINE: &[&str] = &["#"];
const C_BLOCK: &[(&str, &str)] = &[("/*", "*/")];
const HTML_BLOCK: &[(&str, &str)] = &[("<!--", "-->")];
const NO_LINE: &[&str] = &[];
const NO_BLOCK: &[(&str, &str)] = &[];

/// Every language `tudu` knows how to read comments from.
pub static LANGUAGES: &[Language] = &[
    Language {
        name: "Rust",
        extensions: &["rs"],
        line_comments: C_LINE,
        block_comments: C_BLOCK,
    },
    Language {
        name: "Python",
        extensions: &["py"],
        line_comments: HASH_LINE,
        block_comments: &[("\"\"\"", "\"\"\""), ("'''", "'''")],
    },
    Language {
        name: "JavaScript",
        extensions: &["js"],
        line_comments: C_LINE,
        block_comments: C_BLOCK,
    },
    Language {
        name: "TypeScript",
        extensions: &["ts"],
        line_comments: C_LINE,
        block_comments: C_BLOCK,
    },
    Language {
        name: "Java",
        extensions: &["java"],
        line_comments: C_LINE,
        block_comments: C_BLOCK,
    },
    Language {
        name: "C",
        extensions: &["c", "h"],
        line_comments: C_LINE,
        block_comments: C_BLOCK,
    },
    Language {
        name: "C++",
        extensions: &["cpp"],
        line_comments: C_LINE,
        block_comments: C_BLOCK,
    },
    Language {
        name: "C#",
        extensions: &["cs"],
        line_comments: C_LINE,
        block_comments: C_BLOCK,
    },
    Language {
        name: "Go",
        extensions: &["go"],
        line_comments: C_LINE,
        block_comments: C_BLOCK,
    },
    Language {
        name: "Ruby",
        extensions: &["rb"],
        line_comments: HASH_LINE,
        block_comments: &[("=begin", "=end")],
    },
    Language {
        name: "PHP",
        extensions: &["php"],
        line_comments: &["//", "#"],
        block_comments: C_BLOCK,
    },
    Language {
        name: "Swift",
        extensions: &["swift"],
        line_comments: C_LINE,
        block_comments: C_BLOCK,
    },
    Language {
        name: "Kotlin",
        extensions: &["kt"],
        line_comments: C_LINE,
        block_comments: C_BLOCK,
    },
    Language {
        name: "Scala",
        extensions: &["scala"],
        line_comments: C_LINE,
        block_comments: C_BLOCK,
    },
    Language {
        name: "Shell",
        extensions: &["sh", "bash", "zsh"],
        line_comments: HASH_LINE,
        block_comments: NO_BLOCK,
    },
    Language {
        name: "YAML",
        extensions: &["yaml", "yml"],
        line_comments: HASH_LINE,
        block_comments: NO_BLOCK,
    },
    Language {
        name: "TOML",
        extensions: &["toml"],
        line_comments: HASH_LINE,
        block_comments: NO_BLOCK,
    },
    Language {
        name: "Markdown",
        extensions: &["md"],
        line_comments: NO_LINE,
        block_comments: HTML_BLOCK,
    },
    Language {
        name: "HTML",
        extensions: &["html"],
        line_comments: NO_LINE,
        block_comments: HTML_BLOCK,
    },
    Language {
        name: "CSS",
        extensions: &["css"],
        line_comments: NO_LINE,
        block_comments: C_BLOCK,
    },
    Language {
        name: "SCSS",
        extensions: &["scss"],
        line_comments: C_LINE,
        block_comments: C_BLOCK,
    },
    Language {
        name: "Less",
        extensions: &["less"],
        line_comments: C_LINE,
        block_comments: C_BLOCK,
    },
];

/// Looks up a language by file extension (without the leading dot).
pub fn language_for_extension(extension: &str) -> Option<&'static Language> {
    LANGUAGES
        .iter()
        .find(|language| language.extensions.contains(&extension))
}

/// Looks up the language of a path by its extension.
pub fn language_for_path(path: &Path) -> Option<&'static Language> {
    path.extension()
        .and_then(|extension| extension.to_str())
        .and_then(language_for_extension)
}

/// Whether `path` is written in a language `tudu` can scan.
pub fn is_supported_path(path: &Path) -> bool {
    language_for_path(path).is_some()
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

    #[test]
    fn exposes_comment_syntax_per_language() {
        let rust = language_for_extension("rs").unwrap();
        assert_eq!(rust.line_comments, ["//"]);
        assert_eq!(rust.block_comments, [("/*", "*/")]);

        let python = language_for_extension("py").unwrap();
        assert_eq!(python.line_comments, ["#"]);
        assert!(python.block_comments.contains(&("\"\"\"", "\"\"\"")));

        let html = language_for_extension("html").unwrap();
        assert!(html.line_comments.is_empty());
        assert_eq!(html.block_comments, [("<!--", "-->")]);
    }

    #[test]
    fn recognizes_supported_paths() {
        assert!(is_supported_path(Path::new("src/main.rs")));
        assert!(is_supported_path(Path::new("scripts/setup.sh")));
        assert!(!is_supported_path(Path::new("LICENSE")));
        assert!(!is_supported_path(Path::new("image.png")));
    }

    #[test]
    fn extensions_are_registered_at_most_once() {
        let mut seen = Vec::new();
        for language in LANGUAGES {
            for extension in language.extensions {
                assert!(
                    !seen.contains(extension),
                    "extension '{extension}' is registered twice"
                );
                seen.push(extension);
            }
        }
    }
}
