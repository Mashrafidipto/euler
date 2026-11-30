//! Filesystem Undo/Redo Engine.

use super::executor::{copy_path_safe, move_path_safe};
use anyhow::Result;
use std::fs;
use std::path::PathBuf;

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
    Trashed { original_path: PathBuf, trash_path: PathBuf },
}

impl UndoAction {
    /// Reverse this action.
    pub fn revert(&self) -> Result<()> {
        match self {
            UndoAction::CreatedFile(path) => {
                if fs::symlink_metadata(path).is_ok() {
                    fs::remove_file(path)?;
                }
            }
            UndoAction::CreatedDir(path) => {
                if let Ok(meta) = fs::symlink_metadata(path) {
                    if meta.is_dir() {
                        fs::remove_dir_all(path)?;
                    } else {
                        fs::remove_file(path)?;
                    }
                }
            }
            UndoAction::Copied { to, .. } => {
                if let Ok(meta) = fs::symlink_metadata(to) {
                    if meta.is_dir() {
                        fs::remove_dir_all(to)?;
                    } else {
                        fs::remove_file(to)?;
                    }
                }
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
            }
        }
        Ok(())
    }

    /// Re-apply a previously reverted action (used for global filesystem redo).
    pub fn reapply(&self) -> Result<()> {
        match self {
            UndoAction::CreatedFile(path) => {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                if fs::symlink_metadata(path).is_err() {
                    fs::File::create(path)?;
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
                    move_path_safe(from, to)?;
                }
            }
            UndoAction::Trashed { original_path, trash_path } => {
                if fs::symlink_metadata(original_path).is_ok() {
                    move_path_safe(original_path, trash_path)?;
                }
            }
        }
        Ok(())
    }
}
