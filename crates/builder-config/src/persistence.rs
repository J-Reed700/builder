//! How `config.toml` reaches disk: the cross-process lock that serializes
//! writers and the atomic, private replacement of the file.

use super::Config;
use anyhow::{Result, ensure};
use std::io::Write;
use std::path::Path;

impl Config {
    /// Take the exclusive advisory lock that serializes writes of
    /// `config.toml` across processes, waiting briefly before failing rather
    /// than hanging. Released when the returned file is dropped.
    pub(super) fn lock(home: &Path) -> Result<std::fs::File> {
        use fs2::FileExt;
        ensure_home(home)?;
        let file = crate::files::lockfile::private_lock_options().open(home.join("config.lock"))?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match file.try_lock_exclusive() {
                Ok(()) => return Ok(file),
                Err(error) if crate::files::lockfile::lock_contended(&error) => {
                    ensure!(
                        std::time::Instant::now() < deadline,
                        "Another Builder process is updating config.toml; retry the command"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Write this config as `config.toml` without taking the lock or checking
    /// what is on disk, for fixtures that build a config from scratch. It
    /// exists only in tests; the application changes the file with
    /// [`Config::update`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn save(&self, home: &Path) -> Result<()> {
        Self::write(home, &toml::to_string_pretty(self)?)?;
        Ok(())
    }

    pub(super) fn write(home: &Path, source: &str) -> Result<Option<String>> {
        ensure!(
            source.len() <= 1024 * 1024,
            "Config exceeds the 1 MiB limit; existing config unchanged"
        );
        ensure_home(home)?;
        let tmp = home.join(format!("config-{}.tmp", uuid::Uuid::new_v4()));
        let result = (|| -> Result<Option<String>> {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&tmp)?;
            file.write_all(source.as_bytes())?;
            file.sync_all()?;
            // Close the temporary handle before renaming so Windows does not
            // refuse replacement with a sharing violation.
            drop(file);
            // The file has changed once the rename has happened, so a
            // directory that cannot be flushed afterwards is not a failed
            // write: the new config is in place, only its survival of a crash
            // is in doubt, so the caller is told rather than refused.
            let path = home.join("config.toml");
            let unflushed = crate::files::atomic_file::replace_file(&tmp, &path)?;
            Ok(unflushed.map(|error| {
                format!(
                    "`{}` was saved but its directory could not be flushed to disk: {error}",
                    path.display()
                )
            }))
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }
}

pub fn ensure_home(home: &Path) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(home)?;
    Ok(())
}
