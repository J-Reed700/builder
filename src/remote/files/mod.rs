//! Workspace files over the remote API: `GET /api/files`, `GET /api/files/search`,
//! `GET /api/file`, and the files a run is sent with (`attachments`).
//!
//! One policy decides all three. A path is visible when none of its
//! components inside the chat's folder is a dotfile or directory (which also
//! hides `.git` and `.builder`), it is not a sensitive path, it is not ignored
//! by the `.gitignore`, `.ignore` or `.git/info/exclude` of its repository or
//! by the user's global excludes, and, once symlinks are followed, it still
//! lies inside the chat's folder and passes the same tests. A file is opened
//! by one helper
//! ([`builder_config::files::regular_file::open`]) that never blocks on a pipe or
//! follows a link, and the opened handle is checked: it is a regular file
//! with a single hard link, so a name linked to a file elsewhere cannot lead
//! outside. This is a blocklist and an ignore list, not a secret scanner.

mod attachments;
mod policy;
mod routes;
mod search;

pub(super) use attachments::{Attachments, InlineImage, load_attachments};
pub(super) use policy::{FileError, Policy};
pub(super) use routes::{router, with_policy};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::RemoteOptions;
    use ignore::gitignore::Gitignore;
    use std::{collections::HashMap, path::Path, sync::Mutex};

    fn policy(dir: &Path) -> Policy {
        Policy::for_test(dunce::canonicalize(dir).unwrap(), Gitignore::empty())
    }

    #[test]
    fn a_fence_is_longer_than_any_backtick_run_in_the_content() {
        for (content, fence) in [
            ("plain", "```"),
            ("one ` tick", "```"),
            ("```rust\nfn main() {}\n```", "````"),
            ("a ````` b", "``````"),
        ] {
            let attached =
                Attachments::from_files_for_test(vec![("notes.md".into(), content.into())]);
            let context = attached.context().unwrap();
            assert!(
                context.contains(&format!(
                    "[Attached file: notes.md]\n{fence}\n{content}\n{fence}"
                )),
                "{context}"
            );
        }
        assert_eq!(Attachments::default().context(), None);
    }

    #[test]
    fn a_text_file_over_the_limit_is_cut_on_a_character_boundary() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("wide.txt"), "é".repeat(10)).unwrap();
        let read = policy(dir.path()).read("wide.txt", 5).unwrap();
        assert!(read.truncated);
        assert_eq!(read.text, "éé");
    }

    #[test]
    fn a_nul_byte_or_invalid_utf8_is_an_unsupported_media_binary_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.bin"), [0u8, 1, 2]).unwrap();
        std::fs::write(dir.path().join("b.bin"), [0xffu8, 0xfe, 0x41]).unwrap();
        for name in ["a.bin", "b.bin"] {
            assert!(
                matches!(
                    policy(dir.path()).read(name, 1024),
                    Err(FileError::UnsupportedMedia(_))
                ),
                "expected 415 UnsupportedMedia for {name}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn allows_relative_path_rejects_dangling_and_escaping_symlinks() {
        let ws = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join("src")).unwrap();

        // Dangling symlink inside the workspace pointing outside.
        let dangling = ws.path().join("dangling.txt");
        std::os::unix::fs::symlink(outside.path().join("never-existed.txt"), &dangling).unwrap();

        // Symlinked directory pointing outside with a non-existent child path.
        let escape_dir = ws.path().join("escape_dir");
        std::os::unix::fs::symlink(outside.path(), &escape_dir).unwrap();

        let p = policy(ws.path());
        assert!(
            !p.allows_relative_path("dangling.txt"),
            "dangling symlink pointing outside must be rejected"
        );
        assert!(
            !p.allows_relative_path("escape_dir/deleted.txt"),
            "non-existent child under escaping symlink directory must be rejected"
        );
        assert!(
            p.allows_relative_path("src/deleted.rs"),
            "deleted tracked file inside workspace must remain allowed"
        );
    }

    #[test]
    fn a_subfolder_cannot_bypass_sensitive_paths_dotdirs_excluded_or_ancestor_ignores() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let cfg = ws.join("builder-cfg");
        let data = ws.join("builder-data");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(cfg.join("config.toml"), "secret = 1\n").unwrap();
        std::fs::write(data.join("remote-token"), "tok\n").unwrap();

        for (sub, file) in [
            (".aws", "credentials"),
            (".kube", "config"),
            (".docker", "config.json"),
            (".cargo", "credentials.toml"),
            (".config/gh", "hosts.yml"),
            ("gh", "hosts.yml"),
        ] {
            let folder = ws.join(sub);
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join(file), "SECRET\n").unwrap();
        }
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        std::fs::create_dir_all(ws.join(".git/info")).unwrap();
        std::fs::write(ws.join(".gitignore"), "ignored-by-git.txt\n").unwrap();
        std::fs::write(ws.join(".ignore"), "ignored-by-dotignore.txt\n").unwrap();
        std::fs::write(ws.join(".git/info/exclude"), "ignored-by-exclude.txt\n").unwrap();
        std::fs::write(ws.join("sub/ignored-by-git.txt"), "nope\n").unwrap();
        std::fs::write(ws.join("sub/ignored-by-dotignore.txt"), "nope\n").unwrap();
        std::fs::write(ws.join("sub/ignored-by-exclude.txt"), "nope\n").unwrap();
        std::fs::write(ws.join("sub/ok.txt"), "visible\n").unwrap();

        let options = RemoteOptions {
            home: data.clone(),
            config_home: cfg.clone(),
            workspace: ws.to_path_buf(),
            profile: None,
            flags: Default::default(),
            approval: builder_app::agent::ApprovalMode::Ask,
            max_rounds: None,
            origin: "http://127.0.0.1:7432".into(),
        };

        for (sub, file) in [
            (".aws", "credentials"),
            (".kube", "config"),
            (".docker", "config.json"),
            (".cargo", "credentials.toml"),
            (".config/gh", "hosts.yml"),
            ("gh", "hosts.yml"),
            ("builder-cfg", "config.toml"),
            ("builder-data", "remote-token"),
            ("sub", "ignored-by-git.txt"),
            ("sub", "ignored-by-dotignore.txt"),
            ("sub", "ignored-by-exclude.txt"),
        ] {
            let policy = Policy::new(&options, &ws.join(sub)).unwrap();
            assert!(
                matches!(policy.read(file, 1024), Err(FileError::Forbidden(_))),
                "expected {sub}/{file} to be forbidden"
            );
        }

        let sub_policy = Policy::new(&options, &ws.join("sub")).unwrap();
        assert_eq!(sub_policy.read("ok.txt", 1024).unwrap().text, "visible\n");

        // A worktree has its own rules and the repository's `info/exclude`;
        // the `.gitignore` around it, which ignores it whole, does not reach in.
        let tree = ws.join(".worktrees/one");
        let git = ws.join(".git/worktrees/one");
        std::fs::create_dir_all(tree.join("src")).unwrap();
        std::fs::create_dir_all(&git).unwrap();
        std::fs::write(git.join("commondir"), "../..\n").unwrap();
        std::fs::write(ws.join(".gitignore"), ".worktrees/\nignored-by-git.txt\n").unwrap();
        std::fs::write(tree.join(".git"), format!("gitdir: {}\n", git.display())).unwrap();
        std::fs::write(tree.join(".gitignore"), "own.txt\n").unwrap();
        for file in [
            "src/own.txt",
            "src/ignored-by-exclude.txt",
            "src/ok.txt",
            ".env",
        ] {
            std::fs::write(tree.join(file), "visible\n").unwrap();
        }
        for folder in ["", "src"] {
            let policy = Policy::new(&options, &tree.join(folder)).unwrap();
            let inside = if folder.is_empty() { "src/" } else { "" };
            let read = |name: &str| policy.read(&format!("{inside}{name}"), 1024);
            assert_eq!(read("ok.txt").unwrap().text, "visible\n");
            for hidden in ["own.txt", "ignored-by-exclude.txt"] {
                assert!(matches!(read(hidden), Err(FileError::Forbidden(_))));
            }
        }
        let policy = Policy::new(&options, &tree).unwrap();
        assert!(matches!(
            policy.read(".env", 1024),
            Err(FileError::Forbidden(_))
        ));
        let _ = (HashMap::<String, String>::new(), Mutex::new(()));
    }

    #[test]
    fn file_search_ranks_fuzzy_matches_and_hides_dotfiles_and_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        std::fs::create_dir_all(ws.join("src/remote")).unwrap();
        std::fs::write(ws.join(".gitignore"), "ignored.rs\n").unwrap();
        std::fs::write(ws.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(ws.join("src/remote/http.rs"), "fn http() {}\n").unwrap();
        std::fs::write(ws.join("ignored.rs"), "hidden\n").unwrap();
        std::fs::write(ws.join(".env"), "SECRET=1\n").unwrap();

        let p = policy(ws);
        let (all, truncated) = p.search("", 20);
        assert!(!truncated);
        let paths: Vec<&str> = all.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(paths, vec!["src/main.rs", "src/remote/http.rs"]);

        let (fuzzy, _) = p.search("srh", 10);
        assert_eq!(fuzzy.len(), 1);
        assert_eq!(fuzzy[0].0, "src/remote/http.rs");

        let (exact, _) = p.search("http.rs", 10);
        assert_eq!(exact[0].0, "src/remote/http.rs");
    }
}
