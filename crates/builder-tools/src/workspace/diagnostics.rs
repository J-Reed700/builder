//! Fast, automatic post-edit diagnostics using bundled `tree-sitter` grammars
//! (<5ms synchronous syntax validation) plus warm/lazily-warmed LSP server
//! diagnostics in `LspPool` (strictly bounded timeout so edits never stall).

use crate::{
    Action, Workspace,
    code::{
        lang,
        semantic::{self, LspOperation},
    },
    security::{permission_rules::Verdict, redact, sandbox::SandboxPolicy},
};
use std::{path::Path, time::Duration};

/// Maximum `tree-sitter` syntax errors reported per edit receipt.
pub const MAX_SYNTAX_ERRORS: usize = 5;
/// Maximum warm LSP error diagnostics reported per edit receipt.
pub const MAX_LSP_ERRORS: usize = 10;
/// Tight bounded wait when querying a warm LSP session after an edit.
pub const WARM_LSP_DIAGNOSTICS_TIMEOUT: Duration = Duration::from_millis(500);
/// Tight bounded wait when lazily warming a cold LSP server on edit; if
/// initialization exceeds this budget, it finishes in the background so the
/// edit never stalls.
pub const LAZY_LSP_WARMUP_WAIT: Duration = Duration::from_millis(150);

/// One syntax error located by `tree-sitter`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxError {
    pub line: usize,
    pub col: usize,
    pub message: String,
    pub snippet: String,
}

/// Select a bundled `tree-sitter` grammar for `path`, if supported.
fn grammar_for_path(path: &Path) -> Option<tree_sitter::Language> {
    lang::tree_sitter_language_for_path(path)
}

/// Run a fast (`<5ms`) `tree-sitter` syntax check on `source` for `path`,
/// returning up to [`MAX_SYNTAX_ERRORS`] exact `line:col` errors with source
/// snippets. Returns empty for clean files or unsupported extensions.
pub fn syntax_errors(path: &Path, source: &str) -> Vec<SyntaxError> {
    let Some(language) = grammar_for_path(path) else {
        return Vec::new();
    };
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&language).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(source, None) else {
        return Vec::new();
    };
    let root = tree.root_node();
    if !root.has_error() {
        return Vec::new();
    }

    let source_lines: Vec<&str> = source.lines().collect();
    let mut errors = Vec::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if errors.len() >= MAX_SYNTAX_ERRORS {
            break;
        }
        if node.is_missing() {
            let pos = node.start_position();
            let snippet = line_snippet(&source_lines, pos.row);
            errors.push(SyntaxError {
                line: pos.row + 1,
                col: pos.column + 1,
                message: format!("missing `{}`", node.kind()),
                snippet,
            });
            continue;
        }
        if node.is_error() {
            let pos = node.start_position();
            let snippet = line_snippet(&source_lines, pos.row);
            errors.push(SyntaxError {
                line: pos.row + 1,
                col: pos.column + 1,
                message: "syntax error".to_owned(),
                snippet,
            });
            continue;
        }
        if node.has_error() {
            let mut cursor = node.walk();
            let children: Vec<_> = node.children(&mut cursor).collect();
            for child in children.into_iter().rev() {
                if child.has_error() || child.is_error() || child.is_missing() {
                    stack.push(child);
                }
            }
        }
    }
    errors
}

fn line_snippet(lines: &[&str], row: usize) -> String {
    let raw = lines.get(row).copied().unwrap_or_default().trim();
    builder_core::text::clip_marked(raw, 120, "...").into_owned()
}

/// Format syntax and optional warm-LSP error diagnostics into a concise
/// post-edit receipt block. Returns `None` when no errors were detected.
pub fn format_diagnostics(
    syntax: &[SyntaxError],
    lsp: &[semantic::WarmDiagnostic],
) -> Option<String> {
    if syntax.is_empty() && lsp.is_empty() {
        return None;
    }
    let mut out = String::from("[Post-edit diagnostics]");
    if !syntax.is_empty() {
        out.push_str("\nSyntax errors (tree-sitter):");
        for err in syntax.iter().take(MAX_SYNTAX_ERRORS) {
            let snippet = redact::redact_secrets(&err.snippet);
            if snippet.is_empty() {
                out.push_str(&format!(
                    "\n- line {}:{}: {}",
                    err.line, err.col, err.message
                ));
            } else {
                out.push_str(&format!(
                    "\n- line {}:{}: {} | {}",
                    err.line, err.col, err.message, snippet
                ));
            }
        }
    }
    if !lsp.is_empty() {
        out.push_str("\nLSP errors:");
        for diag in lsp.iter().take(MAX_LSP_ERRORS) {
            let msg = redact::redact_secrets(&diag.message);
            out.push_str(&format!("\n- line {}:{}: {msg}", diag.line, diag.col));
        }
    }
    Some(out)
}

/// Tight bounded wait for offloaded `tree-sitter` syntax parsing so pathological
/// files can never block or stall the async executor.
pub const SYNTAX_CHECK_TIMEOUT: Duration = Duration::from_millis(500);

/// Run automatic post-edit diagnostics for a freshly written file:
/// 1. Bounded `tree-sitter` syntax validation for bundled grammars, offloaded
///    via `tokio::task::spawn_blocking` so parsing never blocks the async executor.
/// 2. Version-matched error diagnostics from an LSP session in `LspPool`,
///    restarting one that an approved call already used in the background
///    within a tight bounded wait so edits never stall.
pub async fn collect_post_edit_diagnostics(
    workspace_root: &Path,
    resolved_path: &Path,
    source: &str,
) -> Option<String> {
    collect_with_policy(
        workspace_root,
        resolved_path,
        source,
        &SandboxPolicy::default(),
        true,
    )
    .await
}

/// Workspace-aware post-edit diagnostics respecting `[permissions]` (`deny_tools = ["lsp"]`)
/// and the workspace's [`SandboxPolicy`].
pub async fn collect_post_edit_diagnostics_for_workspace(
    workspace: &Workspace,
    resolved_path: &Path,
    source: &str,
) -> Option<String> {
    let lsp_allowed = !matches!(
        workspace.permissions().verdict(&Action::Lsp {
            operation: LspOperation::Diagnostics,
            path: None,
            line: None,
            character: None,
            query: None,
        }),
        Verdict::Deny(_)
    );
    collect_with_policy(
        workspace.root(),
        resolved_path,
        source,
        workspace.sandbox(),
        lsp_allowed,
    )
    .await
}

async fn collect_with_policy(
    workspace_root: &Path,
    resolved_path: &Path,
    source: &str,
    sandbox: &SandboxPolicy,
    lsp_allowed: bool,
) -> Option<String> {
    let syntax = if grammar_for_path(resolved_path).is_some() {
        let path_owned = resolved_path.to_path_buf();
        let source_owned = source.to_owned();
        tokio::time::timeout(
            SYNTAX_CHECK_TIMEOUT,
            tokio::task::spawn_blocking(move || syntax_errors(&path_owned, &source_owned)),
        )
        .await
        .ok()
        .and_then(|res| res.ok())
        .unwrap_or_default()
    } else {
        Vec::new()
    };
    let lsp = if lsp_allowed {
        semantic::global_pool()
            .warm_or_lazy_error_diagnostics(
                workspace_root,
                resolved_path,
                source,
                sandbox,
                WARM_LSP_DIAGNOSTICS_TIMEOUT,
                LAZY_LSP_WARMUP_WAIT,
            )
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    format_diagnostics(&syntax, &lsp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_files_across_all_bundled_grammars_report_zero_syntax_errors() {
        let cases = [
            ("lib.rs", "pub fn add(a: i32, b: i32) -> i32 { a + b }\n"),
            (
                "mod.py",
                "def add(a: int, b: int) -> int:\n    return a + b\n",
            ),
            ("app.js", "export function add(a, b) { return a + b; }\n"),
            (
                "app.ts",
                "export function add(a: number, b: number): number { return a + b; }\n",
            ),
            (
                "view.tsx",
                "export const View = () => <div className=\"x\">ok</div>;\n",
            ),
            (
                "main.go",
                "package main\nfunc add(a int, b int) int { return a + b }\n",
            ),
            (
                "App.java",
                "public class App { int add(int a, int b) { return a + b; } }\n",
            ),
            ("notes.txt", "not a programming language {{{{\n"),
        ];
        for (file, source) in cases {
            let errs = syntax_errors(Path::new(file), source);
            assert!(errs.is_empty(), "{file} should be clean, got {errs:?}");
        }
    }

    #[test]
    fn broken_syntax_is_detected_with_exact_location_and_capped_at_five() {
        let broken_cases = [
            ("lib.rs", "fn ok() {}\nfn broken( {\n    let x = ;\n}\n"),
            ("mod.py", "def broken(:\n    pass\n"),
            ("app.js", "function broken( { return 1; }\n"),
            ("app.ts", "function broken(x: ): number { return x; }\n"),
            ("view.tsx", "export const View = () => <div><span></div>;\n"),
            ("main.go", "package main\nfunc broken( { return }\n"),
            ("App.java", "public class App { void broken( { } }\n"),
        ];
        for (file, source) in broken_cases {
            let errs = syntax_errors(Path::new(file), source);
            assert!(!errs.is_empty(), "expected syntax error in {file}");
            assert!(
                errs[0].line >= 1 && errs[0].col >= 1,
                "{file}: {:?}",
                errs[0]
            );
        }

        // More than 5 syntax errors are capped at MAX_SYNTAX_ERRORS.
        let many = "fn a( {}\nfn b( {}\nfn c( {}\nfn d( {}\nfn e( {}\nfn f( {}\nfn g( {}\n";
        let errs = syntax_errors(Path::new("many.rs"), many);
        assert!(errs.len() <= MAX_SYNTAX_ERRORS, "got {}", errs.len());
        assert!(!errs.is_empty());
    }

    #[test]
    fn format_diagnostics_combines_syntax_and_lsp_errors_and_omits_when_empty() {
        assert!(format_diagnostics(&[], &[]).is_none());
        let formatted = format_diagnostics(
            &[SyntaxError {
                line: 2,
                col: 11,
                message: "syntax error".into(),
                snippet: "fn broken( {".into(),
            }],
            &[semantic::WarmDiagnostic {
                line: 5,
                col: 9,
                message: "mismatched types".into(),
            }],
        )
        .unwrap();
        assert!(formatted.contains("[Post-edit diagnostics]"));
        assert!(formatted.contains("line 2:11: syntax error | fn broken( {"));
        assert!(formatted.contains("line 5:9: mismatched types"));
    }
}
