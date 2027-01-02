//! Explicit migration from legacy `builder` config, data, and project paths to
//! `buildog`.
//!
//! Invoked by `buildog migrate`. Never follows symlinks and never overwrites
//! existing destination files unless `force` is set. The session journal is not
//! copied here: a live database needs SQLite, so `builder-store` imports it.

use crate::persistence::ensure_home;
use anyhow::{Context, Result};
use std::{
    fs,
    path::{Path, PathBuf},
};

/// Entries of a home that are never copied as files: the journal, which
/// `builder-store` imports, and what Buildog rebuilds by itself.
const NOT_COPIED: [&str; 12] = [
    "builder.sqlite3",
    "builder.sqlite3-wal",
    "builder.sqlite3-shm",
    // A `-wal` file next to a journal it does not belong to would corrupt it.
    "buildog.sqlite3",
    "buildog.sqlite3-wal",
    "buildog.sqlite3-shm",
    "code-index",
    "local-server.pid",
    "local-server.json",
    "builder-index.sqlite3",
    "builder-index.sqlite3-wal",
    "builder-index.sqlite3-shm",
];

#[cfg(unix)]
const PRIVATE_FILENAMES: [&str; 3] = ["config.toml", "remote.env", "remote-token"];

/// Left in a data directory that was migrated, so [`pending`] stops asking.
const DONE_MARKER: &str = ".migrated-from-builder";

/// The settings Buildog reads from `BUILDOG_<name>`. A variable a profile names
/// itself, such as `BUILDER_BASIC_AUTH`, works as before and is not one.
const SETTINGS: [&str; 12] = [
    "HOME",
    "SANDBOX",
    "SANDBOX_NETWORK",
    "DISABLE_USER_HOOKS",
    "THEME",
    "LLAMA_SERVER",
    "LOCAL_MODEL_DIR",
    "WEB_SEARCH_PROVIDER",
    "SEARXNG_URL",
    "TAVILY_API_KEY",
    "BRAVE_API_KEY",
    "BING_API_KEY",
];
const SETTING_GROUPS: [&str; 2] = ["REMOTE_", "GATEWAY_"];

/// What a `BUILDER_*` setting is called now, or `None` for any other name.
fn renamed(name: &str) -> Option<String> {
    let rest = name.strip_prefix("BUILDER_")?;
    (SETTINGS.contains(&rest) || SETTING_GROUPS.iter().any(|group| rest.starts_with(group)))
        .then(|| format!("BUILDOG_{rest}"))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MigrationOptions {
    pub dry_run: bool,
    pub remove_old: bool,
    pub force: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationPaths {
    pub legacy_config: Option<PathBuf>,
    pub new_config: PathBuf,
    pub legacy_data: Option<PathBuf>,
    pub new_data: PathBuf,
    pub project: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MigrationReport {
    pub migrated: Vec<(PathBuf, PathBuf)>,
    pub skipped_existing: Vec<PathBuf>,
    pub skipped_symlinks: Vec<PathBuf>,
    pub removed_sources: Vec<PathBuf>,
    pub legacy_env_vars: Vec<(String, String)>,
}

impl MigrationReport {
    pub fn is_empty(&self) -> bool {
        self.migrated.is_empty()
            && self.skipped_existing.is_empty()
            && self.skipped_symlinks.is_empty()
    }
}

/// Detect the renamed `BUILDER_*` settings still set in the environment and return
/// `(old_name, new_name)` pairs sorted by name.
pub fn detect_legacy_env_vars<I, K>(keys: I) -> Vec<(String, String)>
where
    I: IntoIterator<Item = K>,
    K: AsRef<str>,
{
    let mut found: Vec<(String, String)> = keys
        .into_iter()
        .filter_map(|key| {
            let name = key.as_ref();
            Some((name.to_owned(), renamed(name)?))
        })
        .collect();
    found.sort();
    found.dedup();
    found
}

/// Run the migration described by `paths` and `options`.
pub fn migrate(paths: &MigrationPaths, options: MigrationOptions) -> Result<MigrationReport> {
    let mut report = MigrationReport::default();

    // 1. User configuration directory (`~/.config/builder` -> `~/.config/buildog`).
    if let Some(old_cfg) = paths.legacy_config.as_deref()
        && old_cfg != paths.new_config.as_path()
        && is_real_dir(old_cfg)?
    {
        migrate_tree(
            old_cfg,
            &paths.new_config,
            TreeKind::Config,
            options,
            &mut report,
        )?;
    }

    // 2. User data directory (remote-token, desktop.json, models, ...), unless one
    //    home holds both and step 1 just copied it.
    let one_home = paths.legacy_config == paths.legacy_data && paths.new_config == paths.new_data;
    if let Some(old_data) = paths.legacy_data.as_deref()
        && old_data != paths.new_data.as_path()
        && !one_home
        && is_real_dir(old_data)?
    {
        migrate_data_dir(
            old_data,
            &paths.new_data,
            &paths.new_config,
            options,
            &mut report,
        )?;
    }

    // 3. Optional project directory (`.builder.toml` -> `.buildog.toml`, `.builder/` -> `.buildog/`).
    if let Some(project) = paths.project.as_deref() {
        migrate_project(project, options, &mut report)?;
    }

    let config = paths.new_config.join("config.toml");
    if !options.dry_run && report.migrated.iter().any(|(_, to)| *to == config) {
        repoint_config(&config, paths)?;
    }

    // 4. Clean up migrated originals if `--move` was requested.
    if options.remove_old && !options.dry_run {
        remove_migrated_sources(paths, &mut report);
    }
    if !options.dry_run {
        ensure_home(&paths.new_data)?;
        let marker = paths.new_data.join(DONE_MARKER);
        fs::write(&marker, "").with_context(|| format!("Cannot write {}", marker.display()))?;
    }

    Ok(report)
}

/// The old directories that still hold a journal or a configuration when
/// nothing was migrated into `new_data` yet. An old home in use as the new one
/// (`--home`) counts for the journal alone, whose name changed.
pub fn pending(paths: &MigrationPaths) -> Vec<PathBuf> {
    if paths.new_data.join(DONE_MARKER).exists() {
        return Vec::new();
    }
    let data = paths.legacy_data.as_ref();
    let config = paths.legacy_config.as_ref();
    let mut found: Vec<PathBuf> = data
        .filter(|dir| dir.join(NOT_COPIED[0]).is_file())
        .into_iter()
        .chain(config.filter(|dir| **dir != paths.new_config && dir.join("config.toml").is_file()))
        .cloned()
        .collect();
    found.dedup();
    found
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TreeKind {
    Config,
    Data,
    Project,
}

fn is_real_dir(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(!meta.file_type().is_symlink() && meta.is_dir()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("Cannot inspect {}", path.display())),
    }
}

fn is_symlink(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.file_type().is_symlink()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("Cannot inspect {}", path.display())),
    }
}

fn migrate_data_dir(
    old_data: &Path,
    new_data: &Path,
    new_config: &Path,
    options: MigrationOptions,
    report: &mut MigrationReport,
) -> Result<()> {
    // Handle an even-older `config.toml` that sat inside the data directory
    // before config was split out from data.
    let ancient_config = old_data.join("config.toml");
    if is_symlink(&ancient_config)? {
        report.skipped_symlinks.push(ancient_config);
    } else if ancient_config.is_file() {
        let dest_config = new_config.join("config.toml");
        copy_one_file(&ancient_config, &dest_config, options, report)?;
    }

    migrate_tree(old_data, new_data, TreeKind::Data, options, report)
}

fn migrate_project(
    project: &Path,
    options: MigrationOptions,
    report: &mut MigrationReport,
) -> Result<()> {
    let old_file = project.join(".builder.toml");
    let new_file = project.join(".buildog.toml");
    if is_symlink(&old_file)? {
        report.skipped_symlinks.push(old_file);
    } else if old_file.is_file() {
        copy_one_file(&old_file, &new_file, options, report)?;
    }

    let old_dir = project.join(".builder");
    let new_dir = project.join(".buildog");
    if is_symlink(&old_dir)? {
        report.skipped_symlinks.push(old_dir);
    } else if old_dir.is_dir() {
        migrate_tree(&old_dir, &new_dir, TreeKind::Project, options, report)?;
    }
    Ok(())
}

fn migrate_tree(
    src_root: &Path,
    dst_root: &Path,
    kind: TreeKind,
    options: MigrationOptions,
    report: &mut MigrationReport,
) -> Result<()> {
    migrate_dir_recursive(src_root, dst_root, true, kind, options, report)
}

fn migrate_dir_recursive(
    src_dir: &Path,
    dst_dir: &Path,
    is_root: bool,
    kind: TreeKind,
    options: MigrationOptions,
    report: &mut MigrationReport,
) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(src_dir)
        .with_context(|| format!("Cannot read {}", src_dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());

    for entry in entries {
        let name_os = entry.file_name();
        let name = name_os.to_string_lossy();
        let src = entry.path();
        let meta = fs::symlink_metadata(&src)
            .with_context(|| format!("Cannot inspect {}", src.display()))?;

        if should_skip_entry(&name, is_root, kind) {
            continue;
        }
        if meta.file_type().is_symlink() {
            report.skipped_symlinks.push(src);
            continue;
        }

        let dst = dst_dir.join(&name_os);
        if meta.is_dir() {
            migrate_dir_recursive(&src, &dst, false, kind, options, report)?;
        } else if meta.is_file() {
            copy_one_file(&src, &dst, options, report)?;
        }
    }
    Ok(())
}

fn should_skip_entry(name: &str, is_root: bool, kind: TreeKind) -> bool {
    if name.ends_with(".lock") {
        return true;
    }
    is_root
        && match kind {
            // Checkouts git knows by their path: a copy is broken, and moving
            // one would empty a worktree that is in use.
            TreeKind::Project => name == "worktrees",
            TreeKind::Config => NOT_COPIED.contains(&name),
            TreeKind::Data => name == "config.toml" || NOT_COPIED.contains(&name),
        }
}

fn copy_one_file(
    src: &Path,
    dst: &Path,
    options: MigrationOptions,
    report: &mut MigrationReport,
) -> Result<()> {
    if is_symlink(dst)? {
        report.skipped_symlinks.push(dst.to_path_buf());
        return Ok(());
    }
    if dst.try_exists()? && !options.force {
        report.skipped_existing.push(dst.to_path_buf());
        return Ok(());
    }

    if !options.dry_run {
        let parent = dst
            .parent()
            .with_context(|| format!("Destination has no parent: {}", dst.display()))?;
        ensure_home(parent)?;

        // Streamed, because a model file can be larger than memory.
        let mut source: Box<dyn std::io::Read> = if dst.ends_with("remote.env") {
            let text = fs::read_to_string(src)
                .with_context(|| format!("Cannot read {}", src.display()))?;
            Box::new(std::io::Cursor::new(rename_settings(&text)))
        } else {
            Box::new(fs::File::open(src).with_context(|| format!("Cannot read {}", src.display()))?)
        };
        let tmp = parent.join(format!(".migrate-{}.tmp", uuid::Uuid::new_v4()));
        let write_result = (|| -> Result<()> {
            let mut file_opts = fs::OpenOptions::new();
            file_opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
                let is_private = dst
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| PRIVATE_FILENAMES.contains(&n));
                let mode = if is_private {
                    0o600
                } else {
                    fs::metadata(src)
                        .map(|m| m.permissions().mode() & 0o777)
                        .unwrap_or(0o644)
                };
                file_opts.mode(mode);
            }
            let mut file = file_opts.open(&tmp)?;
            std::io::copy(&mut source, &mut file)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp, dst).with_context(|| format!("Cannot write {}", dst.display()))?;
            Ok(())
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&tmp);
            return write_result;
        }
    }

    report.migrated.push((src.to_path_buf(), dst.to_path_buf()));
    Ok(())
}

/// Point the paths in the migrated `config.toml`, such as
/// `memory.local_model_dir`, at what was copied from the old directories.
fn repoint_config(config: &Path, paths: &MigrationPaths) -> Result<()> {
    let text =
        fs::read_to_string(config).with_context(|| format!("Cannot read {}", config.display()))?;
    let mut moved: Vec<(&Path, &Path)> = [
        (paths.legacy_data.as_deref(), paths.new_data.as_path()),
        (paths.legacy_config.as_deref(), paths.new_config.as_path()),
    ]
    .into_iter()
    .filter_map(|(old, new)| Some((old?, new)))
    .filter(|(old, new)| old != new)
    .collect();
    // The inner of two nested directories is the one a path in it belongs to.
    moved.sort_by_key(|(old, _)| std::cmp::Reverse(old.as_os_str().len()));
    let repointed = repoint(&text, &moved);
    if repointed != text {
        // Written over in place: the copy is private already.
        fs::write(config, repointed)
            .with_context(|| format!("Cannot write {}", config.display()))?;
    }
    Ok(())
}

/// `text` with each quoted path inside an old directory of `moved` changed to
/// the same path in the new one, where there is something at it.
fn repoint(text: &str, moved: &[(&Path, &Path)]) -> String {
    text.split_inclusive('\n')
        .map(|line| {
            let Some((key, value)) = line.split_once('=') else {
                return line.to_owned();
            };
            let Ok(toml::Value::String(path)) = value.trim().parse::<toml::Value>() else {
                return line.to_owned();
            };
            let target = moved.iter().find_map(|(old, new)| {
                let rest = Path::new(&path).strip_prefix(old).ok()?;
                let target = new.join(rest);
                target.exists().then_some(target)
            });
            match target {
                Some(target) => {
                    let quoted = toml::Value::String(target.to_string_lossy().into_owned());
                    format!("{key}= {quoted}\n")
                }
                None => line.to_owned(),
            }
        })
        .collect()
}

/// The service's environment file with its settings under their new names,
/// commented-out ones included. Buildog's service reads only those.
fn rename_settings(text: &str) -> String {
    text.split_inclusive('\n')
        .map(|line| {
            let start = line.find(|c: char| c != '#' && c != ' ').unwrap_or(0);
            let (lead, rest) = line.split_at(start);
            match rest.split_once('=') {
                Some((name, value)) => match renamed(name.trim_end()) {
                    Some(new) => format!("{lead}{new}={value}"),
                    None => line.to_owned(),
                },
                None => line.to_owned(),
            }
        })
        .collect()
}

fn remove_migrated_sources(paths: &MigrationPaths, report: &mut MigrationReport) {
    for (src, _) in &report.migrated {
        if fs::remove_file(src).is_ok() {
            report.removed_sources.push(src.clone());
        }
    }
    if let Some(old_cfg) = paths.legacy_config.as_deref() {
        prune_empty_dirs(old_cfg);
    }
    if let Some(old_data) = paths.legacy_data.as_deref() {
        prune_empty_dirs(old_data);
    }
    if let Some(project) = paths.project.as_deref() {
        prune_empty_dirs(&project.join(".builder"));
    }
}

fn prune_empty_dirs(dir: &Path) {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if fs::symlink_metadata(&path).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir()) {
            prune_empty_dirs(&path);
        }
    }
    let _ = fs::remove_dir(dir);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup_paths(root: &Path) -> MigrationPaths {
        MigrationPaths {
            legacy_config: Some(root.join("old-config")),
            new_config: root.join("new-config"),
            legacy_data: Some(root.join("old-data")),
            new_data: root.join("new-data"),
            project: Some(root.join("project")),
        }
    }

    #[test]
    fn migrates_config_data_and_project_files_without_clobbering() {
        let root = tempfile::tempdir().unwrap();
        let paths = setup_paths(root.path());

        let old_cfg = paths.legacy_config.as_ref().unwrap();
        let old_data = paths.legacy_data.as_ref().unwrap();
        let project = paths.project.as_ref().unwrap();
        fs::create_dir_all(old_cfg.join("skills/deploy")).unwrap();
        fs::create_dir_all(old_data.join("models")).unwrap();
        fs::create_dir_all(project.join(".builder/rules")).unwrap();

        fs::write(old_cfg.join("config.toml"), "default_profile = \"local\"\n").unwrap();
        fs::write(old_cfg.join("skills/deploy/SKILL.md"), "# Deploy\n").unwrap();
        fs::write(old_data.join("builder.sqlite3"), b"sqlite-main").unwrap();
        fs::write(old_data.join("builder.sqlite3-wal"), b"sqlite-wal").unwrap();
        fs::write(old_data.join("desktop.json"), "{\"recent\":[]}").unwrap();
        fs::write(old_data.join("local-server.pid"), "99999").unwrap();
        fs::write(old_data.join("config.lock"), "").unwrap();
        fs::write(
            project.join(".builder.toml"),
            "default_profile = \"local\"\n",
        )
        .unwrap();
        fs::write(project.join(".builder/rules/rust.md"), "Use clippy.\n").unwrap();

        // Dry run reports files without touching disk.
        let preview = migrate(
            &paths,
            MigrationOptions {
                dry_run: true,
                remove_old: true,
                force: false,
            },
        )
        .unwrap();
        assert_eq!(preview.migrated.len(), 5);
        assert!(!paths.new_config.exists());
        assert!(!paths.new_data.exists());
        assert!(!project.join(".buildog.toml").exists());

        // Real copy migrates everything except ephemeral locks/pids.
        let report = migrate(&paths, MigrationOptions::default()).unwrap();
        assert_eq!(report.migrated.len(), 5);
        assert!(report.skipped_existing.is_empty());
        assert_eq!(
            fs::read_to_string(paths.new_config.join("config.toml")).unwrap(),
            "default_profile = \"local\"\n"
        );
        assert_eq!(
            fs::read_to_string(paths.new_config.join("skills/deploy/SKILL.md")).unwrap(),
            "# Deploy\n"
        );
        // The journal is left to `builder-store`, under either name.
        for name in ["builder.sqlite3", "buildog.sqlite3"] {
            assert!(!paths.new_data.join(name).exists());
        }
        assert_eq!(
            fs::read_to_string(paths.new_data.join("desktop.json")).unwrap(),
            "{\"recent\":[]}"
        );
        assert!(!paths.new_data.join("local-server.pid").exists());
        assert!(!paths.new_data.join("config.lock").exists());
        assert_eq!(
            fs::read_to_string(project.join(".buildog.toml")).unwrap(),
            "default_profile = \"local\"\n"
        );
        assert_eq!(
            fs::read_to_string(project.join(".buildog/rules/rust.md")).unwrap(),
            "Use clippy.\n"
        );
        // Originals remain intact when remove_old is false.
        assert!(old_cfg.join("config.toml").exists());
        assert!(old_data.join("builder.sqlite3").exists());

        // Re-running without --force skips all existing files.
        fs::write(paths.new_data.join("desktop.json"), "newer").unwrap();
        let second = migrate(&paths, MigrationOptions::default()).unwrap();
        assert!(second.migrated.is_empty());
        assert_eq!(second.skipped_existing.len(), 5);
        assert_eq!(
            fs::read_to_string(paths.new_data.join("desktop.json")).unwrap(),
            "newer"
        );
    }

    #[test]
    fn move_mode_removes_migrated_files_and_prunes_empty_dirs() {
        let root = tempfile::tempdir().unwrap();
        let paths = setup_paths(root.path());
        let old_cfg = paths.legacy_config.as_ref().unwrap();
        let project = paths.project.as_ref().unwrap();
        fs::create_dir_all(old_cfg).unwrap();
        fs::create_dir_all(project.join(".builder")).unwrap();
        fs::write(old_cfg.join("config.toml"), "default_profile = \"local\"\n").unwrap();
        fs::write(project.join(".builder/review.md"), "- Check errors\n").unwrap();

        let report = migrate(
            &paths,
            MigrationOptions {
                dry_run: false,
                remove_old: true,
                force: false,
            },
        )
        .unwrap();
        assert_eq!(report.migrated.len(), 2);
        assert_eq!(report.removed_sources.len(), 2);
        assert!(!old_cfg.exists());
        assert!(!project.join(".builder").exists());
        assert!(paths.new_config.join("config.toml").exists());
        assert!(project.join(".buildog/review.md").exists());
    }

    #[test]
    fn what_buildog_rebuilds_and_live_worktrees_stay_where_they_are() {
        let root = tempfile::tempdir().unwrap();
        let paths = setup_paths(root.path());
        let old_data = paths.legacy_data.as_ref().unwrap();
        let old_project = paths.project.as_ref().unwrap().join(".builder");
        fs::create_dir_all(old_data.join("code-index")).unwrap();
        fs::create_dir_all(old_project.join("worktrees/one")).unwrap();
        fs::write(old_data.join("code-index/a.sqlite3"), "index").unwrap();
        fs::write(old_data.join("config.toml"), "# before the split\n").unwrap();
        fs::write(old_project.join("worktrees/one/main.rs"), "work").unwrap();
        fs::write(old_project.join("review.md"), "- Check errors\n").unwrap();

        let options = MigrationOptions {
            remove_old: true,
            ..Default::default()
        };
        let report = migrate(&paths, options).unwrap();
        assert_eq!(report.migrated.len(), 2, "{report:?}");
        assert!(old_project.join("worktrees/one/main.rs").exists());
        assert!(old_data.join("code-index/a.sqlite3").exists());
        assert!(!paths.new_data.join("code-index").exists());
        assert_eq!(
            fs::read_to_string(paths.new_config.join("config.toml")).unwrap(),
            "# before the split\n"
        );
    }

    #[test]
    fn one_home_for_everything_is_copied_once_and_without_its_journal() {
        let root = tempfile::tempdir().unwrap();
        let (old, new) = (root.path().join("old"), root.path().join("new"));
        fs::create_dir_all(&old).unwrap();
        for name in [
            "config.toml",
            "desktop.json",
            "builder.sqlite3",
            "buildog.sqlite3-wal",
        ] {
            fs::write(old.join(name), name).unwrap();
        }
        let paths = MigrationPaths {
            legacy_config: Some(old.clone()),
            new_config: new.clone(),
            legacy_data: Some(old),
            new_data: new.clone(),
            project: None,
        };
        let report = migrate(&paths, MigrationOptions::default()).unwrap();
        assert_eq!(report.migrated.len(), 2, "{report:?}");
        assert!(report.skipped_existing.is_empty());
        assert!(!new.join("builder.sqlite3").exists());
        assert!(!new.join("buildog.sqlite3-wal").exists());
    }

    #[test]
    fn the_service_environment_gets_the_new_names() {
        let root = tempfile::tempdir().unwrap();
        let paths = setup_paths(root.path());
        let old = paths.legacy_config.as_ref().unwrap();
        fs::create_dir_all(old).unwrap();
        fs::write(
            old.join("remote.env"),
            "# BUILDER notes\n\nBUILDER_REMOTE_GATEWAY='https://a.example/?x=1'\n\
             #BUILDER_REMOTE_ARGS=\"--approval read-only\"\nBUILDER_BASIC_AUTH=\"Basic x\"",
        )
        .unwrap();
        migrate(&paths, MigrationOptions::default()).unwrap();
        // A profile names BUILDER_BASIC_AUTH itself, so that one has to stay.
        assert_eq!(
            fs::read_to_string(paths.new_config.join("remote.env")).unwrap(),
            "# BUILDER notes\n\nBUILDOG_REMOTE_GATEWAY='https://a.example/?x=1'\n\
             #BUILDOG_REMOTE_ARGS=\"--approval read-only\"\nBUILDER_BASIC_AUTH=\"Basic x\""
        );
    }

    #[test]
    fn old_directories_are_pending_until_a_migration_ran() {
        let root = tempfile::tempdir().unwrap();
        let mut paths = setup_paths(root.path());
        assert!(pending(&paths).is_empty());
        let old_config = paths.legacy_config.clone().unwrap();
        let old_data = paths.legacy_data.clone().unwrap();
        fs::create_dir_all(&old_config).unwrap();
        fs::create_dir_all(&old_data).unwrap();
        fs::write(old_config.join("config.toml"), "").unwrap();
        fs::write(old_data.join("builder.sqlite3"), "").unwrap();
        assert_eq!(pending(&paths), [old_data.clone(), old_config.clone()]);

        let preview = MigrationOptions {
            dry_run: true,
            ..Default::default()
        };
        migrate(&paths, preview).unwrap();
        assert_eq!(pending(&paths).len(), 2);
        migrate(&paths, MigrationOptions::default()).unwrap();
        assert!(pending(&paths).is_empty());

        // An old home kept with `--home`: only its journal has a new name.
        fs::write(old_data.join("config.toml"), "").unwrap();
        paths.legacy_config = Some(old_data.clone());
        paths.new_config = old_data.clone();
        paths.new_data = old_data.clone();
        assert_eq!(pending(&paths), [old_data]);
    }

    #[cfg(unix)]
    #[test]
    fn links_are_reported_and_never_followed() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = tempfile::tempdir().unwrap();
        let paths = setup_paths(root.path());
        let old_config = paths.legacy_config.as_ref().unwrap();
        let old_data = paths.legacy_data.as_ref().unwrap();
        let project = paths.project.as_ref().unwrap();
        for dir in [old_config, old_data, project, &paths.new_config] {
            fs::create_dir_all(dir).unwrap();
        }
        let secret = root.path().join("secret");
        fs::write(&secret, "secret").unwrap();
        let links = [
            paths.new_config.join("hooks.toml"),
            old_config.join("skills"),
            old_data.join("config.toml"),
            project.join(".builder.toml"),
            project.join(".builder"),
        ];
        for link in &links {
            symlink(&secret, link).unwrap();
        }
        fs::write(old_config.join("hooks.toml"), "# hooks").unwrap();
        fs::write(old_data.join("remote-token"), "token").unwrap();

        let options = MigrationOptions {
            force: true,
            ..Default::default()
        };
        let report = migrate(&paths, options).unwrap();
        let mut skipped = report.skipped_symlinks;
        skipped.sort();
        let mut expected = links.to_vec();
        expected.sort();
        assert_eq!(skipped, expected);
        assert_eq!(fs::read_to_string(&secret).unwrap(), "secret");
        let mode = fs::metadata(paths.new_data.join("remote-token"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn detects_legacy_builder_env_vars() {
        let found = detect_legacy_env_vars([
            "PATH",
            "BUILDER_HOME",
            "BUILDOG_HOME",
            "BUILDER_SANDBOX",
            "BUILDER_BASIC_AUTH",
        ]);
        assert_eq!(
            found,
            vec![
                ("BUILDER_HOME".into(), "BUILDOG_HOME".into()),
                ("BUILDER_SANDBOX".into(), "BUILDOG_SANDBOX".into()),
            ]
        );
    }
}
