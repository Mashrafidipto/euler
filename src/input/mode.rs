//! Application operating modes.

/// A single jump target highlighted across visible columns during Flash (`zk`) mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlashMatch {
    pub col_idx: usize,
    pub row_idx: usize,
    pub char_col: usize,
    pub match_len: usize,
    pub label: Option<char>,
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

    /// Command Mode: bottom command bar for `:w`, `:q`, etc.
    Command { input: String },

    /// Search Mode: bottom search prompt for `/pattern` across the visible screen.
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

    /// Pending Diff Preview Modal (:d): inspect pending changes across directories without committing.
    DiffModal { scroll: usize },

    /// Archive Format Mismatch Modal: warn and choose Convert (1), Wrap (2), or Rename (r).
    ArchiveChoiceModal { selected: usize, force: bool },

    /// Help Modal: quick reference cheat sheet.
    HelpModal { scroll: usize },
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
            Mode::Command { .. } => "COMMAND",
            Mode::Search { .. } => "SEARCH",
            Mode::Flash { .. } => "FLASH",
            Mode::OpenWith { .. } => "OPEN WITH",
            Mode::ConfirmModal { .. } => "CONFIRM",
            Mode::DiffModal { .. } => "DIFF",
            Mode::ArchiveChoiceModal { .. } => "ARCHIVE",
            Mode::HelpModal { .. } => "HELP",
        }
    }
}
