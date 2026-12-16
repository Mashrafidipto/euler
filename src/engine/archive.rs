//! Archive format detection, extraction, and compression helpers.

use crate::ui::Terminal;
use anyhow::{bail, Context, Result};
use std::fs::{self, File};
use std::io::ErrorKind;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// Supported archive formats ordered longest-extension-first during detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveFormat {
    TarGz,
    TarXz,
    TarBz2,
    TarZst,
    Tar,
    Zip,
    SevenZ,
    Rar,
    Gz,
    Xz,
    Zst,
}

impl ArchiveFormat {
    /// Return the canonical file extension label for this archive format (e.g. `".tar.gz"`).
    pub fn label(&self) -> &'static str {
        match self {
            ArchiveFormat::TarGz => ".tar.gz",
            ArchiveFormat::TarXz => ".tar.xz",
            ArchiveFormat::TarBz2 => ".tar.bz2",
            ArchiveFormat::TarZst => ".tar.zst",
            ArchiveFormat::Tar => ".tar",
            ArchiveFormat::Zip => ".zip",
            ArchiveFormat::SevenZ => ".7z",
            ArchiveFormat::Rar => ".rar",
            ArchiveFormat::Gz => ".gz",
            ArchiveFormat::Xz => ".xz",
            ArchiveFormat::Zst => ".zst",
        }
    }
}

const ARCHIVE_EXTENSIONS: &[(&str, ArchiveFormat)] = &[
    (".tar.gz", ArchiveFormat::TarGz),
    (".tar.xz", ArchiveFormat::TarXz),
    (".tar.bz2", ArchiveFormat::TarBz2),
    (".tar.zst", ArchiveFormat::TarZst),
    (".tgz", ArchiveFormat::TarGz),
    (".txz", ArchiveFormat::TarXz),
    (".tbz2", ArchiveFormat::TarBz2),
    (".tbz", ArchiveFormat::TarBz2),
    (".tzst", ArchiveFormat::TarZst),
    (".tar", ArchiveFormat::Tar),
    (".zip", ArchiveFormat::Zip),
    (".7z", ArchiveFormat::SevenZ),
    (".rar", ArchiveFormat::Rar),
    (".gz", ArchiveFormat::Gz),
    (".xz", ArchiveFormat::Xz),
    (".zst", ArchiveFormat::Zst),
];

/// Strip a recognized archive extension from a filename, returning `(stem, format)`.
pub fn strip_archive_extension(name: &str) -> Option<(&str, ArchiveFormat)> {
    let lower = name.to_lowercase();
    for &(ext, fmt) in ARCHIVE_EXTENSIONS {
        if lower.ends_with(ext) && name.len() > ext.len() {
            let stem = &name[..name.len() - ext.len()];
            if !stem.is_empty() && !stem.ends_with('/') {
                return Some((stem, fmt));
            }
        }
    }
    None
}

/// Check if an archive extraction should be triggered for `(from, to, raw_text)`.
/// Triggers when `from` is an existing non-dir archive and either:
/// - `to` matches the archive name with its extension stripped,
/// - `raw_text` explicitly ends with `/` (extracting into a named directory), or
/// - `to` has no file extension (e.g. renaming `folder.zip` -> `folder_2`).
pub fn is_extract_transition(from: &Path, to: &Path, raw_text: &str) -> Option<ArchiveFormat> {
    if from.is_dir() {
        return None;
    }
    let from_name = from.file_name()?.to_str()?;
    let (expected_stem, fmt) = strip_archive_extension(from_name)?;
    let to_name = to.file_name()?.to_str()?;

    let has_no_ext = Path::new(to_name).extension().is_none() && !to_name.starts_with('.');
    if to_name == expected_stem
        || (raw_text.ends_with('/') && to_name != from_name)
        || (has_no_ext && to_name != from_name)
    {
        Some(fmt)
    } else {
        None
    }
}

/// Check if archive compression should be triggered for `(from, to)`.
/// Triggers when `to` has an archive extension and `from` is a directory or non-archive file.
pub fn is_compress_transition(from: &Path, to: &Path) -> Option<ArchiveFormat> {
    let to_name = to.file_name()?.to_str()?;
    let (_, fmt) = strip_archive_extension(to_name)?;
    let from_name = from.file_name()?.to_str()?;

    if from.is_dir() || strip_archive_extension(from_name).is_none() {
        Some(fmt)
    } else {
        None
    }
}

/// Check if an existing archive file is being renamed/copied to a DIFFERENT archive format
/// (e.g. `f1.tar.gz` -> `f1.zip`), so the user can choose to convert or wrap it.
pub fn is_archive_format_mismatch(from: &Path, to: &Path) -> Option<(ArchiveFormat, ArchiveFormat)> {
    if from.is_dir() {
        return None;
    }
    let from_name = from.file_name()?.to_str()?;
    let to_name = to.file_name()?.to_str()?;
    let (_, from_fmt) = strip_archive_extension(from_name)?;
    let (_, to_fmt) = strip_archive_extension(to_name)?;

    if from_fmt != to_fmt {
        Some((from_fmt, to_fmt))
    } else {
        None
    }
}

/// Return `true` when `path` points to a regular executable file (following symlinks).
pub(crate) fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Check whether an executable CLI binary is present on `PATH`.
fn find_command_in_path(bin: &str) -> bool {
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path_var).any(|dir| is_executable_file(&dir.join(bin)))
}

/// Resolve `path`'s parent directory canonically while preserving the final filename component.
fn absolutize_preserving_leaf(path: &Path) -> PathBuf {
    let Some(file_name) = path.file_name() else {
        return path
            .canonicalize()
            .unwrap_or_else(|_| path.to_path_buf());
    };
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if let Ok(canon_parent) = parent.canonicalize() {
        return canon_parent.join(file_name);
    }
    if path.is_relative()
        && let Ok(cwd) = std::env::current_dir()
    {
        return cwd.join(path);
    }
    path.to_path_buf()
}

/// Create a temporary staging path next to `target` for atomic archive operations.
fn make_staging_path(target: &Path, suffix: &str) -> PathBuf {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let base = target
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "archive".to_string());
    let mut candidate = parent.join(format!(".{}.__euler_{}__", base, suffix));
    let mut idx = 1usize;
    while candidate.symlink_metadata().is_ok() {
        candidate = parent.join(format!(".{}.__euler_{}_{}__", base, suffix, idx));
        idx += 1;
    }
    candidate
}

/// Detect whether a failed command output indicates an encrypted archive / password failure.
fn output_looks_encrypted(fmt: ArchiveFormat, output: &Output) -> bool {
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout).to_lowercase(),
        String::from_utf8_lossy(&output.stderr).to_lowercase()
    );

    if combined.contains("password") || combined.contains("encrypted") {
        return true;
    }

    match fmt {
        ArchiveFormat::Zip => output.status.code() == Some(82),
        ArchiveFormat::Rar => output.status.code() == Some(11),
        _ => false,
    }
}

/// Run an extraction command non-interactively first; if it fails due to encryption and an
/// interactive terminal is active, suspend the TUI and re-run interactively so the user can enter the password.
fn run_extract_command(
    fmt: ArchiveFormat,
    non_interactive_bin: &str,
    non_interactive_args: &[String],
    interactive_args: &[String],
    terminal: Option<&mut Terminal>,
) -> Result<()> {
    let output = match Command::new(non_interactive_bin)
        .args(non_interactive_args)
        .stdin(Stdio::null())
        .output()
    {
        Ok(out) => out,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            bail!(
                "Missing extraction tool '{}': please install it to extract this archive",
                non_interactive_bin
            );
        }
        Err(e) => return Err(e).with_context(|| format!("Failed to run '{}'", non_interactive_bin)),
    };

    if output.status.success() {
        return Ok(());
    }

    if output_looks_encrypted(fmt, &output) {
        if let Some(term) = terminal
            && term.is_active()
        {
            term.suspend()?;
            let status = Command::new(non_interactive_bin)
                .args(interactive_args)
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status();
            let resume_res = term.resume();
            resume_res?;

            let s = status
                .with_context(|| format!("Failed to run '{}' interactively", non_interactive_bin))?;
            if s.success() {
                return Ok(());
            }
            bail!(
                "Extraction failed (wrong password or cancelled) with {}",
                s
            );
        }
        bail!("Archive is encrypted and requires a password");
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = stderr
        .lines()
        .chain(stdout.lines())
        .find(|l| !l.trim().is_empty())
        .unwrap_or("unknown error")
        .trim();
    bail!("'{}' failed: {}", non_interactive_bin, detail);
}

/// Extract `archive` into a new directory `dest_dir`, prompting interactively for a password
/// if the archive is encrypted.
pub fn extract_archive(
    archive: &Path,
    dest_dir: &Path,
    fmt: ArchiveFormat,
    terminal: Option<&mut Terminal>,
) -> Result<()> {
    if dest_dir.symlink_metadata().is_ok() {
        bail!(
            "Cannot extract to {:?}: destination already exists",
            dest_dir
        );
    }

    let abs_archive = absolutize_preserving_leaf(archive);
    let staging_dir = make_staging_path(dest_dir, "extract");
    fs::create_dir_all(&staging_dir)
        .with_context(|| format!("Failed to create staging directory {:?}", staging_dir))?;

    let result = extract_into_dir(&abs_archive, &staging_dir, fmt, terminal);
    if let Err(e) = result {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(e);
    }

    if let Some(parent) = dest_dir.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    fs::rename(&staging_dir, dest_dir)
        .with_context(|| format!("Failed to move extracted files to {:?}", dest_dir))?;
    Ok(())
}

/// Extract `archive` into `staging_dir` using the external CLI tool for `fmt`.
fn extract_into_dir(
    archive: &Path,
    staging_dir: &Path,
    fmt: ArchiveFormat,
    terminal: Option<&mut Terminal>,
) -> Result<()> {
    let arch_str = archive.to_string_lossy().to_string();
    let dir_str = staging_dir.to_string_lossy().to_string();

    match fmt {
        ArchiveFormat::Zip => {
            if find_command_in_path("unzip") {
                let non_int = vec![
                    "-P".to_string(),
                    String::new(),
                    "-o".to_string(),
                    "-q".to_string(),
                    arch_str.clone(),
                    "-d".to_string(),
                    dir_str.clone(),
                ];
                let inter = vec![
                    "-o".to_string(),
                    arch_str,
                    "-d".to_string(),
                    dir_str,
                ];
                run_extract_command(fmt, "unzip", &non_int, &inter, terminal)
            } else if let Some(bin) = find_7z_binary() {
                run_7z_extract(bin, &arch_str, &dir_str, fmt, terminal)
            } else {
                bail!("Missing extraction tool: install 'unzip' or '7z' to extract .zip archives");
            }
        }
        ArchiveFormat::SevenZ => {
            let Some(bin) = find_7z_binary() else {
                bail!("Missing extraction tool: install '7z' or '7za' to extract .7z archives");
            };
            run_7z_extract(bin, &arch_str, &dir_str, fmt, terminal)
        }
        ArchiveFormat::Rar => {
            if find_command_in_path("unrar") {
                let non_int = vec![
                    "x".to_string(),
                    "-o+".to_string(),
                    "-p-".to_string(),
                    arch_str.clone(),
                    dir_str.clone(),
                ];
                let inter = vec![
                    "x".to_string(),
                    "-o+".to_string(),
                    arch_str,
                    dir_str,
                ];
                run_extract_command(fmt, "unrar", &non_int, &inter, terminal)
            } else if let Some(bin) = find_7z_binary() {
                run_7z_extract(bin, &arch_str, &dir_str, fmt, terminal)
            } else {
                bail!("Missing extraction tool: install 'unrar' or '7z' to extract .rar archives");
            }
        }
        ArchiveFormat::Tar
        | ArchiveFormat::TarGz
        | ArchiveFormat::TarXz
        | ArchiveFormat::TarBz2
        | ArchiveFormat::TarZst => {
            let flag = match fmt {
                ArchiveFormat::Tar => "-xf",
                ArchiveFormat::TarGz => "-xzf",
                ArchiveFormat::TarXz => "-xJf",
                ArchiveFormat::TarBz2 => "-xjf",
                ArchiveFormat::TarZst => "--zstd",
                _ => unreachable!(),
            };
            let mut args = Vec::new();
            if fmt == ArchiveFormat::TarZst {
                args.push("--zstd".to_string());
                args.push("-xf".to_string());
            } else {
                args.push(flag.to_string());
            }
            args.push(arch_str);
            args.push("-C".to_string());
            args.push(dir_str);

            run_simple_tool("tar", &args)
        }
        ArchiveFormat::Gz | ArchiveFormat::Xz | ArchiveFormat::Zst => {
            let bin = match fmt {
                ArchiveFormat::Gz => "gzip",
                ArchiveFormat::Xz => "xz",
                ArchiveFormat::Zst => "zstd",
                _ => unreachable!(),
            };
            if !find_command_in_path(bin) {
                bail!(
                    "Missing extraction tool '{}': install it to extract this archive",
                    bin
                );
            }
            let file_name = archive
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("extracted");
            let inner_name = strip_archive_extension(file_name)
                .map(|(s, _)| s)
                .unwrap_or("extracted");
            let out_file_path = staging_dir.join(inner_name);
            let out_file = File::create(&out_file_path)
                .with_context(|| format!("Failed to create {:?}", out_file_path))?;
            let in_file = File::open(archive)
                .with_context(|| format!("Failed to open archive {:?}", archive))?;

            let output = Command::new(bin)
                .arg("-dc")
                .stdin(Stdio::from(in_file))
                .stdout(Stdio::from(out_file))
                .stderr(Stdio::piped())
                .output()
                .with_context(|| format!("Failed to run '{}'", bin))?;

            if !output.status.success() {
                let detail = String::from_utf8_lossy(&output.stderr);
                bail!("'{}' failed: {}", bin, detail.trim());
            }
            Ok(())
        }
    }
}

/// Locate an available 7-Zip binary (`7z` or `7za`) on `$PATH`.
fn find_7z_binary() -> Option<&'static str> {
    if find_command_in_path("7z") {
        Some("7z")
    } else if find_command_in_path("7za") {
        Some("7za")
    } else {
        None
    }
}

/// Extract an archive using `7z`/`7za`, suspending the TUI if an interactive password is needed.
fn run_7z_extract(
    bin: &str,
    arch_str: &str,
    dir_str: &str,
    fmt: ArchiveFormat,
    terminal: Option<&mut Terminal>,
) -> Result<()> {
    let out_flag = format!("-o{}", dir_str);
    let non_int = vec![
        "x".to_string(),
        "-y".to_string(),
        "-p".to_string(),
        out_flag.clone(),
        arch_str.to_string(),
    ];
    let inter = vec![
        "x".to_string(),
        "-y".to_string(),
        out_flag,
        arch_str.to_string(),
    ];
    run_extract_command(fmt, bin, &non_int, &inter, terminal)
}

/// Compress `source` (directory or file) into `archive_path` in the specified `ArchiveFormat`.
/// When `source` is a directory, its contents are archived directly at the archive root (so
/// extracting does not create an extra nested `folder/folder/`).
pub fn compress_to_archive(source: &Path, archive_path: &Path, fmt: ArchiveFormat) -> Result<()> {
    if archive_path.symlink_metadata().is_ok() {
        bail!(
            "Cannot create archive {:?}: destination already exists",
            archive_path
        );
    }

    if source.is_dir() {
        let abs_source = source
            .canonicalize()
            .unwrap_or_else(|_| source.to_path_buf());
        if matches!(fmt, ArchiveFormat::Gz | ArchiveFormat::Xz | ArchiveFormat::Zst) {
            bail!(
                "Cannot compress directory {:?} directly with single-file format; use .tar.gz / .tar.xz / .tar.zst",
                source
            );
        }

        let mut entry_names: Vec<String> = fs::read_dir(&abs_source)?
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        entry_names.sort();

        if entry_names.is_empty() {
            if matches!(
                fmt,
                ArchiveFormat::Tar
                    | ArchiveFormat::TarGz
                    | ArchiveFormat::TarXz
                    | ArchiveFormat::TarBz2
                    | ArchiveFormat::TarZst
            ) {
                entry_names.push(".".to_string());
            } else {
                bail!("Cannot compress empty directory {:?}", source);
            }
        }

        compress_entries_to_archive(&entry_names, &abs_source, archive_path, fmt)
    } else {
        let abs_source = absolutize_preserving_leaf(source);
        let src_parent = abs_source.parent().unwrap_or_else(|| Path::new("."));
        let src_name = abs_source
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .context("Invalid source path for compression")?;

        compress_entries_to_archive(&[src_name], src_parent, archive_path, fmt)
    }
}

/// Convert an existing archive `from` (`from_fmt`) into `to` (`to_fmt`) by extracting into a
/// staging directory and repacking its contents into the target format.
pub fn convert_archive(
    from: &Path,
    to: &Path,
    from_fmt: ArchiveFormat,
    to_fmt: ArchiveFormat,
    terminal: Option<&mut Terminal>,
) -> Result<()> {
    if to.symlink_metadata().is_ok() {
        bail!("Cannot convert to {:?}: destination already exists", to);
    }

    let staging_extract = make_staging_path(to, "convert_extract");
    let res = (|| -> Result<()> {
        extract_archive(from, &staging_extract, from_fmt, terminal)?;

        let mut entry_names: Vec<String> = fs::read_dir(&staging_extract)?
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        entry_names.sort();

        if entry_names.is_empty() {
            bail!("Cannot convert empty archive {:?}", from);
        }

        let abs_staging = staging_extract
            .canonicalize()
            .unwrap_or_else(|_| staging_extract.clone());
        compress_entries_to_archive(&entry_names, &abs_staging, to, to_fmt)
    })();

    let _ = fs::remove_dir_all(&staging_extract);
    res
}

/// Compress a list of entry names inside `src_dir` into a staging file and atomically rename to `archive_path`.
fn compress_entries_to_archive(
    entries: &[String],
    src_dir: &Path,
    archive_path: &Path,
    fmt: ArchiveFormat,
) -> Result<()> {
    if let Some(parent) = archive_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    let parent_for_canon = archive_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let abs_parent = parent_for_canon
        .canonicalize()
        .unwrap_or_else(|_| parent_for_canon.to_path_buf());
    let abs_archive_path = abs_parent.join(
        archive_path
            .file_name()
            .context("Invalid archive destination name")?,
    );
    let staging_archive = make_staging_path(&abs_archive_path, "compress");
    let staging_str = staging_archive.to_string_lossy().to_string();

    let res = match fmt {
        ArchiveFormat::Zip => {
            if find_command_in_path("zip") {
                let mut args = vec!["-rq".to_string(), staging_str.clone(), "--".to_string()];
                args.extend(entries.iter().cloned());
                run_tool_in_dir("zip", &args, src_dir)
            } else if let Some(bin) = find_7z_binary() {
                let mut args = vec![
                    "a".to_string(),
                    "-tzip".to_string(),
                    "-y".to_string(),
                    staging_str.clone(),
                    "--".to_string(),
                ];
                args.extend(entries.iter().cloned());
                run_tool_in_dir(bin, &args, src_dir)
            } else {
                bail!("Missing compression tool: install 'zip' or '7z' to create .zip archives");
            }
        }
        ArchiveFormat::SevenZ => {
            let Some(bin) = find_7z_binary() else {
                bail!("Missing compression tool: install '7z' or '7za' to create .7z archives");
            };
            let mut args = vec![
                "a".to_string(),
                "-t7z".to_string(),
                "-y".to_string(),
                staging_str.clone(),
                "--".to_string(),
            ];
            args.extend(entries.iter().cloned());
            run_tool_in_dir(bin, &args, src_dir)
        }
        ArchiveFormat::Rar => {
            if !find_command_in_path("rar") {
                bail!("Missing compression tool 'rar': install 'rar' to create .rar archives");
            }
            let mut args = vec![
                "a".to_string(),
                "-inul".to_string(),
                staging_str.clone(),
                "--".to_string(),
            ];
            args.extend(entries.iter().cloned());
            run_tool_in_dir("rar", &args, src_dir)
        }
        ArchiveFormat::Tar
        | ArchiveFormat::TarGz
        | ArchiveFormat::TarXz
        | ArchiveFormat::TarBz2
        | ArchiveFormat::TarZst => {
            let mut args = Vec::new();
            match fmt {
                ArchiveFormat::Tar => args.push("-cf".to_string()),
                ArchiveFormat::TarGz => args.push("-czf".to_string()),
                ArchiveFormat::TarXz => args.push("-cJf".to_string()),
                ArchiveFormat::TarBz2 => args.push("-cjf".to_string()),
                ArchiveFormat::TarZst => {
                    args.push("--zstd".to_string());
                    args.push("-cf".to_string());
                }
                _ => unreachable!(),
            }
            args.push(staging_str.clone());
            args.push("-C".to_string());
            args.push(src_dir.to_string_lossy().to_string());
            args.push("--".to_string());
            args.extend(entries.iter().cloned());
            run_simple_tool("tar", &args)
        }
        ArchiveFormat::Gz | ArchiveFormat::Xz | ArchiveFormat::Zst => {
            if entries.len() != 1 {
                bail!(
                    "Cannot compress multiple items directly with single-file format {}; use .tar.gz / .tar.xz / .tar.zst",
                    fmt.label()
                );
            }
            let single_path = src_dir.join(&entries[0]);
            if single_path.is_dir() {
                bail!(
                    "Cannot compress directory {:?} directly with single-file format; use .tar.gz / .tar.xz / .tar.zst",
                    single_path
                );
            }
            let bin = match fmt {
                ArchiveFormat::Gz => "gzip",
                ArchiveFormat::Xz => "xz",
                ArchiveFormat::Zst => "zstd",
                _ => unreachable!(),
            };
            if !find_command_in_path(bin) {
                bail!(
                    "Missing compression tool '{}': install it to create this archive",
                    bin
                );
            }
            let out_file = File::create(&staging_archive)
                .with_context(|| format!("Failed to create {:?}", staging_archive))?;
            let in_file = File::open(&single_path)
                .with_context(|| format!("Failed to open source {:?}", single_path))?;
            let output = Command::new(bin)
                .arg("-c")
                .stdin(Stdio::from(in_file))
                .stdout(Stdio::from(out_file))
                .stderr(Stdio::piped())
                .output()
                .with_context(|| format!("Failed to run '{}'", bin))?;
            if !output.status.success() {
                let detail = String::from_utf8_lossy(&output.stderr);
                bail!("'{}' failed: {}", bin, detail.trim());
            }
            Ok(())
        }
    };

    if let Err(e) = res {
        let _ = fs::remove_file(&staging_archive);
        return Err(e);
    }

    fs::rename(&staging_archive, archive_path)
        .with_context(|| format!("Failed to finalize archive {:?}", archive_path))?;
    Ok(())
}

/// Run an archive CLI tool in the current working directory and surface any failure details.
fn run_simple_tool(bin: &str, args: &[String]) -> Result<()> {
    run_tool_in_dir(bin, args, Path::new("."))
}

/// Run an archive CLI tool inside `cwd` with null stdin, returning a descriptive error on missing binary or non-zero exit.
fn run_tool_in_dir(bin: &str, args: &[String], cwd: &Path) -> Result<()> {
    let output = match Command::new(bin)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()
    {
        Ok(out) => out,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            bail!(
                "Missing archive tool '{}': please install it first",
                bin
            );
        }
        Err(e) => return Err(e).with_context(|| format!("Failed to run '{}'", bin)),
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = stderr
            .lines()
            .chain(stdout.lines())
            .find(|l| !l.trim().is_empty())
            .unwrap_or("unknown error")
            .trim();
        bail!("'{}' failed: {}", bin, detail);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_strip_archive_extension_and_transitions() {
        assert_eq!(
            strip_archive_extension("app.tar.gz"),
            Some(("app", ArchiveFormat::TarGz))
        );
        assert_eq!(
            strip_archive_extension("BACKUP.ZIP"),
            Some(("BACKUP", ArchiveFormat::Zip))
        );
        assert_eq!(strip_archive_extension("plain.txt"), None);

        let temp_dir =
            std::env::temp_dir().join(format!("euler_arch_unit_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();
        let zip_file = temp_dir.join("data.zip");
        fs::write(&zip_file, "fake").unwrap();

        assert_eq!(
            is_extract_transition(&zip_file, &temp_dir.join("data"), "data"),
            Some(ArchiveFormat::Zip)
        );
        assert_eq!(
            is_extract_transition(&zip_file, &temp_dir.join("folder_2"), "folder_2"),
            Some(ArchiveFormat::Zip)
        );
        assert_eq!(
            is_extract_transition(&zip_file, &temp_dir.join("unpacked"), "unpacked/"),
            Some(ArchiveFormat::Zip)
        );
        // Normal rename to another name without '/' or .zip must not extract
        assert_eq!(
            is_extract_transition(&zip_file, &temp_dir.join("renamed.bak"), "renamed.bak"),
            None
        );
        // Archive -> archive rename stays a normal rename, not re-compression
        assert_eq!(
            is_compress_transition(&zip_file, &temp_dir.join("renamed.zip")),
            None
        );
        assert_eq!(
            is_archive_format_mismatch(&zip_file, &temp_dir.join("renamed.zip")),
            None
        );
        assert_eq!(
            is_archive_format_mismatch(&zip_file, &temp_dir.join("data.tar.gz")),
            Some((ArchiveFormat::Zip, ArchiveFormat::TarGz))
        );

        let folder = temp_dir.join("docs");
        fs::create_dir_all(&folder).unwrap();
        assert_eq!(
            is_compress_transition(&folder, &temp_dir.join("docs.tar.gz")),
            Some(ArchiveFormat::TarGz)
        );
        // Compressing a directory into single-file .gz must error cleanly
        let err = compress_to_archive(&folder, &temp_dir.join("docs.gz"), ArchiveFormat::Gz)
            .unwrap_err();
        assert!(err.to_string().contains("single-file format"));

        // Filenames starting with '-' must not be interpreted as tar/zip flags
        let dash_file = temp_dir.join("-dash.txt");
        fs::write(&dash_file, "dash content").unwrap();
        let dash_tar = temp_dir.join("dash.tar.gz");
        compress_to_archive(&dash_file, &dash_tar, ArchiveFormat::TarGz).unwrap();
        let dash_out = temp_dir.join("dash_out");
        extract_archive(&dash_tar, &dash_out, ArchiveFormat::TarGz, None).unwrap();
        assert_eq!(
            fs::read_to_string(dash_out.join("-dash.txt")).unwrap(),
            "dash content"
        );

        #[cfg(unix)]
        {
            let non_exec = temp_dir.join("unzip");
            fs::write(&non_exec, "#!/bin/sh\n").unwrap();
            let mut perms = fs::metadata(&non_exec).unwrap().permissions();
            perms.set_mode(0o644);
            fs::set_permissions(&non_exec, perms.clone()).unwrap();
            assert!(!is_executable_file(&non_exec));
            perms.set_mode(0o755);
            fs::set_permissions(&non_exec, perms).unwrap();
            assert!(is_executable_file(&non_exec));
        }

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_encrypted_archive_without_tty_reports_password_error() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_enc_arch_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();
        let src = temp_dir.join("secret.txt");
        fs::write(&src, "top secret").unwrap();

        let enc_zip = temp_dir.join("secret.zip");
        assert!(Command::new("7z")
            .args(["a", "-tzip", "-p1234", &enc_zip.to_string_lossy(), &src.to_string_lossy()])
            .stdout(Stdio::null())
            .status()
            .unwrap()
            .success());

        let dest = temp_dir.join("secret");
        let err = extract_archive(&enc_zip, &dest, ArchiveFormat::Zip, None).unwrap_err();
        assert!(
            err.to_string().to_lowercase().contains("password"),
            "Expected password error, got: {}",
            err
        );
        // Staging cleanup ensures no broken destination folder is left behind
        assert!(!dest.exists());

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_archive_relative_dest_and_symlink_gz_name() {
        let abs = absolutize_preserving_leaf(Path::new("rel.zip"));
        assert!(abs.is_absolute());
        assert_eq!(abs.file_name().unwrap(), "rel.zip");

        #[cfg(unix)]
        {
            let temp_dir = std::env::temp_dir()
                .join(format!("euler_arch_symlink_gz_{}", std::process::id()));
            let _ = fs::remove_dir_all(&temp_dir);
            fs::create_dir_all(&temp_dir).unwrap();

            let raw = temp_dir.join("raw.txt");
            fs::write(&raw, "hello symlink gz").unwrap();
            let real_gz = temp_dir.join("blob.gz");
            compress_to_archive(&raw, &real_gz, ArchiveFormat::Gz).unwrap();

            let link_gz = temp_dir.join("friendly.txt.gz");
            std::os::unix::fs::symlink(&real_gz, &link_gz).unwrap();

            let out_dir = temp_dir.join("unpacked");
            extract_archive(&link_gz, &out_dir, ArchiveFormat::Gz, None).unwrap();
            assert_eq!(
                fs::read_to_string(out_dir.join("friendly.txt")).unwrap(),
                "hello symlink gz"
            );

            // Symlink source keeps symlink leaf name inside .gz
            let alias_txt = temp_dir.join("alias.txt");
            std::os::unix::fs::symlink(&raw, &alias_txt).unwrap();
            let alias_zip = temp_dir.join("alias.zip");
            compress_to_archive(&alias_txt, &alias_zip, ArchiveFormat::Zip).unwrap();
            let out_zip = temp_dir.join("out_zip");
            extract_archive(&alias_zip, &out_zip, ArchiveFormat::Zip, None).unwrap();
            assert!(out_zip.join("alias.txt").exists());

            let _ = fs::remove_dir_all(&temp_dir);
        }
    }
}
