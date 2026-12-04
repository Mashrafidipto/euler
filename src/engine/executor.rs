//! Filesystem Action Executor: applies FsPlan changes atomically to disk.

use super::archive::{compress_to_archive, convert_archive, extract_archive};
use super::diff::{FsAction, FsPlan};
use super::undo::UndoAction;
use crate::ui::Terminal;
use anyhow::{bail, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

/// Error returned when a plan fails partway through and automatic rollback could not revert every completed step.
#[derive(Debug)]
pub struct PartialExecutionError {
    pub message: String,
    pub remaining_undo: Vec<UndoAction>,
}

impl std::fmt::Display for PartialExecutionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PartialExecutionError {}

/// Execute all actions in the given plan without an interactive terminal.
pub fn execute_plan(plan: &FsPlan, trash_deletes: bool) -> Result<Vec<UndoAction>> {
    execute_plan_with_terminal(plan, trash_deletes, None)
}

/// Execute all actions in the given plan, optionally suspending `terminal` for interactive
/// password prompts (e.g. encrypted archives). If any step fails partway through, previously
/// completed steps are automatically rolled back in reverse order.
pub fn execute_plan_with_terminal(
    plan: &FsPlan,
    trash_deletes: bool,
    mut terminal: Option<&mut Terminal>,
) -> Result<Vec<UndoAction>> {
    let mut undo_log = Vec::new();

    for action in &plan.actions {
        if let Err(err) =
            execute_single_action(action, trash_deletes, terminal.as_deref_mut(), &mut undo_log)
        {
            let mut un_reverted = Vec::new();
            for done in undo_log.into_iter().rev() {
                if done.revert().is_err() {
                    un_reverted.push(done);
                }
            }
            un_reverted.reverse();

            if un_reverted.is_empty() {
                return Err(err.context("Rolled back completed changes after execution error"));
            }
            return Err(PartialExecutionError {
                message: format!(
                    "{} (automatic rollback left {} un-reverted steps)",
                    err,
                    un_reverted.len()
                ),
                remaining_undo: un_reverted,
            }
            .into());
        }
    }

    Ok(undo_log)
}

/// Execute one [`FsAction`] and record its reversible [`UndoAction`] entries into `undo_log`.
fn execute_single_action(
    action: &FsAction,
    trash_deletes: bool,
    terminal: Option<&mut Terminal>,
    undo_log: &mut Vec<UndoAction>,
) -> Result<()> {
    match action {
        FsAction::CreateDir { path } => {
            if !path.exists() {
                fs::create_dir_all(path)
                    .with_context(|| format!("Failed to create directory: {:?}", path))?;
                undo_log.push(UndoAction::CreatedDir(path.clone()));
            }
        }

        FsAction::CreateFile { path } => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("Failed to create parent dirs for: {:?}", path))?;
            }
            fs::File::create(path)
                .with_context(|| format!("Failed to create file: {:?}", path))?;
            undo_log.push(UndoAction::CreatedFile(path.clone()));
        }

        FsAction::Rename { from, to } | FsAction::Move { from, to } => {
            move_path_safe(from, to)
                .with_context(|| format!("Failed to move {:?} to {:?}", from, to))?;
            undo_log.push(UndoAction::Renamed {
                from: from.clone(),
                to: to.clone(),
            });
        }

        FsAction::Copy { from, to, is_dir } => {
            copy_path_safe(from, to, *is_dir)
                .with_context(|| format!("Failed to copy {:?} to {:?}", from, to))?;
            let actual_is_dir = fs::symlink_metadata(to)
                .map(|m| m.is_dir())
                .unwrap_or(*is_dir);
            undo_log.push(UndoAction::Copied {
                from: from.clone(),
                to: to.clone(),
                is_dir: actual_is_dir,
            });
        }

        FsAction::Extract {
            archive,
            dest_dir,
            format,
            remove_source,
        } => {
            extract_archive(archive, dest_dir, *format, terminal)?;
            undo_log.push(UndoAction::CreatedDir(dest_dir.clone()));
            if *remove_source {
                remove_path_with_undo(archive, false, trash_deletes, undo_log)?;
            }
        }

        FsAction::Compress {
            source,
            archive,
            format,
            remove_source,
        } => {
            compress_to_archive(source, archive, *format)?;
            undo_log.push(UndoAction::CreatedFile(archive.clone()));
            if *remove_source {
                remove_path_with_undo(source, source.is_dir(), trash_deletes, undo_log)?;
            }
        }

        FsAction::ArchiveMismatch { from, to, .. } => {
            bail!(
                "Unresolved archive format change {:?} -> {:?}",
                from,
                to
            );
        }

        FsAction::ConvertArchive {
            from,
            to,
            from_format,
            to_format,
            remove_source,
        } => {
            convert_archive(from, to, *from_format, *to_format, terminal)?;
            undo_log.push(UndoAction::CreatedFile(to.clone()));
            if *remove_source {
                remove_path_with_undo(from, false, trash_deletes, undo_log)?;
            }
        }

        FsAction::Delete { path, is_dir } => {
            remove_path_with_undo(path, *is_dir, trash_deletes, undo_log)?;
        }
    }

    Ok(())
}

/// Remove or trash `path`, appending `UndoAction::Trashed` when moved to XDG Trash.
fn remove_path_with_undo(
    path: &Path,
    is_dir_hint: bool,
    trash_deletes: bool,
    undo_log: &mut Vec<UndoAction>,
) -> Result<()> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(());
    };

    if trash_deletes {
        let trash_dest = move_to_trash(path)?;
        undo_log.push(UndoAction::Trashed {
            original_path: path.to_path_buf(),
            trash_path: trash_dest,
        });
    } else if !meta.file_type().is_symlink() && (is_dir_hint || meta.is_dir()) {
        fs::remove_dir_all(path)
            .with_context(|| format!("Failed to remove directory: {:?}", path))?;
    } else {
        fs::remove_file(path).with_context(|| format!("Failed to remove file: {:?}", path))?;
    }
    Ok(())
}

/// Move a file or directory to the user's system trash following the XDG trash spec.
fn move_to_trash(target: &Path) -> Result<PathBuf> {
    let trash_dir = get_trash_dir()?;
    let files_dir = trash_dir.join("files");
    let info_dir = trash_dir.join("info");

    fs::create_dir_all(&files_dir)?;
    fs::create_dir_all(&info_dir)?;

    let file_name = target
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "unnamed".to_string());

    // Avoid trash collisions (using symlink_metadata so broken symlinks are not overwritten)
    let mut dest_file = files_dir.join(&file_name);
    let mut base_name = file_name.clone();
    let mut counter = 1;
    while dest_file.symlink_metadata().is_ok() {
        base_name = format!("{}.{}", file_name, counter);
        dest_file = files_dir.join(&base_name);
        counter += 1;
    }

    // Move to trash/files (with cross-device EXDEV fallback)
    move_path_safe(target, &dest_file)
        .with_context(|| format!("Failed to move {:?} to trash", target))?;

    // Write .trashinfo file
    let info_file = info_dir.join(format!("{}.trashinfo", base_name));
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let info_content = format!(
        "[Trash Info]\nPath={}\nDeletionTimestamp={}\n",
        target.canonicalize().unwrap_or_else(|_| target.to_path_buf()).display(),
        timestamp
    );
    let _ = fs::write(info_file, info_content);

    Ok(dest_file)
}

/// Retrieve the XDG trash directory ($XDG_DATA_HOME/Trash or ~/.local/share/Trash).
fn get_trash_dir() -> Result<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        return Ok(PathBuf::from(xdg).join("Trash"));
    }
    if let Ok(home) = std::env::var("HOME") {
        return Ok(PathBuf::from(home).join(".local/share/Trash"));
    }
    Ok(PathBuf::from("/tmp/Trash"))
}

/// Copy a file, symlink, or directory tree to `to`.
pub(crate) fn copy_path_safe(from: &Path, to: &Path, is_dir: bool) -> Result<()> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    let sym_meta = fs::symlink_metadata(from)?;
    if sym_meta.file_type().is_symlink() {
        let target = fs::read_link(from)?;
        std::os::unix::fs::symlink(&target, to)?;
    } else if is_dir || sym_meta.is_dir() {
        copy_dir_recursive(from, to)?;
    } else {
        fs::copy(from, to)?;
    }
    Ok(())
}

/// Move a file, symlink, or directory across paths, falling back to copy+remove on EXDEV (errno 18).
pub(crate) fn move_path_safe(from: &Path, to: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create parent dirs for: {:?}", to))?;
    }
    if let Err(e) = fs::rename(from, to) {
        if e.raw_os_error() == Some(18) {
            let sym_meta = fs::symlink_metadata(from)?;
            if sym_meta.file_type().is_symlink() {
                let target = fs::read_link(from)?;
                std::os::unix::fs::symlink(&target, to)?;
                fs::remove_file(from)?;
            } else if sym_meta.is_dir() {
                copy_dir_recursive(from, to)?;
                fs::remove_dir_all(from)
                    .with_context(|| format!("Failed to remove source dir after cross-device move: {:?}", from))?;
            } else {
                fs::copy(from, to)
                    .with_context(|| format!("Failed to copy file across devices: {:?} to {:?}", from, to))?;
                fs::remove_file(from)
                    .with_context(|| format!("Failed to remove source file after cross-device move: {:?}", from))?;
            }
        } else {
            return Err(e.into());
        }
    }
    Ok(())
}

/// Recursively copy a directory tree preserving symlinks (used as fallback for cross-device moves).
fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let entry_path = entry.path();
        let dest_path = dst.join(entry.file_name());
        let sym_meta = fs::symlink_metadata(&entry_path)?;
        if sym_meta.file_type().is_symlink() {
            let target = fs::read_link(&entry_path)?;
            std::os::unix::fs::symlink(&target, &dest_path)?;
        } else if sym_meta.is_dir() {
            copy_dir_recursive(&entry_path, &dest_path)?;
        } else {
            fs::copy(&entry_path, &dest_path)?;
        }
    }
    Ok(())
}
