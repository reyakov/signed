//! Highlights source text into role-styled lines with tree-sitter grammars, or syntect on the web.
//! Roles are resolved to theme colors at render time, so a theme change
//! re-colors code without re-parsing it.
//!
//! # Examples
//!
//! ```no_run
//! use ui::highlight::{Language, highlight};
//!
//! let code = highlight("let answer = 42;\n", Language::Rust);
//! for span in &code.lines[0].spans {
//!     println!("{} ({:?})", span.text, span.role);
//! }
//! ```

#[cfg(not(target_arch = "wasm32"))]
use std::cell::RefCell;
#[cfg(not(target_arch = "wasm32"))]
use std::collections::HashMap;
use std::path::Path;
#[cfg(target_arch = "wasm32")]
use std::sync::OnceLock;

use gpui::SharedString;
#[cfg(target_arch = "wasm32")]
use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxSet};
#[cfg(not(target_arch = "wasm32"))]
use tree_sitter::StreamingIterator as _;

#[cfg(not(target_arch = "wasm32"))]
use crate::components::common::ResultLogErr;

#[cfg(not(target_arch = "wasm32"))]
thread_local! {
    static HIGHLIGHTERS: RefCell<HashMap<Language, Option<Highlighter>>> =
        RefCell::new(HashMap::new());
}

#[cfg(target_arch = "wasm32")]
thread_local! {
    static SYNTAXES: OnceLock<SyntaxSet> = const { OnceLock::new() };
    static ROLE_PREFIXES: OnceLock<Vec<(Scope, Role)>> = const { OnceLock::new() };
}

/// A language source can highlight as.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Language {
    Plain,
    Rust,
    JavaScript,
    TypeScript,
    Python,
}

impl Language {
    /// The grammar for a file path's extension; unknown extensions are plain text.
    pub fn from_path(path: &str) -> Self {
        let extension = Path::new(path)
            .extension()
            .and_then(|extension| extension.to_str())
            .map(|extension| extension.to_ascii_lowercase());

        match extension.as_deref() {
            Some("rs") => Self::Rust,
            Some("ts" | "mts" | "cts" | "tsx") => Self::TypeScript,
            Some("js" | "mjs" | "cjs" | "jsx") => Self::JavaScript,
            Some("py") => Self::Python,
            _ => Self::Plain,
        }
    }
}

/// The semantic role a span plays.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Role {
    Text,
    Keyword,
    String,
    Comment,
    Function,
    Type,
    Number,
    Constant,
    Property,
    Operator,
    Punctuation,
    Tag,
    Escape,
}

/// A grammar's parser and compiled highlight query.
#[cfg(not(target_arch = "wasm32"))]
struct Highlighter {
    parser: tree_sitter::Parser,
    query: tree_sitter::Query,
    roles: Vec<Option<Role>>,
}

/// A run of text sharing one role.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Span {
    /// The run's text.
    pub text: SharedString,
    /// The semantic role applied to the text.
    pub role: Role,
}

/// One rendered line of code.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Line {
    /// The spans making up the line, in character order.
    pub spans: Vec<Span>,
}

impl Line {
    /// The line's flat text, in character order.
    pub fn text(&self) -> String {
        let mut text = String::new();
        for span in &self.spans {
            text.push_str(&span.text);
        }
        text
    }
}

/// Source text split into role-styled lines.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct HighlightedCode {
    /// The source's lines, in order.
    pub lines: Vec<Line>,
}

/// Highlights `source` with `language`'s tree-sitter grammar.
#[cfg(not(target_arch = "wasm32"))]
pub fn highlight(source: &str, language: Language) -> HighlightedCode {
    let Some((grammar, query_source)) = (match language {
        Language::Rust => Some((
            tree_sitter_rust::LANGUAGE.into(),
            tree_sitter_rust::HIGHLIGHTS_QUERY,
        )),
        Language::TypeScript => Some((
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            tree_sitter_typescript::HIGHLIGHTS_QUERY,
        )),
        Language::JavaScript => Some((
            tree_sitter_javascript::LANGUAGE.into(),
            tree_sitter_javascript::HIGHLIGHT_QUERY,
        )),
        Language::Python => Some((
            tree_sitter_python::LANGUAGE.into(),
            tree_sitter_python::HIGHLIGHTS_QUERY,
        )),
        Language::Plain => None,
    }) else {
        return plain(source);
    };

    HIGHLIGHTERS.with(|cache| {
        let mut cache = cache.borrow_mut();
        let highlighter = cache
            .entry(language)
            .or_insert_with(|| {
                let mut parser = tree_sitter::Parser::new();
                parser.set_language(&grammar).log_err()?;
                let query = tree_sitter::Query::new(&grammar, query_source).log_err()?;
                let roles = query
                    .capture_names()
                    .iter()
                    .map(|name| role_for_capture(name))
                    .collect();
                Some(Highlighter {
                    parser,
                    query,
                    roles,
                })
            })
            .as_mut();

        let Some(highlighter) = highlighter else {
            return plain(source);
        };

        let Some(tree) = highlighter.parser.parse(source, None) else {
            log::warn!("tree-sitter failed to parse {language:?}; rendering plain text");
            return plain(source);
        };

        // One role per byte; matches arrive in query order
        let mut role_at = vec![None; source.len()];
        let mut cursor = tree_sitter::QueryCursor::new();
        let mut matches = cursor.matches(&highlighter.query, tree.root_node(), source.as_bytes());

        while let Some(matched) = matches.next() {
            for capture in matched.captures() {
                let Some(role) = highlighter
                    .roles
                    .get(capture.index as usize)
                    .copied()
                    .flatten()
                else {
                    continue;
                };
                for byte in capture.node.byte_range() {
                    if let Some(slot) = role_at.get_mut(byte) {
                        *slot = Some(role);
                    }
                }
            }
        }

        build_lines(source, &role_at)
    })
}

/// The web highlighter is a backtracking regex engine on the foreground thread, so large files stay plain.
#[cfg(target_arch = "wasm32")]
const MAX_HIGHLIGHTED_BYTES: usize = 64 * 1024;

/// Highlights `source` with syntect's regex grammars, the web build's stand-in for tree-sitter.
#[cfg(target_arch = "wasm32")]
pub fn highlight(source: &str, language: Language) -> HighlightedCode {
    let extension = match language {
        Language::Rust => "rs",
        Language::TypeScript => "ts",
        Language::JavaScript => "js",
        Language::Python => "py",
        Language::Plain => return plain(source),
    };
    if source.len() > MAX_HIGHLIGHTED_BYTES {
        return plain(source);
    }

    SYNTAXES.with(|syntaxes| {
        let syntaxes = syntaxes.get_or_init(SyntaxSet::load_defaults_newlines);
        let Some(syntax) = syntaxes.find_syntax_by_extension(extension) else {
            return plain(source);
        };

        let mut state = ParseState::new(syntax);
        let mut stack = ScopeStack::new();
        let mut role_at = vec![None; source.len()];
        let mut offset = 0;

        for line in source.split_inclusive('\n') {
            let text = line.strip_suffix('\n').unwrap_or(line);
            let Ok(ops) = state.parse_line(text, syntaxes) else {
                return plain(source);
            };

            // Each operation reports the role of the text that precedes it.
            let mut previous = 0;
            for (position, op) in ops {
                fill_role(
                    &mut role_at,
                    offset + previous..offset + position,
                    role_for_stack(&stack),
                );
                if stack.apply(&op).is_err() {
                    return plain(source);
                }
                previous = position;
            }
            fill_role(
                &mut role_at,
                offset + previous..offset + text.len(),
                role_for_stack(&stack),
            );
            offset += line.len();
        }

        build_lines(source, &role_at)
    })
}

/// Paints `range` of `role_at`; positions outside the source are ignored.
#[cfg(target_arch = "wasm32")]
fn fill_role(role_at: &mut [Option<Role>], range: std::ops::Range<usize>, role: Option<Role>) {
    if let Some(slots) = role_at.get_mut(range) {
        slots.fill(role);
    }
}

/// The role of the innermost scope that some scope prefix maps.
#[cfg(target_arch = "wasm32")]
fn role_for_stack(stack: &ScopeStack) -> Option<Role> {
    ROLE_PREFIXES.with(|prefixes| {
        let prefixes = prefixes.get_or_init(|| {
            [
                ("constant.character.escape", Role::Escape),
                ("string", Role::String),
                ("comment", Role::Comment),
                ("constant.numeric", Role::Number),
                ("constant", Role::Constant),
                ("keyword.operator", Role::Operator),
                ("keyword", Role::Keyword),
                ("variable.function", Role::Function),
                ("support.function", Role::Function),
                ("entity.name.function", Role::Function),
                ("storage.type", Role::Type),
                ("support.type", Role::Type),
                ("support.class", Role::Type),
                ("entity.name.type", Role::Type),
                ("entity.name.class", Role::Type),
                ("entity.name.interface", Role::Type),
                ("entity.name.tag", Role::Tag),
                ("variable.other.property", Role::Property),
                ("variable.other.member", Role::Property),
                ("punctuation", Role::Punctuation),
            ]
            .into_iter()
            .filter_map(|(prefix, role)| Some((Scope::new(prefix).ok()?, role)))
            .collect()
        });

        stack.as_slice().iter().rev().find_map(|scope| {
            prefixes
                .iter()
                .find(|(prefix, _)| prefix.is_prefix_of(*scope))
                .map(|(_, role)| *role)
        })
    })
}

/// Source rendered without any grammar: plain text roles.
pub(crate) fn plain(source: &str) -> HighlightedCode {
    build_lines(source, &[])
}

#[cfg(not(target_arch = "wasm32"))]
/// Maps a query capture name to a role; unmapped captures render as text.
fn role_for_capture(name: &str) -> Option<Role> {
    match name.split('.').next()? {
        "keyword" => Some(Role::Keyword),
        "string" => Some(Role::String),
        "escape" => Some(Role::Escape),
        "comment" => Some(Role::Comment),
        "function" | "method" => Some(Role::Function),
        "type" | "attribute" => Some(Role::Type),
        "number" => Some(Role::Number),
        "constant" => Some(Role::Constant),
        "property" => Some(Role::Property),
        "operator" => Some(Role::Operator),
        "punctuation" => Some(Role::Punctuation),
        "tag" => Some(Role::Tag),
        _ => None,
    }
}

/// Splits `source` into lines, grouping consecutive bytes that share a role into one span.
fn build_lines(source: &str, role_at: &[Option<Role>]) -> HighlightedCode {
    let role_of =
        |byte: usize| -> Role { role_at.get(byte).copied().flatten().unwrap_or(Role::Text) };

    let mut lines = Vec::new();
    let mut spans: Vec<Span> = Vec::new();
    let mut text = String::new();
    let mut role = Role::Text;

    for (byte, character) in source.char_indices() {
        let byte_role = role_of(byte);
        if character == '\n' {
            flush_run(&mut text, role, &mut spans);
            lines.push(Line {
                spans: std::mem::take(&mut spans),
            });
            continue;
        }
        if byte_role != role && !text.is_empty() {
            flush_run(&mut text, role, &mut spans);
        }
        role = byte_role;
        text.push(character);
    }

    flush_run(&mut text, role, &mut spans);
    lines.push(Line {
        spans: std::mem::take(&mut spans),
    });

    HighlightedCode { lines }
}

fn flush_run(text: &mut String, role: Role, spans: &mut Vec<Span>) {
    if !text.is_empty() {
        spans.push(Span {
            text: SharedString::from(std::mem::take(text)),
            role,
        });
    }
}
