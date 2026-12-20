//! Filesystem Undo/Redo Engine.

use super::archive::{compress_to_archive, convert_archive, extract_archive, ArchiveFormat};
use super::executor::{
    canonicalize_parent_preserving_leaf, copy_path_safe, move_path_safe, trash_info_path_for,
    write_trash_info,
};
use crate::ui::Terminal;
use anyhow::{bail, Result};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// Return `true` if `path` exists (without following symlinks), propagating unexpected I/O errors.
fn path_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Remove a file, symlink, or directory tree at `path` if it exists on disk.
fn remove_path_if_exists(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                fs::remove_file(path)?;
            } else {
                fs::remove_dir_all(path)?;
            }
            Ok(())
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Recorded `.trashinfo` side-effect for a rename/move touching `Trash/files/`.
#[derive(Debug, Clone)]
pub struct TrashInfoUndo {
    pub src_info: PathBuf,
    pub src_bytes: Vec<u8>,
    pub dst_info: Option<PathBuf>,
    pub dst_existed: bool,
}

impl TrashInfoUndo {
    /// Revert the `.trashinfo` rename or deletion.
    fn revert(&self) -> Result<()> {
        if let Some(dst_info) = &self.dst_info
            && !self.dst_existed
            && path_exists(dst_info)?
        {
            if let Some(parent) = self.src_info.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::rename(dst_info, &self.src_info)?;
            return Ok(());
        }
        if let Some(parent) = self.src_info.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&self.src_info, &self.src_bytes)?;
        Ok(())
    }

    /// Re-apply the `.trashinfo` rename or deletion.
    fn reapply(&self) -> Result<()> {
        if !path_exists(&self.src_info)? {
            return Ok(());
        }
        if let Some(dst_info) = &self.dst_info {
            if !self.dst_existed && !path_exists(dst_info)? {
                if let Some(parent) = dst_info.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::rename(&self.src_info, dst_info)?;
            } else {
                fs::remove_file(&self.src_info)?;
            }
        } else {
            fs::remove_file(&self.src_info)?;
        }
        Ok(())
    }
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
    Renamed {
        from: PathBuf,
        to: PathBuf,
        trash_info: Option<TrashInfoUndo>,
    },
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
    Trashed {
        original_path: PathBuf,
        trash_path: PathBuf,
    },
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
            UndoAction::Renamed {
                from,
                to,
                trash_info,
            } => {
                if path_exists(to)? {
                    if path_exists(from)? {
                        bail!(
                            "Cannot undo rename/move: destination {:?} already exists",
                            from
                        );
                    }
                    move_path_safe(to, from)?;
                    if let Some(info) = trash_info {
                        info.revert()?;
                    }
                }
            }
            UndoAction::Trashed {
                original_path,
                trash_path,
            } => {
                if path_exists(trash_path)? {
                    if path_exists(original_path)? {
                        bail!(
                            "Cannot undo trash move: destination {:?} already exists",
                            original_path
                        );
                    }
                    move_path_safe(trash_path, original_path)?;
                    if let Some(info_path) = trash_info_path_for(trash_path) {
                        match fs::remove_file(info_path) {
                            Ok(()) => {}
                            Err(e) if e.kind() == ErrorKind::NotFound => {}
                            Err(e) => return Err(e.into()),
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Re-apply a previously reverted action (used for global filesystem redo).
    pub fn reapply(&self) -> Result<()> {
        self.reapply_with_terminal(None)
    }

    /// Re-apply a previously reverted action, optionally suspending `terminal` for encrypted archives.
    pub fn reapply_with_terminal(&self, terminal: Option<&mut Terminal>) -> Result<()> {
        match self {
            UndoAction::CreatedFile(path) => {
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    fs::create_dir_all(parent)?;
                }
                if !path_exists(path)? {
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
                if path_exists(from)? && !path_exists(to)? {
                    copy_path_safe(from, to, *is_dir)?;
                }
            }
            UndoAction::Renamed {
                from,
                to,
                trash_info,
            } => {
                if path_exists(from)? {
                    if path_exists(to)? {
                        bail!(
                            "Cannot redo rename/move: destination {:?} already exists",
                            to
                        );
                    }
                    move_path_safe(from, to)?;
                    if let Some(info) = trash_info {
                        info.reapply()?;
                    }
                }
            }
            UndoAction::Extracted {
                archive,
                dest_dir,
                format,
            } => {
                if !path_exists(dest_dir)? {
                    if !path_exists(archive)? {
                        bail!(
                            "Cannot redo archive extraction: source {:?} no longer exists",
                            archive
                        );
                    }
                    extract_archive(archive, dest_dir, *format, terminal)?;
                }
            }
            UndoAction::Compressed {
                source,
                archive,
                format,
            } => {
                if !path_exists(archive)? {
                    if !path_exists(source)? {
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
                if !path_exists(to)? {
                    if !path_exists(from)? {
                        bail!(
                            "Cannot redo archive conversion: source {:?} no longer exists",
                            from
                        );
                    }
                    convert_archive(from, to, *from_format, *to_format, terminal)?;
                }
            }
            UndoAction::Trashed {
                original_path,
                trash_path,
            } => {
                if path_exists(original_path)? {
                    if path_exists(trash_path)? {
                        bail!(
                            "Cannot redo trash move: destination {:?} already exists",
                            trash_path
                        );
                    }
                    let resolved = canonicalize_parent_preserving_leaf(original_path);
                    move_path_safe(original_path, trash_path)?;
                    write_trash_info(&resolved, trash_path)?;
                }
            }
        }
        Ok(())
    }
}
