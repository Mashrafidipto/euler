//! Reconciliation and Diff Engine: detects creations, renames, moves, and deletions.

use super::archive::{
    is_archive_format_mismatch, is_compress_transition, is_extract_transition, ArchiveFormat,
};
use crate::buffer::{BufferLine, EntryId, ItemMeta};
use anyhow::{bail, Result};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// User resolution choice when renaming/copying an archive to a different archive format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveResolutionChoice {
    Convert,
    Wrap,
    PlainRename,
}

/// A single proposed filesystem change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsAction {
    CreateFile { path: PathBuf },
    CreateDir { path: PathBuf },
    Rename { from: PathBuf, to: PathBuf },
    Move { from: PathBuf, to: PathBuf },
    Copy { from: PathBuf, to: PathBuf, is_dir: bool },
    Extract {
        archive: PathBuf,
        dest_dir: PathBuf,
        format: ArchiveFormat,
        remove_source: bool,
    },
    Compress {
        source: PathBuf,
        archive: PathBuf,
        format: ArchiveFormat,
        remove_source: bool,
    },
    ArchiveMismatch {
        from: PathBuf,
        to: PathBuf,
        from_format: ArchiveFormat,
        to_format: ArchiveFormat,
        remove_source: bool,
    },
    ConvertArchive {
        from: PathBuf,
        to: PathBuf,
        from_format: ArchiveFormat,
        to_format: ArchiveFormat,
        remove_source: bool,
    },
    Delete { path: PathBuf, is_dir: bool },
}

impl FsAction {
    /// Destination path created or written by this action (used for collision checks).
    pub fn target_path(&self) -> Option<&Path> {
        match self {
            FsAction::CreateFile { path } | FsAction::CreateDir { path } => Some(path),
            FsAction::Rename { to, .. }
            | FsAction::Move { to, .. }
            | FsAction::Copy { to, .. }
            | FsAction::ArchiveMismatch { to, .. }
            | FsAction::ConvertArchive { to, .. } => Some(to),
            FsAction::Extract { dest_dir, .. } => Some(dest_dir),
            FsAction::Compress { archive, .. } => Some(archive),
            FsAction::Delete { .. } => None,
        }
    }

    /// Source path vacated (removed or renamed away) by this action.
    pub fn vacated_source(&self) -> Option<&Path> {
        match self {
            FsAction::Delete { path, .. } => Some(path),
            FsAction::Rename { from, .. } | FsAction::Move { from, .. } => Some(from),
            FsAction::Extract {
                archive,
                remove_source: true,
                ..
            } => Some(archive),
            FsAction::Compress {
                source,
                remove_source: true,
                ..
            } => Some(source),
            FsAction::ArchiveMismatch {
                from,
                remove_source: true,
                ..
            }
            | FsAction::ConvertArchive {
                from,
                remove_source: true,
                ..
            } => Some(from),
            _ => None,
        }
    }

    /// Source path read or moved by this action (must execute before deleting any ancestor).
    pub fn read_source(&self) -> Option<&Path> {
        match self {
            FsAction::Rename { from, .. }
            | FsAction::Move { from, .. }
            | FsAction::Copy { from, .. }
            | FsAction::ArchiveMismatch { from, .. }
            | FsAction::ConvertArchive { from, .. } => Some(from),
            FsAction::Extract { archive, .. } => Some(archive),
            FsAction::Compress { source, .. } => Some(source),
            FsAction::CreateFile { .. }
            | FsAction::CreateDir { .. }
            | FsAction::Delete { .. } => None,
        }
    }

    pub fn description(&self) -> String {
        match self {
            FsAction::CreateFile { path } => {
                format!("+ CREATE FILE  {}", path.display())
            }
            FsAction::CreateDir { path } => {
                format!("+ CREATE DIR   {}/", path.display())
            }
            FsAction::Rename { from, to } => {
                let from_name = from.file_name().unwrap_or_default().to_string_lossy();
                let to_name = to.file_name().unwrap_or_default().to_string_lossy();
                format!("~ RENAME       {} -> {}", from_name, to_name)
            }
            FsAction::Move { from, to } => {
                format!("→ MOVE         {} -> {}", from.display(), to.display())
            }
            FsAction::Copy { from, to, is_dir } => {
                let suffix = if *is_dir { "/" } else { "" };
                format!(
                    "+ COPY         {}{} -> {}{}",
                    from.display(),
                    suffix,
                    to.display(),
                    suffix
                )
            }
            FsAction::Extract {
                archive,
                dest_dir,
                remove_source,
                ..
            } => {
                let note = if *remove_source { " (remove archive)" } else { "" };
                format!(
                    "⤓ EXTRACT      {} -> {}/{}",
                    archive.display(),
                    dest_dir.display(),
                    note
                )
            }
            FsAction::Compress {
                source,
                archive,
                remove_source,
                ..
            } => {
                let note = if *remove_source { " (remove source)" } else { "" };
                format!(
                    "⤒ COMPRESS     {} -> {}{}",
                    source.display(),
                    archive.display(),
                    note
                )
            }
            FsAction::ArchiveMismatch { from, to, .. } => {
                format!(
                    "⚠ ARCHIVE?     {} -> {}",
                    from.display(),
                    to.display()
                )
            }
            FsAction::ConvertArchive {
                from,
                to,
                remove_source,
                ..
            } => {
                let note = if *remove_source { " (remove source)" } else { "" };
                format!(
                    "⇄ CONVERT      {} -> {}{}",
                    from.display(),
                    to.display(),
                    note
                )
            }
            FsAction::Delete { path, is_dir } => {
                let suffix = if *is_dir { "/" } else { "" };
                format!("- DELETE       {}{}", path.display(), suffix)
            }
        }
    }
}

/// A collection of ordered filesystem actions.
#[derive(Debug, Clone, Default)]
pub struct FsPlan {
    pub actions: Vec<FsAction>,
}

impl FsPlan {
    pub fn is_empty(&self) -> bool {
        self.actions.is_empty()
    }

    pub fn len(&self) -> usize {
        self.actions.len()
    }

    /// Whether this plan contains any file or directory deletion actions.
    pub fn has_deletions(&self) -> bool {
        self.actions.iter().any(|a| matches!(a, FsAction::Delete { .. }))
    }

    /// Whether any action still needs the user to resolve an archive-to-archive format mismatch.
    pub fn has_archive_mismatches(&self) -> bool {
        self.actions
            .iter()
            .any(|a| matches!(a, FsAction::ArchiveMismatch { .. }))
    }

    /// Return the first unresolved archive format mismatch in this plan.
    pub fn next_archive_mismatch(&self) -> Option<&FsAction> {
        self.actions
            .iter()
            .find(|a| matches!(a, FsAction::ArchiveMismatch { .. }))
    }

    /// Resolve the first `ArchiveMismatch` action in the plan using the user's choice.
    pub fn resolve_next_archive_mismatch(&mut self, choice: ArchiveResolutionChoice) -> bool {
        let Some(idx) = self
            .actions
            .iter()
            .position(|a| matches!(a, FsAction::ArchiveMismatch { .. }))
        else {
            return false;
        };

        let replacement = match self.actions[idx].clone() {
            FsAction::ArchiveMismatch {
                from,
                to,
                from_format,
                to_format,
                remove_source,
            } => match choice {
                ArchiveResolutionChoice::Convert => FsAction::ConvertArchive {
                    from,
                    to,
                    from_format,
                    to_format,
                    remove_source,
                },
                ArchiveResolutionChoice::Wrap => FsAction::Compress {
                    source: from,
                    archive: to,
                    format: to_format,
                    remove_source,
                },
                ArchiveResolutionChoice::PlainRename => {
                    if !remove_source {
                        FsAction::Copy {
                            from,
                            to,
                            is_dir: false,
                        }
                    } else if from.parent() == to.parent() {
                        FsAction::Rename { from, to }
                    } else {
                        FsAction::Move { from, to }
                    }
                }
            },
            _ => return false,
        };

        self.actions[idx] = replacement;
        true
    }
}

/// Classify a transfer (`copy_source`, `source_path`, or baseline rename/move) into an `FsAction`.
fn classify_transfer_action(from: PathBuf, to: PathBuf, raw_text: &str, is_copy: bool) -> FsAction {
    let remove_source = !is_copy;
    if let Some(format) = is_extract_transition(&from, &to, raw_text) {
        FsAction::Extract {
            archive: from,
            dest_dir: to,
            format,
            remove_source,
        }
    } else if let Some(format) = is_compress_transition(&from, &to) {
        FsAction::Compress {
            source: from,
            archive: to,
            format,
            remove_source,
        }
    } else if let Some((from_format, to_format)) = is_archive_format_mismatch(&from, &to) {
        FsAction::ArchiveMismatch {
            from,
            to,
            from_format,
            to_format,
            remove_source,
        }
    } else if is_copy {
        let is_dir = from.is_dir();
        FsAction::Copy { from, to, is_dir }
    } else if from.parent() == to.parent() {
        FsAction::Rename { from, to }
    } else {
        FsAction::Move { from, to }
    }
}

/// Compare the baseline snapshot against current buffer lines and generate a safe, ordered `FsPlan`.
pub fn compute_diff(
    current_dir: &Path,
    baseline: &BTreeMap<EntryId, (String, ItemMeta)>,
    lines: &[BufferLine],
) -> Result<FsPlan> {
    let mut deletes = Vec::new();

    // 1. Detect Deletions: baseline EntryIds missing from non-empty live lines and active source_paths
    let active_ids: HashSet<EntryId> = lines
        .iter()
        .filter(|l| !l.clean_name().is_empty())
        .filter_map(|l| l.entry_id)
        .collect();
    let active_sources: HashSet<PathBuf> = lines
        .iter()
        .filter(|l| !l.clean_name().is_empty())
        .filter_map(|l| l.source_path.clone())
        .collect();

    for (id, (name, meta)) in baseline {
        let orig_path = current_dir.join(name);
        if !active_ids.contains(id) && !active_sources.contains(&orig_path) {
            deletes.push(FsAction::Delete {
                path: orig_path,
                is_dir: meta.file_type == crate::buffer::FileType::Directory,
            });
        }
    }

    // 2. Detect Creates, Renames, Moves, Copies, Extractions, Compressions, and Archive Mismatches
    let mut renames = Vec::new();
    let mut non_renames = Vec::new();

    for line in lines {
        let text = line.clean_name();
        if text.is_empty() {
            continue;
        }

        let target_path = current_dir.join(text);
        let action_opt = if let Some(ref copy_from) = line.copy_source {
            Some(classify_transfer_action(
                copy_from.clone(),
                target_path,
                &line.text,
                true,
            ))
        } else if let Some(ref from) = line.source_path {
            if from != &target_path {
                Some(classify_transfer_action(
                    from.clone(),
                    target_path,
                    &line.text,
                    false,
                ))
            } else {
                None
            }
        } else if let Some(id) = line.entry_id {
            baseline
                .get(&id)
                .filter(|(original_name, _)| text != original_name)
                .map(|(original_name, _)| {
                    classify_transfer_action(
                        current_dir.join(original_name),
                        target_path,
                        &line.text,
                        false,
                    )
                })
        } else if line.is_dir() {
            Some(FsAction::CreateDir { path: target_path })
        } else {
            Some(FsAction::CreateFile { path: target_path })
        };

        if let Some(action) = action_opt {
            if matches!(action, FsAction::Rename { .. }) {
                renames.push(action);
            } else {
                non_renames.push(action);
            }
        }
    }

    // 3. Collision checks: verify no duplicate targets and no existing unvacated targets
    let vacated_paths: HashSet<PathBuf> = deletes
        .iter()
        .chain(renames.iter())
        .chain(non_renames.iter())
        .filter_map(|a| a.vacated_source().map(Path::to_path_buf))
        .collect();

    let mut seen_targets: HashSet<PathBuf> = HashSet::new();
    for action in renames.iter().chain(non_renames.iter()) {
        let Some(target) = action.target_path() else {
            continue;
        };
        if !seen_targets.insert(target.to_path_buf()) {
            bail!(
                "Collision detected: Multiple entries target the same destination: {:?}",
                target
            );
        }
        if target.symlink_metadata().is_ok() && !vacated_paths.contains(target) {
            bail!(
                "Collision detected: Destination already exists: {:?}",
                target
            );
        }
    }

    // 4. Cycle & chain ordering in Renames (e.g. A <-> B, A -> B -> C)
    let ordered_renames = resolve_rename_cycles(renames)?;

    // 5. Build final ordered action list using shared plan ordering
    let mut combined = deletes;
    combined.extend(ordered_renames);
    combined.extend(non_renames);

    finalize_plan_actions(combined)
}

/// Reconcile cross-column/combined actions: validate no duplicate destinations and
/// order deletions vs moves/creates safely.
pub fn finalize_plan_actions(actions: Vec<FsAction>) -> Result<FsPlan> {
    let mut deletes = Vec::new();
    let mut create_dirs = Vec::new();
    let mut renames = Vec::new();
    let mut moves = Vec::new();
    let mut copies = Vec::new();
    let mut extracts = Vec::new();
    let mut compresses = Vec::new();
    let mut mismatches = Vec::new();
    let mut converts = Vec::new();
    let mut create_files = Vec::new();

    for action in actions {
        match action {
            FsAction::Delete { .. } => deletes.push(action),
            FsAction::CreateDir { .. } => create_dirs.push(action),
            FsAction::Rename { .. } => renames.push(action),
            FsAction::Move { .. } => moves.push(action),
            FsAction::Copy { .. } => copies.push(action),
            FsAction::Extract { .. } => extracts.push(action),
            FsAction::Compress { .. } => compresses.push(action),
            FsAction::ArchiveMismatch { .. } => mismatches.push(action),
            FsAction::ConvertArchive { .. } => converts.push(action),
            FsAction::CreateFile { .. } => create_files.push(action),
        }
    }

    let mut seen_targets: HashSet<PathBuf> = HashSet::new();
    for action in create_dirs
        .iter()
        .chain(renames.iter())
        .chain(moves.iter())
        .chain(copies.iter())
        .chain(extracts.iter())
        .chain(compresses.iter())
        .chain(mismatches.iter())
        .chain(converts.iter())
        .chain(create_files.iter())
    {
        if let Some(target) = action.target_path()
            && !seen_targets.insert(target.to_path_buf())
        {
            bail!(
                "Collision detected: Multiple entries target the same destination: {:?}",
                target
            );
        }
    }

    // Any Delete that is an ancestor of a Move/Rename/Copy/Extract/Compress/Convert/Mismatch source
    // must execute AFTER those operations read/vacate it; all other Deletes execute first.
    let read_or_move_sources: Vec<PathBuf> = renames
        .iter()
        .chain(moves.iter())
        .chain(copies.iter())
        .chain(extracts.iter())
        .chain(compresses.iter())
        .chain(mismatches.iter())
        .chain(converts.iter())
        .filter_map(|a| a.read_source().map(Path::to_path_buf))
        .collect();

    let (post_deletes, pre_deletes): (Vec<_>, Vec<_>) = deletes.into_iter().partition(|a| {
        if let FsAction::Delete { path, .. } = a {
            read_or_move_sources.iter().any(|src| src.starts_with(path))
        } else {
            false
        }
    });

    // Creates targeting a path freed by a post_delete must run after post_deletes
    let post_delete_paths: HashSet<PathBuf> = post_deletes
        .iter()
        .filter_map(|a| match a {
            FsAction::Delete { path, .. } => Some(path.clone()),
            _ => None,
        })
        .collect();

    let (deferred_dirs, immediate_dirs): (Vec<_>, Vec<_>) = create_dirs.into_iter().partition(|a| {
        if let FsAction::CreateDir { path } = a {
            post_delete_paths.iter().any(|del| path.starts_with(del))
        } else {
            false
        }
    });

    let mut ordered = Vec::new();
    ordered.extend(pre_deletes);
    ordered.extend(immediate_dirs);
    ordered.extend(renames);
    ordered.extend(moves);
    ordered.extend(copies);
    ordered.extend(extracts);
    ordered.extend(compresses);
    ordered.extend(mismatches);
    ordered.extend(converts);
    ordered.extend(post_deletes);
    ordered.extend(deferred_dirs);
    ordered.extend(create_files);

    Ok(FsPlan { actions: ordered })
}

/// Order non-cyclic rename chains in reverse dependency order and break rename cycles
/// (such as A -> B and B -> A) using unique temporary filenames.
fn resolve_rename_cycles(renames: Vec<FsAction>) -> Result<Vec<FsAction>> {
    let mut result = Vec::new();
    let mut rename_map: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    let mut in_degree: HashMap<PathBuf, usize> = HashMap::new();

    for r in &renames {
        if let FsAction::Rename { from, to } = r {
            rename_map.insert(from.clone(), to.clone());
            in_degree.entry(from.clone()).or_insert(0);
            *in_degree.entry(to.clone()).or_insert(0) += 1;
        }
    }

    let mut visited: HashSet<PathBuf> = HashSet::new();

    // 1. Process non-cyclic chains starting from nodes with in-degree 0 in reverse order
    let starts: Vec<PathBuf> = rename_map
        .keys()
        .filter(|k| in_degree.get(*k).copied().unwrap_or(0) == 0)
        .cloned()
        .collect();

    for start in starts {
        let mut chain_edges = Vec::new();
        let mut curr = start;
        while !visited.contains(&curr) {
            let Some(next) = rename_map.get(&curr).cloned() else {
                break;
            };
            visited.insert(curr.clone());
            chain_edges.push(FsAction::Rename {
                from: curr,
                to: next.clone(),
            });
            curr = next;
        }
        result.extend(chain_edges.into_iter().rev());
    }

    // 2. Process remaining nodes (pure cycles) using a temporary staging path
    let remaining: Vec<PathBuf> = rename_map.keys().cloned().collect();
    for start in remaining {
        if visited.contains(&start) {
            continue;
        }

        let mut chain = Vec::new();
        let mut curr = start.clone();
        while !visited.contains(&curr) {
            let Some(next) = rename_map.get(&curr).cloned() else {
                break;
            };
            visited.insert(curr.clone());
            chain.push(curr);
            curr = next;
        }

        if chain.len() >= 2 && curr == start {
            let mut temp_path =
                PathBuf::from(format!("{}.__euler_swap_tmp__", chain[0].display()));
            let mut counter = 1usize;
            while temp_path.symlink_metadata().is_ok() {
                temp_path = PathBuf::from(format!(
                    "{}.__euler_swap_tmp_{}",
                    chain[0].display(),
                    counter
                ));
                counter += 1;
            }

            // Stage chain[0] -> tmp, shift chain[len-1] -> chain[0], ..., chain[1] -> chain[2],
            // then tmp -> chain[1].
            result.push(FsAction::Rename {
                from: chain[0].clone(),
                to: temp_path.clone(),
            });

            for i in (1..chain.len()).rev() {
                let next_idx = (i + 1) % chain.len();
                result.push(FsAction::Rename {
                    from: chain[i].clone(),
                    to: chain[next_idx].clone(),
                });
            }

            result.push(FsAction::Rename {
                from: temp_path,
                to: chain[1].clone(),
            });
        } else {
            // Fallback for any degenerate non-cycle edge
            for i in (0..chain.len()).rev() {
                if let Some(to) = rename_map.get(&chain[i]) {
                    result.push(FsAction::Rename {
                        from: chain[i].clone(),
                        to: to.clone(),
                    });
                }
            }
        }
    }

    Ok(result)
}
