//! AST-accurate (`tree-sitter-highlight`) + zero-unsafe streaming syntax
//! highlighter for fenced code blocks.
//!
//! Uses `tree-sitter-highlight` reusing the 6 grammars already compiled in
//! `builder-tools` (`rust`, `python`, `javascript`/`jsx`, `typescript`/`tsx`,
//! `go`, `java`) with a bounded LRU block cache, and falls back cleanly to the
//! fast line-oriented highlighter for TOML, YAML, JSON, SQL, CSS, HTML, Shell,
//! Diff, and C/C++ languages.

use crate::terminal::ui::theme::{Color, Theme};
use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock};
use tree_sitter_highlight::{HighlightConfiguration, HighlightEvent, Highlighter};

/// One syntax-highlighted token for direct Ratatui `Span` rendering without
/// ANSI round-tripping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StyledToken {
    pub text: String,
    pub color: Option<Color>,
    pub italic: bool,
}

/// Recognized Tree-sitter highlight capture names, ordered to match
/// [`capture_token_kind`].
const HIGHLIGHT_NAMES: [&str; 22] = [
    "attribute",
    "comment",
    "constant",
    "constant.builtin",
    "boolean",
    "constructor",
    "type",
    "type.builtin",
    "escape",
    "string",
    "string.special",
    "function",
    "function.builtin",
    "function.method",
    "function.macro",
    "keyword",
    "number",
    "float",
    "property",
    "property.builtin",
    "tag",
    "variable.builtin",
];

fn capture_token_kind(index: usize) -> TokenKind {
    match index {
        0 => TokenKind::Attribute,
        1 => TokenKind::Comment,
        2..=4 | 21 => TokenKind::Constant,
        5..=7 => TokenKind::Type,
        8..=10 => TokenKind::String,
        11..=14 => TokenKind::Function,
        15 => TokenKind::Keyword,
        16 | 17 => TokenKind::Number,
        18 | 19 => TokenKind::Key,
        20 => TokenKind::Tag,
        _ => TokenKind::Plain,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum AstLanguage {
    Rust,
    Python,
    JavaScript,
    TypeScript,
    Tsx,
    Go,
    Java,
}

impl AstLanguage {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "rust" | "rs" => Some(Self::Rust),
            "py" | "python" | "python3" | "pyi" => Some(Self::Python),
            "js" | "jsx" | "javascript" | "mjs" | "cjs" => Some(Self::JavaScript),
            "ts" | "typescript" => Some(Self::TypeScript),
            "tsx" => Some(Self::Tsx),
            "go" | "golang" => Some(Self::Go),
            "java" => Some(Self::Java),
            _ => None,
        }
    }

    fn config(self) -> Option<&'static HighlightConfiguration> {
        match self {
            Self::Rust => {
                static CFG: OnceLock<Option<HighlightConfiguration>> = OnceLock::new();
                CFG.get_or_init(|| {
                    build_config(
                        tree_sitter_rust::LANGUAGE.into(),
                        "rust",
                        tree_sitter_rust::HIGHLIGHTS_QUERY,
                        tree_sitter_rust::INJECTIONS_QUERY,
                        "",
                    )
                })
                .as_ref()
            }
            Self::Python => {
                static CFG: OnceLock<Option<HighlightConfiguration>> = OnceLock::new();
                CFG.get_or_init(|| {
                    build_config(
                        tree_sitter_python::LANGUAGE.into(),
                        "python",
                        tree_sitter_python::HIGHLIGHTS_QUERY,
                        "",
                        "",
                    )
                })
                .as_ref()
            }
            Self::JavaScript => {
                static CFG: OnceLock<Option<HighlightConfiguration>> = OnceLock::new();
                CFG.get_or_init(|| {
                    let combined = format!(
                        "{}\n{}",
                        tree_sitter_javascript::HIGHLIGHT_QUERY,
                        tree_sitter_javascript::JSX_HIGHLIGHT_QUERY
                    );
                    build_config(
                        tree_sitter_javascript::LANGUAGE.into(),
                        "javascript",
                        &combined,
                        tree_sitter_javascript::INJECTIONS_QUERY,
                        tree_sitter_javascript::LOCALS_QUERY,
                    )
                    .or_else(|| {
                        build_config(
                            tree_sitter_javascript::LANGUAGE.into(),
                            "javascript",
                            tree_sitter_javascript::HIGHLIGHT_QUERY,
                            "",
                            "",
                        )
                    })
                })
                .as_ref()
            }
            Self::TypeScript => {
                static CFG: OnceLock<Option<HighlightConfiguration>> = OnceLock::new();
                CFG.get_or_init(|| {
                    let combined = format!(
                        "{}\n{}",
                        tree_sitter_javascript::HIGHLIGHT_QUERY,
                        tree_sitter_typescript::HIGHLIGHTS_QUERY
                    );
                    build_config(
                        tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
                        "typescript",
                        &combined,
                        "",
                        tree_sitter_typescript::LOCALS_QUERY,
                    )
                    .or_else(|| {
                        build_config(
                            tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
                            "typescript",
                            tree_sitter_typescript::HIGHLIGHTS_QUERY,
                            "",
                            "",
                        )
                    })
                })
                .as_ref()
            }
            Self::Tsx => {
                static CFG: OnceLock<Option<HighlightConfiguration>> = OnceLock::new();
                CFG.get_or_init(|| {
                    let combined = format!(
                        "{}\n{}\n{}",
                        tree_sitter_javascript::HIGHLIGHT_QUERY,
                        tree_sitter_javascript::JSX_HIGHLIGHT_QUERY,
                        tree_sitter_typescript::HIGHLIGHTS_QUERY
                    );
                    build_config(
                        tree_sitter_typescript::LANGUAGE_TSX.into(),
                        "tsx",
                        &combined,
                        "",
                        tree_sitter_typescript::LOCALS_QUERY,
                    )
                    .or_else(|| {
                        build_config(
                            tree_sitter_typescript::LANGUAGE_TSX.into(),
                            "tsx",
                            tree_sitter_typescript::HIGHLIGHTS_QUERY,
                            "",
                            "",
                        )
                    })
                })
                .as_ref()
            }
            Self::Go => {
                static CFG: OnceLock<Option<HighlightConfiguration>> = OnceLock::new();
                CFG.get_or_init(|| {
                    build_config(
                        tree_sitter_go::LANGUAGE.into(),
                        "go",
                        tree_sitter_go::HIGHLIGHTS_QUERY,
                        "",
                        "",
                    )
                })
                .as_ref()
            }
            Self::Java => {
                static CFG: OnceLock<Option<HighlightConfiguration>> = OnceLock::new();
                CFG.get_or_init(|| {
                    build_config(
                        tree_sitter_java::LANGUAGE.into(),
                        "java",
                        tree_sitter_java::HIGHLIGHTS_QUERY,
                        "",
                        "",
                    )
                })
                .as_ref()
            }
        }
    }
}

fn build_config(
    language: tree_sitter::Language,
    name: &str,
    highlights: &str,
    injections: &str,
    locals: &str,
) -> Option<HighlightConfiguration> {
    let mut cfg =
        HighlightConfiguration::new(language, name, highlights, injections, locals).ok()?;
    cfg.configure(&HIGHLIGHT_NAMES);
    Some(cfg)
}

type CachedTokenLines = Arc<Vec<Vec<(TokenKind, String)>>>;

const MAX_CACHED_CODE_BLOCKS: usize = 256;

#[derive(Default)]
struct AstBlockCache {
    map: HashMap<(AstLanguage, u64), (u64, CachedTokenLines)>,
    clock: u64,
}

impl AstBlockCache {
    fn get_or_highlight(&mut self, lang: AstLanguage, code: &str) -> Option<CachedTokenLines> {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        code.hash(&mut hasher);
        code.len().hash(&mut hasher);
        let key = (lang, hasher.finish());

        self.clock = self.clock.wrapping_add(1);
        let stamp = self.clock;
        if let Some((last_used, lines)) = self.map.get_mut(&key) {
            *last_used = stamp;
            return Some(Arc::clone(lines));
        }

        let highlighted = Arc::new(highlight_ast_tokens(lang, code)?);
        if self.map.len() >= MAX_CACHED_CODE_BLOCKS
            && let Some(oldest_key) = self
                .map
                .iter()
                .min_by_key(|(_, (used, _))| *used)
                .map(|(k, _)| *k)
        {
            self.map.remove(&oldest_key);
        }
        self.map.insert(key, (stamp, Arc::clone(&highlighted)));
        Some(highlighted)
    }
}

static AST_CACHE: OnceLock<Mutex<AstBlockCache>> = OnceLock::new();

thread_local! {
    static TS_HIGHLIGHTER: RefCell<Highlighter> = RefCell::new(Highlighter::new());
}

fn highlight_ast_tokens(lang: AstLanguage, code: &str) -> Option<Vec<Vec<(TokenKind, String)>>> {
    let config = lang.config()?;
    let bytes = code.as_bytes();
    TS_HIGHLIGHTER.with(|cell| {
        let mut hl = cell.borrow_mut();
        let events = hl.highlight(config, bytes, None, |_| None).ok()?;
        let mut lines: Vec<Vec<(TokenKind, String)>> = vec![Vec::new()];
        let mut stack: Vec<TokenKind> = Vec::new();
        for event in events {
            match event.ok()? {
                HighlightEvent::HighlightStart(h) => {
                    stack.push(capture_token_kind(h.0));
                }
                HighlightEvent::HighlightEnd => {
                    stack.pop();
                }
                HighlightEvent::Source { start, end } => {
                    let slice = code.get(start..end)?;
                    let kind = stack.last().copied().unwrap_or(TokenKind::Plain);
                    for (idx, part) in slice.split('\n').enumerate() {
                        if idx > 0 {
                            lines.push(Vec::new());
                        }
                        if !part.is_empty() {
                            let cur = lines.last_mut().expect("at least one line");
                            if let Some((prev_kind, prev_text)) = cur.last_mut()
                                && *prev_kind == kind
                            {
                                prev_text.push_str(part);
                            } else {
                                cur.push((kind, part.to_owned()));
                            }
                        }
                    }
                }
            }
        }
        Some(lines)
    })
}

/// Highlight an entire code block directly into structured per-line tokens
/// (`Vec<Vec<StyledToken>>`) with zero ANSI serialization overhead.
///
/// Uses `tree-sitter-highlight` (cached per code block) for Rust, Python,
/// JS/JSX, TS/TSX, Go, and Java, falling back cleanly to the fast built-in
/// highlighter for TOML, YAML, JSON, SQL, CSS, HTML, Shell, Diff, and C/C++.
pub fn highlight_block_spans(
    lang: &str,
    code: &str,
    theme: Theme,
    styled: bool,
) -> Vec<Vec<StyledToken>> {
    if code.is_empty() {
        return Vec::new();
    }
    if !styled {
        return code
            .split('\n')
            .map(|line| {
                vec![StyledToken {
                    text: line.to_owned(),
                    color: None,
                    italic: false,
                }]
            })
            .collect();
    }
    if let Some(ast_lang) = AstLanguage::parse(lang) {
        let cached = AST_CACHE
            .get_or_init(|| Mutex::new(AstBlockCache::default()))
            .lock()
            .ok()
            .and_then(|mut cache| cache.get_or_highlight(ast_lang, code));
        if let Some(token_lines) = cached {
            return token_lines
                .iter()
                .map(|tokens| {
                    tokens
                        .iter()
                        .map(|(kind, text)| kind.to_styled_token(text, theme))
                        .collect()
                })
                .collect();
        }
    }

    // Fast built-in fallback highlighter for TOML/YAML/JSON/SQL/CSS/HTML/Shell/Diff/etc.
    let mut state = HighlightState::default();
    let parsed_lang = Language::parse(lang);
    code.split('\n')
        .map(|line| match parsed_lang {
            None => {
                let body = line.trim_start();
                if body.is_empty() {
                    vec![StyledToken {
                        text: line.to_owned(),
                        color: None,
                        italic: false,
                    }]
                } else {
                    let lead = &line[..line.len() - body.len()];
                    let mut row = Vec::with_capacity(2);
                    if !lead.is_empty() {
                        row.push(StyledToken {
                            text: lead.to_owned(),
                            color: None,
                            italic: false,
                        });
                    }
                    row.push(StyledToken {
                        text: body.to_owned(),
                        color: Some(theme.palette.code),
                        italic: false,
                    });
                    row
                }
            }
            Some(language) => tokenize_for_language(language, line, &mut state)
                .into_iter()
                .map(|(kind, slice)| kind.to_styled_token(slice, theme))
                .collect(),
        })
        .collect()
}

/// Cross-line tokenizer state for a single fenced code block.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct HighlightState {
    pub in_block_comment: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Language {
    Rust,
    JsTs,
    Python,
    Go,
    Shell,
    Json,
    Toml,
    Yaml,
    Sql,
    Diff,
    Html,
    Css,
    CFamily,
}

impl Language {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "rust" | "rs" => Some(Self::Rust),
            "ts" | "tsx" | "typescript" | "js" | "jsx" | "javascript" | "mjs" | "cjs" => {
                Some(Self::JsTs)
            }
            "py" | "python" | "python3" | "pyi" => Some(Self::Python),
            "go" | "golang" => Some(Self::Go),
            "sh" | "bash" | "zsh" | "shell" | "fish" | "console" => Some(Self::Shell),
            "json" | "jsonc" | "jsonl" => Some(Self::Json),
            "toml" => Some(Self::Toml),
            "yaml" | "yml" => Some(Self::Yaml),
            "sql" | "sqlite" | "postgres" | "postgresql" | "mysql" => Some(Self::Sql),
            "diff" | "patch" => Some(Self::Diff),
            "html" | "htm" | "xml" | "svg" => Some(Self::Html),
            "css" | "scss" | "less" => Some(Self::Css),
            "c" | "cpp" | "c++" | "cc" | "cxx" | "h" | "hpp" | "java" | "cs" | "csharp"
            | "kotlin" | "kt" | "swift" => Some(Self::CFamily),
            _ => None,
        }
    }

    fn line_comment(self) -> Option<&'static str> {
        match self {
            Self::Rust | Self::JsTs | Self::Go | Self::CFamily | Self::Json => Some("//"),
            Self::Python | Self::Shell | Self::Toml | Self::Yaml => Some("#"),
            Self::Sql => Some("--"),
            Self::Diff | Self::Html | Self::Css => None,
        }
    }

    fn supports_c_block_comment(self) -> bool {
        matches!(
            self,
            Self::Rust | Self::JsTs | Self::Go | Self::Css | Self::CFamily | Self::Sql
        )
    }

    fn keywords(self) -> &'static [&'static str] {
        match self {
            Self::Rust => &[
                "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else",
                "enum", "extern", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod",
                "move", "mut", "pub", "ref", "return", "self", "Self", "static", "struct", "super",
                "trait", "type", "unsafe", "use", "where", "while",
            ],
            Self::JsTs => &[
                "as",
                "async",
                "await",
                "break",
                "case",
                "catch",
                "class",
                "const",
                "continue",
                "default",
                "delete",
                "do",
                "else",
                "enum",
                "export",
                "extends",
                "finally",
                "for",
                "from",
                "function",
                "if",
                "implements",
                "import",
                "in",
                "instanceof",
                "interface",
                "let",
                "new",
                "of",
                "private",
                "protected",
                "public",
                "readonly",
                "return",
                "static",
                "switch",
                "this",
                "throw",
                "try",
                "type",
                "typeof",
                "var",
                "void",
                "while",
                "yield",
            ],
            Self::Python => &[
                "and", "as", "assert", "async", "await", "break", "class", "continue", "def",
                "del", "elif", "else", "except", "finally", "for", "from", "global", "if",
                "import", "in", "is", "lambda", "match", "nonlocal", "not", "or", "pass", "raise",
                "return", "try", "while", "with", "yield",
            ],
            Self::Go => &[
                "break",
                "case",
                "chan",
                "const",
                "continue",
                "default",
                "defer",
                "else",
                "fallthrough",
                "for",
                "func",
                "go",
                "goto",
                "if",
                "import",
                "interface",
                "map",
                "package",
                "range",
                "return",
                "select",
                "struct",
                "switch",
                "type",
                "var",
            ],
            Self::Shell => &[
                "case", "do", "done", "elif", "else", "esac", "export", "fi", "for", "function",
                "if", "in", "local", "readonly", "return", "select", "set", "then", "until",
                "while",
            ],
            Self::Sql => &[
                "select",
                "from",
                "where",
                "insert",
                "into",
                "values",
                "update",
                "set",
                "delete",
                "create",
                "table",
                "index",
                "alter",
                "drop",
                "join",
                "left",
                "right",
                "inner",
                "outer",
                "on",
                "as",
                "and",
                "or",
                "not",
                "in",
                "is",
                "null",
                "order",
                "by",
                "group",
                "having",
                "limit",
                "offset",
                "union",
                "distinct",
                "case",
                "when",
                "then",
                "else",
                "end",
                "primary",
                "key",
                "foreign",
                "references",
                "with",
                "returning",
            ],
            Self::CFamily => &[
                "auto",
                "break",
                "case",
                "catch",
                "class",
                "const",
                "constexpr",
                "continue",
                "default",
                "delete",
                "do",
                "else",
                "enum",
                "extern",
                "final",
                "for",
                "if",
                "import",
                "inline",
                "interface",
                "namespace",
                "new",
                "override",
                "package",
                "private",
                "protected",
                "public",
                "return",
                "sizeof",
                "static",
                "struct",
                "switch",
                "template",
                "this",
                "throw",
                "try",
                "typedef",
                "typename",
                "union",
                "using",
                "virtual",
                "void",
                "volatile",
                "while",
            ],
            Self::Json | Self::Toml | Self::Yaml | Self::Diff | Self::Html | Self::Css => &[],
        }
    }

    fn constants(self) -> &'static [&'static str] {
        match self {
            Self::Rust => &["true", "false", "Some", "None", "Ok", "Err"],
            Self::JsTs => &["true", "false", "null", "undefined", "NaN", "Infinity"],
            Self::Python => &["True", "False", "None", "self", "cls"],
            Self::Go => &["true", "false", "nil", "iota"],
            Self::Json | Self::Toml => &["true", "false", "null"],
            Self::Yaml => &["true", "false", "null", "yes", "no", "~"],
            Self::Sql => &["true", "false", "null"],
            Self::CFamily => &["true", "false", "nullptr", "NULL", "null"],
            Self::Shell | Self::Diff | Self::Html | Self::Css => &[],
        }
    }

    fn builtin_types(self) -> &'static [&'static str] {
        match self {
            Self::Rust => &[
                "bool", "char", "str", "u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16",
                "i32", "i64", "i128", "isize", "f32", "f64", "String", "Vec", "Option", "Result",
                "Box", "Arc", "Rc", "HashMap", "BTreeMap", "HashSet", "BTreeSet", "Path",
                "PathBuf",
            ],
            Self::JsTs => &[
                "string", "number", "boolean", "unknown", "never", "any", "object", "symbol",
                "bigint", "Promise", "Record", "Array", "Map", "Set",
            ],
            Self::Python => &[
                "int", "float", "str", "bool", "bytes", "list", "dict", "set", "tuple", "object",
                "Any", "Optional", "Union",
            ],
            Self::Go => &[
                "bool",
                "byte",
                "complex64",
                "complex128",
                "error",
                "float32",
                "float64",
                "int",
                "int8",
                "int16",
                "int32",
                "int64",
                "rune",
                "string",
                "uint",
                "uint8",
                "uint16",
                "uint32",
                "uint64",
                "uintptr",
                "any",
            ],
            Self::CFamily => &[
                "bool", "char", "short", "int", "long", "float", "double", "size_t", "uint8_t",
                "uint16_t", "uint32_t", "uint64_t", "int32_t", "int64_t", "String", "string",
                "vector",
            ],
            _ => &[],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenKind {
    Plain,
    Keyword,
    Type,
    String,
    Number,
    Comment,
    Function,
    Attribute,
    Constant,
    Key,
    Tag,
    DiffAdd,
    DiffDel,
    DiffHunk,
}

impl TokenKind {
    fn to_styled_token(self, text: &str, theme: Theme) -> StyledToken {
        let p = theme.palette;
        let (color, italic) = match self {
            Self::Plain => (None, false),
            Self::Keyword => (Some(p.syn_keyword), false),
            Self::Type => (Some(p.syn_type), false),
            Self::String => (Some(p.syn_string), false),
            Self::Number => (Some(p.syn_number), false),
            Self::Comment => (Some(p.syn_comment), true),
            Self::Function => (Some(p.syn_function), false),
            Self::Attribute => (Some(p.syn_attribute), false),
            Self::Constant => (Some(p.syn_constant), false),
            Self::Key => (Some(p.syn_key), false),
            Self::Tag => (Some(p.syn_tag), false),
            Self::DiffAdd => (Some(p.diff_add_fg), false),
            Self::DiffDel => (Some(p.diff_del_fg), false),
            Self::DiffHunk => (Some(p.diff_hunk), false),
        };
        StyledToken {
            text: text.to_owned(),
            color,
            italic,
        }
    }

    fn paint(self, text: &str, theme: Theme) -> String {
        if text.is_empty() {
            return String::new();
        }
        let p = theme.palette;
        match self {
            Self::Plain => text.to_owned(),
            Self::Keyword => paint_fg(text, p.syn_keyword, theme),
            Self::Type => paint_fg(text, p.syn_type, theme),
            Self::String => paint_fg(text, p.syn_string, theme),
            Self::Number => paint_fg(text, p.syn_number, theme),
            Self::Comment => format!("\x1b[3;{}m{text}\x1b[23;39m", theme.fg_code(p.syn_comment)),
            Self::Function => paint_fg(text, p.syn_function, theme),
            Self::Attribute => paint_fg(text, p.syn_attribute, theme),
            Self::Constant => paint_fg(text, p.syn_constant, theme),
            Self::Key => paint_fg(text, p.syn_key, theme),
            Self::Tag => paint_fg(text, p.syn_tag, theme),
            Self::DiffAdd => paint_fg(text, p.diff_add_fg, theme),
            Self::DiffDel => paint_fg(text, p.diff_del_fg, theme),
            Self::DiffHunk => paint_fg(text, p.diff_hunk, theme),
        }
    }
}

fn paint_fg(text: &str, color: Color, theme: Theme) -> String {
    format!("\x1b[{}m{text}\x1b[39m", theme.fg_code(color))
}

fn tokenize_for_language<'a>(
    language: Language,
    line: &'a str,
    state: &mut HighlightState,
) -> Vec<(TokenKind, &'a str)> {
    match language {
        Language::Diff => tokenize_diff(line),
        Language::Html => tokenize_html(line, state),
        Language::Css => tokenize_css(line, state),
        Language::Toml => tokenize_toml(line),
        Language::Yaml => tokenize_yaml(line),
        Language::Json => tokenize_json(line),
        _ => tokenize_code(language, line, state),
    }
}

/// Highlight one already-sanitized line of code for `lang`.
///
/// Always preserves the exact visible characters (`strip_ansi(out) == line`).
pub fn highlight_line(
    lang: &str,
    line: &str,
    state: &mut HighlightState,
    theme: Theme,
    styled: bool,
) -> String {
    if !styled || line.is_empty() {
        return line.to_owned();
    }
    let Some(language) = Language::parse(lang) else {
        let body = line.trim_start();
        if body.is_empty() {
            return line.to_owned();
        }
        let lead = &line[..line.len() - body.len()];
        return format!("{lead}{}", paint_fg(body, theme.palette.code, theme));
    };
    let tokens = tokenize_for_language(language, line, state);
    let mut out = String::with_capacity(line.len() + tokens.len() * 16);
    for (kind, slice) in tokens {
        out.push_str(&kind.paint(slice, theme));
    }
    out
}

fn tokenize_diff(line: &str) -> Vec<(TokenKind, &str)> {
    let kind = if line.starts_with("@@") {
        TokenKind::DiffHunk
    } else if line.starts_with("+++") || line.starts_with("---") || line.starts_with("diff ") {
        TokenKind::Keyword
    } else if line.starts_with('+') {
        TokenKind::DiffAdd
    } else if line.starts_with('-') {
        TokenKind::DiffDel
    } else {
        TokenKind::Plain
    };
    vec![(kind, line)]
}

fn tokenize_json(line: &str) -> Vec<(TokenKind, &str)> {
    let mut out = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            out.push((TokenKind::Comment, &line[i..]));
            break;
        }
        if bytes[i] == b'"' {
            let end = scan_quoted(line, i, b'"');
            let rest = line[end..].trim_start();
            let kind = if rest.starts_with(':') {
                TokenKind::Key
            } else {
                TokenKind::String
            };
            out.push((kind, &line[i..end]));
            i = end;
        } else if bytes[i].is_ascii_digit()
            || (bytes[i] == b'-' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit))
        {
            let end = scan_number(line, i);
            out.push((TokenKind::Number, &line[i..end]));
            i = end;
        } else if bytes[i].is_ascii_alphabetic() {
            let end = scan_ident(line, i);
            let word = &line[i..end];
            let kind = if matches!(word, "true" | "false" | "null") {
                TokenKind::Constant
            } else {
                TokenKind::Plain
            };
            out.push((kind, word));
            i = end;
        } else {
            let next = next_char_boundary(line, i);
            push_merged(&mut out, TokenKind::Plain, &line[i..next]);
            i = next;
        }
    }
    out
}

fn tokenize_toml(line: &str) -> Vec<(TokenKind, &str)> {
    let trimmed = line.trim_start();
    let lead = line.len() - trimmed.len();
    if trimmed.starts_with('#') {
        return vec![
            (TokenKind::Plain, &line[..lead]),
            (TokenKind::Comment, trimmed),
        ];
    }
    if trimmed.starts_with('[') {
        let mut out = Vec::new();
        if lead > 0 {
            out.push((TokenKind::Plain, &line[..lead]));
        }
        if let Some(comment) = find_unquoted(trimmed, '#') {
            out.push((TokenKind::Type, &trimmed[..comment]));
            out.push((TokenKind::Comment, &trimmed[comment..]));
        } else {
            out.push((TokenKind::Type, trimmed));
        }
        return out;
    }
    let mut out = Vec::new();
    if let Some(eq) = find_unquoted(line, '=') {
        let key_part = &line[..eq];
        let ktrim = key_part.trim_start();
        let klead = key_part.len() - ktrim.len();
        if klead > 0 {
            out.push((TokenKind::Plain, &key_part[..klead]));
        }
        out.push((TokenKind::Key, ktrim));
        out.push((TokenKind::Plain, "="));
        let mut state = HighlightState::default();
        out.extend(tokenize_code(Language::Toml, &line[eq + 1..], &mut state));
        return out;
    }
    let mut state = HighlightState::default();
    tokenize_code(Language::Toml, line, &mut state)
}

fn tokenize_yaml(line: &str) -> Vec<(TokenKind, &str)> {
    let trimmed = line.trim_start();
    let lead = line.len() - trimmed.len();
    if trimmed.starts_with('#') {
        return vec![
            (TokenKind::Plain, &line[..lead]),
            (TokenKind::Comment, trimmed),
        ];
    }
    if trimmed == "---" || trimmed == "..." {
        return vec![
            (TokenKind::Plain, &line[..lead]),
            (TokenKind::Keyword, trimmed),
        ];
    }
    let mut out = Vec::new();
    if lead > 0 {
        out.push((TokenKind::Plain, &line[..lead]));
    }
    let mut rest = trimmed;
    if let Some(after_dash) = rest.strip_prefix("- ") {
        out.push((TokenKind::Keyword, "- "));
        rest = after_dash;
    }
    if let Some(colon) = find_yaml_colon(rest) {
        out.push((TokenKind::Key, &rest[..colon]));
        out.push((TokenKind::Plain, ":"));
        let mut state = HighlightState::default();
        out.extend(tokenize_code(
            Language::Yaml,
            &rest[colon + 1..],
            &mut state,
        ));
    } else {
        let mut state = HighlightState::default();
        out.extend(tokenize_code(Language::Yaml, rest, &mut state));
    }
    out
}

fn tokenize_html<'a>(line: &'a str, state: &mut HighlightState) -> Vec<(TokenKind, &'a str)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < line.len() {
        if state.in_block_comment {
            if let Some(rel) = line[i..].find("-->") {
                let end = i + rel + 3;
                out.push((TokenKind::Comment, &line[i..end]));
                state.in_block_comment = false;
                i = end;
            } else {
                out.push((TokenKind::Comment, &line[i..]));
                break;
            }
            continue;
        }
        if line[i..].starts_with("<!--") {
            if let Some(rel) = line[i + 4..].find("-->") {
                let end = i + 4 + rel + 3;
                out.push((TokenKind::Comment, &line[i..end]));
                i = end;
            } else {
                state.in_block_comment = true;
                out.push((TokenKind::Comment, &line[i..]));
                break;
            }
            continue;
        }
        if line.as_bytes()[i] == b'<' {
            let start = i;
            i += 1;
            let mut tag_end = i;
            if line.as_bytes().get(tag_end) == Some(&b'/')
                || line.as_bytes().get(tag_end) == Some(&b'!')
            {
                tag_end += 1;
            }
            while tag_end < line.len()
                && (line.as_bytes()[tag_end].is_ascii_alphanumeric()
                    || matches!(line.as_bytes()[tag_end], b'-' | b'_' | b':'))
            {
                tag_end += 1;
            }
            out.push((TokenKind::Tag, &line[start..tag_end]));
            i = tag_end;
            while i < line.len() {
                let b = line.as_bytes()[i];
                if b == b'>' {
                    out.push((TokenKind::Tag, &line[i..i + 1]));
                    i += 1;
                    break;
                }
                if b == b'"' || b == b'\'' {
                    let end = scan_quoted(line, i, b);
                    out.push((TokenKind::String, &line[i..end]));
                    i = end;
                } else if b.is_ascii_alphabetic() {
                    let end = scan_html_attr(line, i);
                    out.push((TokenKind::Attribute, &line[i..end]));
                    i = end;
                } else {
                    let next = next_char_boundary(line, i);
                    push_merged(&mut out, TokenKind::Plain, &line[i..next]);
                    i = next;
                }
            }
            continue;
        }
        let next = line[i..].find('<').map_or(line.len(), |rel| i + rel);
        push_merged(&mut out, TokenKind::Plain, &line[i..next]);
        i = next;
    }
    out
}

fn tokenize_css<'a>(line: &'a str, state: &mut HighlightState) -> Vec<(TokenKind, &'a str)> {
    let mut out = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if state.in_block_comment {
            if let Some(rel) = line[i..].find("*/") {
                let end = i + rel + 2;
                out.push((TokenKind::Comment, &line[i..end]));
                state.in_block_comment = false;
                i = end;
            } else {
                out.push((TokenKind::Comment, &line[i..]));
                break;
            }
            continue;
        }
        if line[i..].starts_with("/*") {
            if let Some(rel) = line[i + 2..].find("*/") {
                let end = i + 2 + rel + 2;
                out.push((TokenKind::Comment, &line[i..end]));
                i = end;
            } else {
                state.in_block_comment = true;
                out.push((TokenKind::Comment, &line[i..]));
                break;
            }
            continue;
        }
        let b = bytes[i];
        if b == b'"' || b == b'\'' {
            let end = scan_quoted(line, i, b);
            out.push((TokenKind::String, &line[i..end]));
            i = end;
        } else if b == b'@' {
            let end = scan_css_ident(line, i + 1);
            out.push((TokenKind::Keyword, &line[i..end]));
            i = end;
        } else if b == b'#' && bytes.get(i + 1).is_some_and(u8::is_ascii_hexdigit) {
            let mut end = i + 1;
            while end < bytes.len() && bytes[end].is_ascii_hexdigit() {
                end += 1;
            }
            out.push((TokenKind::Constant, &line[i..end]));
            i = end;
        } else if b.is_ascii_digit() {
            let mut end = scan_number(line, i);
            while end < bytes.len() && (bytes[end].is_ascii_alphabetic() || bytes[end] == b'%') {
                end += 1;
            }
            out.push((TokenKind::Number, &line[i..end]));
            i = end;
        } else if b.is_ascii_alphabetic() || b == b'-' || b == b'.' {
            let end = scan_css_ident(line, i);
            let rest = line[end..].trim_start();
            let kind = if rest.starts_with(':') && !rest.starts_with("::") {
                TokenKind::Key
            } else if b == b'.' {
                TokenKind::Type
            } else {
                TokenKind::Plain
            };
            push_merged(&mut out, kind, &line[i..end]);
            i = end;
        } else {
            let next = next_char_boundary(line, i);
            push_merged(&mut out, TokenKind::Plain, &line[i..next]);
            i = next;
        }
    }
    out
}

fn tokenize_code<'a>(
    language: Language,
    line: &'a str,
    state: &mut HighlightState,
) -> Vec<(TokenKind, &'a str)> {
    let mut out = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if state.in_block_comment {
            if let Some(rel) = line[i..].find("*/") {
                let end = i + rel + 2;
                out.push((TokenKind::Comment, &line[i..end]));
                state.in_block_comment = false;
                i = end;
            } else {
                out.push((TokenKind::Comment, &line[i..]));
                break;
            }
            continue;
        }

        if language.supports_c_block_comment() && line[i..].starts_with("/*") {
            if let Some(rel) = line[i + 2..].find("*/") {
                let end = i + 2 + rel + 2;
                out.push((TokenKind::Comment, &line[i..end]));
                i = end;
            } else {
                state.in_block_comment = true;
                out.push((TokenKind::Comment, &line[i..]));
                break;
            }
            continue;
        }

        if let Some(prefix) = language.line_comment()
            && line[i..].starts_with(prefix)
        {
            out.push((TokenKind::Comment, &line[i..]));
            break;
        }

        // Rust attributes `#[...]` / `#![...]`
        if language == Language::Rust
            && (line[i..].starts_with("#[") || line[i..].starts_with("#!["))
            && let Some(rel) = line[i..].find(']')
        {
            let end = i + rel + 1;
            out.push((TokenKind::Attribute, &line[i..end]));
            i = end;
            continue;
        }

        // Python / TS / Java decorators `@name`
        if matches!(
            language,
            Language::Python | Language::JsTs | Language::CFamily
        ) && bytes[i] == b'@'
            && bytes
                .get(i + 1)
                .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
        {
            let end = scan_ident(line, i + 1);
            out.push((TokenKind::Attribute, &line[i..end]));
            i = end;
            continue;
        }

        // Shell variables `$VAR` / `${VAR}`
        if language == Language::Shell && bytes[i] == b'$' {
            let mut end = i + 1;
            if bytes.get(end) == Some(&b'{') {
                if let Some(rel) = line[end..].find('}') {
                    end += rel + 1;
                }
            } else {
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
                {
                    end += 1;
                }
            }
            if end > i + 1 {
                out.push((TokenKind::Key, &line[i..end]));
                i = end;
                continue;
            }
        }

        let b = bytes[i];
        // Quoted strings
        if b == b'"' || b == b'`' || (b == b'\'' && !is_rust_lifetime(language, line, i)) {
            let end = scan_quoted(line, i, b);
            out.push((TokenKind::String, &line[i..end]));
            i = end;
            continue;
        }

        // Rust lifetime `'a`
        if language == Language::Rust && b == b'\'' && is_rust_lifetime(language, line, i) {
            let end = scan_ident(line, i + 1);
            out.push((TokenKind::Attribute, &line[i..end]));
            i = end;
            continue;
        }

        // Numbers
        if b.is_ascii_digit() && (i == 0 || !is_ident_continue(bytes[i - 1])) {
            let end = scan_number(line, i);
            out.push((TokenKind::Number, &line[i..end]));
            i = end;
            continue;
        }

        // Identifiers, keywords, types, macros, function calls
        if b.is_ascii_alphabetic() || b == b'_' {
            let end = scan_ident(line, i);
            let word = &line[i..end];
            // Rust macro invocation `foo!`
            if language == Language::Rust && bytes.get(end) == Some(&b'!') {
                out.push((TokenKind::Attribute, &line[i..end + 1]));
                i = end + 1;
                continue;
            }
            let kind = classify_ident(language, word, &line[end..]);
            push_merged(&mut out, kind, word);
            i = end;
            continue;
        }

        let next = next_char_boundary(line, i);
        push_merged(&mut out, TokenKind::Plain, &line[i..next]);
        i = next;
    }

    out
}

fn classify_ident(language: Language, word: &str, after: &str) -> TokenKind {
    if language == Language::Sql {
        let lower = word.to_ascii_lowercase();
        if language.keywords().contains(&lower.as_str()) {
            return TokenKind::Keyword;
        }
        if language.constants().contains(&lower.as_str()) {
            return TokenKind::Constant;
        }
    } else {
        if language.keywords().contains(&word) {
            return TokenKind::Keyword;
        }
        if language.constants().contains(&word) {
            return TokenKind::Constant;
        }
        if language.builtin_types().contains(&word) {
            return TokenKind::Type;
        }
    }
    if after.starts_with('(') {
        return TokenKind::Function;
    }
    // PascalCase type names (at least one lowercase letter so ALL_CAPS stay constants/plain).
    if matches!(
        language,
        Language::Rust | Language::JsTs | Language::Python | Language::Go | Language::CFamily
    ) && word.starts_with(|c: char| c.is_ascii_uppercase())
    {
        if word.chars().any(|c| c.is_ascii_lowercase()) {
            return TokenKind::Type;
        }
        if word.len() >= 2
            && word
                .chars()
                .all(|c| c.is_ascii_uppercase() || c == '_' || c.is_ascii_digit())
        {
            return TokenKind::Constant;
        }
    }
    TokenKind::Plain
}

fn is_rust_lifetime(language: Language, line: &str, quote_pos: usize) -> bool {
    if language != Language::Rust {
        return false;
    }
    let bytes = line.as_bytes();
    let Some(&next) = bytes.get(quote_pos + 1) else {
        return false;
    };
    if !(next.is_ascii_alphabetic() || next == b'_') {
        return false;
    }
    // `'a'` is a char literal, `'a` (not immediately closed by `'`) is a lifetime.
    bytes.get(quote_pos + 2) != Some(&b'\'')
}

fn scan_quoted(line: &str, start: usize, quote: u8) -> usize {
    let bytes = line.as_bytes();
    let mut i = start + 1;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if b == b'\\' && quote != b'`' {
            escaped = true;
            i += 1;
            continue;
        }
        if b == quote {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn scan_number(line: &str, start: usize) -> usize {
    let bytes = line.as_bytes();
    let mut i = start;
    if bytes.get(i) == Some(&b'-') {
        i += 1;
    }
    if bytes.get(i) == Some(&b'0')
        && matches!(
            bytes.get(i + 1),
            Some(b'x' | b'X' | b'b' | b'B' | b'o' | b'O')
        )
    {
        i += 2;
        while i < bytes.len() && (bytes[i].is_ascii_hexdigit() || bytes[i] == b'_') {
            i += 1;
        }
        return i;
    }
    while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
        i += 1;
    }
    if bytes.get(i) == Some(&b'.') && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
        i += 1;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
            i += 1;
        }
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        let mut exp = i + 1;
        if matches!(bytes.get(exp), Some(b'+' | b'-')) {
            exp += 1;
        }
        if bytes.get(exp).is_some_and(u8::is_ascii_digit) {
            i = exp;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                i += 1;
            }
        }
    }
    // Optional Rust-style numeric type suffix (`u64`, `usize`, `f32`).
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    i
}

fn scan_ident(line: &str, start: usize) -> usize {
    let bytes = line.as_bytes();
    let mut i = start;
    while i < bytes.len() && is_ident_continue(bytes[i]) {
        i += 1;
    }
    i
}

fn scan_html_attr(line: &str, start: usize) -> usize {
    let bytes = line.as_bytes();
    let mut i = start;
    while i < bytes.len()
        && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'-' | b'_' | b':'))
    {
        i += 1;
    }
    i
}

fn scan_css_ident(line: &str, start: usize) -> usize {
    let bytes = line.as_bytes();
    let mut i = start;
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
    }
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'-' | b'_')) {
        i += 1;
    }
    i
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn next_char_boundary(text: &str, index: usize) -> usize {
    text[index..]
        .chars()
        .next()
        .map_or(text.len(), |c| index + c.len_utf8())
}

fn find_unquoted(line: &str, target: char) -> Option<usize> {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, c) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if c == '\\' && in_double {
            escaped = true;
            continue;
        }
        if c == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if c == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if !in_single && !in_double && c == target {
            return Some(idx);
        }
    }
    None
}

fn find_yaml_colon(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'"' && !in_single {
            in_double = !in_double;
        } else if b == b'\'' && !in_double {
            in_single = !in_single;
        } else if b == b':'
            && !in_single
            && !in_double
            && idx > 0
            && (idx + 1 == bytes.len() || bytes[idx + 1].is_ascii_whitespace())
        {
            return Some(idx);
        }
    }
    None
}

fn push_merged<'a>(out: &mut Vec<(TokenKind, &'a str)>, kind: TokenKind, slice: &'a str) {
    if !slice.is_empty() {
        out.push((kind, slice));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::ui::ansi::Sgr;

    #[test]
    fn highlights_every_supported_language_and_preserves_exact_text() {
        let samples = [
            (
                "rust",
                "pub fn add<'a>(x: usize) -> Result<String, ()> { println!(\"hi\"); // ok",
            ),
            (
                "ts",
                "export async function load(id: number): Promise<User> { return fetch(`/u/${id}`); }",
            ),
            (
                "python",
                "@dataclass\ndef run(items: list[int]) -> bool: return True # done",
            ),
            ("go", "func main() { count := 42; fmt.Println(\"hello\") }"),
            ("bash", "export PATH=\"$HOME/bin:$PATH\" # setup"),
            (
                "json",
                "  \"name\": \"builder\", \"count\": 42, \"ok\": true",
            ),
            ("toml", "[profiles.local]\ncontext_tokens = 128000 # max"),
            ("yaml", "  - name: build\n    enabled: true"),
            (
                "sql",
                "SELECT id, name FROM users WHERE active = TRUE LIMIT 10; -- query",
            ),
            ("diff", "@@ -1,2 +1,2 @@\n-old line\n+new line"),
            ("html", "<div class=\"card\">Hello <!-- note --></div>"),
            ("css", ".card { color: #ff8800; padding: 12px; /* box */ }"),
            ("unknown", "plain fallback text"),
        ];

        let theme = Theme::dark_truecolor();
        for (lang, sample) in samples {
            let mut state = HighlightState::default();
            for line in sample.lines() {
                let highlighted = highlight_line(lang, line, &mut state, theme, true);
                assert_eq!(
                    console::strip_ansi_codes(&highlighted),
                    line,
                    "visible text changed for {lang}: {highlighted:?}"
                );
                assert!(
                    Sgr::of(&highlighted).is_plain(),
                    "line left SGR open for {lang}: {highlighted:?}"
                );
                assert!(
                    highlighted.contains("\x1b["),
                    "expected syntax coloring for {lang}: {highlighted:?}"
                );
                // Plain mode emits zero escapes.
                assert_eq!(
                    highlight_line(lang, line, &mut HighlightState::default(), theme, false),
                    line
                );
            }
        }
    }

    #[test]
    fn multiline_block_comments_carry_state_across_lines() {
        let theme = Theme::dark_256();
        let mut state = HighlightState::default();
        let l1 = highlight_line("rust", "/* start comment", &mut state, theme, true);
        assert!(state.in_block_comment);
        assert!(l1.contains(&theme.fg_code(theme.palette.syn_comment)));

        let l2 = highlight_line(
            "rust",
            "still comment */ let x = 1;",
            &mut state,
            theme,
            true,
        );
        assert!(!state.in_block_comment);
        assert!(l2.contains(&theme.fg_code(theme.palette.syn_comment)));
        assert!(l2.contains(&theme.fg_code(theme.palette.syn_keyword)));
        assert_eq!(
            console::strip_ansi_codes(&l2),
            "still comment */ let x = 1;"
        );
    }

    #[test]
    fn tree_sitter_ast_highlights_all_six_grammars_and_falls_back_cleanly() {
        let theme = Theme::dark_truecolor();
        let ast_samples = [
            (
                "rust",
                "pub fn fib(n: u64) -> u64 {\n    // comment\n    n + 1\n}",
            ),
            (
                "python",
                "def greet(name: str) -> str:\n    return f'hi {name}'",
            ),
            ("js", "export function add(a, b) { return a + b; }"),
            (
                "ts",
                "interface User { id: number; }\nconst u: User = { id: 1 };",
            ),
            ("go", "package main\nfunc main() { println(\"hi\") }"),
            (
                "java",
                "public class Main { public static void main(String[] args) {} }",
            ),
        ];
        for (lang, code) in ast_samples {
            let lines = highlight_block_spans(lang, code, theme, true);
            let joined = lines
                .iter()
                .map(|row| row.iter().map(|t| t.text.as_str()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(joined, code, "AST text mismatch for {lang}");
            assert!(
                lines.iter().flatten().any(|t| t.color.is_some()),
                "AST produced no colors for {lang}"
            );
            // Second call hits the block cache with identical output.
            let cached = highlight_block_spans(lang, code, theme, true);
            assert_eq!(cached, lines);
        }

        // Built-in fallback works seamlessly for TOML / SQL / Diff.
        let toml = "[profile]\nlimit = 42 # cap";
        let toml_lines = highlight_block_spans("toml", toml, theme, true);
        assert_eq!(toml_lines.len(), 2);
        assert!(toml_lines.iter().flatten().any(|t| t.color.is_some()));
    }
}
