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

/// Remove `#[cfg(test)]` items, in inline modules too, and the functions
/// named in `exempt`, so a rule can cover production code alone.
fn retain_production(items: &mut Vec<syn::Item>, exempt: &[&str]) {
    let test_only = |attrs: &[syn::Attribute]| {
        attrs.iter().any(|attr| {
            attr.path().is_ident("cfg")
                && attr
                    .parse_args::<syn::Ident>()
                    .is_ok_and(|ident| ident == "test")
        })
    };
    items.retain(|item| match item {
        syn::Item::Fn(function) => {
            !test_only(&function.attrs)
                && !exempt.contains(&function.sig.ident.to_string().as_str())
        }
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
            retain_production(items, exempt);
        }
    }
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
                &["crate", "store"],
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
    for module in ["agent", "memory", "code_index", "research", "retrieval"] {
        assert_boundaries(
            &root().join("src").join(module),
            &[
                &["crate", "ui"],
                &["crate", "input"],
                &["crate", "remote"],
                &["console"],
                &["crossterm"],
                &["indicatif"],
                &["axum"],
                &["builder_gateway"],
            ],
        );
    }
    assert_boundaries(
        &root().join("src/remote"),
        &[
            &["crate", "ui"],
            &["crate", "input"],
            &["console"],
            &["crossterm"],
            &["indicatif"],
        ],
    );
    // Code-index policy requires embeddings, never the memory record runtime.
    // Test fixtures may construct MemoryRuntime to check compatibility.
    for file in rust_files(&root().join("src/code_index")) {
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
        &root().join("src/session"),
        &[
            &["crate", "ui"],
            &["crate", "input"],
            &["crate", "presentation"],
            &["crate", "remote"],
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
    // Composition roots: they open the store, take its scheduler or session
    // lock, or restore session overrides, which are config-typed and so have
    // no port in the domain.
    let roots: &[(&str, &[&str])] = &[
        (
            "src/agent/startup.rs",
            &["saved_overrides", "resumed_overrides", "expire_images_in"],
        ),
        ("src/scheduler/mod.rs", &["serve", "execute"]),
    ];
    for module in [
        "agent",
        "memory",
        "code_index",
        "research",
        "retrieval",
        "scheduler",
    ] {
        for file in rust_files(&root().join("src").join(module)) {
            // Test modules may construct a real store. The schedule commands
            // are frontend code that only lives beside the scheduler.
            if file.ends_with("tests.rs") || file.ends_with("src/scheduler/commands.rs") {
                continue;
            }
            let exempt = roots
                .iter()
                .find(|(path, _)| file.ends_with(path))
                .map_or(&[][..], |(_, functions)| functions);
            let mut syntax = parse(&file);
            retain_production(&mut syntax.items, exempt);
            assert_syntax_boundaries(&file, &syntax, &[&["builder_core", "store"]]);
        }
    }
}

#[test]
fn input_adapter_does_not_depend_on_provider_http_or_storage() {
    assert_boundaries(
        &root().join("src/input"),
        &[
            &["builder_provider"],
            &["reqwest"],
            &["rusqlite"],
            &["builder_core", "store"],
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
        let allowed: &[&str] = match name {
            "builder-core" | "builder-remote-protocol" => &[],
            "builder-provider" | "builder-tools" | "builder-embedding" => &["builder-core"],
            "builder-gateway" => &["builder-remote-protocol"],
            _ => panic!("Declare the dependency boundary for new crate {name}"),
        };
        let mut tables = vec![manifest.as_table().unwrap()];
        if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
            tables.extend(targets.values().map(|target| target.as_table().unwrap()));
        }
        for table in tables {
            for kind in ["dependencies", "build-dependencies"] {
                if let Some(dependencies) = table.get(kind).and_then(toml::Value::as_table) {
                    for (alias, dependency) in dependencies {
                        let package = dependency
                            .get("package")
                            .and_then(toml::Value::as_str)
                            .unwrap_or(alias);
                        if package == "builder" || package.starts_with("builder-") {
                            assert!(
                                allowed.contains(&package),
                                "{name} must not depend on {package}"
                            );
                        }
                    }
                }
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
