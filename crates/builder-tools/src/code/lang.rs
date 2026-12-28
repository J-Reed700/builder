//! Canonical file-extension and filename to language / grammar table.
//!
//! Single source of truth shared by the code index (`code::index`), LSP server
//! detection & document sync (`code::semantic`), and post-edit syntax
//! diagnostics (`workspace::diagnostics`).

use std::path::Path;

/// Canonical language name for a workspace path based on well-known build
/// filenames and case-insensitive file extensions.
pub fn language_for_path(path: &Path) -> Option<&'static str> {
    let name = path.file_name()?.to_str()?;
    if matches!(
        name,
        "Dockerfile" | "Makefile" | "Justfile" | "CMakeLists.txt"
    ) {
        return Some("build");
    }
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "rs" => Some("rust"),
        "py" | "pyi" => Some("python"),
        "js" | "mjs" | "cjs" | "jsx" => Some("javascript"),
        "ts" | "mts" | "cts" | "tsx" => Some("typescript"),
        "go" => Some("go"),
        "java" => Some("java"),
        "kt" | "kts" => Some("kotlin"),
        "c" | "h" => Some("c"),
        "cc" | "cpp" | "cxx" | "hh" | "hpp" | "hxx" => Some("cpp"),
        "cs" => Some("csharp"),
        "rb" => Some("ruby"),
        "php" => Some("php"),
        "swift" => Some("swift"),
        "sh" | "bash" | "zsh" | "fish" => Some("shell"),
        "sql" => Some("sql"),
        "html" | "htm" | "vue" | "svelte" => Some("web"),
        "css" | "scss" | "sass" | "less" => Some("style"),
        "json" | "jsonc" => Some("json"),
        "yaml" | "yml" => Some("yaml"),
        "toml" => Some("toml"),
        "md" | "mdx" => Some("markdown"),
        "proto" | "graphql" | "gql" => Some("schema"),
        _ => None,
    }
}

/// LSP `TextDocumentItem.languageId` for `path`, defaulting to `"plaintext"`
/// for unrecognized or non-LSP file types.
pub fn lsp_language_id(path: &Path) -> &'static str {
    match language_for_path(path) {
        Some(
            lang @ ("rust" | "python" | "typescript" | "javascript" | "go" | "c" | "cpp" | "java"
            | "kotlin" | "csharp" | "ruby" | "php" | "swift" | "sql" | "json" | "yaml"
            | "toml" | "markdown"),
        ) => lang,
        Some("shell") => "shellscript",
        _ => "plaintext",
    }
}

/// Language server family used for LSP auto-detection from a target file path.
pub(crate) fn lsp_server_family_for_path(path: &Path) -> Option<&'static str> {
    match language_for_path(path) {
        Some("rust") => Some("rust"),
        Some("python") => Some("python"),
        Some("typescript" | "javascript") => Some("typescript"),
        Some("go") => Some("go"),
        _ => None,
    }
}

/// Bundled `tree-sitter` grammar for a canonical language name.
pub(crate) fn tree_sitter_language_for_name(language: &str) -> Option<tree_sitter::Language> {
    let lang: tree_sitter::Language = match language {
        "rust" => tree_sitter_rust::LANGUAGE.into(),
        "python" => tree_sitter_python::LANGUAGE.into(),
        "javascript" => tree_sitter_javascript::LANGUAGE.into(),
        "typescript" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        "go" => tree_sitter_go::LANGUAGE.into(),
        "java" => tree_sitter_java::LANGUAGE.into(),
        _ => return None,
    };
    Some(lang)
}

/// Bundled `tree-sitter` grammar for `path`, selecting the TSX grammar for
/// `.tsx` files so JSX syntax validates cleanly.
pub(crate) fn tree_sitter_language_for_path(path: &Path) -> Option<tree_sitter::Language> {
    if path
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("tsx"))
    {
        return Some(tree_sitter_typescript::LANGUAGE_TSX.into());
    }
    tree_sitter_language_for_name(language_for_path(path)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_table_covers_extensions_case_insensitively_and_build_files() {
        for (file, expected) in [
            ("Dockerfile", "build"),
            ("Makefile", "build"),
            ("Justfile", "build"),
            ("CMakeLists.txt", "build"),
            ("a.rs", "rust"),
            ("A.RS", "rust"),
            ("a.py", "python"),
            ("a.pyi", "python"),
            ("a.mjs", "javascript"),
            ("a.tsx", "typescript"),
            ("a.mts", "typescript"),
            ("a.go", "go"),
            ("a.java", "java"),
            ("a.kts", "kotlin"),
            ("a.h", "c"),
            ("a.hpp", "cpp"),
            ("a.cc", "cpp"),
            ("a.cs", "csharp"),
            ("a.rb", "ruby"),
            ("a.php", "php"),
            ("a.swift", "swift"),
            ("a.zsh", "shell"),
            ("a.sql", "sql"),
            ("a.vue", "web"),
            ("a.scss", "style"),
            ("a.jsonc", "json"),
            ("a.yml", "yaml"),
            ("a.toml", "toml"),
            ("a.mdx", "markdown"),
            ("a.graphql", "schema"),
        ] {
            assert_eq!(language_for_path(Path::new(file)), Some(expected), "{file}");
        }
        assert_eq!(language_for_path(Path::new("a.bin")), None);
        assert_eq!(language_for_path(Path::new("noext")), None);
        assert_eq!(language_for_path(Path::new("")), None);
    }

    #[test]
    fn lsp_ids_and_grammars_derive_consistently_from_canonical_table() {
        assert_eq!(lsp_language_id(Path::new("src/lib.rs")), "rust");
        assert_eq!(lsp_language_id(Path::new("SRC/LIB.RS")), "rust");
        assert_eq!(lsp_language_id(Path::new("stub.pyi")), "python");
        assert_eq!(lsp_language_id(Path::new("mod.mjs")), "javascript");
        assert_eq!(lsp_language_id(Path::new("view.tsx")), "typescript");
        assert_eq!(lsp_language_id(Path::new("run.sh")), "shellscript");
        assert_eq!(lsp_language_id(Path::new("Makefile")), "plaintext");
        assert_eq!(lsp_language_id(Path::new("notes.txt")), "plaintext");

        assert_eq!(
            lsp_server_family_for_path(Path::new("app.jsx")),
            Some("typescript")
        );
        assert_eq!(
            lsp_server_family_for_path(Path::new("a.pyi")),
            Some("python")
        );
        assert_eq!(lsp_server_family_for_path(Path::new("notes.txt")), None);

        assert!(tree_sitter_language_for_path(Path::new("a.rs")).is_some());
        assert!(tree_sitter_language_for_path(Path::new("a.tsx")).is_some());
        assert!(tree_sitter_language_for_path(Path::new("a.TSX")).is_some());
        assert!(tree_sitter_language_for_path(Path::new("a.txt")).is_none());
    }
}
