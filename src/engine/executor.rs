//! Filesystem Action Executor: applies FsPlan changes atomically to disk.

use super::archive::{compress_to_archive, convert_archive, extract_archive};
use super::diff::{FsAction, FsPlan};
use super::undo::UndoAction;
use crate::ui::Terminal;
use anyhow::{bail, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

/// Execute all actions in the given plan without an interactive terminal.
pub fn execute_plan(plan: &FsPlan, trash_deletes: bool) -> Result<Vec<UndoAction>> {
    execute_plan_with_terminal(plan, trash_deletes, None)
}

/// Execute all actions in the given plan, optionally suspending `terminal` for interactive
/// password prompts (e.g. encrypted archives).
pub fn execute_plan_with_terminal(
    plan: &FsPlan,
    trash_deletes: bool,
    mut terminal: Option<&mut Terminal>,
) -> Result<Vec<UndoAction>> {
    let mut undo_log = Vec::new();

    for action in &plan.actions {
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
                if *is_dir {
                    undo_log.push(UndoAction::CreatedDir(to.clone()));
                } else {
                    undo_log.push(UndoAction::CreatedFile(to.clone()));
                }
            }

            FsAction::Extract {
                archive,
                dest_dir,
                format,
                remove_source,
            } => {
                extract_archive(archive, dest_dir, *format, terminal.as_deref_mut())?;
                undo_log.push(UndoAction::CreatedDir(dest_dir.clone()));

                if *remove_source && fs::symlink_metadata(archive).is_ok() {
                    if trash_deletes {
                        let trash_dest = move_to_trash(archive)?;
                        undo_log.push(UndoAction::Trashed {
                            original_path: archive.clone(),
                            trash_path: trash_dest,
                        });
                    } else {
                        fs::remove_file(archive)
                            .with_context(|| format!("Failed to remove archive: {:?}", archive))?;
                    }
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

                if *remove_source && let Ok(meta) = fs::symlink_metadata(source) {
                    if trash_deletes {
                        let trash_dest = move_to_trash(source)?;
                        undo_log.push(UndoAction::Trashed {
                            original_path: source.clone(),
                            trash_path: trash_dest,
                        });
                    } else if meta.is_dir() {
                        fs::remove_dir_all(source)
                            .with_context(|| format!("Failed to remove source dir: {:?}", source))?;
                    } else {
                        fs::remove_file(source)
                            .with_context(|| format!("Failed to remove source file: {:?}", source))?;
                    }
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
                convert_archive(
                    from,
                    to,
                    *from_format,
                    *to_format,
                    terminal.as_deref_mut(),
                )?;
                undo_log.push(UndoAction::CreatedFile(to.clone()));

                if *remove_source && fs::symlink_metadata(from).is_ok() {
                    if trash_deletes {
                        let trash_dest = move_to_trash(from)?;
                        undo_log.push(UndoAction::Trashed {
                            original_path: from.clone(),
                            trash_path: trash_dest,
                        });
                    } else {
                        fs::remove_file(from)
                            .with_context(|| format!("Failed to remove source archive: {:?}", from))?;
                    }
                }
            }

            FsAction::Delete { path, is_dir } => {
                if fs::symlink_metadata(path).is_err() {
                    continue;
                }

                if trash_deletes {
                    let trash_dest = move_to_trash(path)?;
                    undo_log.push(UndoAction::Trashed {
                        original_path: path.clone(),
                        trash_path: trash_dest,
                    });
                } else if *is_dir {
                    fs::remove_dir_all(path)
                        .with_context(|| format!("Failed to remove directory: {:?}", path))?;
                } else {
                    fs::remove_file(path)
                        .with_context(|| format!("Failed to remove file: {:?}", path))?;
                }
            }
        }
    }

    Ok(undo_log)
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
fn copy_path_safe(from: &Path, to: &Path, is_dir: bool) -> Result<()> {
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
