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

fn has_cfg_test(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if !attr.path().is_ident("cfg") {
            return false;
        }
        let mut is_test = false;
        let _ = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("test") {
                is_test = true;
            } else if meta.path.is_ident("all") {
                let _ = meta.parse_nested_meta(|inner| {
                    if inner.path.is_ident("test") {
                        is_test = true;
                    }
                    Ok(())
                });
            }
            Ok(())
        });
        is_test
    })
}

fn item_attrs(item: &syn::Item) -> &[syn::Attribute] {
    match item {
        syn::Item::Const(i) => &i.attrs,
        syn::Item::Enum(i) => &i.attrs,
        syn::Item::ExternCrate(i) => &i.attrs,
        syn::Item::Fn(i) => &i.attrs,
        syn::Item::ForeignMod(i) => &i.attrs,
        syn::Item::Impl(i) => &i.attrs,
        syn::Item::Macro(i) => &i.attrs,
        syn::Item::Mod(i) => &i.attrs,
        syn::Item::Static(i) => &i.attrs,
        syn::Item::Struct(i) => &i.attrs,
        syn::Item::Trait(i) => &i.attrs,
        syn::Item::TraitAlias(i) => &i.attrs,
        syn::Item::Type(i) => &i.attrs,
        syn::Item::Union(i) => &i.attrs,
        syn::Item::Use(i) => &i.attrs,
        _ => &[],
    }
}

#[derive(Default)]
struct Dependencies {
    paths: Vec<Vec<String>>,
    methods: Vec<String>,
    skip_cfg_test: bool,
}

impl Dependencies {
    fn production_only() -> Self {
        Self {
            paths: Vec::new(),
            methods: Vec::new(),
            skip_cfg_test: true,
        }
    }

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
                self.paths.push(path);
            }
            syn::UseTree::Rename(rename) => {
                let mut path = prefix.to_vec();
                path.push(rename.ident.to_string());
                self.paths.push(path);
            }
            syn::UseTree::Glob(_) => self.paths.push(prefix.to_vec()),
        }
    }
}

impl<'ast> Visit<'ast> for Dependencies {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        if self.skip_cfg_test && has_cfg_test(item_attrs(item)) {
            return;
        }
        syn::visit::visit_item(self, item);
    }

    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        self.use_tree(&item.tree, &[]);
    }

    fn visit_item_extern_crate(&mut self, item: &'ast syn::ItemExternCrate) {
        self.paths.push(vec![item.ident.to_string()]);
        syn::visit::visit_item_extern_crate(self, item);
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        self.paths.push(
            path.segments
                .iter()
                .map(|part| part.ident.to_string())
                .collect(),
        );
        syn::visit::visit_path(self, path);
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        self.methods.push(call.method.to_string());
        syn::visit::visit_expr_method_call(self, call);
    }
}

fn assert_no_forbidden_paths(file: &Path, dependencies: &Dependencies, forbidden: &[&[&str]]) {
    for dependency in &dependencies.paths {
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

fn assert_boundaries(path: &Path, forbidden: &[&[&str]]) {
    for file in rust_files(path) {
        let syntax = syn::parse_file(&fs::read_to_string(&file).unwrap())
            .unwrap_or_else(|error| panic!("{}: {error}", file.display()));
        let mut dependencies = Dependencies::default();
        dependencies.visit_file(&syntax);
        assert_no_forbidden_paths(&file, &dependencies, forbidden);
    }
}

fn assert_production_boundaries(
    path: &Path,
    forbidden_paths: &[&[&str]],
    forbidden_methods: &[&str],
) {
    for file in rust_files(path) {
        let syntax = syn::parse_file(&fs::read_to_string(&file).unwrap())
            .unwrap_or_else(|error| panic!("{}: {error}", file.display()));
        let mut dependencies = Dependencies::production_only();
        dependencies.visit_file(&syntax);
        assert_no_forbidden_paths(&file, &dependencies, forbidden_paths);
        for method in &dependencies.methods {
            assert!(
                !forbidden_methods.contains(&method.as_str()),
                "{} crosses an architecture boundary via .{method}()",
                file.display(),
            );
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
        "indicatif",
    ];
    for package in production_dependencies(&manifest("crates/builder-core")) {
        assert!(
            !adapters.contains(&package.as_str()) && !package.starts_with("builder"),
            "builder-core must not depend on {package}"
        );
    }
}

#[test]
fn domain_production_code_does_not_perform_os_io() {
    // Domain logic in builder-core stays pure: filesystem, process and network
    // I/O belong in outer infrastructure or application adapters.
    assert_production_boundaries(
        &root().join("crates/builder-core/src"),
        &[&["std", "fs"], &["std", "process"], &["std", "net"]],
        &[
            "is_dir",
            "is_file",
            "exists",
            "try_exists",
            "metadata",
            "symlink_metadata",
            "read_dir",
            "read_link",
            "canonicalize",
        ],
    );
}

#[test]
fn config_does_not_depend_on_runtime_network_storage_or_ui_adapters() {
    // Configuration loads and validates settings without pulling in async
    // runtimes, HTTP/server layers, CLI/terminal crates, or SQLite.
    let adapters = [
        "tokio",
        "reqwest",
        "axum",
        "clap",
        "console",
        "crossterm",
        "indicatif",
        "rusqlite",
    ];
    for package in production_dependencies(&manifest("crates/builder-config")) {
        assert!(
            !adapters.contains(&package.as_str()),
            "builder-config must not depend on {package}"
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
    // Code-index policy requires embeddings and the session journal, never the
    // memory record runtime or memory domain port. Test fixtures may construct
    // MemoryRuntime to check compatibility.
    for file in rust_files(&root().join("crates/builder-app/src/code_index")) {
        if file.file_name().is_some_and(|name| name != "tests.rs") {
            assert_boundaries(
                &file,
                &[&["crate", "memory"], &["builder_core", "domain", "memory"]],
            );
        }
    }
    // Shared retrieval helpers sit strictly below code_index, memory and
    // research so no cycle forms back into a bounded context.
    assert_boundaries(
        &root().join("crates/builder-app/src/retrieval"),
        &[
            &["crate", "code_index"],
            &["crate", "memory"],
            &["crate", "research"],
        ],
    );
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
            "builder-desktop" => &[
                "builder-core",
                "builder-config",
                "builder-store",
                "builder-provider",
                "builder-tools",
                "builder-app",
                "builder-remote-protocol",
            ],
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

#[test]
fn ast_boundary_visitor_catches_extern_crate_and_respects_cfg_test() {
    let syntax = syn::parse_file(
        r#"
        extern crate tokio;
        extern crate reqwest as http;
        use std::{fs, net::TcpStream};

        fn prod(p: &std::path::Path) {
            let _ = p.is_dir();
        }

        #[cfg(test)]
        mod tests {
            use std::process::Command;
            fn helper(p: &std::path::Path) {
                let _ = p.is_file();
                let _ = Command::new("echo");
            }
        }
        "#,
    )
    .unwrap();

    let mut prod = Dependencies::production_only();
    prod.visit_file(&syntax);
    assert!(prod.paths.contains(&vec!["tokio".to_owned()]));
    assert!(prod.paths.contains(&vec!["reqwest".to_owned()]));
    assert!(
        prod.paths
            .contains(&vec!["std".to_owned(), "fs".to_owned()])
    );
    assert!(prod.paths.contains(&vec![
        "std".to_owned(),
        "net".to_owned(),
        "TcpStream".to_owned()
    ]));
    assert!(prod.methods.contains(&"is_dir".to_owned()));
    assert!(
        !prod
            .paths
            .iter()
            .any(|p| p.starts_with(&["std".to_owned(), "process".to_owned()]))
    );
    assert!(!prod.methods.contains(&"is_file".to_owned()));

    let mut all = Dependencies::default();
    all.visit_file(&syntax);
    assert!(
        all.paths
            .iter()
            .any(|p| p.starts_with(&["std".to_owned(), "process".to_owned()]))
    );
    assert!(all.methods.contains(&"is_file".to_owned()));
}
