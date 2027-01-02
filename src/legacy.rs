//! Bringing over what Builder, the name Buildog had before, left on this
//! computer: its settings, chats and memories. `buildog migrate` and the
//! desktop app both go through here, so they find the same files and import
//! them in the same order.

use anyhow::Result;
use builder_config::{
    location,
    migrate::{MigrationOptions, MigrationPaths, MigrationReport, migrate},
};
use builder_store::legacy::{ImportOptions, LEGACY_JOURNAL, LegacyImport, import_legacy_journal};
use std::path::Path;

/// Where Builder kept its files and where Buildog keeps them now. With an
/// explicit home (`--home`, `BUILDOG_HOME`), and for a home kept across the
/// rename, which holds the old journal itself, only that home is looked at.
pub fn paths(explicit_home: bool, data: &Path, config: &Path) -> MigrationPaths {
    let (legacy_config, legacy_data) = if explicit_home || data.join(LEGACY_JOURNAL).is_file() {
        (None, Some(data.to_path_buf()))
    } else {
        (
            location::legacy_directory().ok(),
            builder_config::legacy_home().ok(),
        )
    };
    MigrationPaths {
        legacy_config,
        new_config: config.to_path_buf(),
        legacy_data,
        new_data: data.to_path_buf(),
        project: None,
    }
}

/// Import the journal, then everything else. The journal goes first: if it is
/// in use, nothing else has moved yet.
pub fn bring_over(paths: &MigrationPaths, options: MigrationOptions) -> Result<MigrationReport> {
    let journal = match &paths.legacy_data {
        Some(old) => import_legacy_journal(
            old,
            &paths.new_data,
            ImportOptions {
                dry_run: options.dry_run,
                force: options.force,
                remove_old: options.remove_old,
            },
        )?,
        None => LegacyImport::Missing,
    };
    let mut report = migrate(paths, options)?;
    match journal {
        LegacyImport::Missing => {}
        LegacyImport::Symlink(path) => report.skipped_symlinks.insert(0, path),
        LegacyImport::Kept(path) => report.skipped_existing.insert(0, path),
        LegacyImport::Imported { from, to } => report.migrated.insert(0, (from, to)),
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_config::{Config, migrate::pending};
    use std::fs;

    #[test]
    fn an_import_copies_the_settings_once_and_leaves_the_originals() {
        let root = tempfile::tempdir().unwrap();
        let at = |name: &str| root.path().join(name);
        fs::create_dir_all(at("old-config")).unwrap();
        fs::create_dir_all(at("old-data")).unwrap();
        let mut config = Config::default();
        config.profiles.get_mut("local").unwrap().base_url = "https://models.example/v1".into();
        config.save(&at("old-config")).unwrap();
        let paths = MigrationPaths {
            legacy_config: Some(at("old-config")),
            new_config: at("new-config"),
            legacy_data: Some(at("old-data")),
            new_data: at("new-data"),
            project: None,
        };
        assert_eq!(pending(&paths), [at("old-config")]);
        let report = bring_over(&paths, MigrationOptions::default()).unwrap();
        assert!(!report.is_empty());
        assert!(pending(&paths).is_empty());
        assert_eq!(
            Config::load(&at("new-config")).unwrap().profiles["local"].base_url,
            "https://models.example/v1"
        );
        assert!(at("old-config").join("config.toml").is_file());
    }
}
