//! Reconciliation and Diff Engine: detects creations, renames, moves, and deletions.

use super::archive::{
    is_archive_format_mismatch, is_compress_transition, is_extract_transition, ArchiveFormat,
};
use super::executor::{is_inside_trash_files_dir, trash_info_path_for};
use crate::buffer::{dir_buffer::normalize_lexical_path, BufferLine, EntryId, ItemMeta};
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

    /// Format a plain-text summary line for diff and confirmation modals.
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

    /// Return `true` when committing this action will permanently remove an entry inside `trash_files_dir`.
    pub fn is_permanent_trash_deletion(&self, trash_files_dir: &Path) -> bool {
        match self {
            FsAction::Delete { path, .. } => is_inside_trash_files_dir(path, trash_files_dir),
            FsAction::Extract {
                archive,
                remove_source: true,
                ..
            } => is_inside_trash_files_dir(archive, trash_files_dir),
            FsAction::Compress {
                source,
                remove_source: true,
                ..
            } => is_inside_trash_files_dir(source, trash_files_dir),
            FsAction::ConvertArchive {
                from,
                remove_source: true,
                ..
            }
            | FsAction::ArchiveMismatch {
                from,
                remove_source: true,
                ..
            } => is_inside_trash_files_dir(from, trash_files_dir),
            _ => false,
        }
    }
}

/// A collection of ordered filesystem actions.
#[derive(Debug, Clone, Default)]
pub struct FsPlan {
    pub actions: Vec<FsAction>,
}

impl FsPlan {
    /// Return `true` if the plan contains zero filesystem actions.
    pub fn is_empty(&self) -> bool {
        self.actions.is_empty()
    }

    /// Return the total number of actions in this plan.
    pub fn len(&self) -> usize {
        self.actions.len()
    }

    /// Whether this plan contains any file or directory deletion actions.
    pub fn has_deletions(&self) -> bool {
        self.actions.iter().any(|a| matches!(a, FsAction::Delete { .. }))
    }

    /// Whether this plan contains any archive action that permanently removes its source
    /// (because `trash_deletes` is disabled or the source lives inside `trash_files_dir`).
    pub fn has_permanent_archive_removals(
        &self,
        trash_deletes: bool,
        trash_files_dir: &Path,
    ) -> bool {
        self.actions.iter().any(|a| match a {
            FsAction::Extract {
                archive,
                remove_source: true,
                ..
            } => !trash_deletes || is_inside_trash_files_dir(archive, trash_files_dir),
            FsAction::Compress {
                source,
                remove_source: true,
                ..
            } => !trash_deletes || is_inside_trash_files_dir(source, trash_files_dir),
            FsAction::ConvertArchive {
                from,
                remove_source: true,
                ..
            } => !trash_deletes || is_inside_trash_files_dir(from, trash_files_dir),
            _ => false,
        })
    }

    /// Whether this plan permanently deletes any entry inside `trash_files_dir`.
    pub fn has_trash_deletions(&self, trash_files_dir: &Path) -> bool {
        self.actions
            .iter()
            .any(|a| a.is_permanent_trash_deletion(trash_files_dir))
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
    pub fn resolve_next_archive_mismatch(&mut self, choice: ArchiveResolutionChoice) -> Result<bool> {
        let Some(idx) = self
            .actions
            .iter()
            .position(|a| matches!(a, FsAction::ArchiveMismatch { .. }))
        else {
            return Ok(false);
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
                    } else {
                        make_transfer_action(from, to)
                    }
                }
            },
            _ => return Ok(false),
        };

        let mut next_actions = self.actions.clone();
        next_actions[idx] = replacement;
        let still_has_mismatches = next_actions
            .iter()
            .any(|a| matches!(a, FsAction::ArchiveMismatch { .. }));
        if !still_has_mismatches {
            self.actions = finalize_plan_actions(next_actions)?.actions;
        } else {
            self.actions = next_actions;
        }
        Ok(true)
    }
}

/// Construct a `Rename` (same parent) or `Move` (different parent) action.
fn make_transfer_action(from: PathBuf, to: PathBuf) -> FsAction {
    if from.parent() == to.parent() {
        FsAction::Rename { from, to }
    } else {
        FsAction::Move { from, to }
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
        let is_dir = std::fs::symlink_metadata(&from)
            .map(|m| m.is_dir())
            .unwrap_or(false);
        FsAction::Copy { from, to, is_dir }
    } else {
        make_transfer_action(from, to)
    }
}

/// Compare the baseline snapshot against current buffer lines and generate raw [`FsAction`] items
/// without checking cross-column disk collisions yet (call [`finalize_plan_actions`] after merging
/// all modified directories).
pub fn compute_diff_actions(
    current_dir: &Path,
    baseline: &BTreeMap<EntryId, (String, ItemMeta)>,
    lines: &[BufferLine],
) -> Result<Vec<FsAction>> {
    let mut deletes = Vec::new();

    // 1. Detect Deletions: baseline EntryIds missing from non-empty live lines and active source_paths
    let active_ids: HashSet<EntryId> = lines
        .iter()
        .filter(|l| !l.is_current_dir && !l.clean_name().is_empty())
        .filter_map(|l| l.entry_id)
        .collect();
    let active_sources: HashSet<PathBuf> = lines
        .iter()
        .filter(|l| !l.is_current_dir && !l.clean_name().is_empty())
        .filter_map(|l| l.source_path.as_deref().map(normalize_lexical_path))
        .collect();

    for (id, (name, meta)) in baseline {
        let orig_path = normalize_lexical_path(&current_dir.join(name));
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
        if line.is_current_dir || text.is_empty() {
            continue;
        }

        let target_path = normalize_lexical_path(&current_dir.join(text));
        let action_opt = if let Some(ref copy_from) = line.copy_source {
            Some(classify_transfer_action(
                normalize_lexical_path(copy_from),
                target_path,
                &line.text,
                true,
            ))
        } else if let Some(ref from) = line.source_path {
            let norm_from = normalize_lexical_path(from);
            if norm_from != target_path {
                Some(classify_transfer_action(
                    norm_from,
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
                .map(|(original_name, _)| normalize_lexical_path(&current_dir.join(original_name)))
                .filter(|orig_path| orig_path != &target_path)
                .map(|orig_path| {
                    classify_transfer_action(orig_path, target_path, &line.text, false)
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
    }

    let mut combined = deletes;
    combined.extend(renames);
    combined.extend(non_renames);
    Ok(combined)
}

/// Compare the baseline snapshot against current buffer lines and generate a safe, ordered `FsPlan`.
pub fn compute_diff(
    current_dir: &Path,
    baseline: &BTreeMap<EntryId, (String, ItemMeta)>,
    lines: &[BufferLine],
) -> Result<FsPlan> {
    let actions = compute_diff_actions(current_dir, baseline, lines)?;
    finalize_plan_actions(actions)
}

/// An atomic execution unit used during dependency-ordered plan construction.
struct PlanUnit {
    actions: Vec<FsAction>,
    writes: Vec<PathBuf>,
    vacates: Vec<PathBuf>,
    reads: Vec<PathBuf>,
    deletes: Vec<PathBuf>,
    transfer_edges: Vec<(PathBuf, PathBuf)>,
    is_create_dir: bool,
    is_extract: bool,
    rank: u8,
    orig_idx: usize,
}

impl PlanUnit {
    /// Wrap a single [`FsAction`] into a dependency unit for topological sorting.
    fn from_single(action: FsAction, orig_idx: usize) -> Self {
        let writes = action.target_path().map(Path::to_path_buf).into_iter().collect();
        let vacates = action
            .vacated_source()
            .map(Path::to_path_buf)
            .into_iter()
            .collect();
        let reads = action.read_source().map(Path::to_path_buf).into_iter().collect();
        let deletes = match &action {
            FsAction::Delete { path, .. } => vec![path.clone()],
            _ => Vec::new(),
        };
        let transfer_edges = match &action {
            FsAction::Rename { from, to } | FsAction::Move { from, to } => {
                vec![(from.clone(), to.clone())]
            }
            _ => Vec::new(),
        };
        let is_create_dir = matches!(action, FsAction::CreateDir { .. });
        let is_extract = matches!(action, FsAction::Extract { .. });
        let rank = action_rank(&action);

        Self {
            actions: vec![action],
            writes,
            vacates,
            reads,
            deletes,
            transfer_edges,
            is_create_dir,
            is_extract,
            rank,
            orig_idx,
        }
    }

    /// Iterate over all paths read, written, or deleted by this unit.
    fn all_paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.writes
            .iter()
            .chain(self.reads.iter())
            .chain(self.deletes.iter())
    }
}

/// Assign a stable execution phase priority when no explicit dependency edge constrains two units.
fn action_rank(action: &FsAction) -> u8 {
    match action {
        FsAction::Delete { .. } => 0,
        FsAction::CreateDir { .. } => 1,
        FsAction::Rename { .. } => 2,
        FsAction::Move { .. } => 3,
        FsAction::Copy { .. } => 4,
        FsAction::Extract { .. } => 5,
        FsAction::Compress { .. } => 6,
        FsAction::ArchiveMismatch { .. } => 7,
        FsAction::ConvertArchive { .. } => 8,
        FsAction::CreateFile { .. } => 9,
    }
}

/// Reconcile cross-column/combined actions: validate global destination uniqueness and
/// unvacated disk collisions, stage rename/move cycles safely, and sort topologically.
pub fn finalize_plan_actions(actions: Vec<FsAction>) -> Result<FsPlan> {
    let vacated_paths: Vec<PathBuf> = actions
        .iter()
        .filter_map(|a| a.vacated_source().map(normalize_lexical_path))
        .collect();
    let deleted_paths: Vec<PathBuf> = actions
        .iter()
        .filter_map(|a| match a {
            FsAction::Delete { path, is_dir: true } => Some(normalize_lexical_path(path)),
            _ => None,
        })
        .collect();
    let mut seen_targets: HashSet<PathBuf> = HashSet::new();
    let mut reserved_paths: HashSet<PathBuf> = HashSet::new();
    for action in &actions {
        if let Some(src) = action.read_source() {
            reserved_paths.insert(normalize_lexical_path(src));
        }
        if let Some(target) = action.target_path() {
            let norm_target = normalize_lexical_path(target);
            reserved_paths.insert(norm_target.clone());
            if let FsAction::Copy { from, .. } = action {
                let norm_from = normalize_lexical_path(from);
                if norm_from == norm_target {
                    bail!("Cannot copy {:?} onto itself", from);
                }
            }
            if let FsAction::Copy { from, is_dir, .. } = action
                && (*is_dir || from.symlink_metadata().is_ok_and(|m| m.is_dir()))
            {
                let norm_from = normalize_lexical_path(from);
                if norm_target != norm_from && norm_target.starts_with(&norm_from) {
                    bail!(
                        "Cannot copy directory {:?} into its own descendant {:?}",
                        from,
                        target
                    );
                }
            }
            if let FsAction::Rename { from, .. } | FsAction::Move { from, .. } = action
                && from.symlink_metadata().is_ok_and(|m| m.is_dir())
            {
                let norm_from = normalize_lexical_path(from);
                if norm_target != norm_from && norm_target.starts_with(&norm_from) {
                    bail!(
                        "Cannot move directory {:?} into its own descendant {:?}",
                        from,
                        target
                    );
                }
            }
            if !seen_targets.insert(norm_target.clone()) {
                bail!(
                    "Collision detected: Multiple entries target the same destination: {:?}",
                    target
                );
            }
            let reads_under_deleted_dir = action.read_source().is_some_and(|src| {
                let norm_src = normalize_lexical_path(src);
                deleted_paths
                    .iter()
                    .any(|d| norm_target != *d && norm_target.starts_with(d) && norm_src.starts_with(d))
            });
            // Only exact vacated paths (or descendants of deleted directories, unless reading
            // from inside the same deleted directory before deletion) will be cleared before
            // a fresh write; writes inside a renamed/moved directory run BEFORE that directory moves.
            let is_vacated = vacated_paths.contains(&norm_target)
                || (!reads_under_deleted_dir
                    && deleted_paths
                        .iter()
                        .any(|d| norm_target != *d && norm_target.starts_with(d)));
            if target.symlink_metadata().is_ok() && !is_vacated {
                bail!(
                    "Collision detected: Destination already exists: {:?}",
                    target
                );
            }
        }
    }

    let has_mismatches = actions
        .iter()
        .any(|a| matches!(a, FsAction::ArchiveMismatch { .. }));

    let mut transfers: Vec<(usize, PathBuf, PathBuf, FsAction)> = Vec::new();
    let mut units: Vec<PlanUnit> = Vec::new();

    for (idx, action) in actions.into_iter().enumerate() {
        match &action {
            FsAction::Rename { from, to } | FsAction::Move { from, to } if !has_mismatches => {
                let norm_from = normalize_lexical_path(from);
                let norm_to = normalize_lexical_path(to);
                if norm_from != norm_to
                    && norm_from.starts_with(&norm_to)
                    && vacated_paths.contains(&norm_to)
                {
                    let tmp = allocate_swap_temp_path(&norm_to, &mut reserved_paths);
                    units.push(PlanUnit::from_single(
                        make_transfer_action(norm_from, tmp.clone()),
                        idx,
                    ));
                    let mut phase_b =
                        PlanUnit::from_single(make_transfer_action(tmp, norm_to), idx);
                    phase_b.vacates.clear();
                    phase_b.transfer_edges.clear();
                    units.push(phase_b);
                } else {
                    transfers.push((idx, norm_from, norm_to, action));
                }
            }
            FsAction::Copy { from, to, is_dir } if !has_mismatches => {
                let norm_from = normalize_lexical_path(from);
                let norm_to = normalize_lexical_path(to);
                if norm_from != norm_to
                    && norm_from.starts_with(&norm_to)
                    && vacated_paths.contains(&norm_to)
                {
                    let tmp = allocate_swap_temp_path(&norm_to, &mut reserved_paths);
                    units.push(PlanUnit::from_single(
                        FsAction::Copy {
                            from: norm_from,
                            to: tmp.clone(),
                            is_dir: *is_dir,
                        },
                        idx,
                    ));
                    let mut phase_b =
                        PlanUnit::from_single(make_transfer_action(tmp, norm_to), idx);
                    phase_b.vacates.clear();
                    phase_b.transfer_edges.clear();
                    units.push(phase_b);
                } else {
                    units.push(PlanUnit::from_single(action, idx));
                }
            }
            _ => units.push(PlanUnit::from_single(action, idx)),
        }
    }

    if !has_mismatches {
        units.extend(build_transfer_units(transfers, &mut reserved_paths));
    }

    let ordered = topological_order_units(units);
    Ok(FsPlan { actions: ordered })
}

/// Allocate a unique non-UTF-8-safe staging path adjacent to `base` for cyclic or
/// descendant-replacing transfers, avoiding disk files, `.trashinfo`, and reserved plan paths.
fn allocate_swap_temp_path(base: &Path, reserved_paths: &mut HashSet<PathBuf>) -> PathBuf {
    let mut temp_os = base.as_os_str().to_os_string();
    temp_os.push(".__euler_swap_tmp__");
    let mut temp_path = PathBuf::from(temp_os);
    let mut counter = 1usize;
    while temp_path.symlink_metadata().is_ok()
        || trash_info_path_for(&temp_path).is_some_and(|p| p.symlink_metadata().is_ok())
        || reserved_paths.contains(&temp_path)
    {
        let mut next_os = base.as_os_str().to_os_string();
        next_os.push(format!(".__euler_swap_tmp_{}__", counter));
        temp_path = PathBuf::from(next_os);
        counter += 1;
    }
    reserved_paths.insert(temp_path.clone());
    temp_path
}

/// Convert `Rename` and `Move` edges into execution units, staging pure cycles
/// (such as `A -> B` and `B -> A`, including cross-directory moves) through a unique temporary path.
fn build_transfer_units(
    transfers: Vec<(usize, PathBuf, PathBuf, FsAction)>,
    reserved_paths: &mut HashSet<PathBuf>,
) -> Vec<PlanUnit> {
    let mut units = Vec::new();
    let mut transfer_map: BTreeMap<PathBuf, (PathBuf, usize, FsAction)> = BTreeMap::new();
    let mut in_degree: HashMap<PathBuf, usize> = HashMap::new();

    for (idx, from, to, action) in transfers {
        if transfer_map.contains_key(&from) {
            units.push(PlanUnit::from_single(action, idx));
            continue;
        }
        transfer_map.insert(from.clone(), (to.clone(), idx, action));
        in_degree.entry(from).or_insert(0);
        *in_degree.entry(to).or_insert(0) += 1;
    }

    let mut visited: HashSet<PathBuf> = HashSet::new();

    // 1. Non-cyclic edges starting from in-degree 0 nodes become individual units;
    //    DAG dependency edges will order chains (B -> C before A -> B) safely.
    let starts: Vec<PathBuf> = transfer_map
        .keys()
        .filter(|k| in_degree.get(*k).copied().unwrap_or(0) == 0)
        .cloned()
        .collect();

    for start in starts {
        let mut curr = start;
        while !visited.contains(&curr) {
            let Some((next, idx, action)) = transfer_map.get(&curr).cloned() else {
                break;
            };
            visited.insert(curr);
            units.push(PlanUnit::from_single(action, idx));
            curr = next;
        }
    }

    // 2. Remaining unvisited nodes form pure directed cycles -> stage atomically through temp path
    let remaining: Vec<PathBuf> = transfer_map.keys().cloned().collect();
    for start in remaining {
        if visited.contains(&start) {
            continue;
        }

        let mut chain = Vec::new();
        let mut min_idx = usize::MAX;
        let mut has_move = false;
        let mut curr = start.clone();
        while !visited.contains(&curr) {
            let Some((next, idx, action)) = transfer_map.get(&curr).cloned() else {
                break;
            };
            visited.insert(curr.clone());
            min_idx = min_idx.min(idx);
            if matches!(action, FsAction::Move { .. }) {
                has_move = true;
            }
            chain.push(curr);
            curr = next;
        }

        if chain.len() >= 2 && curr == start {
            let temp_path = allocate_swap_temp_path(&chain[0], reserved_paths);

            let mut staged_actions = Vec::with_capacity(chain.len() + 1);
            staged_actions.push(make_transfer_action(chain[0].clone(), temp_path.clone()));

            let mut transfer_edges = Vec::with_capacity(chain.len());
            for i in (1..chain.len()).rev() {
                let next_idx = (i + 1) % chain.len();
                staged_actions.push(make_transfer_action(
                    chain[i].clone(),
                    chain[next_idx].clone(),
                ));
            }
            for i in 0..chain.len() {
                let next_idx = (i + 1) % chain.len();
                transfer_edges.push((chain[i].clone(), chain[next_idx].clone()));
            }

            staged_actions.push(make_transfer_action(temp_path, chain[1].clone()));

            units.push(PlanUnit {
                actions: staged_actions,
                writes: chain.clone(),
                vacates: chain.clone(),
                reads: chain,
                deletes: Vec::new(),
                transfer_edges,
                is_create_dir: false,
                is_extract: false,
                rank: if has_move { 3 } else { 2 },
                orig_idx: min_idx,
            });
        } else {
            for node in chain {
                if let Some((_, idx, action)) = transfer_map.get(&node).cloned() {
                    units.push(PlanUnit::from_single(action, idx));
                }
            }
        }
    }

    units
}

/// Order execution units using Kahn's topological sort with `(rank, orig_idx)` priority.
fn topological_order_units(units: Vec<PlanUnit>) -> Vec<FsAction> {
    let n = units.len();
    if n <= 1 {
        return units.into_iter().flat_map(|u| u.actions).collect();
    }

    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut in_deg: Vec<usize> = vec![0; n];

    let mut add_edge = |from: usize, to: usize| {
        if from != to && !adj[from].contains(&to) {
            adj[from].push(to);
            in_deg[to] += 1;
        }
    };

    let transfer_srcs: HashSet<PathBuf> = units
        .iter()
        .flat_map(|u| u.transfer_edges.iter().map(|(src, _)| src.clone()))
        .collect();

    for i in 0..n {
        for j in 0..n {
            if i == j {
                continue;
            }

            // 1. Vacating a path must happen before writing to that path (or inside a deleted dir);
            //    non-vacating readers must read a path (or its descendants) BEFORE another action vacates it.
            for vac in &units[i].vacates {
                for w in &units[j].writes {
                    let writes_under_deleted = units[i].deletes.contains(vac)
                        && w.starts_with(vac)
                        && !units[j].reads.iter().any(|r| r.starts_with(vac));
                    if w == vac || writes_under_deleted {
                        add_edge(i, j);
                    }
                }
                if !units[j].vacates.iter().any(|v| v == vac || vac.starts_with(v))
                    && units[j].reads.iter().any(|r| r == vac || r.starts_with(vac))
                    && !units[j].writes.iter().any(|w| w == vac)
                {
                    add_edge(j, i);
                }
            }

            // 2. Reading from (or deleting inside) a directory must happen before deleting that directory
            for del in &units[j].deletes {
                if units[i].reads.iter().any(|r| r.starts_with(del))
                    || units[i]
                        .deletes
                        .iter()
                        .any(|d| d != del && d.starts_with(del))
                {
                    add_edge(i, j);
                }
            }

            // 3. Operations strictly inside a renamed/moved source directory must run BEFORE that
            //    directory is moved; fresh writes strictly inside a non-vacated destination run AFTER.
            for (src, dst) in &units[j].transfer_edges {
                let touches_src = units[i].all_paths().any(|p| p != src && p.starts_with(src));
                if touches_src {
                    add_edge(i, j);
                } else if !transfer_srcs.contains(dst)
                    && !units[i].reads.iter().any(|r| r != dst && r.starts_with(dst))
                    && !units[i]
                        .deletes
                        .iter()
                        .any(|d| d != dst && d.starts_with(dst))
                    && units[i].writes.iter().any(|w| w != dst && w.starts_with(dst))
                {
                    add_edge(j, i);
                }
            }

            // 3b. Operations strictly inside a non-delete vacated source (e.g. Compress with
            //     remove_source: true) must finish before that source is archived and removed.
            for vac in &units[j].vacates {
                if !units[j].deletes.contains(vac)
                    && !units[i]
                        .vacates
                        .iter()
                        .any(|v| v == vac || vac.starts_with(v))
                    && units[i].all_paths().any(|p| p != vac && p.starts_with(vac))
                {
                    add_edge(i, j);
                }
            }

            // 4. Parent CreateDir / Extract must run before writes strictly inside it
            if units[i].is_create_dir || units[i].is_extract {
                for dir in &units[i].writes {
                    if units[j].writes.iter().any(|w| w != dir && w.starts_with(dir)) {
                        add_edge(i, j);
                    }
                }
            }
        }
    }

    let mut emitted = vec![false; n];
    let mut ordered_units = Vec::with_capacity(n);

    while ordered_units.len() < n {
        // Pick ready unit (in_deg == 0) with lowest (rank, orig_idx); fall back to lowest
        // remaining unit if a contradictory cycle exists.
        let next_idx = (0..n)
            .filter(|&i| !emitted[i] && in_deg[i] == 0)
            .min_by_key(|&i| (units[i].rank, units[i].orig_idx))
            .or_else(|| {
                (0..n)
                    .filter(|&i| !emitted[i])
                    .min_by_key(|&i| (units[i].rank, units[i].orig_idx))
            });

        let Some(u) = next_idx else {
            break;
        };
        emitted[u] = true;
        ordered_units.push(u);
        for &v in &adj[u] {
            in_deg[v] = in_deg[v].saturating_sub(1);
        }
    }

    let mut unit_opts: Vec<Option<PlanUnit>> = units.into_iter().map(Some).collect();
    let mut ordered_actions = Vec::new();
    for u in ordered_units {
        if let Some(unit) = unit_opts[u].take() {
            ordered_actions.extend(unit.actions);
        }
    }
    ordered_actions
}
