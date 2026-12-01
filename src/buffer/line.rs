//! Buffer line and metadata representation.

use std::path::PathBuf;

/// Immutable identifier assigned to each filesystem item loaded from disk.
/// This disambiguates text renames from deletes + creates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EntryId(pub usize);

/// Filesystem kind recorded for an entry loaded from disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileType {
    /// Regular file (or non-directory special entry).
    File,
    /// Directory.
    Directory,
    /// Symbolic link (target may be a file, directory, or broken).
    Symlink,
}

/// Cached filesystem metadata attached to a [`BufferLine`] loaded from disk.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ItemMeta {
    /// Entry type from `symlink_metadata`.
    pub file_type: FileType,
    /// File byte length (or 0 if metadata lookup failed).
    pub size: u64,
    /// Unix permission mode bits.
    pub permissions: u32,
    /// Last modification timestamp, when available.
    pub modified: Option<std::time::SystemTime>,
    /// Raw link target if `file_type` is [`FileType::Symlink`].
    pub symlink_target: Option<PathBuf>,
}

/// A single editable line in the Euler directory buffer.
#[derive(Debug, Clone)]
pub struct BufferLine {
    /// `Some(id)` if this line represents an existing file loaded from disk.
    /// `None` if this line was newly created / typed by the user.
    pub entry_id: Option<EntryId>,

    /// The editable filename or relative path.
    pub text: String,

    /// Original filesystem metadata (if loaded from disk).
    pub meta: Option<ItemMeta>,

    /// Original absolute filesystem path if this entry originated from disk (or was cut).
    pub source_path: Option<PathBuf>,

    /// Original absolute filesystem path if this line was yanked/copied (`yy` + `p`).
    pub copy_source: Option<PathBuf>,

    /// Whether this synthetic entry represents the current directory (`.`) at row 0.
    pub is_current_dir: bool,
}

impl BufferLine {
    /// Create a line representing an existing file or directory on disk.
    pub fn from_disk(entry_id: EntryId, name: String, source_path: PathBuf, meta: ItemMeta) -> Self {
        Self {
            entry_id: Some(entry_id),
            text: name,
            meta: Some(meta),
            source_path: Some(source_path),
            copy_source: None,
            is_current_dir: false,
        }
    }

    /// Create the synthetic `.` entry representing the pane's current directory.
    pub fn current_dir_entry(meta: ItemMeta) -> Self {
        Self {
            entry_id: None,
            text: ".".to_string(),
            meta: Some(meta),
            source_path: None,
            copy_source: None,
            is_current_dir: true,
        }
    }

    /// Create a brand new uncommitted line entered by the user.
    pub fn new_empty() -> Self {
        Self {
            entry_id: None,
            text: String::new(),
            meta: None,
            source_path: None,
            copy_source: None,
            is_current_dir: false,
        }
    }

    /// Whether this entry represents a directory (either from disk or indicated by trailing '/').
    pub fn is_dir(&self) -> bool {
        if let Some(meta) = &self.meta {
            meta.file_type == FileType::Directory
        } else {
            self.text.ends_with('/')
        }
    }

    /// Whether this entry represents a symbolic link.
    pub fn is_symlink(&self) -> bool {
        self.meta
            .as_ref()
            .map(|m| m.file_type == FileType::Symlink)
            .unwrap_or(false)
    }

    /// Return the clean filename without trailing slash.
    pub fn clean_name(&self) -> &str {
        self.text.trim_end_matches('/')
    }

    /// Whether this entry is a recognized archive file (not a directory).
    pub fn is_archive(&self) -> bool {
        !self.is_dir()
            && crate::engine::archive::strip_archive_extension(self.clean_name()).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_archive_detection() {
        let mut zip_line = BufferLine::new_empty();
        zip_line.text = "release.tar.gz".to_string();
        assert!(zip_line.is_archive());

        let mut dir_line = BufferLine::new_empty();
        dir_line.text = "folder.zip/".to_string();
        assert!(!dir_line.is_archive());

        let mut txt_line = BufferLine::new_empty();
        txt_line.text = "notes.md".to_string();
        assert!(!txt_line.is_archive());
    }
}
