//! What the app remembers between starts: the projects opened before, in
//! `desktop.json` next to Buildog's own data.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const MAX_PROJECTS: usize = 12;

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Saved {
    /// Most recently opened first.
    pub projects: Vec<Project>,
    /// The size of the last window, in logical pixels.
    pub window: Option<(f64, f64)>,
    /// The theme chosen last. Without one, the system's is used.
    pub light: Option<bool>,
    /// The user does not want the app to look for new versions by itself.
    pub no_update_checks: bool,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Project {
    pub path: PathBuf,
    /// The port its page was last served on. The page keeps its theme by
    /// address, so it is served there again when the port is free.
    pub port: Option<u16>,
    /// The address last shown in its preview.
    pub preview: Option<String>,
}

fn file(home: &Path) -> PathBuf {
    home.join("desktop.json")
}

impl Saved {
    /// A missing or damaged file is an empty list: nothing here is worth
    /// refusing to start over.
    pub fn load(home: &Path) -> Self {
        std::fs::read(file(home))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn store(&self, home: &Path) {
        let path = file(home);
        let partial = path.with_extension("json.tmp");
        let written = serde_json::to_vec_pretty(self)
            .map_err(std::io::Error::other)
            .and_then(|bytes| std::fs::write(&partial, bytes))
            .and_then(|()| std::fs::rename(&partial, &path));
        if let Err(error) = written {
            eprintln!("Could not save {}: {error}", path.display());
        }
    }

    pub fn project(&self, path: &Path) -> Option<&Project> {
        self.projects.iter().find(|project| project.path == path)
    }

    /// The entry of `path`, moved to the front of the list.
    pub fn opened(&mut self, path: &Path) -> &mut Project {
        let project = match self.projects.iter().position(|known| known.path == path) {
            Some(at) => self.projects.remove(at),
            None => Project {
                path: path.to_owned(),
                ..Default::default()
            },
        };
        self.projects.insert(0, project);
        self.projects.truncate(MAX_PROJECTS);
        &mut self.projects[0]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_opened_project_is_first_and_keeps_what_was_saved_for_it() {
        let home = tempfile::tempdir().unwrap();
        let mut saved = Saved::load(home.path());
        assert!(saved.projects.is_empty());
        saved.opened(Path::new("/one")).port = Some(4000);
        saved.opened(Path::new("/two"));
        saved.opened(Path::new("/one"));
        saved.window = Some((900.0, 700.0));
        saved.store(home.path());

        let saved = Saved::load(home.path());
        let paths: Vec<_> = saved.projects.iter().map(|p| p.path.clone()).collect();
        assert_eq!(paths, [PathBuf::from("/one"), PathBuf::from("/two")]);
        assert_eq!(saved.project(Path::new("/one")).unwrap().port, Some(4000));
        assert_eq!(saved.window, Some((900.0, 700.0)));
    }

    #[test]
    fn the_list_is_bounded_and_a_damaged_file_starts_a_new_one() {
        let home = tempfile::tempdir().unwrap();
        let mut saved = Saved::default();
        for n in 0..MAX_PROJECTS + 3 {
            saved.opened(Path::new(&format!("/{n}")));
        }
        assert_eq!(saved.projects.len(), MAX_PROJECTS);
        std::fs::write(file(home.path()), "{ not json").unwrap();
        assert!(Saved::load(home.path()).projects.is_empty());
    }
}
