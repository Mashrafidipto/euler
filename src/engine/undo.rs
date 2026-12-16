//! Filesystem Undo/Redo Engine.

use super::archive::{compress_to_archive, convert_archive, extract_archive, ArchiveFormat};
use super::executor::{
    canonicalize_parent_preserving_leaf, copy_path_safe, move_path_safe, trash_info_path_for,
    write_trash_info,
};
use anyhow::{bail, Result};
use std::fs;
use std::path::{Path, PathBuf};

/// Remove a file, symlink, or directory tree at `path` if it exists on disk.
fn remove_path_if_exists(path: &Path) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            fs::remove_file(path)?;
        } else {
            fs::remove_dir_all(path)?;
        }
    }
    Ok(())
}

/// A reversible action recorded during plan execution.
#[derive(Debug, Clone)]
pub enum UndoAction {
    CreatedFile(PathBuf),
    CreatedDir(PathBuf),
    Copied {
        from: PathBuf,
        to: PathBuf,
        is_dir: bool,
    },
    Renamed { from: PathBuf, to: PathBuf },
    Extracted {
        archive: PathBuf,
        dest_dir: PathBuf,
        format: ArchiveFormat,
    },
    Compressed {
        source: PathBuf,
        archive: PathBuf,
        format: ArchiveFormat,
    },
    ConvertedArchive {
        from: PathBuf,
        to: PathBuf,
        from_format: ArchiveFormat,
        to_format: ArchiveFormat,
    },
    Trashed { original_path: PathBuf, trash_path: PathBuf },
}

impl UndoAction {
    /// Reverse this action.
    pub fn revert(&self) -> Result<()> {
        match self {
            UndoAction::CreatedFile(path)
            | UndoAction::CreatedDir(path)
            | UndoAction::Copied { to: path, .. }
            | UndoAction::Extracted { dest_dir: path, .. }
            | UndoAction::Compressed { archive: path, .. }
            | UndoAction::ConvertedArchive { to: path, .. } => {
                remove_path_if_exists(path)?;
            }
            UndoAction::Renamed { from, to } => {
                if fs::symlink_metadata(to).is_ok() {
                    move_path_safe(to, from)?;
                }
            }
            UndoAction::Trashed { original_path, trash_path } => {
                if fs::symlink_metadata(trash_path).is_ok() {
                    move_path_safe(trash_path, original_path)?;
                }
                if let Some(info_path) = trash_info_path_for(trash_path) {
                    let _ = fs::remove_file(info_path);
                }
            }
        }
        Ok(())
    }

    /// Re-apply a previously reverted action (used for global filesystem redo).
    pub fn reapply(&self) -> Result<()> {
        match self {
            UndoAction::CreatedFile(path) => {
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    fs::create_dir_all(parent)?;
                }
                if fs::symlink_metadata(path).is_err() {
                    fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(path)?;
                }
            }
            UndoAction::CreatedDir(path) => {
                fs::create_dir_all(path)?;
            }
            UndoAction::Copied { from, to, is_dir } => {
                if fs::symlink_metadata(from).is_ok() && fs::symlink_metadata(to).is_err() {
                    copy_path_safe(from, to, *is_dir)?;
                }
            }
            UndoAction::Renamed { from, to } => {
                if fs::symlink_metadata(from).is_ok() {
                    if fs::symlink_metadata(to).is_ok() {
                        bail!(
                            "Cannot redo rename/move: destination {:?} already exists",
                            to
                        );
                    }
                    move_path_safe(from, to)?;
                }
            }
            UndoAction::Extracted {
                archive,
                dest_dir,
                format,
            } => {
                if fs::symlink_metadata(dest_dir).is_err() {
                    if fs::symlink_metadata(archive).is_err() {
                        bail!(
                            "Cannot redo archive extraction: source {:?} no longer exists",
                            archive
                        );
                    }
                    extract_archive(archive, dest_dir, *format, None)?;
                }
            }
            UndoAction::Compressed {
                source,
                archive,
                format,
            } => {
                if fs::symlink_metadata(archive).is_err() {
                    if fs::symlink_metadata(source).is_err() {
                        bail!(
                            "Cannot redo archive compression: source {:?} no longer exists",
                            source
                        );
                    }
                    compress_to_archive(source, archive, *format)?;
                }
            }
            UndoAction::ConvertedArchive {
                from,
                to,
                from_format,
                to_format,
            } => {
                if fs::symlink_metadata(to).is_err() {
                    if fs::symlink_metadata(from).is_err() {
                        bail!(
                            "Cannot redo archive conversion: source {:?} no longer exists",
                            from
                        );
                    }
                    convert_archive(from, to, *from_format, *to_format, None)?;
                }
            }
            UndoAction::Trashed { original_path, trash_path } => {
                if fs::symlink_metadata(original_path).is_ok() {
                    if fs::symlink_metadata(trash_path).is_ok() {
                        bail!(
                            "Cannot redo trash move: destination {:?} already exists",
                            trash_path
                        );
                    }
                    let resolved = canonicalize_parent_preserving_leaf(original_path);
                    move_path_safe(original_path, trash_path)?;
                    write_trash_info(&resolved, trash_path);
                }
            }
        }
        Ok(())
    }
}
