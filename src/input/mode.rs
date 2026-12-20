//! Application operating modes.

pub use crate::bookmarks::BookmarkTab;
use crate::engine::FindFilter;

/// A single jump target highlighted across visible columns during Flash (`zk`) mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlashMatch {
    pub col_idx: usize,
    pub row_idx: usize,
    pub char_col: usize,
    pub match_len: usize,
    pub label: Option<char>,
}

/// Visual tone applied to a property row inside the file properties (`gi`) modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropertyTone {
    Normal,
    Accent,
    Dir,
    Symlink,
    Warning,
    Error,
    Success,
    Muted,
}

/// One labeled property entry displayed inside [`Mode::InfoModal`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PropertyRow {
    pub label: String,
    pub value: String,
    pub tone: PropertyTone,
}

/// Collected filesystem and buffer metadata shown by the `gi` properties modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileProperties {
    pub title: String,
    pub rows: Vec<PropertyRow>,
}

/// The current interactive mode of Euler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    /// Normal Mode: Vim motions, line ops, multi-column directory navigation.
    Normal,

    /// Insert Mode: direct in-buffer text editing of filenames.
    Insert,

    /// Visual Mode: character-wise (`v`) or line-wise (`V`) selection.
    Visual {
        start_row: usize,
        start_col: usize,
        line_wise: bool,
    },

    /// Multicursor Mode (`Ctrl-v`): simultaneous independent cursors across lines,
    /// with optional per-cursor selection toggled via `v`.
    Multicursor {
        /// Anchor row where `Ctrl-v` started (for extending/shrinking the row span vertically).
        anchor_row: usize,
        /// Per-line cursors `(row, col, sel_anchor)` sorted by `row`.
        /// `sel_anchor` is `Some(anchor_col)` when per-cursor visual selection (`v`) is active.
        cursors: Vec<(usize, usize, Option<usize>)>,
        /// Index of the primary cursor in `cursors` (synced with `buf.cursor_row`/`cursor_col`).
        primary_idx: usize,
        /// Whether `$` sticky end-of-line tracking is active when adding new rows vertically.
        dollar_end: bool,
        /// Preferred column for vertical span expansion to lines not yet in `cursors`.
        target_col: usize,
    },

    /// Multi-Cursor Insert Mode: simultaneous live editing across multiple `(row, col)` cursors.
    MultiInsert {
        cursors: Vec<(usize, usize)>,
        primary_idx: usize,
    },

    /// Command Mode: bottom command bar for `:w`, `:q`, etc.
    Command { input: String },

    /// Search Mode: bottom search prompt for live active-pane `/pattern` filtering.
    Search { input: String },

    /// Flash Mode (`zk`): incremental screen-wide jump labels (like flash.nvim).
    Flash {
        input: String,
        matches: Vec<FlashMatch>,
    },

    /// Open-With Mode: bottom prompt (`go`) to open selected item in a user-specified program.
    OpenWith { input: String },

    /// Diff Confirmation Modal: review pending changes across directories before writing to disk.
    ConfirmModal { scroll: usize },

    /// Split-Group Choice Modal: pick which open `:e` folder group (`1..=4`) to close when opening a 5th.
    ConfirmCloseGroupModal {
        groups: Vec<(String, usize)>,
        target_dir: std::path::PathBuf,
        focus_entry: Option<String>,
        selected: usize,
        active_idx: usize,
    },

    /// Non-Text File Open Confirmation Modal: confirm before opening binary/PDF/non-text files in `$EDITOR`.
    ConfirmOpenModal {
        path: std::path::PathBuf,
        reason: String,
        editor: String,
        opener: String,
        selected: usize,
    },

    /// Pending Diff Preview Modal (:d): inspect pending changes across directories without committing.
    DiffModal { scroll: usize },

    /// Archive Format Mismatch Modal: warn and choose Convert (1), Wrap (2), or Rename (r).
    ArchiveChoiceModal { selected: usize, force: bool },

    /// Recursive Fuzzy Finder Modal (`gf`, `gd`, `gs`, `:find`): locate files and folders.
    FindModal {
        query: String,
        filter: FindFilter,
        include_ignored: bool,
        selected: usize,
        scroll: usize,
    },

    /// Help Modal: quick reference cheat sheet.
    HelpModal { scroll: usize },

    /// File/Folder Properties Modal (`gi`): inspect metadata for the selected entry.
    InfoModal {
        props: FileProperties,
        scroll: usize,
    },

    /// Bookmark Panel Modal (`gb`, `:bm`): manage and open separated folder and file bookmarks.
    BookmarkModal {
        tab: BookmarkTab,
        selected: usize,
        scroll: usize,
        pending_prefix: Option<char>,
    },
}

impl Mode {
    /// Display name of the active mode for the status bar.
    pub fn name(&self) -> &'static str {
        match self {
            Mode::Normal => "NORMAL",
            Mode::Insert => "INSERT",
            Mode::Visual { line_wise: true, .. } => "VISUAL LINE",
            Mode::Visual {
                line_wise: false, ..
            } => "VISUAL",
            Mode::Multicursor { .. } => "MULTICURSOR",
            Mode::MultiInsert { .. } => "MULTI INSERT",
            Mode::Command { .. } => "COMMAND",
            Mode::Search { .. } => "SEARCH",
            Mode::Flash { .. } => "FLASH",
            Mode::OpenWith { .. } => "OPEN WITH",
            Mode::ConfirmModal { .. }
            | Mode::ConfirmCloseGroupModal { .. }
            | Mode::ConfirmOpenModal { .. } => "CONFIRM",
            Mode::DiffModal { .. } => "DIFF",
            Mode::ArchiveChoiceModal { .. } => "ARCHIVE",
            Mode::FindModal { .. } => "FIND",
            Mode::HelpModal { .. } => "HELP",
            Mode::InfoModal { .. } => "INFO",
            Mode::BookmarkModal { .. } => "BOOKMARKS",
        }
    }
}
