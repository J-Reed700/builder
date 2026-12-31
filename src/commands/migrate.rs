//! `buildog migrate` — move or copy legacy `builder` config, data, and project
//! files into Buildog's directories.

use anyhow::Result;
use builder::terminal::ui;
use builder_config::{
    self as config,
    migrate::{MigrationOptions, MigrationPaths, detect_legacy_env_vars},
};
use std::path::{Path, PathBuf};

#[derive(clap::Args)]
pub struct MigrateArgs {
    /// Preview what would be migrated without writing or deleting anything.
    #[arg(long)]
    pub dry_run: bool,
    /// Delete each legacy source file after it is copied and prune empty legacy
    /// directories.
    #[arg(long = "move")]
    pub remove_old: bool,
    /// Overwrite files that already exist in the Buildog destination.
    #[arg(long)]
    pub force: bool,
    /// Also migrate `.builder.toml` and `.builder/` in a project directory
    /// (defaults to the current workspace when passed without a path).
    #[arg(long, value_name = "PATH")]
    pub project: Option<Option<PathBuf>>,
    /// Override the legacy config directory to migrate from (default: ~/.config/builder).
    #[arg(long, value_name = "PATH")]
    pub from_config: Option<PathBuf>,
    /// Override the legacy data directory to migrate from.
    #[arg(long, value_name = "PATH")]
    pub from_data: Option<PathBuf>,
}

pub(crate) fn run(
    args: &MigrateArgs,
    workspace: &Path,
    new_data: &Path,
    new_config: &Path,
) -> Result<()> {
    let legacy_config = match &args.from_config {
        Some(path) => Some(path.clone()),
        None => config::location::legacy_directory().ok(),
    };
    let legacy_data = match &args.from_data {
        Some(path) => Some(path.clone()),
        None => config::legacy_home().ok(),
    };
    let project = args.project.as_ref().map(|maybe_path| {
        maybe_path
            .clone()
            .unwrap_or_else(|| workspace.to_path_buf())
    });

    let paths = MigrationPaths {
        legacy_config,
        new_config: new_config.to_path_buf(),
        legacy_data,
        new_data: new_data.to_path_buf(),
        project,
    };
    let options = MigrationOptions {
        dry_run: args.dry_run,
        remove_old: args.remove_old,
        force: args.force,
    };

    let mut report = config::migrate::migrate(&paths, options)?;
    report.legacy_env_vars = detect_legacy_env_vars(std::env::vars().map(|(k, _)| k));

    let verb = if args.dry_run {
        if args.remove_old {
            "Would move"
        } else {
            "Would copy"
        }
    } else if args.remove_old {
        "Moved"
    } else {
        "Copied"
    };

    if report.is_empty() {
        println!("No legacy Builder files found to migrate.");
    } else {
        for (src, dst) in &report.migrated {
            println!(
                "  {verb}: {} -> {}",
                ui::safe(&src.display().to_string()),
                ui::safe(&dst.display().to_string())
            );
        }
        for skipped in &report.skipped_existing {
            println!(
                "  Skipped (already exists; pass --force to overwrite): {}",
                ui::safe(&skipped.display().to_string())
            );
        }
        for skipped in &report.skipped_symlinks {
            println!(
                "  Skipped symlink: {}",
                ui::safe(&skipped.display().to_string())
            );
        }

        let count = report.migrated.len();
        let noun = if count == 1 { "file" } else { "files" };
        if args.dry_run {
            println!("\nDry run: {verb} {count} {noun}. Re-run without --dry-run to apply.");
        } else if args.remove_old {
            println!("\nMigrated {count} {noun} and removed the migrated legacy sources.");
        } else {
            println!(
                "\nCopied {count} {noun} to Buildog. Original files were left in place as a backup; delete them once verified (or use --move to remove originals while migrating)."
            );
        }
    }

    if !report.legacy_env_vars.is_empty() {
        println!("\nLegacy environment variables detected in this shell:");
        for (old, new) in &report.legacy_env_vars {
            println!("  {old} -> rename to {new}");
        }
    }

    Ok(())
}
