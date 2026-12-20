//! Recursive `.gitignore`-aware file and folder discovery with live fuzzy filtering.

use ignore::{DirEntry, WalkBuilder, WalkState};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;

/// Maximum entries buffered from a single recursive Finder scan to avoid unbounded memory growth.
const MAX_FIND_ENTRIES: usize = 100_000;

/// Number of entries buffered per worker thread before flushing across the MPSC channel.
const FIND_BATCH_SIZE: usize = 128;

/// Filter selecting which entry kinds appear in Finder results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FindFilter {
    /// Show both files and folders.
    All,
    /// Show regular files, file symlinks, and broken symlinks.
    Files,
    /// Show directories and symlinks resolving to directories.
    Folders,
}

impl FindFilter {
    /// Cycle to the next filter (`All` -> `Files` -> `Folders` -> `All`).
    pub fn next(self) -> Self {
        match self {
            FindFilter::All => FindFilter::Files,
            FindFilter::Files => FindFilter::Folders,
            FindFilter::Folders => FindFilter::All,
        }
    }

    /// Human-readable label shown inside the Finder modal.
    pub fn label(self) -> &'static str {
        match self {
            FindFilter::All => "All",
            FindFilter::Files => "Files",
            FindFilter::Folders => "Folders",
        }
    }
}

/// Filesystem kind of an entry indexed by the Finder walker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FindEntryKind {
    File,
    Directory,
    Symlink { is_dir: bool },
}

/// A single indexed path discovered below the Finder search root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindEntry {
    /// Relative display path from the search root using `/` separators.
    pub rel_path: String,
    /// Entry path on disk (absolute when `root` is absolute).
    pub abs_path: PathBuf,
    /// Entry classification used for icons and `[Files]`/`[Folders]` filtering.
    pub kind: FindEntryKind,
    /// Zero-based directory nesting depth (`0` for direct children of search root).
    pub depth: usize,
}

impl FindEntry {
    /// Whether this entry should sort/filter as a folder (directories and folder symlinks).
    pub fn is_folder(&self) -> bool {
        matches!(
            self.kind,
            FindEntryKind::Directory | FindEntryKind::Symlink { is_dir: true }
        )
    }

    /// Return `true` if `self` matches `filter`.
    pub fn matches_filter(&self, filter: FindFilter) -> bool {
        match filter {
            FindFilter::All => true,
            FindFilter::Files => !self.is_folder(),
            FindFilter::Folders => self.is_folder(),
        }
    }
}

/// A scored Finder result referencing an entry in [`FindSession::entries`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindMatch {
    /// Index into `FindSession::entries`.
    pub entry_idx: usize,
    /// Ranking score (higher ranks first).
    pub score: i64,
    /// Sorted character indices inside `entry.rel_path` highlighted as fuzzy match hits.
    pub matched_indices: Vec<usize>,
}

/// Message streamed incrementally from the background directory walker thread.
#[derive(Debug)]
enum FindScanMsg {
    Batch(Vec<FindEntry>),
    Done { truncated: bool },
}

/// Cancellation guard that stops an active background Finder scan on drop.
#[derive(Debug)]
struct FindScanHandle {
    cancelled: Arc<AtomicBool>,
}

impl Drop for FindScanHandle {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

/// Active Finder session holding streamed entries, ranked matches, and scan progress.
#[derive(Debug)]
pub struct FindSession {
    /// Directory root currently being searched.
    pub root: PathBuf,
    /// All entries received so far from the background walker.
    pub entries: Vec<FindEntry>,
    /// Filtered and scored indices into `entries`.
    pub matches: Vec<FindMatch>,
    /// Whether the background traversal thread is still running.
    pub scanning: bool,
    /// Whether traversal stopped early after hitting `MAX_FIND_ENTRIES`.
    pub truncated: bool,
    rx: Receiver<FindScanMsg>,
    _scan_handle: FindScanHandle,
}

/// Per-worker entry batcher that flushes any remaining entries when dropped.
struct ThreadBatch {
    tx: Sender<FindScanMsg>,
    batch: Vec<FindEntry>,
}

impl ThreadBatch {
    fn new(tx: Sender<FindScanMsg>) -> Self {
        Self {
            tx,
            batch: Vec::with_capacity(FIND_BATCH_SIZE),
        }
    }

    fn push(&mut self, entry: FindEntry) {
        self.batch.push(entry);
        if self.batch.len() >= FIND_BATCH_SIZE {
            let _ = self
                .tx
                .send(FindScanMsg::Batch(std::mem::take(&mut self.batch)));
        }
    }
}

impl Drop for ThreadBatch {
    fn drop(&mut self) {
        if !self.batch.is_empty() {
            let _ = self
                .tx
                .send(FindScanMsg::Batch(std::mem::take(&mut self.batch)));
        }
    }
}

impl FindSession {
    /// Start an asynchronous background walk rooted at `root` and rank initial entries against `query`/`filter`.
    pub fn start(
        root: PathBuf,
        show_hidden: bool,
        respect_ignore: bool,
        query: &str,
        filter: FindFilter,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let handle = FindScanHandle {
            cancelled: Arc::clone(&cancelled),
        };
        spawn_finder_walk(root.clone(), show_hidden, respect_ignore, tx, cancelled);

        let mut session = Self {
            root,
            entries: Vec::new(),
            matches: Vec::new(),
            scanning: true,
            truncated: false,
            rx,
            _scan_handle: handle,
        };
        session.refilter(query, filter);
        session
    }

    /// Construct a completed Finder session from pre-built entries (for deterministic unit tests).
    pub fn from_entries(
        root: PathBuf,
        entries: Vec<FindEntry>,
        query: &str,
        filter: FindFilter,
    ) -> Self {
        let (_tx, rx) = mpsc::channel();
        let mut session = Self {
            root,
            entries,
            matches: Vec::new(),
            scanning: false,
            truncated: false,
            rx,
            _scan_handle: FindScanHandle {
                cancelled: Arc::new(AtomicBool::new(true)),
            },
        };
        session.refilter(query, filter);
        session
    }

    /// Drain all queued walker messages and refilter `matches` when new entries or completion arrive.
    /// Returns `true` if any state changed and requires a re-render.
    pub fn drain_messages(&mut self, query: &str, filter: FindFilter) -> bool {
        let mut got_entries = false;
        let mut state_changed = false;

        let mut disconnected = false;
        loop {
            match self.rx.try_recv() {
                Ok(FindScanMsg::Batch(mut batch)) => {
                    if !batch.is_empty() {
                        self.entries.append(&mut batch);
                        got_entries = true;
                        state_changed = true;
                    }
                }
                Ok(FindScanMsg::Done { truncated }) => {
                    self.scanning = false;
                    self.truncated = truncated;
                    state_changed = true;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        if disconnected && self.scanning {
            self.scanning = false;
            state_changed = true;
        }

        if got_entries {
            self.refilter(query, filter);
        }
        state_changed
    }

    /// Recompute `self.matches` from `self.entries` using `query` and `filter`.
    pub fn refilter(&mut self, query: &str, filter: FindFilter) {
        let trimmed = query.trim();
        let tokens: Vec<Vec<char>> = trimmed
            .split_whitespace()
            .map(fold_lowercase_chars)
            .filter(|t| !t.is_empty())
            .collect();

        self.matches.clear();
        for (idx, entry) in self.entries.iter().enumerate() {
            if !entry.matches_filter(filter) {
                continue;
            }
            if tokens.is_empty() {
                self.matches.push(FindMatch {
                    entry_idx: idx,
                    score: 0,
                    matched_indices: Vec::new(),
                });
            } else if let Some((score, matched_indices)) = fuzzy_score_entry(&tokens, entry) {
                self.matches.push(FindMatch {
                    entry_idx: idx,
                    score,
                    matched_indices,
                });
            }
        }

        if tokens.is_empty() {
            self.matches.sort_by(|a, b| {
                let ea = &self.entries[a.entry_idx];
                let eb = &self.entries[b.entry_idx];
                ea.depth
                    .cmp(&eb.depth)
                    .then_with(|| ea.is_folder().cmp(&eb.is_folder()))
                    .then_with(|| natord::compare(&ea.rel_path, &eb.rel_path))
            });
        } else {
            self.matches.sort_by(|a, b| {
                let ea = &self.entries[a.entry_idx];
                let eb = &self.entries[b.entry_idx];
                b.score
                    .cmp(&a.score)
                    .then_with(|| ea.depth.cmp(&eb.depth))
                    .then_with(|| ea.is_folder().cmp(&eb.is_folder()))
                    .then_with(|| natord::compare(&ea.rel_path, &eb.rel_path))
            });
        }
    }
}

/// Convert a background `ignore::DirEntry` under `walk_root` into a [`FindEntry`] rooted at `root`.
fn dir_entry_to_find_entry(
    root: &std::path::Path,
    walk_root: &std::path::Path,
    dent: &DirEntry,
) -> Option<FindEntry> {
    if dent.depth() == 0 {
        return None;
    }
    let rel = dent.path().strip_prefix(walk_root).ok()?;
    #[cfg(windows)]
    let rel_path = rel.to_string_lossy().replace('\\', "/");
    #[cfg(not(windows))]
    let rel_path = rel.to_string_lossy().into_owned();
    if rel_path.is_empty() {
        return None;
    }

    let ft = dent
        .file_type()
        .or_else(|| fs::symlink_metadata(dent.path()).ok().map(|m| m.file_type()));
    let kind = match ft {
        Some(t) if t.is_symlink() => {
            let is_dir = fs::metadata(dent.path()).is_ok_and(|m| m.is_dir());
            FindEntryKind::Symlink { is_dir }
        }
        Some(t) if t.is_dir() => FindEntryKind::Directory,
        _ => FindEntryKind::File,
    };

    let abs_path = if root == walk_root {
        dent.path().to_path_buf()
    } else {
        root.join(rel)
    };

    Some(FindEntry {
        rel_path,
        abs_path,
        kind,
        depth: dent.depth().saturating_sub(1),
    })
}

/// Launch a parallel `ignore::WalkBuilder` traversal sending batched entries over `tx`.
fn spawn_finder_walk(
    root: PathBuf,
    show_hidden: bool,
    respect_ignore: bool,
    tx: Sender<FindScanMsg>,
    cancelled: Arc<AtomicBool>,
) {
    thread::spawn(move || {
        let threads = thread::available_parallelism()
            .map(|n| n.get().min(4))
            .unwrap_or(2);
        let total_sent = Arc::new(AtomicUsize::new(0));
        let truncated = Arc::new(AtomicBool::new(false));

        // Canonicalize only when `root` itself is a symlinked directory so WalkBuilder descends
        // while still keeping `follow_links(false)` inside the tree. Strip trailing slashes so
        // `symlink_metadata` inspects the link itself on Unix.
        let trimmed_root = {
            let s = root.to_string_lossy();
            let t = s.trim_end_matches('/');
            if t.is_empty() {
                root.clone()
            } else {
                PathBuf::from(t)
            }
        };
        let walk_root = if fs::symlink_metadata(&trimmed_root).is_ok_and(|m| m.file_type().is_symlink())
            && root.is_dir()
        {
            fs::canonicalize(&trimmed_root).unwrap_or_else(|_| root.clone())
        } else {
            root.clone()
        };

        let mut builder = WalkBuilder::new(&walk_root);
        builder
            .hidden(!show_hidden)
            .git_ignore(respect_ignore)
            .git_global(respect_ignore)
            .git_exclude(respect_ignore)
            .ignore(respect_ignore)
            .parents(respect_ignore)
            .follow_links(false)
            .threads(threads)
            .filter_entry(|dent| !(dent.depth() > 0 && dent.file_name() == ".git"));

        builder.build_parallel().run(|| {
            let mut batcher = ThreadBatch::new(tx.clone());
            let cancelled = Arc::clone(&cancelled);
            let total_sent = Arc::clone(&total_sent);
            let truncated = Arc::clone(&truncated);
            let root = root.clone();
            let walk_root = walk_root.clone();

            Box::new(move |res| {
                if cancelled.load(Ordering::Relaxed) {
                    return WalkState::Quit;
                }
                let Ok(dent) = res else {
                    return WalkState::Continue;
                };
                if let Some(entry) = dir_entry_to_find_entry(&root, &walk_root, &dent) {
                    let prev = total_sent.fetch_add(1, Ordering::Relaxed);
                    if prev >= MAX_FIND_ENTRIES {
                        truncated.store(true, Ordering::Relaxed);
                        return WalkState::Quit;
                    }
                    batcher.push(entry);
                }
                WalkState::Continue
            })
        });

        // All worker ThreadBatch guards have dropped and flushed remaining batches here.
        let _ = tx.send(FindScanMsg::Done {
            truncated: truncated.load(Ordering::Relaxed),
        });
    });
}

/// Lowercase a token using full Unicode case folding.
fn fold_lowercase_chars(s: &str) -> Vec<char> {
    s.chars()
        .flat_map(|c| c.to_uppercase())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// Fold `text` while keeping original character indices for boundary scoring.
fn fold_candidate_with_info(text: &str) -> Vec<(usize, char)> {
    let mut out = Vec::new();
    for (orig_idx, ch) in text.chars().enumerate() {
        for uc in ch.to_uppercase() {
            for lc in uc.to_lowercase() {
                out.push((orig_idx, lc));
            }
        }
    }
    out
}

/// Score `entry.rel_path` against whitespace-split lowercase fuzzy `tokens`.
/// Returns total score and sorted unique character hit indices for UI highlighting.
pub fn fuzzy_score_entry(tokens: &[Vec<char>], entry: &FindEntry) -> Option<(i64, Vec<usize>)> {
    let folded = fold_candidate_with_info(&entry.rel_path);
    if folded.is_empty() {
        return None;
    }

    let raw_chars: Vec<char> = entry.rel_path.chars().collect();
    let basename_start = entry
        .rel_path
        .rfind('/')
        .map(|byte_pos| entry.rel_path[..=byte_pos].chars().count())
        .unwrap_or(0);

    let mut total_score = 0i64;
    let mut all_hits = Vec::new();

    for tok in tokens {
        let (tok_score, hits) = score_single_token(tok, &folded, &raw_chars, basename_start)?;
        total_score += tok_score;
        all_hits.extend(hits);
    }

    total_score -= (entry.depth as i64) * 3 + (raw_chars.len() as i64);
    all_hits.sort_unstable();
    all_hits.dedup();
    Some((total_score, all_hits))
}

/// Find the highest-scoring subsequence alignment for `token` across `folded` candidate chars.
fn score_single_token(
    token: &[char],
    folded: &[(usize, char)],
    raw_chars: &[char],
    basename_start: usize,
) -> Option<(i64, Vec<usize>)> {
    if token.is_empty() {
        return Some((0, Vec::new()));
    }

    let mut best: Option<(i64, Vec<usize>)> = None;
    let first = token[0];

    for start_f in 0..folded.len() {
        if folded[start_f].1 != first {
            continue;
        }

        let mut f_idx = start_f;
        let mut t_idx = 0usize;
        let mut hit_orig = Vec::with_capacity(token.len());

        while f_idx < folded.len() && t_idx < token.len() {
            if folded[f_idx].1 == token[t_idx] {
                hit_orig.push(folded[f_idx].0);
                t_idx += 1;
            }
            f_idx += 1;
        }

        if t_idx < token.len() {
            break;
        }

        hit_orig.dedup();
        let mut score = 0i64;
        let mut prev_orig: Option<usize> = None;
        let mut streak = 0i64;

        for &orig in &hit_orig {
            score += 10;
            if orig >= basename_start {
                score += 18;
            }
            let is_boundary = orig == 0
                || matches!(
                    raw_chars.get(orig.saturating_sub(1)),
                    Some('/' | '_' | '-' | '.' | ' ')
                )
                || (orig > 0
                    && raw_chars[orig].is_uppercase()
                    && !raw_chars[orig - 1].is_uppercase());
            if is_boundary {
                score += 24;
            }

            if let Some(prev) = prev_orig {
                if orig == prev + 1 {
                    streak += 1;
                    score += 25 + streak * 5;
                } else {
                    streak = 0;
                    let gap = orig.saturating_sub(prev + 1) as i64;
                    score -= gap * 2;
                }
            }
            prev_orig = Some(orig);
        }

        if hit_orig.len() == raw_chars.len().saturating_sub(basename_start)
            && hit_orig.first().copied() == Some(basename_start)
        {
            score += 40;
        }
        if best.as_ref().is_none_or(|(b_score, _)| score > *b_score) {
            best = Some((score, hit_orig));
        }
    }

    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn test_fuzzy_score_ranks_contiguous_basename_and_boundaries_higher() {
        let entries = vec![
            FindEntry {
                rel_path: "src/engine/archive_helper_plus.rs".to_string(),
                abs_path: PathBuf::from("/tmp/src/engine/archive_helper_plus.rs"),
                kind: FindEntryKind::File,
                depth: 2,
            },
            FindEntry {
                rel_path: "src/app.rs".to_string(),
                abs_path: PathBuf::from("/tmp/src/app.rs"),
                kind: FindEntryKind::File,
                depth: 1,
            },
            FindEntry {
                rel_path: "src/ui".to_string(),
                abs_path: PathBuf::from("/tmp/src/ui"),
                kind: FindEntryKind::Directory,
                depth: 1,
            },
        ];

        let session = FindSession::from_entries(
            PathBuf::from("/tmp"),
            entries.clone(),
            "app",
            FindFilter::All,
        );
        assert!(!session.matches.is_empty());
        assert_eq!(
            session.entries[session.matches[0].entry_idx].rel_path,
            "src/app.rs"
        );
        assert_eq!(session.matches[0].matched_indices, vec![4, 5, 6]);

        // Multi-token query matches across path components
        let term_entries = vec![
            FindEntry {
                rel_path: "src/ui/terminal.rs".to_string(),
                abs_path: PathBuf::from("/tmp/src/ui/terminal.rs"),
                kind: FindEntryKind::File,
                depth: 2,
            },
            FindEntry {
                rel_path: "src/ui/theme.rs".to_string(),
                abs_path: PathBuf::from("/tmp/src/ui/theme.rs"),
                kind: FindEntryKind::File,
                depth: 2,
            },
        ];
        let ui_term = FindSession::from_entries(
            PathBuf::from("/tmp"),
            term_entries,
            "ui term",
            FindFilter::Files,
        );
        assert_eq!(ui_term.matches.len(), 1);
        assert_eq!(
            ui_term.entries[ui_term.matches[0].entry_idx].rel_path,
            "src/ui/terminal.rs"
        );

        // Filter isolates Files vs Folders cleanly
        let folder_only =
            FindSession::from_entries(PathBuf::from("/tmp"), entries, "", FindFilter::Folders);
        assert_eq!(folder_only.matches.len(), 1);
        assert_eq!(
            folder_only.entries[folder_only.matches[0].entry_idx].rel_path,
            "src/ui"
        );
    }

    #[test]
    fn test_finder_walk_respects_gitignore_hidden_and_symlinks() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_finder_walk_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(temp_dir.join(".git/objects")).unwrap();
        fs::create_dir_all(temp_dir.join("src")).unwrap();
        fs::create_dir_all(temp_dir.join("target_ignored")).unwrap();
        fs::write(temp_dir.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(temp_dir.join(".gitignore"), "target_ignored/\n*.log\n").unwrap();
        fs::write(temp_dir.join(".hidden_env"), "SECRET=1\n").unwrap();
        fs::write(temp_dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(temp_dir.join("target_ignored/build.out"), "bin\n").unwrap();
        fs::write(temp_dir.join("debug.log"), "trace\n").unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(temp_dir.join("src"), temp_dir.join("src_link")).unwrap();
            std::os::unix::fs::symlink(temp_dir.join("src/main.rs"), temp_dir.join("main_link"))
                .unwrap();
        }

        // Default: hidden visible (show_hidden=true), .gitignore respected (respect_ignore=true)
        let mut filtered = FindSession::start(temp_dir.clone(), true, true, "", FindFilter::All);
        let deadline = Instant::now() + Duration::from_secs(5);
        while filtered.scanning && Instant::now() < deadline {
            filtered.drain_messages("", FindFilter::All);
            thread::sleep(Duration::from_millis(10));
        }
        filtered.drain_messages("", FindFilter::All);
        assert!(!filtered.scanning);

        let paths: Vec<&str> = filtered
            .entries
            .iter()
            .map(|e| e.rel_path.as_str())
            .collect();
        assert!(paths.contains(&"src/main.rs"));
        assert!(paths.contains(&".hidden_env"));
        assert!(!paths.iter().any(|p| p.starts_with(".git/")));
        assert!(!paths.iter().any(|p| p.contains("target_ignored")));
        assert!(!paths.contains(&"debug.log"));

        #[cfg(unix)]
        {
            let dir_link = filtered
                .entries
                .iter()
                .find(|e| e.rel_path == "src_link")
                .unwrap();
            assert!(dir_link.is_folder());
            let file_link = filtered
                .entries
                .iter()
                .find(|e| e.rel_path == "main_link")
                .unwrap();
            assert!(!file_link.is_folder());
        }

        // With show_hidden=true, respect_ignore=false: .gitignore'd entries appear while .git internals stay excluded
        let mut unrestricted =
            FindSession::start(temp_dir.clone(), true, false, "", FindFilter::All);
        let deadline = Instant::now() + Duration::from_secs(5);
        while unrestricted.scanning && Instant::now() < deadline {
            unrestricted.drain_messages("", FindFilter::All);
            thread::sleep(Duration::from_millis(10));
        }
        unrestricted.drain_messages("", FindFilter::All);
        let all_paths: Vec<&str> = unrestricted
            .entries
            .iter()
            .map(|e| e.rel_path.as_str())
            .collect();
        assert!(all_paths.contains(&"target_ignored/build.out"));
        assert!(all_paths.contains(&"debug.log"));
        assert!(!all_paths.iter().any(|p| p.starts_with(".git/")));

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_finder_disconnect_stops_scanning_and_symlink_root_walks() {
        let (tx, rx) = mpsc::channel();
        let mut disconnected_session = FindSession {
            root: PathBuf::from("/tmp"),
            entries: Vec::new(),
            matches: Vec::new(),
            scanning: true,
            truncated: false,
            rx,
            _scan_handle: FindScanHandle {
                cancelled: Arc::new(AtomicBool::new(true)),
            },
        };
        drop(tx);
        assert!(disconnected_session.drain_messages("", FindFilter::All));
        assert!(!disconnected_session.scanning);

        #[cfg(unix)]
        {
            let temp_dir =
                std::env::temp_dir().join(format!("euler_finder_sym_root_{}", std::process::id()));
            let _ = fs::remove_dir_all(&temp_dir);
            let real_root = temp_dir.join("real_root");
            let sym_root = temp_dir.join("sym_root");
            fs::create_dir_all(&real_root).unwrap();
            fs::write(real_root.join("inside.rs"), "fn main() {}").unwrap();
            std::os::unix::fs::symlink(&real_root, &sym_root).unwrap();

            let mut sym_session =
                FindSession::start(sym_root.clone(), true, false, "", FindFilter::All);
            let deadline = Instant::now() + Duration::from_secs(5);
            while sym_session.scanning && Instant::now() < deadline {
                sym_session.drain_messages("", FindFilter::All);
                thread::sleep(Duration::from_millis(10));
            }
            sym_session.drain_messages("", FindFilter::All);
            assert!(!sym_session.scanning);
            assert!(sym_session.entries.iter().any(|e| e.rel_path == "inside.rs"));
            let _ = fs::remove_dir_all(&temp_dir);
        }
    }
}
