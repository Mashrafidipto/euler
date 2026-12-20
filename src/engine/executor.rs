//! Filesystem Action Executor: applies FsPlan changes atomically to disk.

use super::archive::{compress_to_archive, convert_archive, extract_archive};
use super::diff::{FsAction, FsPlan};
use super::undo::{TrashInfoUndo, UndoAction};
use crate::buffer::dir_buffer::normalize_lexical_path;
use crate::ui::Terminal;
use anyhow::{bail, Context, Result};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// Error returned when a plan fails partway through and automatic rollback could not revert every completed step
/// (or a permanent deletion occurred before the failure).
#[derive(Debug)]
pub struct PartialExecutionError {
    pub message: String,
    pub remaining_undo: Vec<UndoAction>,
    pub had_permanent_removal: bool,
}

impl std::fmt::Display for PartialExecutionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PartialExecutionError {}

/// Outcome of deleting or trashing a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemovedOutcome {
    NotPresent,
    Trashed,
    Permanent,
}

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
    terminal: Option<&mut Terminal>,
) -> Result<Vec<UndoAction>> {
    let trash_files_dir = resolve_trash_files_dir();
    execute_plan_with_trash_root(plan, trash_deletes, terminal, &trash_files_dir)
}

/// Execute all actions in the given plan against an explicit `trash_files_dir` root.
pub(crate) fn execute_plan_with_trash_root(
    plan: &FsPlan,
    trash_deletes: bool,
    mut terminal: Option<&mut Terminal>,
    trash_files_dir: &Path,
) -> Result<Vec<UndoAction>> {
    let mut undo_log = Vec::new();
    let mut had_permanent_removal = false;

    for action in &plan.actions {
        if let Err(err) = execute_single_action(
            action,
            trash_deletes,
            terminal.as_deref_mut(),
            trash_files_dir,
            &mut undo_log,
            &mut had_permanent_removal,
        ) {
            let mut un_reverted = Vec::new();
            let mut rollback_errs = Vec::new();
            for done in undo_log.into_iter().rev() {
                if let Err(rb_err) = done.revert() {
                    rollback_errs.push(rb_err.to_string());
                    un_reverted.push(done);
                }
            }
            un_reverted.reverse();

            if un_reverted.is_empty() && !had_permanent_removal {
                return Err(err.context("Rolled back completed changes after execution error"));
            }
            let detail = match (un_reverted.is_empty(), had_permanent_removal) {
                (true, true) => "permanent deletion could not be rolled back".to_string(),
                (false, true) => format!(
                    "automatic rollback left {} un-reverted steps and permanent deletions could not be undone",
                    un_reverted.len()
                ),
                (false, false) => format!(
                    "automatic rollback left {} un-reverted steps",
                    un_reverted.len()
                ),
                (true, false) => unreachable!(),
            };
            let suffix = if rollback_errs.is_empty() {
                String::new()
            } else {
                format!(": {}", rollback_errs[0])
            };
            return Err(PartialExecutionError {
                message: format!("{} ({}{})", err, detail, suffix),
                remaining_undo: un_reverted,
                had_permanent_removal,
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
    trash_files_dir: &Path,
    undo_log: &mut Vec<UndoAction>,
    had_permanent_removal: &mut bool,
) -> Result<()> {
    match action {
        FsAction::CreateDir { path } => {
            match fs::symlink_metadata(path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    fs::create_dir_all(path)
                        .with_context(|| format!("Failed to create directory: {:?}", path))?;
                    undo_log.push(UndoAction::CreatedDir(path.clone()));
                }
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("Failed to inspect directory: {:?}", path));
                }
                Ok(_) if path.is_dir() => {}
                Ok(_) => {
                    anyhow::bail!(
                        "Cannot create directory {:?}: a non-directory entry already exists",
                        path
                    );
                }
            }
        }

        FsAction::CreateFile { path } => {
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent)
                    .with_context(|| format!("Failed to create parent dirs for: {:?}", path))?;
            }
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .with_context(|| format!("Failed to create file: {:?}", path))?;
            undo_log.push(UndoAction::CreatedFile(path.clone()));
        }

        FsAction::Rename { from, to } | FsAction::Move { from, to } => {
            let from_info = trash_info_path_in_dir(from, trash_files_dir);
            let to_info = trash_info_path_in_dir(to, trash_files_dir);
            move_path_safe(from, to)
                .with_context(|| format!("Failed to move {:?} to {:?}", from, to))?;
            let mut trash_info = None;
            if let Some(src_info) = from_info
                && src_info.symlink_metadata().is_ok()
            {
                let src_bytes = fs::read(&src_info).ok();
                if let Some(dst_info) = to_info {
                    if src_info != dst_info {
                        let dst_existed = dst_info.symlink_metadata().is_ok();
                        if !dst_existed {
                            if let Some(parent) = dst_info.parent() {
                                fs::create_dir_all(parent)?;
                            }
                            fs::rename(&src_info, &dst_info)?;
                        } else {
                            fs::remove_file(&src_info)?;
                        }
                        if let Some(bytes) = src_bytes {
                            trash_info = Some(TrashInfoUndo {
                                src_info,
                                src_bytes: bytes,
                                dst_info: Some(dst_info),
                                dst_existed,
                            });
                        }
                    }
                } else {
                    fs::remove_file(&src_info)?;
                    if let Some(bytes) = src_bytes {
                        trash_info = Some(TrashInfoUndo {
                            src_info,
                            src_bytes: bytes,
                            dst_info: None,
                            dst_existed: false,
                        });
                    }
                }
            }
            undo_log.push(UndoAction::Renamed {
                from: from.clone(),
                to: to.clone(),
                trash_info,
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
            let action_idx = undo_log.len();
            undo_log.push(UndoAction::Extracted {
                archive: archive.clone(),
                dest_dir: dest_dir.clone(),
                format: *format,
            });
            if *remove_source
                && remove_path_with_trash_root(archive, trash_deletes, trash_files_dir, undo_log)?
                    == RemovedOutcome::Permanent
            {
                undo_log.remove(action_idx);
                *had_permanent_removal = true;
            }
        }

        FsAction::Compress {
            source,
            archive,
            format,
            remove_source,
        } => {
            compress_to_archive(source, archive, *format)?;
            let action_idx = undo_log.len();
            undo_log.push(UndoAction::Compressed {
                source: source.clone(),
                archive: archive.clone(),
                format: *format,
            });
            if *remove_source
                && remove_path_with_trash_root(source, trash_deletes, trash_files_dir, undo_log)?
                    == RemovedOutcome::Permanent
            {
                undo_log.remove(action_idx);
                *had_permanent_removal = true;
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
            let action_idx = undo_log.len();
            undo_log.push(UndoAction::ConvertedArchive {
                from: from.clone(),
                to: to.clone(),
                from_format: *from_format,
                to_format: *to_format,
            });
            if *remove_source
                && remove_path_with_trash_root(from, trash_deletes, trash_files_dir, undo_log)?
                    == RemovedOutcome::Permanent
            {
                undo_log.remove(action_idx);
                *had_permanent_removal = true;
            }
        }

        FsAction::Delete { path, .. } => {
            if remove_path_with_trash_root(path, trash_deletes, trash_files_dir, undo_log)?
                == RemovedOutcome::Permanent
            {
                *had_permanent_removal = true;
            }
        }
    }

    Ok(())
}

/// Remove or trash `path` relative to `trash_files_dir` (permanently removing entries already in `trash_files_dir`).
fn remove_path_with_trash_root(
    path: &Path,
    trash_deletes: bool,
    trash_files_dir: &Path,
    undo_log: &mut Vec<UndoAction>,
) -> Result<RemovedOutcome> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(RemovedOutcome::NotPresent),
        Err(e) => return Err(e).with_context(|| format!("Failed to inspect {:?}", path)),
    };

    let inside_trash = is_inside_trash_files_dir(path, trash_files_dir);
    if trash_deletes && !inside_trash {
        let original_path = canonicalize_parent_preserving_leaf(path);
        let trash_dest = move_to_trash(path, trash_files_dir)?;
        undo_log.push(UndoAction::Trashed {
            original_path,
            trash_path: trash_dest,
        });
        Ok(RemovedOutcome::Trashed)
    } else {
        if !meta.file_type().is_symlink() && meta.is_dir() {
            fs::remove_dir_all(path)
                .with_context(|| format!("Failed to remove directory: {:?}", path))?;
        } else {
            fs::remove_file(path).with_context(|| format!("Failed to remove file: {:?}", path))?;
        }
        if inside_trash && let Some(info_path) = trash_info_path_in_dir(path, trash_files_dir) {
            match fs::remove_file(info_path) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(RemovedOutcome::Permanent)
    }
}

/// Move a file or directory into `files_dir` following the XDG trash specification.
fn move_to_trash(target: &Path, files_dir: &Path) -> Result<PathBuf> {
    fs::create_dir_all(files_dir)?;
    let is_xdg_files_dir = files_dir.file_name() == Some(OsStr::new("files"));
    let info_dir = if is_xdg_files_dir {
        files_dir.parent().map(|root| root.join("info"))
    } else {
        None
    };
    if let Some(dir) = &info_dir {
        fs::create_dir_all(dir)?;
    }

    let file_name: OsString = target
        .file_name()
        .map(OsStr::to_os_string)
        .unwrap_or_else(|| OsString::from("unnamed"));

    // Avoid trash and .trashinfo collisions (using symlink_metadata so broken symlinks are not overwritten)
    let info_exists = |name: &OsStr| -> bool {
        info_dir.as_ref().is_some_and(|dir| {
            let mut info_name = name.to_os_string();
            info_name.push(".trashinfo");
            dir.join(info_name).symlink_metadata().is_ok()
        })
    };
    let mut candidate_name = file_name.clone();
    let mut dest_file = files_dir.join(&candidate_name);
    let mut counter = 1;
    while dest_file.symlink_metadata().is_ok() || info_exists(&candidate_name) {
        candidate_name = file_name.clone();
        candidate_name.push(format!(".{}", counter));
        dest_file = files_dir.join(&candidate_name);
        counter += 1;
    }

    // Capture canonical path BEFORE moving away (canonicalizing parent preserves symlinks/broken links)
    let original_path = canonicalize_parent_preserving_leaf(target);

    // Move to trash/files (with cross-device EXDEV fallback)
    move_path_safe(target, &dest_file)
        .with_context(|| format!("Failed to move {:?} to trash", target))?;

    // Write XDG spec .trashinfo file
    write_trash_info(&original_path, &dest_file)?;

    Ok(dest_file)
}

/// Compute the `.trashinfo` path when `entry` is a direct child of `trash_files_dir`.
fn trash_info_path_in_dir(entry: &Path, trash_files_dir: &Path) -> Option<PathBuf> {
    let raw_parent = entry.parent()?;
    let parent = if raw_parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        raw_parent
    };
    let norm_parent = parent.canonicalize().unwrap_or_else(|_| parent.to_path_buf());
    let norm_files = trash_files_dir
        .canonicalize()
        .unwrap_or_else(|_| trash_files_dir.to_path_buf());
    if norm_parent != norm_files && parent != trash_files_dir {
        return None;
    }
    if norm_files.file_name()? != "files" {
        return None;
    }
    let trash_root = norm_files.parent()?;
    let mut info_name = entry.file_name()?.to_os_string();
    info_name.push(".trashinfo");
    Some(trash_root.join("info").join(info_name))
}

/// Compute the XDG `.trashinfo` path matching a trashed entry under `.../Trash/files/`.
pub(crate) fn trash_info_path_for(trash_file: &Path) -> Option<PathBuf> {
    let files_dir = trash_file.parent()?;
    if files_dir.file_name()? != "files" {
        return None;
    }
    let trash_root = files_dir.parent()?;
    let mut info_name = trash_file.file_name()?.to_os_string();
    info_name.push(".trashinfo");
    Some(trash_root.join("info").join(info_name))
}

/// Write XDG `.trashinfo` metadata recording `original_path` and the current UTC timestamp.
pub(crate) fn write_trash_info(original_path: &Path, trash_file: &Path) -> Result<()> {
    let Some(info_file) = trash_info_path_for(trash_file) else {
        return Ok(());
    };
    if let Some(info_dir) = info_file.parent() {
        fs::create_dir_all(info_dir)?;
    }
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let info_content = format!(
        "[Trash Info]\nPath={}\nDeletionDate={}\n",
        percent_encode_trash_path(original_path),
        format_unix_timestamp_iso8601(secs)
    );
    fs::write(info_file, info_content)?;
    Ok(())
}

/// Resolve `target` to its canonical parent + filename so symlinks and pre-move paths are preserved.
pub(crate) fn canonicalize_parent_preserving_leaf(target: &Path) -> PathBuf {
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
    if target.is_relative()
        && let Ok(cwd) = std::env::current_dir()
    {
        return cwd.join(target);
    }
    target.to_path_buf()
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
pub(crate) fn format_unix_timestamp_iso8601(secs: u64) -> String {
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

/// Format a [`std::time::SystemTime`] into human-readable UTC `YYYY-MM-DD HH:MM:SS UTC`.
pub(crate) fn format_system_time_utc(time: std::time::SystemTime) -> String {
    match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => format!("{} UTC", format_unix_timestamp_iso8601(d.as_secs()).replace('T', " ")),
        Err(_) => "Before 1970-01-01 UTC".to_string(),
    }
}

/// Resolve the XDG trash directory from explicit `XDG_DATA_HOME` / `HOME` overrides.
/// Relative `XDG_DATA_HOME` values are ignored per the XDG Base Directory specification.
#[cfg(test)]
fn resolve_trash_dir(xdg_data_home: Option<&str>, home: Option<&str>) -> PathBuf {
    if let Some(xdg) = xdg_data_home
        .map(str::trim)
        .filter(|s| !s.is_empty() && Path::new(s).is_absolute())
    {
        return PathBuf::from(xdg).join("Trash");
    }
    if let Some(h) = home.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(h).join(".local/share/Trash");
    }
    PathBuf::from("/tmp/Trash")
}

/// Return the XDG Trash `files` directory (`$XDG_DATA_HOME/Trash/files` or `~/.local/share/Trash/files`).
pub(crate) fn resolve_trash_files_dir() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
        let p = PathBuf::from(&xdg);
        if !xdg.is_empty() && p.is_absolute() {
            return p.join("Trash").join("files");
        }
    }
    if let Some(h) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        return PathBuf::from(h).join(".local/share/Trash/files");
    }
    PathBuf::from("/tmp/Trash/files")
}

/// Return `true` when `path` is inside `trash_files_dir`.
pub(crate) fn is_inside_trash_files_dir(path: &Path, trash_files_dir: &Path) -> bool {
    let canon_files = trash_files_dir
        .canonicalize()
        .unwrap_or_else(|_| trash_files_dir.to_path_buf());
    let canon_target = canonicalize_parent_preserving_leaf(path);
    canon_target.starts_with(&canon_files) && canon_target != canon_files
}

/// Reject copying or moving a directory into its own descendant.
fn ensure_not_descendant(from: &Path, to: &Path, op: &str) -> Result<()> {
    let abs_from = normalize_lexical_path(&canonicalize_parent_preserving_leaf(from));
    let abs_to = normalize_lexical_path(&canonicalize_parent_preserving_leaf(to));
    if abs_to != abs_from && abs_to.starts_with(&abs_from) {
        bail!(
            "Cannot {} directory {:?} into its own descendant {:?}",
            op,
            from,
            to
        );
    }
    Ok(())
}

/// Copy a file, symlink, or directory tree to `to`.
pub(crate) fn copy_path_safe(from: &Path, to: &Path, _is_dir: bool) -> Result<()> {
    if fs::symlink_metadata(to).is_ok() {
        bail!("Cannot copy to {:?}: destination already exists", to);
    }
    let sym_meta = fs::symlink_metadata(from)?;
    if !sym_meta.file_type().is_symlink() && sym_meta.is_dir() {
        ensure_not_descendant(from, to, "copy")?;
    }
    if let Some(parent) = to.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    if sym_meta.file_type().is_symlink() {
        let target = fs::read_link(from)?;
        std::os::unix::fs::symlink(&target, to)?;
    } else if sym_meta.is_dir() {
        copy_dir_recursive(from, to)?;
    } else if sym_meta.is_file() {
        fs::copy(from, to)?;
    } else {
        anyhow::bail!("Cannot copy special file {:?}: unsupported file type", from);
    }
    Ok(())
}

/// Move a file, symlink, or directory across paths, falling back to copy+remove on EXDEV (errno 18).
pub(crate) fn move_path_safe(from: &Path, to: &Path) -> Result<()> {
    let norm_from = normalize_lexical_path(&canonicalize_parent_preserving_leaf(from));
    let norm_to = normalize_lexical_path(&canonicalize_parent_preserving_leaf(to));
    if norm_from == norm_to {
        return Ok(());
    }
    if fs::symlink_metadata(to).is_ok() {
        bail!("Cannot move to {:?}: destination already exists", to);
    }
    let src_sym_meta = fs::symlink_metadata(from)?;
    if !src_sym_meta.file_type().is_symlink() && src_sym_meta.is_dir() {
        ensure_not_descendant(from, to, "move")?;
    }
    if let Some(parent) = to.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create parent dirs for: {:?}", to))?;
    }
    if let Err(e) = fs::rename(from, to) {
        if e.raw_os_error() == Some(18) {
            if src_sym_meta.file_type().is_symlink() {
                let target = fs::read_link(from)?;
                std::os::unix::fs::symlink(&target, to)?;
                if let Err(rm_err) = fs::remove_file(from) {
                    let _ = fs::remove_file(to);
                    return Err(rm_err).with_context(|| {
                        format!(
                            "Failed to remove source symlink after cross-device move: {:?}",
                            from
                        )
                    });
                }
            } else if src_sym_meta.is_dir() {
                if let Err(copy_err) = copy_dir_recursive(from, to) {
                    let _ = fs::remove_dir_all(to);
                    return Err(copy_err);
                }
                if let Err(rm_err) = fs::remove_dir_all(from) {
                    let _ = fs::remove_dir_all(to);
                    return Err(rm_err).with_context(|| {
                        format!(
                            "Failed to remove source dir after cross-device move: {:?}",
                            from
                        )
                    });
                }
            } else if src_sym_meta.is_file() {
                if let Err(copy_err) = fs::copy(from, to) {
                    let _ = fs::remove_file(to);
                    return Err(copy_err).with_context(|| {
                        format!("Failed to copy file across devices: {:?} to {:?}", from, to)
                    });
                }
                if let Err(rm_err) = fs::remove_file(from) {
                    let _ = fs::remove_file(to);
                    return Err(rm_err).with_context(|| {
                        format!(
                            "Failed to remove source file after cross-device move: {:?}",
                            from
                        )
                    });
                }
            } else {
                anyhow::bail!(
                    "Cannot move special file {:?} across filesystems: unsupported file type",
                    from
                );
            }
        } else {
            return Err(e.into());
        }
    }
    Ok(())
}

/// Recursively copy a directory tree preserving symlinks and directory permissions.
fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    let src_meta = fs::symlink_metadata(src)?;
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
        } else if sym_meta.is_file() {
            fs::copy(&entry_path, &dest_path)?;
        } else {
            anyhow::bail!(
                "Cannot copy special file {:?}: unsupported file type",
                entry_path
            );
        }
    }
    let _ = fs::set_permissions(dst, src_meta.permissions());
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

    #[test]
    fn test_trashed_undo_removes_trashinfo_and_redo_restores_it() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_trashinfo_undo_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        let work_dir = temp_dir.join("work");
        let files_dir = temp_dir.join("Trash/files");
        let info_dir = temp_dir.join("Trash/info");
        fs::create_dir_all(&work_dir).unwrap();
        fs::create_dir_all(&files_dir).unwrap();
        fs::create_dir_all(&info_dir).unwrap();

        let orig = work_dir.join("victim.txt");
        let trashed = files_dir.join("victim.txt");
        let expected_info = info_dir.join("victim.txt.trashinfo");
        fs::write(&trashed, "payload").unwrap();
        write_trash_info(&orig, &trashed).unwrap();
        assert!(expected_info.exists());

        let action = UndoAction::Trashed {
            original_path: orig.clone(),
            trash_path: trashed.clone(),
        };
        action.revert().unwrap();
        assert!(orig.exists());
        assert!(!trashed.exists());
        assert!(
            !expected_info.exists(),
            "Undoing trashed file must delete orphaned .trashinfo metadata"
        );

        action.reapply().unwrap();
        assert!(!orig.exists());
        assert!(trashed.exists());
        assert!(
            expected_info.exists(),
            "Redoing trashed file must recreate .trashinfo metadata"
        );

        // Deleting an item already inside Trash/files must permanently remove it + its .trashinfo
        // rather than moving it to victim.txt.1
        let mut undo_log = Vec::new();
        remove_path_with_trash_root(&trashed, true, &files_dir, &mut undo_log).unwrap();
        assert!(!trashed.exists());
        assert!(!files_dir.join("victim.txt.1").exists());
        assert!(!expected_info.exists());
        assert!(undo_log.is_empty());

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_trash_spec_deletion_date_move_cleanup_collision_and_overwrite_guards() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_exec_hardening_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        let work_dir = temp_dir.join("work");
        let files_dir = temp_dir.join("Trash/files");
        let info_dir = temp_dir.join("Trash/info");
        fs::create_dir_all(&work_dir).unwrap();
        fs::create_dir_all(&files_dir).unwrap();
        fs::create_dir_all(&info_dir).unwrap();

        // 1. write_trash_info emits XDG DeletionDate= and orphaned .trashinfo triggers .1 suffix
        fs::write(info_dir.join("orphan.txt.trashinfo"), "stale").unwrap();
        let src = work_dir.join("orphan.txt");
        fs::write(&src, "data").unwrap();
        let trashed_dest = move_to_trash(&src, &files_dir).unwrap();
        assert_eq!(trashed_dest.file_name().unwrap(), "orphan.txt.1");
        let info_text =
            fs::read_to_string(info_dir.join("orphan.txt.1.trashinfo")).unwrap();
        assert!(info_text.contains("DeletionDate="));
        assert!(!info_text.contains("DeletionTimestamp="));

        // 2. Rename inside Trash/files renames .trashinfo; Move out of Trash/files deletes .trashinfo
        let renamed_trash = files_dir.join("renamed.txt");
        let rename_plan = FsPlan {
            actions: vec![FsAction::Rename {
                from: trashed_dest.clone(),
                to: renamed_trash.clone(),
            }],
        };
        execute_plan_with_trash_root(&rename_plan, true, None, &files_dir).unwrap();
        assert!(!info_dir.join("orphan.txt.1.trashinfo").exists());
        assert!(info_dir.join("renamed.txt.trashinfo").exists());

        let restored = work_dir.join("restored.txt");
        let move_out_plan = FsPlan {
            actions: vec![FsAction::Move {
                from: renamed_trash.clone(),
                to: restored.clone(),
            }],
        };
        let undo_move_out =
            execute_plan_with_trash_root(&move_out_plan, true, None, &files_dir).unwrap();
        assert!(restored.exists());
        assert!(!info_dir.join("renamed.txt.trashinfo").exists());
        for act in undo_move_out.iter().rev() {
            act.revert().unwrap();
        }
        assert!(renamed_trash.exists());
        assert!(info_dir.join("renamed.txt.trashinfo").exists());
        for act in &undo_move_out {
            act.reapply().unwrap();
        }
        assert!(restored.exists());
        assert!(!info_dir.join("renamed.txt.trashinfo").exists());

        // 3. Removing a file under an unrelated "files/" folder does not remove its "info/" metadata
        let proj_files = temp_dir.join("proj/files");
        let proj_info = temp_dir.join("proj/info");
        fs::create_dir_all(&proj_files).unwrap();
        fs::create_dir_all(&proj_info).unwrap();
        let non_trash_file = proj_files.join("keep.txt");
        let non_trash_info = proj_info.join("keep.txt.trashinfo");
        fs::write(&non_trash_file, "x").unwrap();
        fs::write(&non_trash_info, "keep metadata").unwrap();
        let mut log = Vec::new();
        remove_path_with_trash_root(&non_trash_file, false, &files_dir, &mut log).unwrap();
        assert!(non_trash_info.exists());

        // 4. CreateFile refuses to overwrite an existing file, and Undo reapply refuses overwrite
        fs::write(&restored, "important").unwrap();
        let create_existing = FsPlan {
            actions: vec![FsAction::CreateFile {
                path: restored.clone(),
            }],
        };
        assert!(execute_plan_with_trash_root(&create_existing, false, None, &files_dir).is_err());
        assert_eq!(fs::read_to_string(&restored).unwrap(), "important");

        let colliding_dst = work_dir.join("dst.txt");
        fs::write(&colliding_dst, "keep_dst").unwrap();
        let redo_rename = UndoAction::Renamed {
            from: restored.clone(),
            to: colliding_dst.clone(),
            trash_info: None,
        };
        assert!(redo_rename.reapply().is_err());
        assert_eq!(fs::read_to_string(&colliding_dst).unwrap(), "keep_dst");

        let occupied_trash = files_dir.join("occupied.txt");
        fs::write(&occupied_trash, "keep_trash").unwrap();
        let redo_trash = UndoAction::Trashed {
            original_path: restored.clone(),
            trash_path: occupied_trash.clone(),
        };
        assert!(redo_trash.reapply().is_err());
        assert_eq!(fs::read_to_string(&occupied_trash).unwrap(), "keep_trash");

        let _ = fs::remove_dir_all(&temp_dir);
    }
}
