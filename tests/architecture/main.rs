//! Executable dependency rules. These inspect syntax and manifests rather than
//! imposing file-size limits or freezing implementation module names.
use std::{
    fs,
    path::{Path, PathBuf},
};
use syn::visit::Visit;

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn rust_files(path: &Path) -> Vec<PathBuf> {
    if path.is_file() {
        return vec![path.to_owned()];
    }
    fs::read_dir(path)
        .unwrap()
        .flat_map(|entry| {
            let path = entry.unwrap().path();
            if path.is_dir() {
                rust_files(&path)
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                vec![path]
            } else {
                vec![]
            }
        })
        .collect()
}

#[derive(Default)]
struct Dependencies(Vec<Vec<String>>);

impl Dependencies {
    fn use_tree(&mut self, tree: &syn::UseTree, prefix: &[String]) {
        match tree {
            syn::UseTree::Path(path) => {
                let mut prefix = prefix.to_vec();
                prefix.push(path.ident.to_string());
                self.use_tree(&path.tree, &prefix);
            }
            syn::UseTree::Group(group) => {
                for item in &group.items {
                    self.use_tree(item, prefix);
                }
            }
            syn::UseTree::Name(name) => {
                let mut path = prefix.to_vec();
                path.push(name.ident.to_string());
                self.0.push(path);
            }
            syn::UseTree::Rename(rename) => {
                let mut path = prefix.to_vec();
                path.push(rename.ident.to_string());
                self.0.push(path);
            }
            syn::UseTree::Glob(_) => self.0.push(prefix.to_vec()),
        }
    }
}

impl<'ast> Visit<'ast> for Dependencies {
    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        self.use_tree(&item.tree, &[]);
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        self.0.push(
            path.segments
                .iter()
                .map(|part| part.ident.to_string())
                .collect(),
        );
        syn::visit::visit_path(self, path);
    }
}

fn parse(file: &Path) -> syn::File {
    syn::parse_file(&fs::read_to_string(file).unwrap())
        .unwrap_or_else(|error| panic!("{}: {error}", file.display()))
}

fn assert_boundaries(path: &Path, forbidden: &[&[&str]]) {
    for file in rust_files(path) {
        assert_syntax_boundaries(&file, &parse(&file), forbidden);
    }
}

fn assert_syntax_boundaries(file: &Path, syntax: &syn::File, forbidden: &[&[&str]]) {
    let mut dependencies = Dependencies::default();
    dependencies.visit_file(syntax);
    for dependency in dependencies.0 {
        for prefix in forbidden {
            assert!(
                !dependency
                    .iter()
                    .map(String::as_str)
                    .take(prefix.len())
                    .eq(prefix.iter().copied()),
                "{} crosses an architecture boundary via {}",
                file.display(),
                dependency.join("::"),
            );
        }
    }
}

/// Remove `#[cfg(test)]` items, in inline modules too, so a rule can cover
/// production code alone.
fn retain_production(items: &mut Vec<syn::Item>) {
    let test_only = |attrs: &[syn::Attribute]| {
        attrs.iter().any(|attr| {
            attr.path().is_ident("cfg")
                && attr
                    .parse_args::<syn::Ident>()
                    .is_ok_and(|ident| ident == "test")
        })
    };
    items.retain(|item| match item {
        syn::Item::Fn(function) => !test_only(&function.attrs),
        syn::Item::Mod(module) => !test_only(&module.attrs),
        syn::Item::Impl(block) => !test_only(&block.attrs),
        syn::Item::Use(import) => !test_only(&import.attrs),
        _ => true,
    });
    for item in items {
        if let syn::Item::Mod(syn::ItemMod {
            content: Some((_, items)),
            ..
        }) = item
        {
            retain_production(items);
        }
    }
}

/// Every dependency a manifest declares, target tables included, as
/// `(kind, package)`; a renamed entry is listed under its real package.
fn manifest_dependencies(manifest: &toml::Value) -> Vec<(String, String)> {
    let mut tables = vec![manifest.as_table().unwrap()];
    if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
        tables.extend(targets.values().map(|target| target.as_table().unwrap()));
    }
    let mut out = Vec::new();
    for table in tables {
        for kind in ["dependencies", "build-dependencies", "dev-dependencies"] {
            if let Some(dependencies) = table.get(kind).and_then(toml::Value::as_table) {
                for (alias, dependency) in dependencies {
                    let package = dependency
                        .get("package")
                        .and_then(toml::Value::as_str)
                        .unwrap_or(alias);
                    out.push((kind.to_owned(), package.to_owned()));
                }
            }
        }
    }
    out
}

fn manifest(package: &str) -> toml::Value {
    toml::from_str(&fs::read_to_string(root().join(package).join("Cargo.toml")).unwrap()).unwrap()
}

#[test]
fn domain_values_do_not_depend_on_storage_or_adapters() {
    for module in [
        "protocol",
        "execution",
        "memory",
        "code_index",
        "research",
        "schedule",
        "session",
        "todo",
        "usage",
    ] {
        assert_boundaries(
            &root().join(format!("crates/builder-core/src/domain/{module}.rs")),
            &[
                &["rusqlite"],
                &["builder_store"],
                &["super", "store"],
                &["reqwest"],
                &["tokio"],
                &["console"],
                &["crossterm"],
                &["axum"],
            ],
        );
    }
}

#[test]
fn application_policy_does_not_depend_on_ui_or_remote_adapters() {
    // builder-app is the application: it never reaches a frontend, whether the
    // terminal, the remote host or the gateway, nor a terminal or server crate.
    let frontends = [
        "builder",
        "builder-gateway",
        "builder-remote-protocol",
        "axum",
        "console",
        "crossterm",
        "indicatif",
    ];
    for (_, package) in manifest_dependencies(&manifest("crates/builder-app")) {
        assert!(
            !frontends.contains(&package.as_str()),
            "builder-app must not depend on {package}"
        );
    }
    assert_boundaries(
        &root().join("crates/builder-app/src"),
        &[
            &["console"],
            &["crossterm"],
            &["indicatif"],
            &["axum"],
            &["builder_gateway"],
        ],
    );
    assert_boundaries(
        &root().join("src/remote"),
        &[
            &["crate", "terminal"],
            &["console"],
            &["crossterm"],
            &["indicatif"],
        ],
    );
    // Code-index policy requires embeddings, never the memory record runtime.
    // Test fixtures may construct MemoryRuntime to check compatibility.
    for file in rust_files(&root().join("crates/builder-app/src/code_index")) {
        if file.file_name().is_some_and(|name| name != "tests.rs") {
            assert_boundaries(&file, &[&["crate", "memory"]]);
        }
    }
}

/// The session service returns data to both frontends, the terminal and the
/// remote host, so it may use neither of them, their presentation, or the
/// crates they draw and serve with.
#[test]
fn session_service_does_not_depend_on_frontends() {
    assert_boundaries(
        &root().join("crates/builder-app/src/session"),
        &[
            &["builder", "terminal", "ui"],
            &["builder", "terminal", "input"],
            &["builder", "presentation"],
            &["builder", "remote"],
            &["console"],
            &["crossterm"],
            &["indicatif"],
            &["axum"],
            &["builder_gateway"],
        ],
    );
}

#[test]
fn application_code_reaches_storage_through_repository_ports() {
    for module in [
        "agent",
        "memory",
        "code_index",
        "research",
        "retrieval",
        "scheduling",
        "session",
    ] {
        for file in rust_files(&root().join("crates/builder-app/src").join(module)) {
            // Test modules may construct a real store.
            if file.ends_with("tests.rs") {
                continue;
            }
            let mut syntax = parse(&file);
            retain_production(&mut syntax.items);
            assert_syntax_boundaries(&file, &syntax, &[&["builder_store"]]);
        }
    }
}

#[test]
fn input_adapter_does_not_depend_on_provider_http_or_storage() {
    assert_boundaries(
        &root().join("src/terminal/input"),
        &[
            &["builder_provider"],
            &["reqwest"],
            &["rusqlite"],
            &["builder_store"],
            &["axum"],
            &["builder_gateway"],
        ],
    );
}

#[test]
fn workspace_dependencies_follow_the_inward_rule() {
    for entry in fs::read_dir(root().join("crates")).unwrap() {
        let manifest_path = entry.unwrap().path().join("Cargo.toml");
        let manifest: toml::Value =
            toml::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
        let name = manifest["package"]["name"].as_str().unwrap();
        // Each layer builds only on the layers inside it: the domain, then the
        // configuration, the store and the other infrastructure, then the
        // application. The frontends are the root package and the gateway.
        let allowed: &[&str] = match name {
            "builder-core" | "builder-remote-protocol" => &[],
            "builder-config" => &["builder-core"],
            "builder-store" => &["builder-core", "builder-config"],
            "builder-provider" | "builder-tools" | "builder-embedding" => {
                &["builder-core", "builder-config"]
            }
            // The application still names the concrete Store in places; drop
            // builder-store here once every caller goes through the domain's
            // repository traits.
            "builder-app" => &[
                "builder-core",
                "builder-config",
                "builder-store",
                "builder-provider",
                "builder-tools",
                "builder-embedding",
            ],
            "builder-gateway" => &["builder-remote-protocol"],
            _ => panic!("Declare the dependency boundary for new crate {name}"),
        };
        for (kind, package) in manifest_dependencies(&manifest) {
            if kind != "dev-dependencies"
                && (package == "builder" || package.starts_with("builder-"))
            {
                assert!(
                    allowed.contains(&package.as_str()),
                    "{name} must not depend on {package}"
                );
            }
        }
        for key in ["version", "edition", "license", "rust-version"] {
            assert_eq!(
                manifest["package"][key]["workspace"].as_bool(),
                Some(true),
                "{name} must inherit workspace {key}"
            );
        }
    }
}
