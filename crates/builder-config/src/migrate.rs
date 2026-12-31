//! Explicit migration from legacy `builder` config, data, and project paths to
//! `buildog`.
//!
//! Invoked by `buildog migrate`. Never follows symlinks, never overwrites
//! existing destination files unless `force` is set, and treats the SQLite
//! journal files (`builder.sqlite3`, `-wal`, `-shm`) as one atomic group so a
//! stale WAL can never attach to a different database.

use crate::persistence::ensure_home;
use anyhow::{Context, Result};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

const LEGACY_DB: &str = "builder.sqlite3";
const NEW_DB: &str = "buildog.sqlite3";
const DB_SUFFIXES: [&str; 3] = ["", "-wal", "-shm"];

const EPHEMERAL_DATA_FILES: [&str; 5] = [
    "local-server.pid",
    "local-server.json",
    "builder-index.sqlite3",
    "builder-index.sqlite3-wal",
    "builder-index.sqlite3-shm",
];

const PRIVATE_FILENAMES: [&str; 6] = [
    "config.toml",
    "remote.env",
    "remote-token",
    "buildog.sqlite3",
    "buildog.sqlite3-wal",
    "buildog.sqlite3-shm",
];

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

/// Detect any `BUILDER_*` variables currently set in the environment and return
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
            let rest = name.strip_prefix("BUILDER_")?;
            Some((name.to_owned(), format!("BUILDOG_{rest}")))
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

    // 2. User data directory (sessions, DB, remote-token, desktop.json, models, ...).
    if let Some(old_data) = paths.legacy_data.as_deref()
        && old_data != paths.new_data.as_path()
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

    // 4. Clean up migrated originals if `--move` was requested.
    if options.remove_old && !options.dry_run {
        remove_migrated_sources(paths, &mut report);
    }

    Ok(report)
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
    // Handle SQLite database + WAL/SHM together as one atomic group.
    migrate_sqlite_group(old_data, new_data, options, report)?;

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

fn migrate_sqlite_group(
    old_data: &Path,
    new_data: &Path,
    options: MigrationOptions,
    report: &mut MigrationReport,
) -> Result<()> {
    let old_main = old_data.join(LEGACY_DB);
    if is_symlink(&old_main)? {
        report.skipped_symlinks.push(old_main);
        return Ok(());
    }
    if !old_main.is_file() {
        return Ok(());
    }

    let new_main = new_data.join(NEW_DB);
    if new_main.try_exists()? && !options.force {
        report.skipped_existing.push(new_main);
        return Ok(());
    }

    // Collect every existing component of the SQLite trio first; refuse symlinks.
    let mut group: Vec<(PathBuf, PathBuf)> = Vec::new();
    for suffix in DB_SUFFIXES {
        let src = old_data.join(format!("{LEGACY_DB}{suffix}"));
        let dst = new_data.join(format!("{NEW_DB}{suffix}"));
        if is_symlink(&src)? {
            report.skipped_symlinks.push(src);
            return Ok(());
        }
        if src.is_file() {
            group.push((src, dst));
        }
    }

    // When forcing over an existing database, drop stale destination WAL/SHM
    // companions that do not exist in the source so SQLite cannot replay them
    // onto the replaced database.
    if options.force && !options.dry_run {
        for suffix in ["-wal", "-shm"] {
            let src = old_data.join(format!("{LEGACY_DB}{suffix}"));
            let dst = new_data.join(format!("{NEW_DB}{suffix}"));
            if !src.exists() && dst.exists() {
                let _ = fs::remove_file(&dst);
            }
        }
    }

    for (src, dst) in group {
        copy_one_file(&src, &dst, options, report)?;
    }
    Ok(())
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

        if meta.file_type().is_symlink() {
            report.skipped_symlinks.push(src);
            continue;
        }
        if should_skip_entry(&name, is_root, kind) {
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
        && kind == TreeKind::Data
        && (name == "config.toml"
            || EPHEMERAL_DATA_FILES.contains(&name)
            || DB_SUFFIXES
                .iter()
                .any(|suffix| name == format!("{LEGACY_DB}{suffix}")))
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

        let bytes = fs::read(src).with_context(|| format!("Cannot read {}", src.display()))?;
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
            file.write_all(&bytes)?;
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
    fn migrates_config_data_sqlite_and_project_files_without_clobbering() {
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
        assert_eq!(preview.migrated.len(), 7);
        assert!(!paths.new_config.exists());
        assert!(!paths.new_data.exists());
        assert!(!project.join(".buildog.toml").exists());

        // Real copy migrates everything except ephemeral locks/pids.
        let report = migrate(&paths, MigrationOptions::default()).unwrap();
        assert_eq!(report.migrated.len(), 7);
        assert!(report.skipped_existing.is_empty());
        assert_eq!(
            fs::read_to_string(paths.new_config.join("config.toml")).unwrap(),
            "default_profile = \"local\"\n"
        );
        assert_eq!(
            fs::read_to_string(paths.new_config.join("skills/deploy/SKILL.md")).unwrap(),
            "# Deploy\n"
        );
        assert_eq!(
            fs::read(paths.new_data.join("buildog.sqlite3")).unwrap(),
            b"sqlite-main"
        );
        assert_eq!(
            fs::read(paths.new_data.join("buildog.sqlite3-wal")).unwrap(),
            b"sqlite-wal"
        );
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

        // Re-running without --force skips all existing files and leaves SQLite intact.
        fs::write(paths.new_data.join("buildog.sqlite3"), b"newer-db").unwrap();
        fs::remove_file(paths.new_data.join("buildog.sqlite3-wal")).unwrap();
        let second = migrate(&paths, MigrationOptions::default()).unwrap();
        assert!(second.migrated.is_empty());
        assert_eq!(second.skipped_existing.len(), 6);
        assert!(!paths.new_data.join("buildog.sqlite3-wal").exists());
        assert_eq!(
            fs::read(paths.new_data.join("buildog.sqlite3")).unwrap(),
            b"newer-db"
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
    fn force_replacing_db_drops_stale_destination_wal() {
        let root = tempfile::tempdir().unwrap();
        let paths = setup_paths(root.path());
        let old_data = paths.legacy_data.as_ref().unwrap();
        fs::create_dir_all(old_data).unwrap();
        fs::create_dir_all(&paths.new_data).unwrap();

        fs::write(old_data.join("builder.sqlite3"), b"old-clean-db").unwrap();
        fs::write(paths.new_data.join("buildog.sqlite3"), b"existing-db").unwrap();
        fs::write(paths.new_data.join("buildog.sqlite3-wal"), b"stale-wal").unwrap();

        let report = migrate(
            &paths,
            MigrationOptions {
                dry_run: false,
                remove_old: false,
                force: true,
            },
        )
        .unwrap();
        assert_eq!(report.migrated.len(), 1);
        assert_eq!(
            fs::read(paths.new_data.join("buildog.sqlite3")).unwrap(),
            b"old-clean-db"
        );
        assert!(!paths.new_data.join("buildog.sqlite3-wal").exists());
    }

    #[test]
    fn detects_legacy_builder_env_vars() {
        let found =
            detect_legacy_env_vars(["PATH", "BUILDER_HOME", "BUILDOG_HOME", "BUILDER_SANDBOX"]);
        assert_eq!(
            found,
            vec![
                ("BUILDER_HOME".into(), "BUILDOG_HOME".into()),
                ("BUILDER_SANDBOX".into(), "BUILDOG_SANDBOX".into()),
            ]
        );
    }
}
