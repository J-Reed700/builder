//! Taking and reading workspace snapshots as git trees.
//!
//! Every command here runs against a private, temporary `GIT_DIR` that Builder
//! writes itself, so nothing in the repository's own config can run code
//! (filters, hooks, fsmonitor) or change the bytes that are stored, and the
//! user's index, HEAD and refs are never touched. The objects and the index
//! (kept so an unchanged file is not hashed again) live under
//! `.buildog/git-shadows`, out of reach of the repository's `git gc`; objects
//! the repository already has are read from there instead of being copied.

use anyhow::{Context, Result, bail, ensure};
use builder_tools::MAX_FILE;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs,
    io::{ErrorKind, Write as _},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::UNIX_EPOCH,
};

pub(super) const SHADOW_SUBDIR: &str = ".buildog/git-shadows";
/// How long an undo record's content is kept.
const KEEP_OBJECTS: &str = "--expire=2.weeks.ago";

/// The workspace at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Snapshot {
    pub(super) tree: String,
    /// Files too large to restore, which are left out of the tree.
    pub(super) large: Vec<LargeFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(super) struct LargeFile {
    pub(super) path: String,
    size: u64,
    modified_ns: u128,
}

/// One path that differs between two snapshots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TreeChange {
    pub(super) path: String,
    pub(super) before: Entry,
    pub(super) after: Entry,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Entry {
    Absent,
    File {
        oid: String,
        executable: bool,
    },
    /// A symlink or a nested repository, which undo leaves alone.
    Other,
}

/// The repository whose top-level directory is the workspace.
pub(super) struct ShadowRepo {
    root: PathBuf,
    git_dir: TempGitDir,
    objects: PathBuf,
    alternates: String,
}

/// A `GIT_DIR` that exists only while Builder uses it.
struct TempGitDir(PathBuf);

impl Drop for TempGitDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl ShadowRepo {
    /// `Ok(None)` unless `workspace_root` is the top-level directory of a git
    /// work tree (never a parent repository outside the workspace).
    pub(super) fn open(workspace_root: &Path) -> Result<Option<Self>> {
        let Ok(root) = dunce::canonicalize(workspace_root) else {
            return Ok(None);
        };
        let Ok(facts) = run(
            user_git(&root).args([
                "rev-parse",
                "--show-toplevel",
                "--git-path",
                "objects",
                "--git-path",
                "info/exclude",
                "--show-object-format",
            ]),
            None,
        ) else {
            return Ok(None);
        };
        let facts = String::from_utf8_lossy(&facts).into_owned();
        let mut lines = facts.lines();
        let (Some(top), Some(user_objects), Some(exclude)) =
            (lines.next(), lines.next(), lines.next())
        else {
            return Ok(None);
        };
        if !dunce::canonicalize(top).is_ok_and(|top| top == root) {
            return Ok(None);
        }
        let sha256 = lines.next() == Some("sha256");

        let shadows = shadow_dir(&root)?;
        let objects = shadows.join("objects");
        refuse_symlink(&objects)?;
        fs::create_dir_all(&objects)?;
        let git_dir = TempGitDir::create(sha256, &root.join(exclude))?;
        Ok(Some(Self {
            alternates: alternate_entry(&root.join(user_objects)),
            root,
            git_dir,
            objects,
        }))
    }

    /// Snapshot every tracked file and every untracked file that is not
    /// ignored, exactly as its bytes are on disk.
    pub(super) fn capture(&self) -> Result<Snapshot> {
        let kept_index = self.objects.with_file_name("index");
        refuse_symlink(&kept_index)?;
        let index = self.git_dir.0.join("index");
        if copy_with_mtime(&kept_index, &index).is_ok()
            && let Ok(snapshot) = self.capture_into(&index, &kept_index)
        {
            return Ok(snapshot);
        }
        // No usable index: the first snapshot, or objects it names are gone.
        let _ = fs::remove_file(&index);
        self.capture_into(&index, &kept_index)
    }

    fn capture_into(&self, index: &Path, kept_index: &Path) -> Result<Snapshot> {
        let mut changed: BTreeSet<Vec<u8>> = split_nul(&run(
            self.git().args([
                "ls-files",
                "-z",
                "--others",
                "--modified",
                "--deleted",
                "--exclude-standard",
                "--",
                ".",
                ":(exclude).buildog",
            ]),
            None,
        )?)
        .collect();
        // Files the user tracks although an ignore rule matches them.
        if let Ok(ignored) = run(
            user_git(&self.root).args([
                "ls-files",
                "-z",
                "--cached",
                "--ignored",
                "--exclude-standard",
                "--",
                ".",
                ":(exclude).buildog",
            ]),
            None,
        ) {
            changed.extend(split_nul(&ignored));
        }

        let (mut present, mut gone, mut large) = (Vec::new(), Vec::new(), Vec::new());
        for raw in changed {
            // A nested repository is listed as a directory.
            if raw.ends_with(b"/") {
                continue;
            }
            let path = self.root.join(os_path(&raw));
            match fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_file() => {
                    if meta.len() > MAX_FILE {
                        large.push(LargeFile {
                            path: String::from_utf8_lossy(&raw).into_owned(),
                            size: meta.len(),
                            modified_ns: meta
                                .modified()
                                .ok()
                                .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
                                .map_or(0, |since| since.as_nanos()),
                        });
                    } else if fs::File::open(&path).is_ok() {
                        push_nul(&mut present, &raw);
                    }
                }
                Ok(meta) if meta.is_symlink() => push_nul(&mut present, &raw),
                Ok(_) => push_nul(&mut gone, &raw),
                Err(error) if is_absent(&error) => push_nul(&mut gone, &raw),
                Err(_) => {}
            }
        }
        if !gone.is_empty() {
            run(
                self.git()
                    .args(["update-index", "-z", "--force-remove", "--stdin"]),
                Some(&gone),
            )?;
        }
        if !present.is_empty() {
            run(
                self.git()
                    .args(["update-index", "-z", "--add", "--replace", "--stdin"]),
                Some(&present),
            )?;
        }
        let tree = run(self.git().arg("write-tree"), None)?;
        let tree = String::from_utf8_lossy(&tree).trim().to_owned();
        ensure!(
            is_valid_oid(&tree),
            "Unexpected git write-tree output: '{tree}'"
        );
        if index.exists() {
            let staged = kept_index.with_file_name(format!("index.{}", uuid::Uuid::new_v4()));
            if copy_with_mtime(index, &staged)
                .and_then(|()| fs::rename(&staged, kept_index))
                .is_err()
            {
                let _ = fs::remove_file(&staged);
            }
        }
        Ok(Snapshot { tree, large })
    }

    pub(super) fn diff(&self, before: &str, after: &str) -> Result<Vec<TreeChange>> {
        ensure!(
            is_valid_oid(before) && is_valid_oid(after),
            "Invalid snapshot id"
        );
        let output = run(
            self.git().args([
                "diff-tree",
                "-r",
                "--no-renames",
                "--raw",
                "-z",
                before,
                after,
            ]),
            None,
        )?;
        let mut parts = split_nul(&output);
        let mut changes = Vec::new();
        while let (Some(meta), Some(path)) = (parts.next(), parts.next()) {
            let meta = String::from_utf8_lossy(&meta).into_owned();
            let mut fields = meta.trim_start_matches(':').split_whitespace();
            let (Some(src_mode), Some(dst_mode), Some(src_oid), Some(dst_oid)) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            // A name that is not UTF-8 cannot be a restore target.
            let Ok(path) = String::from_utf8(path) else {
                continue;
            };
            changes.push(TreeChange {
                path,
                before: Entry::new(src_mode, src_oid),
                after: Entry::new(dst_mode, dst_oid),
            });
        }
        Ok(changes)
    }

    pub(super) fn read_blob(&self, oid: &str) -> Result<Vec<u8>> {
        ensure!(is_valid_oid(oid), "Invalid git blob id '{oid}'");
        run(self.git().args(["cat-file", "blob", oid]), None)
    }

    /// The blob ids `paths` would have if they were snapshotted now.
    pub(super) fn hash_files(&self, paths: &[&str]) -> Result<BTreeMap<String, String>> {
        let (lines, single): (Vec<&str>, Vec<&str>) =
            paths.iter().partition(|path| !path.contains('\n'));
        let mut hashes = BTreeMap::new();
        if !lines.is_empty() {
            let output = run(
                self.git()
                    .args(["hash-object", "--no-filters", "--stdin-paths"]),
                Some((lines.join("\n") + "\n").as_bytes()),
            )?;
            let output = String::from_utf8_lossy(&output).into_owned();
            let oids: Vec<&str> = output.lines().collect();
            ensure!(oids.len() == lines.len(), "git hash-object skipped a file");
            hashes.extend(
                lines
                    .iter()
                    .zip(oids)
                    .map(|(path, oid)| ((*path).to_owned(), oid.to_owned())),
            );
        }
        for path in single {
            let output = run(
                self.git()
                    .args(["hash-object", "--no-filters", "--"])
                    .arg(path),
                None,
            )?;
            hashes.insert(
                path.to_owned(),
                String::from_utf8_lossy(&output).trim().to_owned(),
            );
        }
        Ok(hashes)
    }

    /// Drop content no undo has needed for two weeks.
    pub(super) fn prune(&self) -> Result<()> {
        let kept_index = self.objects.with_file_name("index");
        let _ = copy_with_mtime(&kept_index, &self.git_dir.0.join("index"));
        run(self.git().args(["prune", KEEP_OBJECTS]), None).map(drop)
    }

    fn git(&self) -> Command {
        let mut command = base_git(&self.root);
        let mut no_hooks = OsString::from("core.hooksPath=");
        no_hooks.push(self.git_dir.0.join("no-hooks"));
        command
            .arg("-c")
            .arg(no_hooks)
            .env("GIT_DIR", &self.git_dir.0)
            .env("GIT_WORK_TREE", &self.root)
            .env("GIT_OBJECT_DIRECTORY", &self.objects)
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &self.alternates);
        command
    }
}

impl Entry {
    fn new(mode: &str, oid: &str) -> Self {
        match mode {
            "000000" => Self::Absent,
            "100644" | "100755" => Self::File {
                oid: oid.to_owned(),
                executable: mode == "100755",
            },
            _ => Self::Other,
        }
    }
}

impl TempGitDir {
    fn create(sha256: bool, user_exclude: &Path) -> Result<Self> {
        let dir =
            Self(std::env::temp_dir().join(format!("builder-shadow-{}", uuid::Uuid::new_v4())));
        for sub in ["refs", "objects", "info", "no-hooks"] {
            fs::create_dir_all(dir.0.join(sub))?;
        }
        let case_insensitive = cfg!(any(target_os = "macos", windows));
        let mut config = format!(
            "[core]\n\trepositoryformatversion = {}\n\tbare = false\n\tfsmonitor = false\n\
             \tuntrackedCache = false\n\tautocrlf = false\n\
             \tsafecrlf = false\n\tignorecase = {case_insensitive}\n\
             \tprecomposeunicode = {}\n\tlooseCompression = 1\n\tlongpaths = true\n\
             [index]\n\tsparse = false\n[gc]\n\tauto = 0\n",
            u8::from(sha256),
            cfg!(target_os = "macos"),
        );
        if sha256 {
            config.push_str("[extensions]\n\tobjectformat = sha256\n");
        }
        fs::write(dir.0.join("HEAD"), "ref: refs/heads/builder\n")?;
        fs::write(dir.0.join("config"), config)?;
        // The highest-precedence attributes file: store bytes as they are.
        fs::write(
            dir.0.join("info/attributes"),
            "* -text -ident -filter -working-tree-encoding\n",
        )?;
        let _ = fs::copy(user_exclude, dir.0.join("info/exclude"));
        Ok(dir)
    }
}

/// `git` in the user's repository, for facts that need its own `GIT_DIR`.
fn user_git(root: &Path) -> Command {
    let mut command = base_git(root);
    command.args(["-c", "core.fsmonitor=false"]);
    command
}

fn base_git(root: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(root)
        .env("LC_ALL", "C")
        // A missing object is an error here, never a reason to go online.
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "");
    for inherited in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_PREFIX",
    ] {
        command.env_remove(inherited);
    }
    command
}

fn run(command: &mut Command, stdin: Option<&[u8]>) -> Result<Vec<u8>> {
    let mut child = command
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to start git")?;
    let output = std::thread::scope(|scope| {
        if let (Some(input), Some(mut pipe)) = (stdin, child.stdin.take()) {
            // Written from its own thread: git answers while it reads.
            scope.spawn(move || {
                let _ = pipe.write_all(input);
            });
        }
        child.wait_with_output()
    })
    .context("Failed to run git")?;
    if !output.status.success() {
        bail!(
            "git failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

/// `.buildog/git-shadows`, created if needed. The workspace may not be
/// trusted, so neither directory may lead somewhere else.
pub(super) fn shadow_dir(root: &Path) -> Result<PathBuf> {
    let dir = root.join(SHADOW_SUBDIR);
    refuse_symlink(&root.join(".buildog"))?;
    refuse_symlink(&dir)?;
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn refuse_symlink(path: &Path) -> Result<()> {
    ensure!(
        !fs::symlink_metadata(path).is_ok_and(|meta| meta.is_symlink()),
        "Refusing to follow the symlink {}",
        path.display()
    );
    Ok(())
}

/// Copy an index with its modification time, which git compares with each
/// file's to know which entries it still has to check.
fn copy_with_mtime(from: &Path, to: &Path) -> std::io::Result<()> {
    let modified = fs::metadata(from)?.modified()?;
    fs::copy(from, to)?;
    fs::File::options()
        .write(true)
        .open(to)?
        .set_modified(modified)
}

/// One entry of the separated list git reads alternates from, quoted when the
/// path holds the separator.
fn alternate_entry(path: &Path) -> String {
    let text = path.to_string_lossy();
    let separator = if cfg!(windows) { ';' } else { ':' };
    if text.contains([separator, '"', '\n']) {
        let escaped = text
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n");
        format!("\"{escaped}\"")
    } else {
        text.into_owned()
    }
}

fn is_absent(error: &std::io::Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

fn is_valid_oid(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit())
}

fn split_nul(bytes: &[u8]) -> impl Iterator<Item = Vec<u8>> + '_ {
    bytes
        .split(|&b| b == 0)
        .filter(|part| !part.is_empty())
        .map(<[u8]>::to_vec)
}

fn push_nul(list: &mut Vec<u8>, path: &[u8]) {
    list.extend_from_slice(path);
    list.push(0);
}

#[cfg(unix)]
fn os_path(raw: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt as _;
    PathBuf::from(std::ffi::OsStr::from_bytes(raw))
}

#[cfg(not(unix))]
fn os_path(raw: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(raw).into_owned())
}
