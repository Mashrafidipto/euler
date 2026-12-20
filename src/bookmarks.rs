//! Separated folder and file bookmarks persisted in `$XDG_CONFIG_HOME/euler/bookmarks.yaml`
//! (or `~/.config/euler/bookmarks.yaml`).

use crate::buffer::dir_buffer::normalize_lexical_path;
use crate::config::{deserialize_null_default, dirs_config_path, expand_tilde, resolve_home_dir};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// Which separated section is active inside the Bookmark Menu (`gb` / `:bm`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BookmarkTab {
    Folders,
    Files,
}

impl BookmarkTab {
    /// Switch between `Folders` and `Files`.
    pub fn toggle(self) -> Self {
        match self {
            BookmarkTab::Folders => BookmarkTab::Files,
            BookmarkTab::Files => BookmarkTab::Folders,
        }
    }

    /// Lowercase singular label used in status messages and empty hints.
    pub fn item_kind(self) -> &'static str {
        match self {
            BookmarkTab::Folders => "folder",
            BookmarkTab::Files => "file",
        }
    }
}

/// Persisted folder and file bookmarks loaded from `$XDG_CONFIG_HOME/euler/bookmarks.yaml`
/// (or `~/.config/euler/bookmarks.yaml`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Bookmarks {
    /// Bookmarked folder paths, kept separate from files.
    #[serde(deserialize_with = "deserialize_null_default")]
    pub folders: Vec<PathBuf>,

    /// Bookmarked file paths, kept separate from folders.
    #[serde(deserialize_with = "deserialize_null_default")]
    pub files: Vec<PathBuf>,
}

/// Resolve the default bookmarks file path (`$XDG_CONFIG_HOME/euler/bookmarks.yaml`
/// or `~/.config/euler/bookmarks.yaml`).
pub(crate) fn default_bookmarks_path() -> Option<PathBuf> {
    dirs_config_path().map(|dir| dir.join("euler").join("bookmarks.yaml"))
}

impl Bookmarks {
    /// Load bookmarks from `path`, returning empty bookmarks if the file does not exist yet.
    pub fn load_from_path(path: &Path) -> Result<Self, String> {
        match fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => {
                return Err(format!(
                    "Error: failed to read bookmarks '{}': {}",
                    path.display(),
                    e
                ));
            }
            Ok(_) => {}
        }

        let content = fs::read_to_string(path).map_err(|e| {
            format!("Error: failed to read bookmarks '{}': {}", path.display(), e)
        })?;

        if content.trim().is_empty() {
            return Ok(Self::default());
        }

        let val: serde_yaml::Value = serde_yaml::from_str(&content).map_err(|e| {
            format!("Error: invalid YAML in bookmarks '{}': {}", path.display(), e)
        })?;
        if val.is_null() {
            return Ok(Self::default());
        }

        let mut loaded = serde_yaml::from_value::<Bookmarks>(val).map_err(|e| {
            format!("Error: invalid bookmarks '{}': {}", path.display(), e)
        })?;
        loaded.folders = normalize_list(loaded.folders);
        loaded.files = normalize_list(loaded.files);
        Ok(loaded)
    }

    /// Persist bookmarks cleanly to `path`, creating parent directories as needed.
    pub fn save_to_path(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "Error: failed to create bookmarks dir '{}': {}",
                    parent.display(),
                    e
                )
            })?;
        }

        let yaml = serde_yaml::to_string(self).map_err(|e| {
            format!("Error: failed to serialize bookmarks: {}", e)
        })?;

        let tmp_name = format!(
            ".{}.tmp.{}",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("bookmarks.yaml"),
            std::process::id()
        );
        let tmp_path = path.with_file_name(tmp_name);
        fs::write(&tmp_path, yaml).map_err(|e| {
            format!("Error: failed to write bookmarks '{}': {}", path.display(), e)
        })?;
        if let Err(e) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!(
                "Error: failed to save bookmarks '{}': {}",
                path.display(),
                e
            ));
        }
        Ok(())
    }

    /// Immutable slice for the given separated bookmark tab.
    pub fn list(&self, tab: BookmarkTab) -> &[PathBuf] {
        match tab {
            BookmarkTab::Folders => &self.folders,
            BookmarkTab::Files => &self.files,
        }
    }

    /// Mutable list for the given separated bookmark tab.
    pub fn list_mut(&mut self, tab: BookmarkTab) -> &mut Vec<PathBuf> {
        match tab {
            BookmarkTab::Folders => &mut self.folders,
            BookmarkTab::Files => &mut self.files,
        }
    }

    /// Toggle `path` in `folders`, returning `true` if added or `false` if removed.
    pub fn toggle_folder(&mut self, path: &Path) -> bool {
        toggle_in_list(&mut self.folders, path)
    }

    /// Toggle `path` in `files`, returning `true` if added or `false` if removed.
    pub fn toggle_file(&mut self, path: &Path) -> bool {
        toggle_in_list(&mut self.files, path)
    }

    /// Remove and return the bookmark at `idx` in `tab`, if in bounds.
    pub fn remove_at(&mut self, tab: BookmarkTab, idx: usize) -> Option<PathBuf> {
        let list = self.list_mut(tab);
        if idx < list.len() {
            Some(list.remove(idx))
        } else {
            None
        }
    }

    /// Return `true` when `path` is already present in `folders`.
    pub fn contains_folder(&self, path: &Path) -> bool {
        contains_path(&self.folders, path)
    }

    /// Return `true` when `path` is already present in `files`.
    pub fn contains_file(&self, path: &Path) -> bool {
        contains_path(&self.files, path)
    }
}

/// Normalize a single stored or toggled path (expanding leading `~/` and cleaning `.`/`..`).
pub(crate) fn normalize_bookmark_path(path: &Path) -> Option<PathBuf> {
    let raw = path.to_string_lossy();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let home = resolve_home_dir();
    let expanded = expand_tilde(trimmed, home.as_deref());
    Some(normalize_lexical_path(Path::new(&expanded)))
}

fn normalize_list(entries: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in entries {
        if let Some(norm) = normalize_bookmark_path(&entry)
            && !contains_path(&out, &norm)
        {
            out.push(norm);
        }
    }
    out
}

fn paths_match(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    matches!(
        (a.canonicalize(), b.canonicalize()),
        (Ok(ca), Ok(cb)) if ca == cb
    )
}

fn contains_path(list: &[PathBuf], target: &Path) -> bool {
    let Some(norm) = normalize_bookmark_path(target) else {
        return false;
    };
    list.iter().any(|existing| paths_match(existing, &norm))
}

fn toggle_in_list(list: &mut Vec<PathBuf>, target: &Path) -> bool {
    let Some(norm) = normalize_bookmark_path(target) else {
        return false;
    };
    if let Some(pos) = list.iter().position(|existing| paths_match(existing, &norm)) {
        list.remove(pos);
        false
    } else {
        list.push(norm);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bookmarks_toggle_dedup_and_yaml_roundtrip() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_bookmarks_unit_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        let dir_a = temp_dir.join("proj");
        let file_a = temp_dir.join("notes.md");
        fs::create_dir_all(&dir_a).unwrap();
        fs::write(&file_a, "# notes").unwrap();
        let yaml_path = temp_dir.join("cfg/euler/bookmarks.yaml");

        let mut bm = Bookmarks::default();
        assert!(bm.toggle_folder(&dir_a));
        assert!(bm.contains_folder(&dir_a));
        assert!(!bm.contains_file(&dir_a));

        assert!(bm.toggle_file(&file_a));
        assert!(bm.contains_file(&file_a));
        assert!(!bm.contains_folder(&file_a));

        bm.save_to_path(&yaml_path).unwrap();
        if let Some(default_path) = default_bookmarks_path() {
            assert!(default_path.ends_with(Path::new("euler").join("bookmarks.yaml")));
        }
        let reloaded = Bookmarks::load_from_path(&yaml_path).unwrap();
        assert_eq!(reloaded, bm);

        // Toggle off removes cleanly
        let mut bm2 = reloaded;
        assert!(!bm2.toggle_folder(&dir_a));
        assert!(bm2.folders.is_empty());
        assert_eq!(bm2.files.len(), 1);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_bookmarks_null_and_empty_yaml_safe() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_bookmarks_null_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();
        let yaml_path = temp_dir.join("bookmarks.yaml");

        fs::write(&yaml_path, "# empty\n").unwrap();
        assert_eq!(
            Bookmarks::load_from_path(&yaml_path).unwrap(),
            Bookmarks::default()
        );

        fs::write(&yaml_path, "folders: null\nfiles: null\n").unwrap();
        assert_eq!(
            Bookmarks::load_from_path(&yaml_path).unwrap(),
            Bookmarks::default()
        );

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_bookmarks_contains_normalizes_and_broken_symlink_errors() {
        let mut bm = Bookmarks::default();
        let target = PathBuf::from("/tmp/euler_nonexistent_dir_xyz/sub");
        assert!(bm.toggle_folder(&target));
        assert!(bm.contains_folder(&PathBuf::from(
            "/tmp/euler_nonexistent_dir_xyz/nested/../sub"
        )));
        assert!(!bm.contains_file(Path::new("   ")));

        #[cfg(unix)]
        {
            let temp_dir = std::env::temp_dir()
                .join(format!("euler_bookmarks_broken_sym_{}", std::process::id()));
            let _ = fs::remove_dir_all(&temp_dir);
            fs::create_dir_all(&temp_dir).unwrap();
            let yaml_link = temp_dir.join("bookmarks.yaml");
            std::os::unix::fs::symlink(temp_dir.join("missing.yaml"), &yaml_link).unwrap();
            assert!(Bookmarks::load_from_path(&yaml_link).is_err());
            let _ = fs::remove_dir_all(&temp_dir);
        }
    }
}
