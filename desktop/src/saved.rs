//! What the app remembers between starts: the projects opened before, in
//! `desktop.json` next to Buildog's own data.

use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_PROJECTS: usize = 12;

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Saved {
    /// Most recently opened first.
    pub projects: Vec<SavedProject>,
    /// The size of the last window, in logical pixels.
    pub window: Option<(f64, f64)>,
    /// The theme chosen last. Without one, the system's is used.
    pub light: Option<bool>,
    /// The user does not want the app to look for new versions by itself.
    pub no_update_checks: bool,
    /// The user did not want Builder's settings and chats brought over.
    pub declined_import: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedProject {
    pub path: PathBuf,
    /// The port its page was last served on. The page keeps its theme by
    /// address, so it is served there again when the port is free.
    pub port: Option<u16>,
    /// The address last shown in its preview.
    pub preview: Option<String>,
    /// Kept at the top of the launcher and protected from recent-list eviction.
    pub pinned: bool,
    /// Unix timestamp in seconds when the project was last opened.
    pub last_opened: Option<i64>,
}

fn file(home: &Path) -> PathBuf {
    home.join("desktop.json")
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_secs()).ok())
        .unwrap_or(0)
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

    pub fn project(&self, path: &Path) -> Option<&SavedProject> {
        self.projects.iter().find(|project| project.path == path)
    }

    /// The entry of `path`, moved to the front of the list with an updated timestamp.
    pub fn opened(&mut self, path: &Path) -> &mut SavedProject {
        self.opened_at(path, unix_now())
    }

    pub fn opened_at(&mut self, path: &Path, now: i64) -> &mut SavedProject {
        let mut project = match self.projects.iter().position(|known| known.path == path) {
            Some(at) => self.projects.remove(at),
            None => SavedProject {
                path: path.to_owned(),
                ..Default::default()
            },
        };
        project.last_opened = Some(now);
        self.projects.insert(0, project);
        self.trim();
        &mut self.projects[0]
    }

    /// Add the projects of `other` that are not listed yet, after those that are.
    pub fn adopt(&mut self, other: Self) {
        for project in other.projects {
            if self.project(&project.path).is_none() {
                self.projects.push(project);
            }
        }
        self.trim();
    }

    /// Pin or unpin an existing saved project path.
    pub fn set_pinned(&mut self, path: &Path, pinned: bool) -> bool {
        let Some(project) = self
            .projects
            .iter_mut()
            .find(|project| project.path == path)
        else {
            return false;
        };
        project.pinned = pinned;
        if !pinned {
            self.trim();
        }
        true
    }

    /// Remove `path` from the saved project history.
    pub fn remove(&mut self, path: &Path) -> bool {
        let before = self.projects.len();
        self.projects.retain(|project| project.path != path);
        self.projects.len() != before
    }

    fn trim(&mut self) {
        while self.projects.len() > MAX_PROJECTS {
            if let Some(at) = self
                .projects
                .iter()
                .rposition(|project| !project.pinned)
                .filter(|&at| at > 0)
            {
                self.projects.remove(at);
            } else {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imported_projects_follow_the_ones_already_listed() {
        let listed = |paths: &[&str]| {
            let mut saved = Saved::default();
            for path in paths.iter().rev() {
                saved.opened_at(Path::new(path), 1);
            }
            saved
        };
        let mut saved = listed(&["/a", "/b"]);
        saved.adopt(listed(&["/b", "/c"]));
        let paths: Vec<_> = saved.projects.iter().map(|p| p.path.as_path()).collect();
        assert_eq!(paths, [Path::new("/a"), Path::new("/b"), Path::new("/c")]);
    }

    #[test]
    fn the_last_opened_project_is_first_and_keeps_what_was_saved_for_it() {
        let home = tempfile::tempdir().unwrap();
        let mut saved = Saved::load(home.path());
        assert!(saved.projects.is_empty());
        saved.opened_at(Path::new("/one"), 1_700_000_000).port = Some(4000);
        saved.set_pinned(Path::new("/one"), true);
        saved.opened_at(Path::new("/two"), 1_700_000_100);
        saved.opened_at(Path::new("/one"), 1_700_000_200);
        saved.window = Some((900.0, 700.0));
        saved.store(home.path());

        let saved = Saved::load(home.path());
        let paths: Vec<_> = saved.projects.iter().map(|p| p.path.clone()).collect();
        assert_eq!(paths, [PathBuf::from("/one"), PathBuf::from("/two")]);
        let one = saved.project(Path::new("/one")).unwrap();
        assert_eq!(one.port, Some(4000));
        assert!(one.pinned);
        assert_eq!(one.last_opened, Some(1_700_000_200));
        assert_eq!(
            saved.project(Path::new("/two")).unwrap().last_opened,
            Some(1_700_000_100)
        );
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
        assert!(saved.projects[0].last_opened.unwrap_or(0) > 0);
        std::fs::write(file(home.path()), "{ not json").unwrap();
        assert!(Saved::load(home.path()).projects.is_empty());
    }

    #[test]
    fn legacy_json_without_pinned_or_timestamps_loads_and_supports_pin_and_remove() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            file(home.path()),
            r#"{"projects":[{"path":"/legacy","port":4123,"preview":"http://localhost:3000"}]}"#,
        )
        .unwrap();

        let mut saved = Saved::load(home.path());
        let legacy = saved.project(Path::new("/legacy")).unwrap();
        assert!(!legacy.pinned);
        assert_eq!(legacy.last_opened, None);
        assert_eq!(legacy.port, Some(4123));

        assert!(saved.set_pinned(Path::new("/legacy"), true));
        assert!(!saved.set_pinned(Path::new("/missing"), true));

        // Pinned entries survive recent-list eviction when many unpinned folders open.
        for n in 0..MAX_PROJECTS + 4 {
            saved.opened_at(Path::new(&format!("/recent-{n}")), 1_700_001_000 + n as i64);
        }
        assert!(saved.project(Path::new("/legacy")).unwrap().pinned);
        assert_eq!(saved.projects.len(), MAX_PROJECTS);

        assert!(saved.set_pinned(Path::new("/legacy"), false));
        assert!(saved.remove(Path::new("/legacy")));
        assert!(!saved.remove(Path::new("/legacy")));
        assert!(saved.project(Path::new("/legacy")).is_none());
    }
}
