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

    // Capture canonical path BEFORE moving away (canonicalizing parent preserves symlinks/broken links)
    let original_path = canonicalize_parent_preserving_leaf(target);

    // Move to trash/files (with cross-device EXDEV fallback)
    move_path_safe(target, &dest_file)
        .with_context(|| format!("Failed to move {:?} to trash", target))?;

    // Write XDG spec .trashinfo file
    let info_file = info_dir.join(format!("{}.trashinfo", base_name));
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let info_content = format!(
        "[Trash Info]\nPath={}\nDeletionTimestamp={}\n",
        percent_encode_trash_path(&original_path),
        format_unix_timestamp_iso8601(secs)
    );
    let _ = fs::write(info_file, info_content);

    Ok(dest_file)
}

/// Resolve `target` to its canonical parent + filename so symlinks and pre-move paths are preserved.
fn canonicalize_parent_preserving_leaf(target: &Path) -> PathBuf {
    if let (Some(parent), Some(name)) = (target.parent(), target.file_name()) {
        let abs_parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if let Ok(canon_parent) = abs_parent.canonicalize() {
            return canon_parent.join(name);
        }
    }
    target.canonicalize().unwrap_or_else(|_| target.to_path_buf())
}

/// Percent-encode a filesystem path for XDG `.trashinfo` `Path=` entries.
fn percent_encode_trash_path(path: &Path) -> String {
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    };
    #[cfg(not(unix))]
    let bytes = path.to_string_lossy().into_owned().into_bytes();

    let mut out = String::with_capacity(bytes.len());
    for b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(&mut out, "%{:02X}", b);
        }
    }
    out
}

/// Format Unix epoch seconds into UTC `YYYY-MM-DDThh:mm:ss` per XDG Trash specification.
fn format_unix_timestamp_iso8601(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;

    // Howard Hinnant's civil-from-days conversion
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y_base = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y_base + i64::from(m <= 2);

    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}", y, m, d, hour, min, sec)
}

/// Resolve the XDG trash directory from explicit `XDG_DATA_HOME` / `HOME` overrides.
fn resolve_trash_dir(xdg_data_home: Option<&str>, home: Option<&str>) -> PathBuf {
    if let Some(xdg) = xdg_data_home.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(xdg).join("Trash");
    }
    if let Some(h) = home.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(h).join(".local/share/Trash");
    }
    PathBuf::from("/tmp/Trash")
}

/// Retrieve the XDG trash directory ($XDG_DATA_HOME/Trash or ~/.local/share/Trash).
fn get_trash_dir() -> Result<PathBuf> {
    Ok(resolve_trash_dir(
        std::env::var("XDG_DATA_HOME").ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
    ))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_xdg_trash_dir_encoding_and_timestamp_format() {
        // Empty XDG_DATA_HOME must fall back to HOME/.local/share/Trash, never relative "./Trash"
        assert_eq!(
            resolve_trash_dir(Some(""), Some("/home/alice")),
            PathBuf::from("/home/alice/.local/share/Trash")
        );
        assert_eq!(
            resolve_trash_dir(Some("  "), None),
            PathBuf::from("/tmp/Trash")
        );
        assert_eq!(
            resolve_trash_dir(Some("/custom/data"), Some("/home/alice")),
            PathBuf::from("/custom/data/Trash")
        );

        assert_eq!(
            percent_encode_trash_path(Path::new("/tmp/my folder/a%b.txt")),
            "/tmp/my%20folder/a%25b.txt"
        );
        assert_eq!(format_unix_timestamp_iso8601(0), "1970-01-01T00:00:00");
        assert_eq!(
            format_unix_timestamp_iso8601(1_700_000_000),
            "2023-11-14T22:13:20"
        );
    }
}
