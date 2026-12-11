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

fn assert_boundaries(path: &Path, forbidden: &[&[&str]]) {
    for file in rust_files(path) {
        let syntax = syn::parse_file(&fs::read_to_string(&file).unwrap())
            .unwrap_or_else(|error| panic!("{}: {error}", file.display()));
        let mut dependencies = Dependencies::default();
        dependencies.visit_file(&syntax);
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
}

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

/// The packages a crate depends on outside its tests.
fn production_dependencies(manifest: &toml::Value) -> Vec<String> {
    manifest_dependencies(manifest)
        .into_iter()
        .filter(|(kind, _)| kind != "dev-dependencies")
        .map(|(_, package)| package)
        .collect()
}

#[test]
fn domain_values_do_not_depend_on_storage_or_adapters() {
    // The domain is the whole of builder-core. With none of these in its
    // manifest, no file in it, a new one included, can name them: the
    // compiler holds the line, as for builder-app. Its tests may use them.
    let adapters = [
        "rusqlite",
        "tokio",
        "reqwest",
        "axum",
        "clap",
        "console",
        "crossterm",
    ];
    for package in production_dependencies(&manifest("crates/builder-core")) {
        assert!(
            !adapters.contains(&package.as_str()) && !package.starts_with("builder"),
            "builder-core must not depend on {package}"
        );
    }
}

#[test]
fn only_the_store_depends_on_sqlite() {
    // Storage sits behind the domain's repository traits, carried out by
    // builder-store alone. Tests elsewhere may open a database to check one.
    let mut manifests = vec![("builder".to_owned(), manifest("."))];
    for entry in fs::read_dir(root().join("crates")).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let crate_manifest = manifest(&format!("crates/{name}"));
        manifests.push((name, crate_manifest));
    }
    for (name, manifest) in &manifests {
        if name != "builder-store" {
            assert!(
                !production_dependencies(manifest).contains(&"rusqlite".to_owned()),
                "{name} must reach storage through builder-store"
            );
        }
    }
}

#[test]
fn application_policy_does_not_depend_on_ui_or_remote_adapters() {
    // builder-app is the application: it never reaches a frontend, whether the
    // terminal, the remote host or the gateway, nor a terminal, command-line or
    // server crate. So the session service in it returns data that both the
    // terminal and the remote host present in their own way.
    let frontends = [
        "builder",
        "builder-gateway",
        "builder-remote-protocol",
        "axum",
        "clap",
        "console",
        "crossterm",
        "indicatif",
    ];
    // Not even in its tests: with none of them in its manifest, no file in it
    // can name them.
    for (_, package) in manifest_dependencies(&manifest("crates/builder-app")) {
        assert!(
            !frontends.contains(&package.as_str()),
            "builder-app must not depend on {package}"
        );
    }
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
            "builder-store" | "builder-provider" | "builder-tools" => {
                &["builder-core", "builder-config"]
            }
            // Embedding needs no configuration: the application hands it the
            // model's directory.
            "builder-embedding" => &["builder-core"],
            // The application reaches storage only through the domain's
            // repository traits; the frontends open the store and hand it in.
            // With no normal dependency on builder-store, production code in
            // builder-app cannot name it: the compiler holds the line.
            "builder-app" => &[
                "builder-core",
                "builder-config",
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
