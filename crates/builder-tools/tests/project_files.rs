//! Agents, commands, and skills read from a user's or a project's files: which
//! files are used, what is read from them, and why a file is skipped.
use builder_tools::extensions::{
    agents::AgentRegistry, commands::CommandRegistry, skills::SkillRegistry,
};
use std::{fs, path::Path};
use tempfile::TempDir;

/// The names found in a workspace, and the reasons given for files left out.
type Found = (Vec<String>, Vec<String>);

fn agents(workspace: &Path) -> Found {
    let found = AgentRegistry::discover_trusted(None, Some(workspace), true).unwrap();
    (
        found.list().iter().map(|a| a.name.clone()).collect(),
        found.warnings().iter().map(|w| w.reason.clone()).collect(),
    )
}

fn commands(workspace: &Path) -> Found {
    let found = CommandRegistry::discover_trusted(None, Some(workspace), true).unwrap();
    (
        found.list().iter().map(|c| c.name.clone()).collect(),
        found.warnings().iter().map(|w| w.reason.clone()).collect(),
    )
}

fn skills(workspace: &Path) -> Found {
    let found = SkillRegistry::discover_from_paths(None, Some(workspace)).unwrap();
    (
        found.list().iter().map(|s| s.name.clone()).collect(),
        found.warnings().iter().map(|w| w.reason.clone()).collect(),
    )
}

/// A workspace whose `.buildog` holds `files`.
fn workspace<C: AsRef<[u8]>>(files: &[(&str, C)]) -> TempDir {
    let workspace = tempfile::tempdir().unwrap();
    for (path, content) in files {
        let file = workspace.path().join(".buildog").join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, content).unwrap();
    }
    workspace
}

/// Every one of `cases` leaves its file out, for the reason beside it, and the
/// good file next to it in.
fn assert_skipped(
    read: fn(&Path) -> Found,
    path: &str,
    good: (&str, &str),
    cases: &[(Vec<u8>, &str)],
) {
    for (content, reason) in cases {
        let files = [(path, content.clone()), (good.0, good.1.into())];
        let workspace = workspace(&files);
        let (names, reasons) = read(workspace.path());
        let start = String::from_utf8_lossy(&content[..content.len().min(60)]).into_owned();
        assert_eq!(names, ["good"], "{start:?}");
        assert_eq!(reasons.len(), 1, "{start:?}: {reasons:?}");
        assert!(reasons[0].contains(reason), "{start:?}: {reasons:?}");
    }
}

#[test]
fn an_agent_file_that_cannot_be_used_is_left_out_with_a_reason() {
    let named = |name: &str| format!("---\nname: {name}\n---\nBody").into_bytes();
    assert_skipped(
        agents,
        "agents/bad.md",
        ("agents/good.md", "Body"),
        &[
            (b"---\nname: a\n".into(), "Unterminated YAML frontmatter"),
            (
                b"---\nnonsense\n---\nBody".into(),
                "Invalid YAML frontmatter line",
            ),
            (
                b"---\nread_only: maybe\n---\nBody".into(),
                "Invalid boolean",
            ),
            (
                b"---\ntools: []\n---\nBody".into(),
                "cannot be empty when specified",
            ),
            (named("-x"), "must start with an ASCII letter"),
            (named("a b"), "unsupported characters"),
            (named(&"x".repeat(65)), "length must be"),
            (b"---\nname: x\n---\n \n".into(), "body cannot be empty"),
            (vec![b'x'; 128 * 1024 + 1], "size limit"),
            (vec![0xff, 0xfe], "not valid UTF-8"),
        ],
    );
}

#[test]
fn a_command_file_that_cannot_be_used_is_left_out_with_a_reason() {
    let named = |name: &str| format!("---\nname: {name}\n---\nBody").into_bytes();
    assert_skipped(
        commands,
        "commands/bad.md",
        ("commands/good.md", "Body"),
        &[
            (b"---\nname: a\n".into(), "Unterminated YAML frontmatter"),
            (named("-x"), "must start with an ASCII letter"),
            (named("a b"), "unsupported characters"),
            (named(&"x".repeat(65)), "Invalid command name length"),
            (b"---\nname: x\n---\n \n".into(), "body is empty"),
            (vec![b'x'; 128 * 1024 + 1], "size limit"),
            (vec![0xff, 0xfe], "not valid UTF-8"),
        ],
    );
}

#[test]
fn a_skill_file_that_cannot_be_used_is_left_out_with_a_reason() {
    let named = |name: &str| format!("---\nname: {name}\ndescription: D\n---\n").into_bytes();
    assert_skipped(
        skills,
        "skills/bad/SKILL.md",
        ("skills/good/SKILL.md", "---\ndescription: D\n---\nBody"),
        &[
            (b"Body".into(), "must begin with YAML frontmatter"),
            (b"---\nname: a\n".into(), "Unterminated YAML frontmatter"),
            (
                b"---\nnonsense\n---\n".into(),
                "Invalid YAML frontmatter line",
            ),
            (
                b"---\nname: a\n---\n".into(),
                "Missing non-empty 'description'",
            ),
            (named("a..b"), "cannot contain '..'"),
            (named("a b"), "may only contain"),
            (named(&"x".repeat(65)), "must be 1..=64"),
            (vec![b'x'; 256 * 1024 + 1], "size limit"),
            (vec![0xff, 0xfe], "not valid UTF-8"),
        ],
    );
}

#[test]
fn only_so_many_files_are_read() {
    for (read, directory, limit, suffix) in [
        (agents as fn(&Path) -> Found, "agents", 64, ".md"),
        (commands, "commands", 128, ".md"),
        (skills, "skills", 256, "/SKILL.md"),
    ] {
        let paths: Vec<String> = (0..limit + 2)
            .map(|i| format!("{directory}/n{i:03}{suffix}"))
            .collect();
        let files: Vec<_> = paths
            .iter()
            .map(|path| (path.as_str(), "---\ndescription: D\n---\nBody"))
            .collect();
        let workspace = workspace(&files);
        let (names, reasons) = read(workspace.path());
        assert_eq!(names.len(), limit, "{directory}");
        assert_eq!(reasons.len(), 1, "{directory}: {reasons:?}");
        assert!(reasons[0].contains("limit"), "{reasons:?}");
    }
}

#[test]
fn what_is_not_a_definition_is_passed_over_silently() {
    let workspace = workspace(&[
        ("agents/notes.txt", "x"),
        ("agents/nested/a.md", "x"),
        ("commands/notes.txt", "x"),
        ("commands/1/2/3/4/ok.md", "x"),
        ("commands/1/2/3/4/5/deep.md", "x"),
        ("skills/README.md", "x"),
        ("skills/empty/other.md", "x"),
    ]);
    assert_eq!(agents(workspace.path()), (vec![], vec![]));
    assert_eq!(
        commands(workspace.path()),
        (vec!["1:2:3:4:ok".into()], vec![])
    );
    assert_eq!(skills(workspace.path()), (vec![], vec![]));

    // Nothing there, or a file where the directory should be.
    let bare = tempfile::tempdir().unwrap();
    fs::create_dir(bare.path().join(".buildog")).unwrap();
    for (read, directory) in [
        (agents as fn(&Path) -> Found, "agents"),
        (commands, "commands"),
        (skills, "skills"),
    ] {
        assert_eq!(read(bare.path()), (vec![], vec![]));
        fs::write(bare.path().join(".buildog").join(directory), "x").unwrap();
        assert_eq!(read(bare.path()), (vec![], vec![]));
    }
}

#[cfg(unix)]
#[test]
fn a_link_is_refused_at_every_level() {
    use std::os::unix::fs::symlink;
    let definition = "---\ndescription: D\n---\nBody";
    let real = workspace(&[
        ("agents/a.md", definition),
        ("commands/a.md", definition),
        ("skills/a/SKILL.md", definition),
    ]);
    let real = real.path().join(".buildog");
    for (read, directory, entry) in [
        (agents as fn(&Path) -> Found, "agents", "a.md"),
        (commands, "commands", "a.md"),
        (skills, "skills", "a"),
    ] {
        assert_eq!(read(real.parent().unwrap()).0, ["a"]);
        for link in [".buildog", directory, entry] {
            let other = tempfile::tempdir().unwrap();
            let container = other.path().join(".buildog");
            if link == ".buildog" {
                symlink(&real, &container).unwrap();
            } else if link == directory {
                fs::create_dir(&container).unwrap();
                symlink(real.join(directory), container.join(directory)).unwrap();
            } else {
                fs::create_dir_all(container.join(directory)).unwrap();
                let path = Path::new(directory).join(entry);
                symlink(real.join(&path), container.join(&path)).unwrap();
            }
            let (names, reasons) = read(other.path());
            assert!(names.is_empty(), "{directory} by {link}: {names:?}");
            assert_eq!(reasons.len(), 1, "{directory} by {link}: {reasons:?}");
            assert!(reasons[0].contains("symlink"), "{reasons:?}");
        }
    }
}

#[test]
fn an_agent_takes_its_settings_in_any_usual_form() {
    let workspace = workspace(&[
        (
            "agents/block.md",
            "\u{feff}---\r\n# who\r\nname: \"Block\"\r\nhooks:\r\n  - x: 1\r\n\r\ndescription: 'Reads  code'\r\n\
             tools:\r\n  # reading\r\n  - read_file\r\n\r\n  - 'search'\r\n    more\r\n  -\r\nread-only: No\r\n...\r\nBody\r\n",
        ),
        (
            "agents/commas.md",
            "---\nmodel: fast\ntools: read_file, \"search\", , read_file\nreadonly: yes\n---\nBody",
        ),
        (
            "agents/quoted-both.md",
            "---\ntools: \"read_file\", \"search\"\n---\nBody",
        ),
        (
            "agents/quoted-first.md",
            "---\ntools: \"read_file\", search\n---\nBody",
        ),
        ("agents/plain.md", "Just a prompt."),
    ]);
    let found = AgentRegistry::discover_trusted(None, Some(workspace.path()), true).unwrap();
    assert_eq!(found.warnings(), []);
    let tools = |name: &str| found.get(name).unwrap().tools.clone().unwrap_or_default();
    let block = found.get("BLOCK").unwrap();
    assert_eq!(block.description, "Reads code");
    assert!(!block.read_only);
    assert_eq!(tools("block"), ["read_file", "search"]);
    assert_eq!(tools("commas"), ["read_file", "search"]);
    assert_eq!(tools("quoted-both"), ["read_file", "search"]);
    assert_eq!(tools("quoted-first"), ["read_file", "search"]);
    let plain = found.get("plain").unwrap();
    assert_eq!((plain.read_only, plain.tools.is_none()), (true, true));
    assert_eq!(plain.system_prompt, "Just a prompt.");
    assert_eq!(plain.display_path, ".buildog/agents/plain.md");
    assert_eq!(plain.scope.to_string(), "workspace:.buildog");

    let catalog = found.render_catalog().unwrap();
    for line in [
        "- **@block** [worktree-capable]: Reads code [tools: read_file, search]",
        "- **@commas** [read-only]: Custom subagent persona 'commas' (model: fast) [tools: read_file, search]",
        "- **@plain** [read-only]: Custom subagent persona 'plain'",
    ] {
        assert!(catalog.lines().any(|l| l == line), "{line}\n{catalog}");
    }
    for (description, prompt, agent) in [
        ("plain", "", Some("plain")),
        ("@plain, look", "", Some("plain")),
        ("@", "@", None),
        ("@nobody", "do it", None),
        ("read it all", "do it", None),
    ] {
        let resolved = found.resolve_for_call(description, prompt);
        assert_eq!(resolved.map(|a| a.name.as_str()), agent, "{description}");
    }
    let none = AgentRegistry::empty();
    assert!(none.render_catalog().is_none() && none.resolve_for_call("a", "").is_none());
}

#[test]
fn a_command_takes_its_settings_and_arguments_in_any_usual_form() {
    let home = tempfile::tempdir().unwrap();
    fs::create_dir(home.path().join("commands")).unwrap();
    fs::write(home.path().join("commands/mine.md"), "# Mine\nDo $1").unwrap();
    let workspace = workspace(&[
        (
            "commands/full.md",
            "\u{feff}---\r\n# about\r\nname: fix\r\ndescription:\r\nargument-hint: '<file>  <why>'\r\n  nested: x\r\nother: y\r\n---\r\n\r\n## Fix it\r\nNow",
        ),
        ("commands/hashes.md", "###\nText"),
    ]);
    let found =
        CommandRegistry::discover_trusted(Some(home.path()), Some(workspace.path()), true).unwrap();
    assert_eq!(found.warnings(), []);
    let fix = found.get("/fix").unwrap();
    assert_eq!(fix.description, "Fix it");
    assert_eq!(fix.argument_hint.as_deref(), Some("<file> <why>"));
    assert_eq!(fix.scope.to_string(), "workspace:.buildog");
    assert_eq!(found.get("hashes").unwrap().description, "Custom command");
    let mine = found.get("mine").unwrap();
    assert_eq!(mine.scope.to_string(), "user");
    for (line, expanded) in [
        (r#"/mine 'a b' c"#, Some("# Mine\nDo a b")),
        (r#"/mine "a \"b\"" c"#, Some("# Mine\nDo a \"b\"")),
        (r"/mine a\ b c", Some("# Mine\nDo a b")),
        ("/mine ''", Some("# Mine\nDo ")),
        ("/", None),
        ("mine", None),
        ("/nothing", None),
    ] {
        let result = found.match_and_expand(line).map(|(_, text)| text);
        assert_eq!(result.as_deref(), expanded, "{line}");
    }
    let expand = builder_tools::extensions::commands::expand_template;
    for (template, expanded) in [
        ("$ARGUMENTS_X ${ARGUMENTS}", "$ARGUMENTS_X a b"),
        ("$0 ${0} ${x} ${1 $1", "$0 ${0} ${x} ${1 a"),
        ("${2}é$", "bé$"),
    ] {
        assert_eq!(expand(template, " a b "), expanded, "{template}");
    }
}

#[test]
fn a_skill_takes_its_settings_in_any_usual_form() {
    let long = format!("---\ndescription: D\n---\n{}", "word ".repeat(10_000));
    let workspace = workspace(&[
        (
            "skills/folded/SKILL.md",
            "\u{feff}---\r\n# about\r\nlicense:\r\n  - MIT\r\n\r\ndescription: >-\r\n  Cuts a\r\n\r\n  release.\r\n\r\n\
             tags:\r\n  # two\r\n  - ship\r\n    more\r\n  - \"a\\tb\\\"\\\\\\q\"\r\n\r\nglobs: '*.toml'\r\n---\r\nSteps\r\n",
        ),
        (
            "skills/literal/SKILL.md",
            "---\nname: ''\ndescription: |\n  One\n    two\nglobs: [\"a,b\", 'it''s', , c]\ntags:\n---\nSteps",
        ),
        ("skills/long/SKILL.md", &long),
        ("skills/long/scripts/a/b/c/deep.sh", "x"),
        ("skills/long/scripts/a/b/c/d/deeper.sh", "x"),
        ("skills/long/other/unlisted.md", "x"),
    ]);
    let found = SkillRegistry::discover_from_paths(None, Some(workspace.path())).unwrap();
    assert_eq!(found.warnings(), []);
    let folded = found.get("folded").unwrap();
    assert_eq!(folded.description, "Cuts a release.");
    assert_eq!(folded.tags, ["ship", "a b\"\\\\q"]);
    assert_eq!(folded.globs, ["*.toml"]);
    let literal = found.get("literal").unwrap();
    assert_eq!(literal.description, "One two");
    assert_eq!(literal.globs, ["a,b", "it's", "c"]);
    assert!(literal.tags.is_empty());

    let shown = found.load_skill("folded").unwrap().render();
    assert!(shown.contains("(workspace:.buildog)"), "{shown}");
    assert!(shown.contains("\nGlobs: *.toml"), "{shown}");
    assert!(shown.ends_with("## Instructions\nSteps"), "{shown}");
    let long = found.load_skill("long").unwrap();
    assert_eq!(long.companion_files, ["scripts/a/b/c/deep.sh"]);
    assert!(long.render().contains("[skill body truncated at"));

    let error = found.load_skill("nope").unwrap_err().to_string();
    assert!(error.contains("folded, literal, long"), "{error}");
    let none = SkillRegistry::empty();
    let error = none.load_skill("nope").unwrap_err().to_string();
    assert!(error.contains("no skills are currently"), "{error}");
    assert!(none.is_empty() && none.render_catalog().is_none());
}
