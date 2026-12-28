#[cfg(unix)]
use super::reader::MAX_GATED_BYTES;
use super::{
    Gate, Gated, HOOKS_FILE, MCP_FILE, Refusal, TrustChange, TrustState, TrustedWorkspace,
    escape_untrusted, gated_files, is_gated_path, is_protected_git_path, policy::fingerprint_of,
};
use crate::{Config, PROJECT_FILES};
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::Path;

fn workspace_with(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (relative, content) in files {
        let path = dir.path().join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }
    dir
}

fn gate(root: &Path, trusted: &[TrustedWorkspace]) -> Gate {
    Gate::read(root, trusted).unwrap()
}

fn fingerprint(root: &Path) -> String {
    gate(root, &[]).fingerprint().to_owned()
}

fn state(root: &Path, trusted: &[TrustedWorkspace]) -> TrustState {
    gate(root, trusted).state()
}

fn pinned(root: &Path) -> Vec<TrustedWorkspace> {
    vec![gate(root, &[]).pin()]
}

#[test]
fn the_fingerprint_is_stable_and_follows_every_gated_file_being_added_or_removed() {
    let dir = workspace_with(&[]);
    let empty = fingerprint(dir.path());
    assert_eq!(empty, fingerprint(dir.path()));
    for file in gated_files() {
        let path = dir.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "x").unwrap();
        assert_ne!(empty, fingerprint(dir.path()), "adding {file}");
        std::fs::remove_file(&path).unwrap();
        assert_eq!(empty, fingerprint(dir.path()), "removing {file}");
    }
}

#[test]
fn the_fingerprint_algorithm_is_the_one_existing_pins_were_made_with() {
    // Reference values computed outside this code, from the definition:
    // sha256 over (len, name, 0 | 1 + sha256(content)) of the sorted files.
    // A pin written before the gate existed must keep matching; change
    // these only if every existing pin is meant to go stale.
    assert_eq!(
        fingerprint(workspace_with(&[]).path()),
        "6ffce58e7a4dbe7d4b52cde164fe3734eaebcbb1413ee95b08c9faa279f4023d"
    );
    assert_eq!(
        fingerprint(workspace_with(&[(MCP_FILE, "{}")]).path()),
        "9cde729d487d1cd6ef2dbb2c05d348100de0ccfc0681420501a84926f70fd5dc"
    );
}

#[test]
fn an_edit_an_empty_file_and_a_removal_all_differ() {
    let dir = workspace_with(&[(MCP_FILE, "{}")]);
    let original = fingerprint(dir.path());
    std::fs::write(dir.path().join(MCP_FILE), "{ }").unwrap();
    let edited = fingerprint(dir.path());
    std::fs::write(dir.path().join(MCP_FILE), "").unwrap();
    let empty = fingerprint(dir.path());
    std::fs::remove_file(dir.path().join(MCP_FILE)).unwrap();
    let absent = fingerprint(dir.path());
    let all = [original, edited, empty, absent];
    for (index, digest) in all.iter().enumerate() {
        assert!(
            !all[..index].contains(digest),
            "{index} repeats an earlier state"
        );
    }
}

#[test]
fn the_same_content_in_a_different_file_is_a_different_fingerprint() {
    let hooks = workspace_with(&[(HOOKS_FILE, "x")]);
    let mcp = workspace_with(&[(MCP_FILE, "x")]);
    assert_ne!(fingerprint(hooks.path()), fingerprint(mcp.path()));
}

#[test]
fn files_outside_the_gate_do_not_change_the_fingerprint() {
    let dir = workspace_with(&[(HOOKS_FILE, "a")]);
    let before = fingerprint(dir.path());
    std::fs::write(dir.path().join("README.md"), "hello").unwrap();
    std::fs::write(dir.path().join(".builder/notes.txt"), "hello").unwrap();
    assert_eq!(before, fingerprint(dir.path()));
}

#[test]
fn a_gate_holds_the_bytes_it_read_whatever_the_files_say_later() {
    let dir = workspace_with(&[(HOOKS_FILE, "benign")]);
    let root = dunce::canonicalize(dir.path()).unwrap();
    let read = gate(&root, &[TrustedWorkspace::Path(root.clone())]);
    let before = read.fingerprint().to_owned();
    std::fs::write(root.join(HOOKS_FILE), "swapped").unwrap();
    std::fs::write(root.join(MCP_FILE), "{}").unwrap();
    assert_eq!(read.honored(HOOKS_FILE), &Gated::Bytes(b"benign".to_vec()));
    assert_eq!(read.honored(MCP_FILE), &Gated::Absent);
    assert_eq!(read.fingerprint(), before);
    assert_eq!(read.present(), [HOOKS_FILE]);
}

#[test]
fn an_untrusted_gate_honors_nothing_but_still_shows_what_it_found() {
    let dir = workspace_with(&[(HOOKS_FILE, "a")]);
    let read = gate(dir.path(), &[]);
    assert_eq!(read.honored(HOOKS_FILE), &Gated::Absent);
    assert_eq!(read.file(HOOKS_FILE), &Gated::Bytes(b"a".to_vec()));
}

/// A thread swaps `.builder` between a real directory and a link to a
/// directory outside the workspace while this one reads the gate. A read
/// may find the file or not, but it must never return the outside bytes.
/// Before the path was opened component by component this accepted them
/// about once a second.
#[cfg(unix)]
#[test]
fn a_directory_swapped_for_a_link_while_reading_is_never_followed() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let outside = workspace_with(&[("hooks.toml", "OUTSIDE")]);
    let dir = workspace_with(&[(HOOKS_FILE, "INSIDE")]);
    let root = dunce::canonicalize(dir.path()).unwrap();
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let swapper = {
        let (root, outside, stop) = (root.clone(), outside.path().to_owned(), stop.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let _ = std::fs::rename(root.join(".builder"), root.join(".real"));
                let _ = std::os::unix::fs::symlink(&outside, root.join(".builder"));
                let _ = std::fs::remove_file(root.join(".builder"));
                let _ = std::fs::rename(root.join(".real"), root.join(".builder"));
            }
        })
    };
    let started = std::time::Instant::now();
    let (mut reads, mut escaped) = (0, 0);
    while started.elapsed() < std::time::Duration::from_millis(1500) {
        if let Gated::Bytes(bytes) = Gate::read(&root, &[]).unwrap().file(HOOKS_FILE)
            && bytes != b"INSIDE"
        {
            escaped += 1;
        }
        reads += 1;
    }
    stop.store(true, Ordering::Relaxed);
    swapper.join().unwrap();
    assert_eq!(
        escaped, 0,
        "{escaped} of {reads} reads followed the swapped link"
    );
}

#[cfg(unix)]
#[test]
fn gated_paths_are_never_followed_through_links_nor_read_unbounded() {
    use std::os::unix::fs::symlink;
    let outside = workspace_with(&[("secret", "outside the workspace")]);
    let dir = workspace_with(&[]);
    std::fs::create_dir(dir.path().join(".builder")).unwrap();
    symlink(
        outside.path().join("secret"),
        dir.path().join(".builder/hooks.toml"),
    )
    .unwrap();
    symlink("/dev/zero", dir.path().join(".builder.toml")).unwrap();
    let read = gate(dir.path(), &[]);
    for file in [HOOKS_FILE, ".builder.toml"] {
        let Gated::Refused(why) = read.file(file) else {
            panic!("{file} was read: {:?}", read.file(file));
        };
        assert_eq!(*why, Refusal::Symlink);
    }
    assert!(
        read.present().contains(&HOOKS_FILE),
        "a refused file is present"
    );

    // A linked directory is not followed either.
    let linked = workspace_with(&[]);
    symlink(outside.path(), linked.path().join(".builder")).unwrap();
    std::fs::write(outside.path().join("hooks.toml"), "x").unwrap();
    assert!(matches!(
        gate(linked.path(), &[]).file(HOOKS_FILE),
        Gated::Refused(_)
    ));

    // A directory where a file belongs and a file over the limit are refused.
    let heavy = workspace_with(&[]);
    std::fs::create_dir(heavy.path().join(".builder.toml")).unwrap();
    std::fs::create_dir(heavy.path().join(".builder")).unwrap();
    std::fs::write(
        heavy.path().join(MCP_FILE),
        vec![b' '; MAX_GATED_BYTES as usize + 1],
    )
    .unwrap();
    let read = gate(heavy.path(), &[]);
    assert!(matches!(read.file(".builder.toml"), Gated::Refused(_)));
    assert_eq!(read.file(MCP_FILE), &Gated::Refused(Refusal::TooLarge));
    // A file at exactly the limit is read.
    std::fs::write(
        heavy.path().join(MCP_FILE),
        vec![b' '; MAX_GATED_BYTES as usize],
    )
    .unwrap();
    assert!(matches!(
        gate(heavy.path(), &[]).file(MCP_FILE),
        Gated::Bytes(bytes) if bytes.len() as u64 == MAX_GATED_BYTES
    ));
}

#[test]
fn a_refused_file_changes_the_fingerprint_and_is_never_text_for_a_loader() {
    let dir = workspace_with(&[]);
    let empty = fingerprint(dir.path());
    std::fs::create_dir(dir.path().join(".builder.toml")).unwrap();
    let read = gate(dir.path(), &[]);
    assert_ne!(read.fingerprint(), empty);
    let error = read
        .file(".builder.toml")
        .text(".builder.toml")
        .unwrap_err();
    assert!(format!("{error}").contains("not a regular file"), "{error}");
    assert!(Gated::Bytes(vec![0xff]).text("x").is_err());
    assert_eq!(Gated::Absent.text("x").unwrap(), None);
}

#[test]
fn a_refusal_hashes_a_fixed_code_that_no_file_content_can_collide_with() {
    // A regular file whose bytes spell out the old prose hashed the same
    // as a refused one; now a refusal has its own tag.
    let linked = workspace_with(&[]);
    std::fs::create_dir(linked.path().join(".builder")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("/dev/null", linked.path().join(MCP_FILE)).unwrap();
    #[cfg(unix)]
    {
        let lookalike = workspace_with(&[(
            MCP_FILE,
            "refused: is a symbolic link, which is not followed",
        )]);
        assert_ne!(fingerprint(linked.path()), fingerprint(lookalike.path()));
    }
    // The fingerprint depends on the kind, not the wording: two files
    // refused for the same reason in different places hash alike.
    let fp = |gated: Gated| fingerprint_of(&[(MCP_FILE, gated)]);
    assert_eq!(
        fp(Gated::Refused(Refusal::Unreadable(
            ErrorKind::PermissionDenied
        ))),
        fp(Gated::Refused(Refusal::Unreadable(ErrorKind::TimedOut)))
    );
    let kinds = [
        Refusal::Symlink,
        Refusal::NotAFile,
        Refusal::ParentNotADirectory,
        Refusal::TooLarge,
        Refusal::Unreadable(ErrorKind::Other),
        Refusal::Changed,
    ];
    for (i, a) in kinds.iter().enumerate() {
        for b in &kinds[..i] {
            assert_ne!(fp(Gated::Refused(*a)), fp(Gated::Refused(*b)));
        }
    }
}

#[cfg(unix)]
#[test]
fn a_pin_made_before_a_gated_file_became_a_link_goes_stale() {
    let dir = workspace_with(&[(HOOKS_FILE, "a")]);
    let root = dunce::canonicalize(dir.path()).unwrap();
    let entries = pinned(&root);
    std::fs::remove_file(root.join(HOOKS_FILE)).unwrap();
    std::fs::write(root.join("elsewhere"), "a").unwrap();
    std::os::unix::fs::symlink(root.join("elsewhere"), root.join(HOOKS_FILE)).unwrap();
    assert_eq!(state(&root, &entries), TrustState::Changed);
}

#[test]
fn a_parent_that_is_not_a_directory_is_refused_not_absent() {
    let dir = workspace_with(&[]);
    std::fs::write(dir.path().join(".builder"), "a file").unwrap();
    let read = gate(dir.path(), &[]);
    assert_eq!(
        read.file(HOOKS_FILE),
        &Gated::Refused(Refusal::ParentNotADirectory)
    );
    assert!(read.notice().is_some());
}

#[test]
fn escaping_is_injective_and_leaves_only_printable_ascii() {
    // A real escape and text that looks like one stay apart.
    assert_eq!(escape_untrusted("a\u{1b}b"), r"a\u{1b}b");
    assert_eq!(escape_untrusted(r"a\u{1b}b"), r"a\\u{1b}b");
    assert_eq!(escape_untrusted(r"C:\users"), r"C:\\users");
    assert_ne!(
        escape_untrusted("\\\u{202e}"),
        escape_untrusted(r"\\u{202e}")
    );
    assert_ne!(escape_untrusted("\u{202e}"), escape_untrusted(r"\u{202e}"));
    // Every scalar value: combining marks, format, bidi, spaces, private
    // use, unassigned, letters and all.
    for code in 0..=0x10FFFFu32 {
        let Some(c) = char::from_u32(code) else {
            continue;
        };
        let shown = escape_untrusted(&c.to_string());
        assert!(
            shown.chars().all(|c| c.is_ascii_graphic() || c == ' '),
            "U+{code:04X} leaves {shown:?}"
        );
    }
    for code in [
        0x338u32, 0x1D173, 0x13430, 0x1BCA0, 0xFFFC, 0x202E, 0x200B, 0xE000,
    ] {
        let c = char::from_u32(code).unwrap().to_string();
        assert_eq!(escape_untrusted(&c), format!("\\u{{{code:x}}}"));
    }
}

#[test]
fn every_gated_file_is_a_protected_path_and_other_files_are_not() {
    for file in gated_files() {
        assert!(is_gated_path(Path::new(file)), "{file}");
        assert!(is_gated_path(Path::new(&format!("./{file}"))), "./{file}");
    }
    assert!(is_gated_path(Path::new(".builder/backups/x")));
    assert!(!is_gated_path(Path::new("src/.builder.toml")));
    assert!(!is_gated_path(Path::new(".builder.toml.bak")));
    assert!(!is_gated_path(Path::new("README.md")));
    for file in [
        ".BUILDER/hooks.toml",
        ".Builder.toml",
        ".builder.TOML",
        ".Builder/x",
    ] {
        assert!(is_gated_path(Path::new(file)), "{file}");
    }
    for path in [
        ".git/config",
        ".GIT/Config",
        ".git/hooks/pre-commit",
        ".Git/HOOKS",
        ".git/info/attributes",
        ".git/INFO/Attributes",
    ] {
        assert!(is_protected_git_path(Path::new(path)), "{path}");
    }
    for path in [".git/info/exclude", ".git/HEAD", "src/.git/config", ".git"] {
        assert!(!is_protected_git_path(Path::new(path)), "{path}");
    }
    assert!(!is_gated_path(Path::new("")));

    // ParentDir segments must be normalized, and escaping traversals rejected.
    assert!(is_gated_path(Path::new("foo/../.builder/hooks.toml")));
    assert!(is_gated_path(Path::new("a/b/../../.builder.toml")));
    assert!(is_gated_path(Path::new("../.builder/hooks.toml")));
    assert!(!is_gated_path(Path::new("src/foo/../bar.rs")));
    assert!(is_protected_git_path(Path::new("foo/../.git/config")));
    assert!(is_protected_git_path(Path::new(
        "foo/../.git/hooks/pre-commit"
    )));
    assert!(is_protected_git_path(Path::new("../.git/config")));
    assert!(!is_protected_git_path(Path::new("src/foo/../bar.rs")));
}

#[test]
fn a_plain_path_trusts_by_path_whatever_the_files_say() {
    let dir = workspace_with(&[(HOOKS_FILE, "a")]);
    let root = dunce::canonicalize(dir.path()).unwrap();
    let by_path = vec![TrustedWorkspace::Path(root.clone())];
    assert_eq!(state(&root, &by_path), TrustState::Trusted);
    std::fs::write(root.join(HOOKS_FILE), "rewritten").unwrap();
    assert_eq!(state(&root, &by_path), TrustState::Trusted);
}

#[test]
fn a_pinned_entry_is_untrusted_once_the_files_change_and_trusted_again_on_revert() {
    let dir = workspace_with(&[(HOOKS_FILE, "a")]);
    let root = dunce::canonicalize(dir.path()).unwrap();
    let entries = pinned(&root);
    assert_eq!(state(&root, &entries), TrustState::Trusted);
    std::fs::write(root.join(HOOKS_FILE), "b").unwrap();
    assert_eq!(state(&root, &entries), TrustState::Changed);
    std::fs::write(root.join(HOOKS_FILE), "a").unwrap();
    assert_eq!(state(&root, &entries), TrustState::Trusted);
    std::fs::write(root.join(".builder.toml"), "").unwrap();
    assert_eq!(state(&root, &entries), TrustState::Changed);
}

#[test]
fn a_workspace_that_is_not_listed_is_untrusted_and_entries_compare_canonically() {
    let base = tempfile::tempdir().unwrap();
    std::fs::create_dir(base.path().join("repo")).unwrap();
    let root = dunce::canonicalize(base.path().join("repo")).unwrap();
    let aliased = TrustedWorkspace::Path(base.path().join("repo/../repo"));
    assert_eq!(state(&root, &[aliased]), TrustState::Trusted);
    let elsewhere = TrustedWorkspace::Path(base.path().join("other"));
    assert_eq!(state(&root, &[elsewhere]), TrustState::Untrusted);
    assert_eq!(state(&root, &[]), TrustState::Untrusted);
}

#[test]
fn plain_and_pinned_entries_read_and_write_in_one_list() {
    let source = "trusted_workspaces = [\"/work/a\", { path = \"/work/b\", fingerprint = \"abc\" }]\ndefault_profile = \"local\"\n[profiles.local]\nbase_url = \"http://127.0.0.1:8080/v1\"\nmodel = \"m\"\n";
    let config: Config = toml::from_str(source).unwrap();
    assert_eq!(
        config.trusted_workspaces,
        [
            TrustedWorkspace::Path("/work/a".into()),
            TrustedWorkspace::Pinned {
                path: "/work/b".into(),
                fingerprint: "abc".into(),
                files: BTreeMap::new(),
            },
        ]
    );
    let written = toml::to_string_pretty(&config).unwrap();
    let again: Config = toml::from_str(&written).unwrap();
    assert_eq!(again.trusted_workspaces, config.trusted_workspaces);
    assert!(written.contains("\"/work/a\""), "{written}");
}

#[test]
fn a_malformed_entry_is_named_instead_of_matching_no_variant() {
    let base = "default_profile = \"local\"\n[profiles.local]\nbase_url = \"http://127.0.0.1:8080/v1\"\nmodel = \"m\"\n";
    for (entry, expected) in [
        ("{ path = \"/work/b\" }", "/work/b is missing `fingerprint`"),
        ("{ fingerprint = \"abc\" }", "needs a `path`"),
        (
            "{ path = \"/a\", fingerprint = \"x\", extra = 1 }",
            "unknown key `extra`",
        ),
    ] {
        let source = format!("trusted_workspaces = [{entry}]\n{base}");
        let error = toml::from_str::<Config>(&source).unwrap_err().to_string();
        assert!(error.contains(expected), "{expected} missing from: {error}");
        assert!(!error.contains("any variant"), "{error}");
    }
    let error = toml::from_str::<Config>(&format!("trusted_workspaces = [5]\n{base}"))
        .unwrap_err()
        .to_string();
    assert!(error.contains("path string"), "{error}");
}

#[test]
fn granting_and_revoking_round_trip_through_the_config_file() {
    let home = tempfile::tempdir().unwrap();
    let workspace = workspace_with(&[(HOOKS_FILE, "a")]);
    let root = dunce::canonicalize(workspace.path()).unwrap();
    let mut config = Config::default();
    config.save(home.path()).unwrap();
    let (_, mut baseline) = Config::load_with_baseline(home.path()).unwrap();

    let had = config
        .change_trust(
            home.path(),
            Some(&mut baseline),
            TrustChange::Grant(&gate(&root, &[])),
        )
        .unwrap()
        .0;
    assert!(!had);
    let saved = Config::load(home.path()).unwrap();
    assert_eq!(saved.trusted_workspaces, pinned(&root));
    assert_eq!(config.trusted_workspaces, pinned(&root));

    // Granting again replaces the entry, and a plain path for the same
    // workspace is replaced by the pinned one.
    std::fs::write(root.join(HOOKS_FILE), "b").unwrap();
    config
        .update(home.path(), Some(&mut baseline), |latest| {
            latest
                .trusted_workspaces
                .push(TrustedWorkspace::Path(root.clone()));
            Ok(())
        })
        .unwrap();
    assert!(
        config
            .change_trust(
                home.path(),
                Some(&mut baseline),
                TrustChange::Grant(&gate(&root, &[]))
            )
            .unwrap()
            .0
    );
    let saved = Config::load(home.path()).unwrap();
    assert_eq!(saved.trusted_workspaces, pinned(&root));
    assert_eq!(state(&root, &saved.trusted_workspaces), TrustState::Trusted);

    assert!(
        config
            .change_trust(home.path(), Some(&mut baseline), TrustChange::Revoke(&root))
            .unwrap()
            .0
    );
    assert!(
        Config::load(home.path())
            .unwrap()
            .trusted_workspaces
            .is_empty()
    );
    assert!(
        !config
            .change_trust(home.path(), Some(&mut baseline), TrustChange::Revoke(&root))
            .unwrap()
            .0
    );
}

#[test]
fn a_grant_pins_the_bytes_that_were_read_and_a_later_edit_is_untrusted_not_trusted() {
    let home = tempfile::tempdir().unwrap();
    let workspace = workspace_with(&[(HOOKS_FILE, "benign")]);
    let root = dunce::canonicalize(workspace.path()).unwrap();
    let mut config = Config::default();
    let mut read = gate(&root, &[]);
    // The file is swapped after it was read and shown, before the grant.
    std::fs::write(root.join(HOOKS_FILE), "swapped").unwrap();
    config
        .change_trust(home.path(), None, TrustChange::Grant(&read))
        .unwrap();
    // This start keeps working from what was shown and trusted ...
    read.retrust(&config.trusted_workspaces);
    assert_eq!(read.state(), TrustState::Trusted);
    assert_eq!(read.honored(HOOKS_FILE), &Gated::Bytes(b"benign".to_vec()));
    // ... and the next start sees the swapped file as a change.
    assert_eq!(
        state(&root, &config.trusted_workspaces),
        TrustState::Changed
    );
}

#[test]
fn a_gate_that_read_nothing_cannot_be_granted() {
    let home = tempfile::tempdir().unwrap();
    let workspace = workspace_with(&[(HOOKS_FILE, "a")]);
    let mut config = Config::default();
    let unread = Gate::unread(workspace.path()).unwrap();
    let error = config
        .change_trust(home.path(), None, TrustChange::Grant(&unread))
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("nothing to trust"),
        "{error:#}"
    );
    assert!(config.trusted_workspaces.is_empty());
    assert!(unread.present().is_empty() && !unread.is_trusted());
    // Not even a plain path entry makes a gate that read nothing trusted.
    let mut unread = unread;
    unread.retrust(&[TrustedWorkspace::Path(unread.root().to_owned())]);
    assert!(!unread.is_trusted());
}

#[test]
fn a_workspace_that_does_not_exist_has_no_gate() {
    let home = tempfile::tempdir().unwrap();
    let error = Gate::read(&home.path().join("missing"), &[]).unwrap_err();
    assert!(format!("{error:#}").contains("does not exist"), "{error:#}");
}

#[test]
fn trust_for_a_deleted_workspace_can_be_removed() {
    let home = tempfile::tempdir().unwrap();
    let parent = tempfile::tempdir().unwrap();
    let workspace = parent.path().join("repo");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join(".builder.toml"), "").unwrap();
    let root = dunce::canonicalize(&workspace).unwrap();
    let mut config = Config::default();
    config
        .change_trust(home.path(), None, TrustChange::Grant(&gate(&root, &[])))
        .unwrap();
    config
        .update(home.path(), None, |latest| {
            latest
                .trusted_workspaces
                .push(TrustedWorkspace::Path(workspace.clone()));
            Ok(())
        })
        .unwrap();
    std::fs::remove_dir_all(&workspace).unwrap();
    let had = config
        .change_trust(home.path(), None, TrustChange::Revoke(&workspace))
        .unwrap()
        .0;
    assert!(had);
    assert!(
        Config::load(home.path())
            .unwrap()
            .trusted_workspaces
            .is_empty()
    );
    // Re-creating the directory does not bring the trust back.
    std::fs::create_dir(&workspace).unwrap();
    assert_eq!(
        state(
            &dunce::canonicalize(&workspace).unwrap(),
            &config.trusted_workspaces
        ),
        TrustState::Untrusted
    );
}

#[test]
fn the_notice_names_the_present_files_the_cause_and_builder_trust() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(gate(dir.path(), &[]).notice(), None);
    let dir = workspace_with(&[(MCP_FILE, "{}")]);
    let root = dunce::canonicalize(dir.path()).unwrap();
    let notice = gate(&root, &[]).notice().unwrap();
    assert!(
        notice.contains(MCP_FILE) && !notice.contains("hooks.toml"),
        "{notice}"
    );
    assert!(notice.contains("builder trust"), "{notice}");
    assert!(notice.contains("untrusted workspace"), "{notice}");
    assert!(!notice.contains('\n'));
    let stale = vec![TrustedWorkspace::Pinned {
        path: root.clone(),
        fingerprint: "old".into(),
        files: BTreeMap::new(),
    }];
    let changed = gate(&root, &stale).notice().unwrap();
    assert!(
        changed.contains("changed since you trusted it"),
        "{changed}"
    );
    let by_path = [TrustedWorkspace::Path(root.clone())];
    assert_eq!(gate(&root, &by_path).notice(), None);
}

#[test]
fn the_notice_names_ignored_skills_even_without_a_gated_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    // A skills directory with nothing to load is not worth a notice.
    std::fs::create_dir_all(root.join(".agents/skills/empty")).unwrap();
    assert_eq!(gate(&root, &[]).notice(), None);

    let skill = root.join(".builder/skills/deploy");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(skill.join("SKILL.md"), "---\nname: deploy\n---\n").unwrap();
    let untrusted = gate(&root, &[]);
    assert_eq!(untrusted.skill_dirs(), [".builder/skills"]);
    let notice = untrusted.notice().unwrap();
    assert!(
        notice.contains("Ignoring .builder/skills in this untrusted workspace")
            && notice.contains("builder trust")
            && !notice.contains(".agents"),
        "{notice}"
    );
    // The pin covers the gated files only, so it holds with a skill there.
    assert_eq!(gate(&root, &[untrusted.pin()]).notice(), None);
}

#[test]
fn the_notices_command_quotes_the_path_so_a_copy_cannot_run_it() {
    let base = tempfile::tempdir().unwrap();
    for name in ["x$(touch pwned)", "it's `here` $HOME; rm -rf x", "a b"] {
        let dir = base.path().join(name);
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join(".builder.toml"), "").unwrap();
        let root = dunce::canonicalize(&dir).unwrap();
        let notice = gate(&root, &[]).notice().unwrap();
        let quoted = format!("'{}'", root.display().to_string().replace('\'', "'\\''"));
        assert!(
            notice.contains(&format!("`builder trust {quoted}`")),
            "{notice}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_path_with_a_line_break_is_not_offered_as_a_command() {
    let base = tempfile::tempdir().unwrap();
    let dir = base.path().join("a\nb");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join(".builder.toml"), "").unwrap();
    let notice = gate(&dir, &[]).notice().unwrap();
    assert!(
        !notice.contains('\n') && !notice.contains("a\nb"),
        "{notice}"
    );
    assert!(notice.contains("from inside that directory"), "{notice}");
}

#[test]
fn the_notice_covers_the_project_settings_files_too() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".builder")).unwrap();
    for file in PROJECT_FILES {
        std::fs::write(dir.path().join(file), "").unwrap();
    }
    let notice = gate(dir.path(), &[]).notice().unwrap();
    for file in PROJECT_FILES {
        assert!(notice.contains(file), "{file} missing from: {notice}");
    }
    assert!(
        !notice.contains("mcp.json") && !notice.contains("hooks.toml"),
        "{notice}"
    );
}
#[test]
fn a_pin_in_the_old_format_still_verifies_and_says_only_that_something_changed() {
    let dir = workspace_with(&[(".builder.toml", "system_prompt = \"first\"\n")]);
    let root = dunce::canonicalize(dir.path()).unwrap();
    // `{ path, fingerprint }` as written before per-file digests existed.
    let source = format!(
        "trusted_workspaces = [{{ path = {:?}, fingerprint = {:?} }}]\ndefault_profile = \"local\"\n[profiles.local]\nbase_url = \"http://127.0.0.1:8080/v1\"\nmodel = \"m\"\n",
        root.display().to_string(),
        fingerprint(&root)
    );
    let config: Config = toml::from_str(&source).unwrap();
    assert_eq!(
        state(&root, &config.trusted_workspaces),
        TrustState::Trusted
    );
    std::fs::write(root.join(".builder.toml"), "system_prompt = \"second\"\n").unwrap();
    let changed = gate(&root, &config.trusted_workspaces);
    assert_eq!(changed.state(), TrustState::Changed);
    assert_eq!(changed.changes(), None);
}

#[test]
fn a_pin_records_each_file_so_a_changed_workspace_says_which() {
    let dir = workspace_with(&[
        (".builder.toml", "system_prompt = \"first\"\n"),
        (HOOKS_FILE, "x = 1\n"),
        (MCP_FILE, "{}"),
    ]);
    let root = dunce::canonicalize(dir.path()).unwrap();
    let pin = gate(&root, &[]).pin();
    let written = toml::to_string(&Config {
        trusted_workspaces: vec![pin.clone()],
        ..Config::default()
    })
    .unwrap();
    let reread: Config = toml::from_str(&written).unwrap();
    assert_eq!(reread.trusted_workspaces, std::slice::from_ref(&pin));
    let pins = [pin];
    assert_eq!(state(&root, &pins), TrustState::Trusted);
    std::fs::write(root.join(".builder.toml"), "system_prompt = \"second\"\n").unwrap();
    std::fs::remove_file(root.join(MCP_FILE)).unwrap();
    std::fs::write(root.join(".builder/config.toml"), "").unwrap();
    let changed = gate(&root, &pins);
    assert_eq!(changed.state(), TrustState::Changed);
    assert_eq!(
        changed.changes().unwrap(),
        [
            ".builder/mcp.json (removed)",
            ".builder.toml (edited)",
            ".builder/config.toml (added)",
        ]
    );
}
