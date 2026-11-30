//! Application controller: owns multi-column directory state and handles user input.

use crate::buffer::{BufferLine, DirectoryBuffer};
use crate::config::Config;
use crate::engine::{
    compute_diff, execute_plan_with_terminal, finalize_plan_actions, ArchiveResolutionChoice,
    FsAction, FsPlan, UndoAction,
};
use crate::input::Mode;
use crate::ui::Terminal;
use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

const MAX_COLUMNS: usize = 4;

/// An item stored in the Euler clipboard from a delete (cut) or yank (copy) operation.
#[derive(Debug, Clone)]
pub struct ClipboardItem {
    pub line: BufferLine,
    pub is_cut: bool,
}

/// A single chronological step on Euler's global undo/redo timeline across all columns and disk commits.
#[derive(Debug, Clone)]
pub enum GlobalUndoEntry {
    BufferEdit {
        columns: Vec<DirectoryBuffer>,
        active_col: usize,
        view_offset: usize,
        clipboard: Vec<ClipboardItem>,
    },
    FsCommit {
        actions: Vec<UndoAction>,
    },
}

pub struct App {
    /// Active directory columns open side-by-side (up to 4 in a row like mini.files).
    pub columns: Vec<DirectoryBuffer>,

    /// Index of the currently focused column (0 <= active_col < columns.len()).
    pub active_col: usize,

    /// Index of the leftmost visible column in the 4-column viewport.
    pub view_offset: usize,

    pub config: Config,
    pub mode: Mode,
    pub pending_plan: Option<FsPlan>,
    pub undo_history: Vec<GlobalUndoEntry>,
    pub redo_history: Vec<GlobalUndoEntry>,
    pub clipboard: Vec<ClipboardItem>,
    pub search_query: Option<String>,
    pub status_msg: Option<(String, Instant)>,
    pub opener_tx: Sender<String>,
    pub opener_rx: Receiver<String>,
    pub should_quit: bool,
    pub quit_after_confirm: bool,
}

impl App {
    /// Initialize Euler on a target directory, loading multi-column preview.
    pub fn new(path: &Path, config: Config) -> Result<Self> {
        let root_buffer = DirectoryBuffer::load(path, config.show_hidden, config.natural_sort)?;
        let (opener_tx, opener_rx) = mpsc::channel();
        let mut app = Self {
            columns: vec![root_buffer],
            active_col: 0,
            view_offset: 0,
            config,
            mode: Mode::Normal,
            pending_plan: None,
            undo_history: Vec::new(),
            redo_history: Vec::new(),
            clipboard: Vec::new(),
            search_query: None,
            status_msg: None,
            opener_tx,
            opener_rx,
            should_quit: false,
            quit_after_confirm: false,
        };

        // Open child directory in the next column if cursor is on a directory
        app.ensure_child_preview();

        Ok(app)
    }

    /// Reference to the currently active directory buffer.
    pub fn active_buffer(&self) -> &DirectoryBuffer {
        &self.columns[self.active_col]
    }

    /// Mutable reference to the currently active directory buffer.
    pub fn active_buffer_mut(&mut self) -> &mut DirectoryBuffer {
        &mut self.columns[self.active_col]
    }

    /// Set a temporary status message to be displayed in the bottom bar.
    pub fn set_status(&mut self, msg: impl Into<String>) {
        self.status_msg = Some((msg.into(), Instant::now()));
    }

    /// Check if the status message has expired (after 4 seconds).
    fn current_status(&mut self) -> Option<String> {
        if let Some((_, time)) = &self.status_msg
            && time.elapsed() >= Duration::from_secs(4) {
                self.status_msg = None;
            }
        self.status_msg.as_ref().map(|(msg, _)| msg.clone())
    }

    /// Ensure the column to the right shows the directory under the active cursor.
    fn ensure_child_preview(&mut self) {
        if self.active_col >= self.columns.len() {
            return;
        }

        let child_path_opt = {
            let active = &self.columns[self.active_col];
            if let Some(line) = active.current_line() {
                let name = line.clean_name();
                if !name.is_empty() && (line.is_dir() || line.is_symlink()) {
                    let raw = active.current_dir.join(name);
                    if raw.is_dir() {
                        raw.canonicalize().ok().or(Some(raw))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        };

        if let Some(child_path) = child_path_opt
            && child_path.is_dir() {
                let next_col = self.active_col + 1;
                if next_col < self.columns.len() {
                    // Update next column if its path changed and it's not modified
                    if self.columns[next_col].current_dir != child_path
                        && !self.columns[next_col].is_dirty()
                        && let Ok(buf) = DirectoryBuffer::load(
                            &child_path,
                            self.config.show_hidden,
                            self.config.natural_sort,
                        ) {
                            self.columns[next_col] = buf;
                            // Clean up stale grandchild columns if not modified
                            if next_col + 1 < self.columns.len()
                                && !self.columns[next_col + 1].is_dirty()
                            {
                                self.columns.truncate(next_col + 1);
                            }
                        }
                } else {
                    // Open as new adjacent column (even beyond 4 so the 4-col viewport can slide right)
                    if let Ok(buf) = DirectoryBuffer::load(
                        &child_path,
                        self.config.show_hidden,
                        self.config.natural_sort,
                    ) {
                        self.columns.push(buf);
                    }
                }
            }
        self.adjust_viewport_for_active_col();
        // Note: When cursor is on a file (child_path_opt is None), do NOT close
        // or truncate adjacent columns. Keep open folders viewable side-by-side.
        // Adjacent columns are only updated when the cursor moves to a new folder.
    }

    /// Slide the 4-column viewport (`view_offset`) so that when 4 folders are open and
    /// navigating deeper, the 1st folder hides and the new one shows on the right, keeping
    /// the active cursor in screen column 2 or 3 whenever adjacent columns exist.
    fn adjust_viewport_for_active_col(&mut self) {
        if self.columns.len() <= MAX_COLUMNS {
            self.view_offset = 0;
            return;
        }

        let max_offset = self.columns.len() - MAX_COLUMNS;

        // Moving right onto the 4th visible slot while another folder exists on the right:
        // shift viewport right so cursor stays in column 3.
        if self.active_col >= self.view_offset + MAX_COLUMNS - 1 && self.view_offset < max_offset {
            self.view_offset = (self.active_col + 2 - MAX_COLUMNS).min(max_offset);
        }

        // Moving left onto the 1st visible slot while parent folders exist to the left:
        // shift viewport left so cursor stays in column 2.
        if self.active_col <= self.view_offset && self.view_offset > 0 {
            self.view_offset = self.active_col.saturating_sub(1);
        }

        // Hard clamp to keep active_col inside the visible window
        if self.active_col < self.view_offset {
            self.view_offset = self.active_col;
        } else if self.active_col >= self.view_offset + MAX_COLUMNS {
            self.view_offset = self.active_col + 1 - MAX_COLUMNS;
        }
        self.view_offset = self.view_offset.min(max_offset);
    }

    /// Main application loop with event-driven rendering.
    pub fn run(&mut self, terminal: &mut Terminal) -> Result<()> {
        let mut needs_render = true;

        while !self.should_quit {
            // Drain any asynchronous error notifications from background opener processes
            while let Ok(err_msg) = self.opener_rx.try_recv() {
                self.set_status(err_msg);
                needs_render = true;
            }

            let status_msg = self.current_status();

            if needs_render {
                terminal.cursorline = self.config.cursorline;
                terminal.render(
                    &mut self.columns,
                    self.active_col,
                    self.view_offset,
                    &self.mode,
                    self.pending_plan.as_ref(),
                    status_msg.as_deref(),
                )?;
                needs_render = false;
            }

            let poll_duration = if self.status_msg.is_some() {
                Duration::from_millis(150)
            } else {
                Duration::from_secs(60)
            };

            if event::poll(poll_duration)? {
                match event::read()? {
                    Event::Key(key) => {
                        if key.kind == KeyEventKind::Press {
                            if let Err(e) = self.handle_key(key, terminal) {
                                self.set_status(format!("Error: {}", e));
                                self.mode = Mode::Normal;
                            }
                            needs_render = true;
                        }
                    }
                    Event::Resize(_, _) => {
                        needs_render = true;
                    }
                    _ => {}
                }
            } else if self.status_msg.is_some() {
                needs_render = true;
            }
        }

        Ok(())
    }

    /// Dispatch keyboard events based on the active mode.
    fn handle_key(&mut self, key: KeyEvent, terminal: &mut Terminal) -> Result<()> {
        // Enforce rule: Explicitly disable and ignore ALL arrow keys
        if self.config.disable_arrow_keys {
            match key.code {
                KeyCode::Up | KeyCode::Down | KeyCode::Left | KeyCode::Right => {
                    return Ok(());
                }
                _ => {}
            }
        }

        match &self.mode {
            Mode::Normal => self.handle_normal_mode(key, terminal)?,
            Mode::Insert => self.handle_insert_mode(key)?,
            Mode::VisualLine { start_row } => {
                let start = *start_row;
                self.handle_visual_mode(key, start)?;
            }
            Mode::Command { input } => {
                let input_str = input.clone();
                self.handle_command_mode(key, input_str, terminal)?;
            }
            Mode::Search { input } => {
                let input_str = input.clone();
                self.handle_search_mode(key, input_str)?;
            }
            Mode::OpenWith { input } => {
                let input_str = input.clone();
                self.handle_open_with_mode(key, input_str, terminal)?;
            }
            Mode::ConfirmModal { scroll } => {
                let s = *scroll;
                self.handle_confirm_modal(key, s, terminal)?;
            }
            Mode::ArchiveChoiceModal { selected, force } => {
                let (sel, f) = (*selected, *force);
                self.handle_archive_choice_modal(key, sel, f, terminal)?;
            }
            Mode::HelpModal { scroll } => {
                let s = *scroll;
                self.handle_help_modal(key, s)?;
            }
        }

        Ok(())
    }

    // --- Mode Handlers ---

    /// Normal Mode event dispatching.
    fn handle_normal_mode(&mut self, key: KeyEvent, terminal: &mut Terminal) -> Result<()> {
        match key.code {
            // Ctrl-h / Ctrl-l: move cursor focus between visible columns WITHOUT changing layout
            KeyCode::Char('h') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if self.active_col > self.view_offset {
                    self.active_col -= 1;
                }
            }
            KeyCode::Char('l') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let visible_end = (self.view_offset + MAX_COLUMNS).min(self.columns.len());
                if self.active_col + 1 < visible_end {
                    self.active_col += 1;
                }
            }

            // Move to previous / parent column (left) without requiring save!
            KeyCode::Char('h') => {
                if self.active_col > 0 {
                    // Move focus to left column; edits in current column are preserved in memory!
                    self.active_col -= 1;
                    self.adjust_viewport_for_active_col();
                } else {
                    // Leftmost column: load parent directory as new leftmost column
                    let parent_opt = self.columns[0]
                        .current_dir
                        .parent()
                        .map(|p| p.to_path_buf());

                    if let Some(parent_path) = parent_opt {
                        let current_folder_name = self.columns[0]
                            .current_dir
                            .file_name()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_default();

                        if let Ok(mut parent_buf) = DirectoryBuffer::load(
                            &parent_path,
                            self.config.show_hidden,
                            self.config.natural_sort,
                        ) {
                            // Position cursor in parent onto the folder we just came from
                            if let Some(pos) = parent_buf
                                .lines
                                .iter()
                                .position(|l| l.clean_name() == current_folder_name)
                            {
                                parent_buf.cursor_row = pos;
                                parent_buf.clamp_cursor_normal();
                            }

                            self.columns.insert(0, parent_buf);
                            self.active_col = 0;
                            self.view_offset = 0;
                        }
                    } else {
                        self.set_status("Already at root directory.");
                    }
                }
            }

            // Move to child column (right) or open file in $EDITOR
            KeyCode::Char('l') => {
                if let Some(target_path) = self.resolve_selected_target() {
                    if target_path.is_dir() {
                        self.enter_child_dir(&target_path);
                    } else {
                        self.open_in_editor(&target_path, terminal)?;
                    }
                }
            }

            // Move to child column (right) or open file with xdg-open
            KeyCode::Enter => {
                if let Some(target_path) = self.resolve_selected_target() {
                    if target_path.is_dir() {
                        self.enter_child_dir(&target_path);
                    } else {
                        self.open_path_with_system_opener(&target_path);
                    }
                }
            }

            // Hyphen is disabled by specification
            KeyCode::Char('-') => {}

            // Delete character under cursor: 'x'
            KeyCode::Char('x') if key.modifiers.contains(KeyModifiers::NONE) => {
                self.push_undo_snapshot();
                self.active_buffer_mut().delete_char_under();
            }

            // 'g' prefix chords
            KeyCode::Char('g') => {
                if let Some(next) = Self::read_next_key_press() {
                        match next.code {
                            KeyCode::Char('g') => {
                                self.active_buffer_mut().cursor_row = 0;
                                self.active_buffer_mut().clamp_cursor_normal();
                                self.ensure_child_preview();
                            }
                            KeyCode::Char('.') => {
                                self.config.show_hidden = !self.config.show_hidden;
                                // Reload clean columns with new hidden setting
                                for col in &mut self.columns {
                                    if !col.is_dirty() {
                                        let _ = col.reload(
                                            self.config.show_hidden,
                                            self.config.natural_sort,
                                        );
                                    }
                                }
                                let state = if self.config.show_hidden {
                                    "visible"
                                } else {
                                    "hidden"
                                };
                                self.set_status(format!("Dotfiles are now {}", state));
                                self.ensure_child_preview();
                            }
                            KeyCode::Char('x') => {
                                self.open_with_system_opener()?;
                            }
                            KeyCode::Char('o') => {
                                if self.active_buffer().current_line().is_some() {
                                    self.mode = Mode::OpenWith {
                                        input: String::new(),
                                    };
                                } else {
                                    self.set_status("No item under cursor to open");
                                }
                            }
                            KeyCode::Char('t') => {
                                self.run_in_terminal_shell(None, terminal)?;
                            }
                            _ => {}
                        }
                    }
            }

            // Vertical Motions: 'j' and 'k'
            KeyCode::Char('j') => {
                let total = self.active_buffer().lines.len();
                if total > 0 {
                    self.active_buffer_mut().cursor_row =
                        (self.active_buffer().cursor_row + 1).min(total - 1);
                    self.active_buffer_mut().clamp_cursor_normal();
                    self.ensure_child_preview();
                }
            }
            KeyCode::Char('k') => {
                self.active_buffer_mut().cursor_row =
                    self.active_buffer().cursor_row.saturating_sub(1);
                self.active_buffer_mut().clamp_cursor_normal();
                self.ensure_child_preview();
            }

            // Horizontal Motions: 'w', 'b', '0', '$'
            KeyCode::Char('w') => {
                let col = self.active_buffer().cursor_col;
                if let Some(line) = self.active_buffer().current_line() {
                    let chars: Vec<char> = line.text.chars().collect();
                    let mut new_col = col;
                    while new_col < chars.len() && !chars[new_col].is_whitespace() {
                        new_col += 1;
                    }
                    while new_col < chars.len() && chars[new_col].is_whitespace() {
                        new_col += 1;
                    }
                    self.active_buffer_mut().cursor_col = new_col;
                    self.active_buffer_mut().clamp_cursor_normal();
                }
            }
            KeyCode::Char('b') => {
                let col = self.active_buffer().cursor_col;
                if let Some(line) = self.active_buffer().current_line() {
                    let chars: Vec<char> = line.text.chars().collect();
                    if !chars.is_empty() {
                        let mut new_col = col.min(chars.len());
                        if new_col > 0 {
                            new_col -= 1;
                            while new_col > 0 && chars[new_col].is_whitespace() {
                                new_col -= 1;
                            }
                            while new_col > 0 && !chars[new_col - 1].is_whitespace() {
                                new_col -= 1;
                            }
                        }
                        self.active_buffer_mut().cursor_col = new_col;
                    }
                }
            }
            KeyCode::Char('0') => {
                self.active_buffer_mut().cursor_col = 0;
            }
            KeyCode::Char('$') => {
                if let Some(line) = self.active_buffer().current_line() {
                    let len = line.text.chars().count();
                    self.active_buffer_mut().cursor_col = len.saturating_sub(1);
                }
            }
            KeyCode::Char('G') => {
                let total = self.active_buffer().lines.len();
                if total > 0 {
                    self.active_buffer_mut().cursor_row = total - 1;
                    self.active_buffer_mut().clamp_cursor_normal();
                    self.ensure_child_preview();
                }
            }

            // Scrolling: Ctrl-d / Ctrl-u
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let total = self.active_buffer().lines.len();
                if total > 0 {
                    self.active_buffer_mut().cursor_row =
                        (self.active_buffer().cursor_row + 10).min(total - 1);
                    self.active_buffer_mut().clamp_cursor_normal();
                    self.ensure_child_preview();
                }
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.active_buffer_mut().cursor_row =
                    self.active_buffer().cursor_row.saturating_sub(10);
                self.active_buffer_mut().clamp_cursor_normal();
                self.ensure_child_preview();
            }

            // Entering Insert Mode
            KeyCode::Char('i') => {
                self.push_undo_snapshot();
                self.mode = Mode::Insert;
            }
            KeyCode::Char('a') => {
                self.push_undo_snapshot();
                if let Some(line) = self.active_buffer().current_line() {
                    let len = line.text.chars().count();
                    self.active_buffer_mut().cursor_col =
                        (self.active_buffer().cursor_col + 1).min(len);
                }
                self.mode = Mode::Insert;
            }
            KeyCode::Char('I') => {
                self.push_undo_snapshot();
                self.active_buffer_mut().cursor_col = 0;
                self.mode = Mode::Insert;
            }
            KeyCode::Char('A') => {
                self.push_undo_snapshot();
                if let Some(line) = self.active_buffer().current_line() {
                    self.active_buffer_mut().cursor_col = line.text.chars().count();
                }
                self.mode = Mode::Insert;
            }
            KeyCode::Char('o') => {
                self.push_undo_snapshot();
                self.active_buffer_mut().insert_line_below();
                self.mode = Mode::Insert;
            }
            KeyCode::Char('O') => {
                self.push_undo_snapshot();
                self.active_buffer_mut().insert_line_above();
                self.mode = Mode::Insert;
            }

            // Change operations: 'c' prefix
            KeyCode::Char('c') => {
                if let Some(next) = Self::read_next_key_press() {
                        match next.code {
                            KeyCode::Char('w') => {
                                self.push_undo_snapshot();
                                let cursor_col = self.active_buffer().cursor_col;
                                if let Some(line) = self.active_buffer_mut().current_line_mut() {
                                    let chars: Vec<char> = line.text.chars().collect();
                                    let start = cursor_col.min(chars.len());
                                    let mut end = start;
                                    while end < chars.len() && !chars[end].is_whitespace() {
                                        end += 1;
                                    }
                                    let mut new_chars = chars[..start].to_vec();
                                    new_chars.extend_from_slice(&chars[end..]);
                                    line.text = new_chars.into_iter().collect();
                                    self.active_buffer_mut().cursor_col = start;
                                }
                                self.mode = Mode::Insert;
                            }
                            KeyCode::Char('c') => {
                                self.push_undo_snapshot();
                                if let Some(line) = self.active_buffer_mut().current_line_mut() {
                                    line.text.clear();
                                }
                                self.active_buffer_mut().cursor_col = 0;
                                self.mode = Mode::Insert;
                            }
                            _ => {}
                        }
                    }
            }
            KeyCode::Char('C') => {
                self.push_undo_snapshot();
                self.active_buffer_mut().delete_to_end_of_line();
                self.mode = Mode::Insert;
            }

            // Deletions: 'dd', 'D'
            KeyCode::Char('d') => {
                if let Some(next) = Self::read_next_key_press()
                    && next.code == KeyCode::Char('d') {
                        self.push_undo_snapshot();
                        if let Some(deleted) = self.active_buffer_mut().delete_line() {
                            self.clipboard = vec![ClipboardItem {
                                line: deleted,
                                is_cut: true,
                            }];
                            self.ensure_child_preview();
                        }
                    }
            }
            KeyCode::Char('D') => {
                self.push_undo_snapshot();
                self.active_buffer_mut().delete_to_end_of_line();
            }

            // Yank & Paste: 'yy', 'p', 'P'
            KeyCode::Char('y') => {
                if let Some(next) = Self::read_next_key_press()
                    && next.code == KeyCode::Char('y')
                        && let Some(line) = self.active_buffer().current_line() {
                            self.clipboard = vec![ClipboardItem {
                                line: line.clone(),
                                is_cut: false,
                            }];
                            self.set_status("Line yanked");
                        }
            }
            KeyCode::Char('p') => {
                self.paste_clipboard(true);
            }
            KeyCode::Char('P') => {
                self.paste_clipboard(false);
            }

            // Visual Line Mode: 'V'
            KeyCode::Char('V') => {
                self.mode = Mode::VisualLine {
                    start_row: self.active_buffer().cursor_row,
                };
            }

            // Global Undo / Redo across all columns & filesystem transactions: 'u', 'Ctrl-r'
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::NONE) => {
                self.undo()?;
            }
            KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.redo()?;
            }
            KeyCode::Char('r') => {
                if let Some(next) = Self::read_next_key_press()
                        && let KeyCode::Char(ch) = next.code {
                            self.push_undo_snapshot();
                            self.active_buffer_mut().delete_char_under();
                            self.active_buffer_mut().insert_char(ch);
                            self.active_buffer_mut().clamp_cursor_normal();
                        }
            }

            // Command Mode: ':'
            KeyCode::Char(':') => {
                self.mode = Mode::Command {
                    input: String::new(),
                };
            }

            // Search: '/'
            KeyCode::Char('/') => {
                self.mode = Mode::Search {
                    input: String::new(),
                };
            }
            KeyCode::Char('n') => {
                if let Some(query) = self.search_query.clone() {
                    self.jump_to_next_match(&query);
                } else {
                    self.set_status("No previous search query");
                }
            }
            KeyCode::Char('N') => {
                if let Some(query) = self.search_query.clone() {
                    self.jump_to_prev_match(&query);
                } else {
                    self.set_status("No previous search query");
                }
            }

            _ => {}
        }

        Ok(())
    }

    /// Insert Mode event dispatching.
    fn handle_insert_mode(&mut self, key: KeyEvent) -> Result<()> {
        match key.code {
            KeyCode::Esc => {
                self.active_buffer_mut().clamp_cursor_normal();
                self.mode = Mode::Normal;
                self.ensure_child_preview();
            }
            KeyCode::Backspace => {
                self.active_buffer_mut().delete_char_before();
            }
            KeyCode::Delete => {
                self.active_buffer_mut().delete_char_under();
            }
            KeyCode::Enter => {
                self.active_buffer_mut().insert_line_below();
            }
            KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.active_buffer_mut().delete_word_before();
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.active_buffer_mut().clear_to_start();
            }
            KeyCode::Char(c) => {
                self.active_buffer_mut().insert_char(c);
            }
            _ => {}
        }
        Ok(())
    }

    /// Visual Line Mode event dispatching.
    fn handle_visual_mode(&mut self, key: KeyEvent, start_row: usize) -> Result<()> {
        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Normal;
            }
            KeyCode::Char('j') => {
                let total = self.active_buffer().lines.len();
                if total > 0 {
                    self.active_buffer_mut().cursor_row =
                        (self.active_buffer().cursor_row + 1).min(total - 1);
                }
            }
            KeyCode::Char('k') => {
                self.active_buffer_mut().cursor_row =
                    self.active_buffer().cursor_row.saturating_sub(1);
            }
            KeyCode::Char('d') | KeyCode::Char('x') => {
                if self.active_buffer().lines.is_empty() {
                    self.mode = Mode::Normal;
                    return Ok(());
                }
                self.push_undo_snapshot();
                let max_row = self.active_buffer().lines.len() - 1;
                let cur_row = self.active_buffer().cursor_row.min(max_row);
                let s_row = start_row.min(max_row);
                let (low, high) = if s_row <= cur_row {
                    (s_row, cur_row)
                } else {
                    (cur_row, s_row)
                };

                let mut deleted_items = Vec::new();
                for _ in low..=high {
                    if low < self.active_buffer().lines.len() {
                        let removed = self.active_buffer_mut().lines.remove(low);
                        deleted_items.push(ClipboardItem {
                            line: removed,
                            is_cut: true,
                        });
                    }
                }
                self.clipboard = deleted_items;
                self.active_buffer_mut().cursor_row =
                    low.min(self.active_buffer().lines.len().saturating_sub(1));
                self.active_buffer_mut().clamp_cursor_normal();
                self.mode = Mode::Normal;
                self.ensure_child_preview();
            }
            KeyCode::Char('y') => {
                if !self.active_buffer().lines.is_empty() {
                    let max_row = self.active_buffer().lines.len() - 1;
                    let cur_row = self.active_buffer().cursor_row.min(max_row);
                    let s_row = start_row.min(max_row);
                    let (low, high) = if s_row <= cur_row {
                        (s_row, cur_row)
                    } else {
                        (cur_row, s_row)
                    };

                    self.clipboard = self.active_buffer().lines[low..=high]
                        .iter()
                        .map(|l| ClipboardItem {
                            line: l.clone(),
                            is_cut: false,
                        })
                        .collect();
                    self.set_status(format!("{} lines yanked", self.clipboard.len()));
                }
                self.mode = Mode::Normal;
            }
            _ => {}
        }
        Ok(())
    }

    /// Command Mode (:w, :q, :e, :!cmd, :sh, etc.).
    fn handle_command_mode(
        &mut self,
        key: KeyEvent,
        mut input: String,
        terminal: &mut Terminal,
    ) -> Result<()> {
        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Normal;
            }
            KeyCode::Backspace => {
                input.pop();
                if input.is_empty() {
                    self.mode = Mode::Normal;
                } else {
                    self.mode = Mode::Command { input };
                }
            }
            KeyCode::Char(c) => {
                input.push(c);
                self.mode = Mode::Command { input };
            }
            KeyCode::Enter => {
                self.execute_colon_command(&input, terminal)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Collect diffs from ALL modified open directories and compute combined plan.
    fn collect_all_diffs(&self) -> Result<FsPlan> {
        let mut combined_actions = Vec::new();

        for col in &self.columns {
            if col.is_dirty() {
                let plan = compute_diff(&col.current_dir, &col.baseline, &col.lines)?;
                combined_actions.extend(plan.actions);
            }
        }

        // Reconcile: If a file, archive, or directory is being Moved, Renamed, Extracted, or
        // Compressed with source removal, cancel any Delete action for that same source path.
        let moved_from: HashSet<PathBuf> = combined_actions
            .iter()
            .filter_map(|a| match a {
                FsAction::Move { from, .. } | FsAction::Rename { from, .. } => Some(from.clone()),
                FsAction::Extract {
                    archive,
                    remove_source: true,
                    ..
                } => Some(archive.clone()),
                FsAction::Compress {
                    source,
                    remove_source: true,
                    ..
                } => Some(source.clone()),
                FsAction::ArchiveMismatch {
                    from,
                    remove_source: true,
                    ..
                }
                | FsAction::ConvertArchive {
                    from,
                    remove_source: true,
                    ..
                } => Some(from.clone()),
                _ => None,
            })
            .collect();

        combined_actions.retain(|a| match a {
            FsAction::Delete { path, .. } => !moved_from.contains(path),
            _ => true,
        });

        finalize_plan_actions(combined_actions)
    }

    /// Parse and execute colon commands (:w, :q, :!cmd, :sh, etc.).
    fn execute_colon_command(&mut self, cmd: &str, terminal: &mut Terminal) -> Result<()> {
        let trimmed = cmd.trim();
        if let Some(rest) = trimmed.strip_prefix('!') {
            let shell_cmd = rest.trim();
            self.mode = Mode::Normal;
            if shell_cmd.is_empty() {
                self.run_in_terminal_shell(None, terminal)?;
            } else {
                self.run_in_terminal_shell(Some(shell_cmd), terminal)?;
            }
            return Ok(());
        }

        match trimmed {
            // :w to save changes (prompts on archive mismatch or deletions)
            "w" | "write" => {
                let plan = self.collect_all_diffs()?;
                self.commit_or_prompt_plan(plan, false, false, Some(terminal))?;
            }

            // :w! to force save all directories without deletion confirmation dialog
            "w!" => {
                let plan = self.collect_all_diffs()?;
                self.commit_or_prompt_plan(plan, true, false, Some(terminal))?;
            }

            // :q to quit
            "q" | "quit" => {
                let dirty_count = self.columns.iter().filter(|c| c.is_dirty()).count();
                if dirty_count > 0 {
                    self.set_status(format!(
                        "{} directories have unsaved edits! Use :w to save or :q! to force quit.",
                        dirty_count
                    ));
                    self.mode = Mode::Normal;
                } else {
                    self.should_quit = true;
                }
            }

            // :q! to force quit
            "q!" => {
                self.should_quit = true;
            }

            // :wq or :x
            "wq" | "x" => {
                let plan = self.collect_all_diffs()?;
                self.commit_or_prompt_plan(plan, false, true, Some(terminal))?;
            }

            // :e to reload active directory
            "e" | "edit" => {
                let show_hidden = self.config.show_hidden;
                let natural_sort = self.config.natural_sort;
                self.active_buffer_mut()
                    .reload(show_hidden, natural_sort)?;
                self.set_status("Active directory reloaded from disk");
                self.mode = Mode::Normal;
                self.ensure_child_preview();
            }

            // :sh or :shell to open interactive $SHELL in active directory
            "sh" | "shell" => {
                self.mode = Mode::Normal;
                self.run_in_terminal_shell(None, terminal)?;
            }

            // :help or :h
            "h" | "help" => {
                self.mode = Mode::HelpModal { scroll: 0 };
            }

            // :set cursorline / :set nocursorline
            "set cursorline" | "set cul" => {
                self.config.cursorline = true;
                self.set_status("cursorline enabled");
                self.mode = Mode::Normal;
            }
            "set nocursorline" | "set nocul" => {
                self.config.cursorline = false;
                self.set_status("cursorline disabled");
                self.mode = Mode::Normal;
            }

            _ => {
                self.set_status(format!("Not an editor command: {}", trimmed));
                self.mode = Mode::Normal;
            }
        }

        Ok(())
    }

    /// Search Mode (/pattern).
    fn handle_search_mode(&mut self, key: KeyEvent, mut input: String) -> Result<()> {
        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Normal;
            }
            KeyCode::Backspace => {
                input.pop();
                self.mode = Mode::Search { input };
            }
            KeyCode::Char(c) => {
                input.push(c);
                self.mode = Mode::Search { input };
            }
            KeyCode::Enter => {
                if !input.is_empty() {
                    self.search_query = Some(input.clone());
                    self.jump_to_next_match(&input);
                }
                self.mode = Mode::Normal;
            }
            _ => {}
        }
        Ok(())
    }

    /// Open-With Mode (`go`): prompt for a program name to open the selected item.
    fn handle_open_with_mode(
        &mut self,
        key: KeyEvent,
        mut input: String,
        terminal: &mut Terminal,
    ) -> Result<()> {
        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Normal;
            }
            KeyCode::Backspace => {
                input.pop();
                self.mode = Mode::OpenWith { input };
            }
            KeyCode::Char(c) => {
                input.push(c);
                self.mode = Mode::OpenWith { input };
            }
            KeyCode::Enter => {
                let program = input.trim().to_string();
                self.mode = Mode::Normal;
                if !program.is_empty() {
                    self.open_in_program(&program, terminal)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Jump to next filename matching search query in active buffer.
    fn jump_to_next_match(&mut self, query: &str) {
        let query_lower = query.to_lowercase();
        let total = self.active_buffer().lines.len();
        if total == 0 {
            return;
        }

        let start = (self.active_buffer().cursor_row + 1) % total;
        for i in 0..total {
            let idx = (start + i) % total;
            if self.active_buffer().lines[idx]
                .text
                .to_lowercase()
                .contains(&query_lower)
            {
                self.active_buffer_mut().cursor_row = idx;
                self.active_buffer_mut().clamp_cursor_normal();
                self.set_status(format!("Match: {}", self.active_buffer().lines[idx].text));
                self.ensure_child_preview();
                return;
            }
        }
        self.set_status(format!("Pattern not found: {}", query));
    }

    /// Jump to previous filename matching search query in active buffer.
    fn jump_to_prev_match(&mut self, query: &str) {
        let query_lower = query.to_lowercase();
        let total = self.active_buffer().lines.len();
        if total == 0 {
            return;
        }

        let current = self.active_buffer().cursor_row;
        for i in 1..=total {
            let idx = (current + total - (i % total)) % total;
            if self.active_buffer().lines[idx]
                .text
                .to_lowercase()
                .contains(&query_lower)
            {
                self.active_buffer_mut().cursor_row = idx;
                self.active_buffer_mut().clamp_cursor_normal();
                self.set_status(format!("Match: {}", self.active_buffer().lines[idx].text));
                self.ensure_child_preview();
                return;
            }
        }
        self.set_status(format!("Pattern not found: {}", query));
    }

    /// Route a pending `FsPlan` through archive mismatch prompts, deletion confirmation, or direct execution.
    fn commit_or_prompt_plan(
        &mut self,
        plan: FsPlan,
        force: bool,
        quit_after: bool,
        terminal: Option<&mut Terminal>,
    ) -> Result<()> {
        if plan.is_empty() {
            if quit_after {
                self.should_quit = true;
            } else {
                self.set_status("No changes to save across any directory");
                self.mode = Mode::Normal;
            }
        } else if plan.has_archive_mismatches() {
            self.pending_plan = Some(plan);
            self.quit_after_confirm = quit_after;
            self.mode = Mode::ArchiveChoiceModal {
                selected: 0,
                force,
            };
        } else if plan.has_deletions() && self.config.confirm_diff && !force {
            self.pending_plan = Some(plan);
            self.quit_after_confirm = quit_after;
            self.mode = Mode::ConfirmModal { scroll: 0 };
        } else {
            self.apply_plan_with_terminal(plan, terminal)?;
            if quit_after {
                self.should_quit = true;
            } else {
                self.mode = Mode::Normal;
            }
        }
        Ok(())
    }

    /// Archive Format Mismatch Modal event dispatching (`1` convert, `2` wrap, `r` rename, `Esc` cancel).
    fn handle_archive_choice_modal(
        &mut self,
        key: KeyEvent,
        selected: usize,
        force: bool,
        terminal: &mut Terminal,
    ) -> Result<()> {
        let choice_opt = match key.code {
            KeyCode::Char('1') => Some(ArchiveResolutionChoice::Convert),
            KeyCode::Char('2') => Some(ArchiveResolutionChoice::Wrap),
            KeyCode::Char('r') => Some(ArchiveResolutionChoice::PlainRename),
            KeyCode::Char('j') => {
                self.mode = Mode::ArchiveChoiceModal {
                    selected: (selected + 1) % 3,
                    force,
                };
                return Ok(());
            }
            KeyCode::Char('k') => {
                let prev = if selected == 0 { 2 } else { selected - 1 };
                self.mode = Mode::ArchiveChoiceModal {
                    selected: prev,
                    force,
                };
                return Ok(());
            }
            KeyCode::Enter => match selected {
                0 => Some(ArchiveResolutionChoice::Convert),
                1 => Some(ArchiveResolutionChoice::Wrap),
                _ => Some(ArchiveResolutionChoice::PlainRename),
            },
            KeyCode::Char('n') | KeyCode::Esc | KeyCode::Char('q') => {
                self.pending_plan = None;
                self.quit_after_confirm = false;
                self.set_status("Changes aborted");
                self.mode = Mode::Normal;
                return Ok(());
            }
            _ => None,
        };

        if let Some(choice) = choice_opt
            && let Some(mut plan) = self.pending_plan.take()
        {
            plan.resolve_next_archive_mismatch(choice);
            let quit_after = self.quit_after_confirm;
            self.commit_or_prompt_plan(plan, force, quit_after, Some(terminal))?;
        }

        Ok(())
    }

    /// Diff Confirmation Modal event dispatching.
    fn handle_confirm_modal(
        &mut self,
        key: KeyEvent,
        mut scroll: usize,
        terminal: &mut Terminal,
    ) -> Result<()> {
        match key.code {
            KeyCode::Char('y') | KeyCode::Enter => {
                if let Some(plan) = self.pending_plan.take() {
                    self.apply_plan_with_terminal(plan, Some(terminal))?;
                }
                if self.quit_after_confirm {
                    self.should_quit = true;
                } else {
                    self.mode = Mode::Normal;
                }
            }
            KeyCode::Char('n') | KeyCode::Esc | KeyCode::Char('q') => {
                self.pending_plan = None;
                self.quit_after_confirm = false;
                self.set_status("Changes aborted");
                self.mode = Mode::Normal;
            }
            KeyCode::Char('j') => {
                if let Some(plan) = &self.pending_plan
                    && scroll + 1 < plan.len() {
                        scroll += 1;
                        self.mode = Mode::ConfirmModal { scroll };
                    }
            }
            KeyCode::Char('k') => {
                scroll = scroll.saturating_sub(1);
                self.mode = Mode::ConfirmModal { scroll };
            }
            _ => {}
        }
        Ok(())
    }

    /// Help Modal event dispatching.
    fn handle_help_modal(&mut self, key: KeyEvent, _scroll: usize) -> Result<()> {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => {
                self.mode = Mode::Normal;
            }
            _ => {}
        }
        Ok(())
    }

    // --- Helpers ---

    /// Read the next `KeyEventKind::Press` event, ignoring resize or key release/repeat events.
    fn read_next_key_press() -> Option<KeyEvent> {
        loop {
            match event::read() {
                Ok(Event::Key(k)) if k.kind == KeyEventKind::Press => return Some(k),
                Ok(Event::Key(_)) | Ok(Event::Resize(_, _)) | Ok(Event::FocusGained) | Ok(Event::FocusLost) => continue,
                _ => return None,
            }
        }
    }

    /// Focus or load the child directory column on the right.
    fn enter_child_dir(&mut self, target_path: &Path) {
        let next_col = self.active_col + 1;
        if next_col < self.columns.len() && self.columns[next_col].current_dir == target_path {
            self.active_col += 1;
            self.ensure_child_preview();
        } else {
            match DirectoryBuffer::load(
                target_path,
                self.config.show_hidden,
                self.config.natural_sort,
            ) {
                Ok(buf) => {
                    if next_col < self.columns.len() {
                        self.columns[next_col] = buf;
                        self.columns.truncate(next_col + 1);
                    } else {
                        self.columns.push(buf);
                    }
                    self.active_col += 1;
                    self.ensure_child_preview();
                }
                Err(e) => {
                    self.set_status(format!(
                        "Error: cannot open directory '{}': {}",
                        target_path.display(),
                        e
                    ));
                }
            }
        }
    }

    /// Save current global state (all columns, focus, viewport, clipboard) onto the global undo timeline.
    fn push_undo_snapshot(&mut self) {
        self.undo_history.push(GlobalUndoEntry::BufferEdit {
            columns: self.columns.clone(),
            active_col: self.active_col,
            view_offset: self.view_offset,
            clipboard: self.clipboard.clone(),
        });
        self.redo_history.clear();
    }

    /// Global undo across all columns (uncommitted edits first, then committed filesystem changes).
    fn undo(&mut self) -> Result<bool> {
        match self.undo_history.pop() {
            Some(GlobalUndoEntry::BufferEdit {
                columns,
                active_col,
                view_offset,
                clipboard,
            }) => {
                self.redo_history.push(GlobalUndoEntry::BufferEdit {
                    columns: self.columns.clone(),
                    active_col: self.active_col,
                    view_offset: self.view_offset,
                    clipboard: self.clipboard.clone(),
                });
                self.columns = columns;
                self.active_col = active_col;
                self.view_offset = view_offset;
                self.clipboard = clipboard;
                self.adjust_viewport_for_active_col();
                self.set_status("Undid edit");
                Ok(true)
            }
            Some(GlobalUndoEntry::FsCommit { actions }) => {
                for action in actions.iter().rev() {
                    action.revert()?;
                }
                self.redo_history.push(GlobalUndoEntry::FsCommit { actions });
                self.reload_columns_after_fs_change();
                self.set_status("Undid last filesystem change");
                Ok(true)
            }
            None => {
                self.set_status("Already at oldest change");
                Ok(false)
            }
        }
    }

    /// Global redo across all columns (buffer edits and committed filesystem changes).
    fn redo(&mut self) -> Result<bool> {
        match self.redo_history.pop() {
            Some(GlobalUndoEntry::BufferEdit {
                columns,
                active_col,
                view_offset,
                clipboard,
            }) => {
                self.undo_history.push(GlobalUndoEntry::BufferEdit {
                    columns: self.columns.clone(),
                    active_col: self.active_col,
                    view_offset: self.view_offset,
                    clipboard: self.clipboard.clone(),
                });
                self.columns = columns;
                self.active_col = active_col;
                self.view_offset = view_offset;
                self.clipboard = clipboard;
                self.adjust_viewport_for_active_col();
                self.set_status("Redid edit");
                Ok(true)
            }
            Some(GlobalUndoEntry::FsCommit { actions }) => {
                for action in &actions {
                    action.reapply()?;
                }
                self.undo_history.push(GlobalUndoEntry::FsCommit { actions });
                self.reload_columns_after_fs_change();
                self.set_status("Redid filesystem change");
                Ok(true)
            }
            None => {
                self.set_status("Already at newest change");
                Ok(false)
            }
        }
    }

    /// Commit the given plan to disk and reload all columns safely.
    #[cfg_attr(not(test), allow(dead_code))]
    fn apply_plan(&mut self, plan: FsPlan) -> Result<()> {
        self.apply_plan_with_terminal(plan, None)
    }

    /// Commit the given plan to disk (with optional terminal for interactive prompts) and reload columns.
    fn apply_plan_with_terminal(
        &mut self,
        plan: FsPlan,
        terminal: Option<&mut Terminal>,
    ) -> Result<()> {
        let count = plan.len();
        let undo_batch = execute_plan_with_terminal(&plan, self.config.trash_deletes, terminal)?;
        if !undo_batch.is_empty() {
            // Materialized uncommitted buffer edits are now represented by this FsCommit
            self.undo_history
                .retain(|e| matches!(e, GlobalUndoEntry::FsCommit { .. }));
            self.undo_history
                .push(GlobalUndoEntry::FsCommit { actions: undo_batch });
            self.redo_history.clear();
        }

        self.reload_columns_after_fs_change();
        self.set_status(format!(
            "Successfully applied {} changes across directories",
            count
        ));
        Ok(())
    }

    /// Reload open directory columns after a disk transaction (`:w`, `u`, `Ctrl-r`),
    /// pruning any child columns whose directories were deleted or renamed.
    fn reload_columns_after_fs_change(&mut self) {
        let show_hidden = self.config.show_hidden;
        let natural_sort = self.config.natural_sort;

        let mut valid_len = 0;
        for col in &mut self.columns {
            if col.reload(show_hidden, natural_sort).is_ok() {
                valid_len += 1;
            } else {
                break;
            }
        }

        if valid_len == 0 && !self.columns.is_empty() {
            // Walk up to nearest existing parent if column 0 was deleted/renamed
            let mut probe = self.columns[0].current_dir.clone();
            while !probe.is_dir() {
                if let Some(p) = probe.parent() {
                    probe = p.to_path_buf();
                } else {
                    break;
                }
            }
            if let Ok(buf) = DirectoryBuffer::load(&probe, show_hidden, natural_sort) {
                self.columns = vec![buf];
            }
        } else if valid_len < self.columns.len() {
            self.columns.truncate(valid_len);
        }

        if !self.columns.is_empty() {
            self.active_col = self.active_col.min(self.columns.len() - 1);
        }
        self.adjust_viewport_for_active_col();

        // Refresh clipboard cut/copy state so already-committed or reloaded items
        // don't carry stale EntryIds or nonexistent source paths.
        for item in &mut self.clipboard {
            item.line.entry_id = None;
            if let Some(ref src) = item.line.source_path
                && src.symlink_metadata().is_err()
            {
                item.is_cut = false;
                item.line.source_path = None;
            }
            if let Some(ref src) = item.line.copy_source
                && src.symlink_metadata().is_err()
            {
                item.line.copy_source = None;
            }
        }

        self.ensure_child_preview();
    }

    /// Safely paste clipboard items after (`after == true`, 'p') or before ('P') the cursor.
    fn paste_clipboard(&mut self, after: bool) {
        if self.clipboard.is_empty() {
            return;
        }

        self.push_undo_snapshot();
        let items = self.clipboard.clone();
        let mut before_insert_idx = self
            .active_buffer()
            .cursor_row
            .min(self.active_buffer().lines.len());

        for (idx, item) in items.iter().enumerate() {
            let mut pasted_line = item.line.clone();
            let buf_len = self.active_buffer().lines.len();
            let insert_idx = if after {
                if buf_len == 0 {
                    0
                } else {
                    (self.active_buffer().cursor_row + 1).min(buf_len)
                }
            } else {
                before_insert_idx.min(buf_len)
            };

            if item.is_cut {
                let source_exists = pasted_line
                    .source_path
                    .as_ref()
                    .map(|p| p.symlink_metadata().is_ok())
                    .unwrap_or(false);

                if !source_exists {
                    // Previously cut item no longer exists at source (already trashed/moved)
                    pasted_line.entry_id = None;
                    pasted_line.source_path = None;
                } else {
                    let is_same_dir = pasted_line
                        .source_path
                        .as_ref()
                        .and_then(|p| p.parent())
                        .map(|p| p == self.active_buffer().current_dir)
                        .unwrap_or(false);

                    // Check if the current buffer already contains a line referencing this source
                    let already_in_buf = pasted_line.source_path.as_ref().is_some_and(|src| {
                        self.active_buffer()
                            .lines
                            .iter()
                            .any(|l| l.source_path.as_ref() == Some(src))
                    });

                    if already_in_buf {
                        // File was already restored/present; treat extra paste as new entry
                        pasted_line.entry_id = None;
                        pasted_line.source_path = None;
                    } else if !is_same_dir {
                        pasted_line.entry_id = None;
                    } else if let Some(id) = pasted_line.entry_id {
                        // Verify EntryId still matches the same file in baseline after reloads
                        let matches_baseline = self
                            .active_buffer()
                            .baseline
                            .get(&id)
                            .map(|(name, _)| {
                                Some(self.active_buffer().current_dir.join(name))
                                    == pasted_line.source_path
                            })
                            .unwrap_or(false);
                        if !matches_baseline {
                            pasted_line.entry_id = None;
                        }
                    }
                }
            } else {
                pasted_line.entry_id = None;
                pasted_line.copy_source = pasted_line
                    .source_path
                    .take()
                    .or(pasted_line.copy_source);
            }

            self.active_buffer_mut().lines.insert(insert_idx, pasted_line);
            if after {
                self.active_buffer_mut().cursor_row = insert_idx;
            } else {
                before_insert_idx = insert_idx + 1;
            }

            // Consume cut flag so pasting a second time doesn't issue duplicate moves;
            // yanked (`yy`) items retain their `source_path` for repeated pastes.
            if let Some(orig) = self.clipboard.get_mut(idx)
                && orig.is_cut
            {
                orig.is_cut = false;
                orig.line.entry_id = None;
                orig.line.source_path = None;
            }
        }

        self.active_buffer_mut().clamp_cursor_normal();
        self.ensure_child_preview();
    }

    /// Resolve the currently selected entry to its real filesystem path.
    /// Symbolic links are resolved to their original target; broken or missing
    /// targets record an error status and return `None`.
    fn resolve_selected_target(&mut self) -> Option<PathBuf> {
        let (raw_path, clean_name) = self.columns.get(self.active_col).and_then(|c| {
            c.current_line()
                .map(|l| (c.current_dir.join(l.clean_name()), l.clean_name().to_string()))
        })?;

        if clean_name.is_empty() {
            return None;
        }

        match std::fs::symlink_metadata(&raw_path) {
            Ok(sym_meta) if sym_meta.file_type().is_symlink() => {
                match std::fs::canonicalize(&raw_path) {
                    Ok(resolved) => Some(resolved),
                    Err(e) => {
                        let detail = match std::fs::read_link(&raw_path) {
                            Ok(target) => format!(
                                "Error: cannot open link '{}' -> '{}': {}",
                                clean_name,
                                target.display(),
                                e
                            ),
                            Err(_) => format!("Error: cannot open link '{}': {}", clean_name, e),
                        };
                        self.set_status(detail);
                        None
                    }
                }
            }
            Ok(_) => Some(raw_path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.set_status(format!(
                    "Error: cannot open '{}' (does not exist on disk)",
                    clean_name
                ));
                None
            }
            Err(e) => {
                self.set_status(format!("Error: cannot open '{}': {}", clean_name, e));
                None
            }
        }
    }

    /// Suspend the TUI and run either an interactive `$SHELL` (`shell_cmd == None`) or
    /// `$SHELL -c <cmd>` (`shell_cmd == Some(cmd)`) inside the active directory, then reload clean panes.
    fn run_in_terminal_shell(
        &mut self,
        shell_cmd: Option<&str>,
        terminal: &mut Terminal,
    ) -> Result<()> {
        let shell = std::env::var("SHELL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "sh".to_string());
        let cwd = self.active_buffer().current_dir.clone();
        let was_active = terminal.is_active();

        terminal.suspend()?;

        let current_level: usize = std::env::var("EULER_LEVEL")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0);
        let next_level = current_level + 1;

        let mut cmd = Command::new(&shell);
        cmd.current_dir(&cwd)
            .env("EULER_LEVEL", next_level.to_string());
        if let Some(script) = shell_cmd {
            cmd.arg("-c").arg(script);
        }
        cmd.stdin(std::process::Stdio::inherit())
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit());

        let status = cmd.status();

        if shell_cmd.is_some() && was_active {
            use std::io::Write;
            match &status {
                Ok(s) if !s.success() => eprintln!("\n[Command exited with {}]", s),
                Err(e) => eprintln!("\n[Failed to run '{}': {}]", shell, e),
                _ => println!(),
            }
            print!("Press Enter to return to Euler...");
            let _ = std::io::stdout().flush();
            let _ = std::io::stdin().read_line(&mut String::new());
        }

        if was_active {
            terminal.resume()?;
        }

        match status {
            Ok(s) if !s.success() && shell_cmd.is_some() => {
                self.set_status(format!("Error: shell command exited with {}", s));
            }
            Err(e) => {
                self.set_status(format!("Error: failed to run shell '{}': {}", shell, e));
            }
            _ => {
                if let Some(c) = shell_cmd {
                    self.set_status(format!("Ran: {}", c));
                }
            }
        }

        // Reload clean columns so changes made in the shell show up immediately
        let show_hidden = self.config.show_hidden;
        let natural_sort = self.config.natural_sort;
        for col in &mut self.columns {
            if !col.is_dirty() {
                let _ = col.reload(show_hidden, natural_sort);
            }
        }
        self.ensure_child_preview();
        Ok(())
    }

    /// Open a file in the user's terminal $EDITOR, falling back to `xdg-open` if none is configured.
    fn open_in_editor(&mut self, path: &Path, terminal: &mut Terminal) -> Result<()> {
        let parts: Vec<String> = self
            .config
            .default_editor
            .split_whitespace()
            .map(String::from)
            .collect();

        let Some((bin, args)) = parts.split_first() else {
            self.open_path_with_system_opener(path);
            return Ok(());
        };

        if !self.launch_terminal_program(bin, args, path, terminal, true)? {
            self.open_path_with_system_opener(path);
        }
        Ok(())
    }

    /// Open item with system opener (e.g. xdg-open for Enter / 'gx'), reporting errors on failure.
    fn open_with_system_opener(&mut self) -> Result<()> {
        if let Some(target) = self.resolve_selected_target() {
            self.open_path_with_system_opener(&target);
        }
        Ok(())
    }

    /// Open an already-resolved filesystem path with the configured system opener.
    fn open_path_with_system_opener(&mut self, target: &Path) {
        let opener_cmd = self.config.opener.clone();
        self.launch_detached_from_cmd(&opener_cmd, "xdg-open", target);
    }

    /// Open the selected item using a user-specified program command (`go`).
    fn open_in_program(&mut self, program_cmd: &str, terminal: &mut Terminal) -> Result<()> {
        let Some(target) = self.resolve_selected_target() else {
            return Ok(());
        };

        let parts: Vec<String> = program_cmd.split_whitespace().map(String::from).collect();
        let Some((bin, args)) = parts.split_first() else {
            return Ok(());
        };

        if self.is_terminal_program(bin) {
            self.launch_terminal_program(bin, args, &target, terminal, false)?;
        } else {
            self.spawn_detached_program(bin, args, &target);
        }
        Ok(())
    }

    /// Heuristic to detect interactive terminal programs that require suspending the TUI.
    fn is_terminal_program(&self, bin: &str) -> bool {
        let bin_name = Path::new(bin)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(bin);

        let configured_editor = self
            .config
            .default_editor
            .split_whitespace()
            .next()
            .and_then(|s| Path::new(s).file_name().and_then(|n| n.to_str()))
            .unwrap_or("");

        (!configured_editor.is_empty() && bin_name == configured_editor)
            || matches!(
                bin_name,
                "vi" | "vim"
                    | "nvim"
                    | "nano"
                    | "micro"
                    | "hx"
                    | "helix"
                    | "kak"
                    | "pico"
                    | "joe"
                    | "ed"
                    | "less"
                    | "more"
                    | "view"
                    | "man"
            )
    }

    /// Suspend TUI, run an interactive terminal program with inherited stdio, and resume cleanly.
    /// Returns `Ok(false)` when `fallback_on_not_found` is true and the binary was not found.
    fn launch_terminal_program(
        &mut self,
        bin: &str,
        args: &[String],
        path: &Path,
        terminal: &mut Terminal,
        fallback_on_not_found: bool,
    ) -> Result<bool> {
        terminal.suspend()?;

        let mut cmd = Command::new(bin);
        cmd.args(args);
        cmd.arg(path);
        cmd.stdin(std::process::Stdio::inherit());
        cmd.stdout(std::process::Stdio::inherit());
        cmd.stderr(std::process::Stdio::inherit());

        let status = cmd.status();

        terminal.resume()?;

        match status {
            Ok(s) if !s.success() => {
                self.set_status(format!("Error: '{}' exited with {}", bin, s));
            }
            Err(e) if fallback_on_not_found && e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(false);
            }
            Err(e) => {
                self.set_status(format!("Error: failed to run '{}': {}", bin, e));
            }
            _ => {
                let show_hidden = self.config.show_hidden;
                let natural_sort = self.config.natural_sort;
                if !self.active_buffer().is_dirty() {
                    let _ = self
                        .active_buffer_mut()
                        .reload(show_hidden, natural_sort);
                }
            }
        }

        Ok(true)
    }

    /// Parse a command string and launch the target item detached in background.
    fn launch_detached_from_cmd(&mut self, cmd_str: &str, default_bin: &str, target: &Path) {
        let parts: Vec<String> = cmd_str.split_whitespace().map(String::from).collect();
        let (bin, args) = match parts.split_first() {
            Some((b, a)) => (b.as_str(), a),
            None => (default_bin, &[][..]),
        };

        self.spawn_detached_program(bin, args, target);
    }

    /// Spawn a program detached in background and report stderr/non-zero failures asynchronously.
    fn spawn_detached_program(&mut self, bin: &str, args: &[String], target: &Path) {
        let res = Command::new(bin)
            .args(args)
            .arg(target)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn();

        match res {
            Ok(child) => {
                self.set_status(format!("Opening with {}...", bin));
                let tx = self.opener_tx.clone();
                let bin_name = bin.to_string();
                std::thread::spawn(move || match child.wait_with_output() {
                    Ok(output) if !output.status.success() => {
                        let stderr = String::from_utf8_lossy(&output.stderr);
                        let detail = stderr.lines().next().unwrap_or("").trim();
                        let msg = if detail.is_empty() {
                            format!("Error: {} exited with {}", bin_name, output.status)
                        } else {
                            format!("Error: {} failed: {}", bin_name, detail)
                        };
                        let _ = tx.send(msg);
                    }
                    Err(e) => {
                        let _ = tx.send(format!("Error: failed waiting on {}: {}", bin_name, e));
                    }
                    _ => {}
                });
            }
            Err(e) => {
                self.set_status(format!("Error: failed to run '{}': {}", bin, e));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn test_keep_columns_open_when_cursor_on_file() {
        let temp_dir = std::env::temp_dir().join(format!("euler_col_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(temp_dir.join("subfolder")).unwrap();
        fs::create_dir_all(temp_dir.join("subfolder2")).unwrap();
        fs::write(temp_dir.join("a_file.txt"), "hello").unwrap();
        fs::write(temp_dir.join("subfolder/inner.txt"), "inner").unwrap();
        fs::write(temp_dir.join("subfolder2/other.txt"), "other").unwrap();

        let config = Config::default();
        let mut app = App::new(&temp_dir, config).unwrap();

        // Position cursor on 'subfolder'
        let subfolder_pos = app.columns[0]
            .lines
            .iter()
            .position(|l| l.clean_name() == "subfolder")
            .unwrap();
        app.columns[0].cursor_row = subfolder_pos;
        app.ensure_child_preview();

        // subfolder column should now be open (2 columns total)
        assert_eq!(app.columns.len(), 2);
        assert_eq!(
            app.columns[1].current_dir,
            temp_dir.join("subfolder")
        );

        // Move cursor onto a regular file ('a_file.txt')
        let file_pos = app.columns[0]
            .lines
            .iter()
            .position(|l| l.clean_name() == "a_file.txt")
            .unwrap();
        app.columns[0].cursor_row = file_pos;
        app.ensure_child_preview();

        // REQUIREMENT: Open column MUST NOT close when cursor moves to a file!
        assert_eq!(
            app.columns.len(),
            2,
            "Open column must remain viewable when cursor moves to a file"
        );
        assert_eq!(
            app.columns[1].current_dir,
            temp_dir.join("subfolder")
        );

        // Move cursor to another folder ('subfolder2')
        let subfolder2_pos = app.columns[0]
            .lines
            .iter()
            .position(|l| l.clean_name() == "subfolder2")
            .unwrap();
        app.columns[0].cursor_row = subfolder2_pos;
        app.ensure_child_preview();

        // REQUIREMENT: When cursor moves to a new folder, update the view!
        assert_eq!(app.columns.len(), 2);
        assert_eq!(
            app.columns[1].current_dir,
            temp_dir.join("subfolder2")
        );

        // Clean up
        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_move_file_operation_via_dd_and_paste() {
        let temp_dir = std::env::temp_dir().join(format!("euler_move_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);

        let dir_a = temp_dir.join("folder_a");
        let dir_b = temp_dir.join("folder_b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();

        let file_path = dir_a.join("document.txt");
        fs::write(&file_path, "important data not to be lost").unwrap();

        let config = Config::default();
        let buf_a = DirectoryBuffer::load(&dir_a, config.show_hidden, config.natural_sort).unwrap();
        let buf_b = DirectoryBuffer::load(&dir_b, config.show_hidden, config.natural_sort).unwrap();

        let (opener_tx, opener_rx) = mpsc::channel();
        let mut app = App {
            columns: vec![buf_a, buf_b],
            active_col: 0,
            view_offset: 0,
            config,
            mode: Mode::Normal,
            pending_plan: None,
            undo_history: Vec::new(),
            redo_history: Vec::new(),
            clipboard: Vec::new(),
            search_query: None,
            status_msg: None,
            opener_tx,
            opener_rx,
            should_quit: false,
            quit_after_confirm: false,
        };

        // 1. In folder_a: delete with 'dd' (cut)
        let deleted = app.active_buffer_mut().delete_line().expect("Should delete document.txt");
        assert_eq!(deleted.clean_name(), "document.txt");
        assert_eq!(deleted.source_path, Some(file_path.clone()));

        app.clipboard = vec![ClipboardItem {
            line: deleted,
            is_cut: true,
        }];

        // 2. Navigate to folder_b (col 1) and paste with 'p'
        app.active_col = 1;
        let items = app.clipboard.clone();
        for item in &items {
            let mut pasted_line = item.line.clone();
            // Moved to a different directory: clear local entry_id
            pasted_line.entry_id = None;
            app.active_buffer_mut().lines.push(pasted_line);
        }

        // 3. Compute diff across all columns
        let plan = app.collect_all_diffs().unwrap();

        // CRITICAL: Must be a MOVE action, NOT Delete + Create!
        assert_eq!(plan.actions.len(), 1, "Plan should contain exactly 1 action (Move)");
        assert_eq!(
            plan.actions[0],
            FsAction::Move {
                from: dir_a.join("document.txt"),
                to: dir_b.join("document.txt"),
            }
        );
        assert!(!plan.has_deletions(), "Move plan must NOT have deletions");

        // 4. Apply the plan to disk
        app.apply_plan(plan).unwrap();

        // 5. Verify filesystem: file moved and content preserved!
        assert!(!dir_a.join("document.txt").exists(), "Source file should be moved away");
        assert!(dir_b.join("document.txt").exists(), "Destination file must exist");
        let content = fs::read_to_string(dir_b.join("document.txt")).unwrap();
        assert_eq!(content, "important data not to be lost");

        // 6. Test Undo: 'u' rolls back the move
        assert!(app.undo().unwrap());
        assert!(dir_a.join("document.txt").exists(), "File should be restored to folder_a");
        assert!(!dir_b.join("document.txt").exists(), "File should no longer be in folder_b");

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_same_directory_dd_and_paste_is_not_delete() {
        let temp_dir = std::env::temp_dir().join(format!("euler_same_dir_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();

        let file_path = temp_dir.join("file.txt");
        fs::write(&file_path, "same directory content").unwrap();

        let config = Config::default();
        let mut app = App::new(&temp_dir, config).unwrap();

        // 1. Delete line with 'dd'
        let deleted = app.active_buffer_mut().delete_line().unwrap();
        app.clipboard = vec![ClipboardItem {
            line: deleted,
            is_cut: true,
        }];

        // 2. Paste back in the SAME directory with 'p'
        let item = &app.clipboard[0];
        let pasted_line = item.line.clone();
        app.active_buffer_mut().lines.push(pasted_line);

        // 3. Compute diff: since source_path == target_path and entry_id is retained,
        // no filesystem action should be generated!
        let plan = app.collect_all_diffs().unwrap();
        assert!(
            plan.is_empty(),
            "Cutting and pasting in the same directory without rename should produce 0 changes"
        );

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_search_navigation_next_and_prev() {
        let temp_dir = std::env::temp_dir().join(format!("euler_search_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();

        fs::write(temp_dir.join("alpha.txt"), "").unwrap();
        fs::write(temp_dir.join("beta.txt"), "").unwrap();
        fs::write(temp_dir.join("gamma.txt"), "").unwrap();
        fs::write(temp_dir.join("alphabet.txt"), "").unwrap();

        let config = Config::default();
        let mut app = App::new(&temp_dir, config).unwrap();
        // At start, cursor is at row 0 ("alpha.txt")
        assert_eq!(app.active_buffer().cursor_row, 0);

        // Next match 'n': advances to next match at row 1 ("alphabet.txt")
        app.jump_to_next_match("alpha");
        assert_eq!(app.active_buffer().cursor_row, 1);

        // Next match 'n' again: wraps around to row 0 ("alpha.txt")
        app.jump_to_next_match("alpha");
        assert_eq!(app.active_buffer().cursor_row, 0);

        // Previous match 'N': moves backward to row 1 ("alphabet.txt")
        app.jump_to_prev_match("alpha");
        assert_eq!(app.active_buffer().cursor_row, 1);

        // Previous match 'N' again: moves backward to row 0 ("alpha.txt")
        app.jump_to_prev_match("alpha");
        assert_eq!(app.active_buffer().cursor_row, 0);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_undo_delete_then_rename_and_paste_safety() {
        let temp_dir = std::env::temp_dir().join(format!("euler_undo_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(temp_dir.join("folder1")).unwrap();
        fs::write(temp_dir.join("a_file.txt"), "hello").unwrap();

        let config = Config {
            trash_deletes: false,
            ..Default::default()
        };
        let mut app = App::new(&temp_dir, config).unwrap();

        // 1. Delete 'a_file.txt' in buffer (dd)
        app.push_undo_snapshot();
        let deleted = app.active_buffer_mut().delete_line().unwrap();
        assert_eq!(deleted.clean_name(), "a_file.txt");
        app.clipboard = vec![ClipboardItem {
            line: deleted,
            is_cut: true,
        }];
        app.ensure_child_preview();

        // 'folder1' preview should now be open as column 1
        assert_eq!(app.columns.len(), 2);

        // 2. Rename 'folder1' to 'folder2' in buffer
        app.push_undo_snapshot();
        app.active_buffer_mut().lines[0].text = "folder2".to_string();

        // 3. Pressing undo ('u') first undoes ONLY the rename, NOT the delete!
        assert!(app.undo().unwrap());
        assert_eq!(app.active_buffer().lines.len(), 1);
        assert_eq!(app.active_buffer().lines[0].clean_name(), "folder1");

        // 4. Pressing undo ('u') a second time undoes the delete!
        assert!(app.undo().unwrap());
        assert_eq!(app.active_buffer().lines.len(), 2);

        // 5. Redo rename? Actually 1st redo redoes delete, then redo rename or delete remaining line:
        assert!(app.redo().unwrap()); // Redoes dd
        app.push_undo_snapshot();
        let _ = app.active_buffer_mut().delete_line();
        assert!(app.active_buffer().lines.is_empty());

        // Pasting into an empty buffer with 'p' or 'P' must never panic
        app.paste_clipboard(true);
        assert_eq!(app.active_buffer().lines.len(), 1);
        assert_eq!(app.active_buffer().lines[0].clean_name(), "a_file.txt");

        // 6. Test renaming an open child column folder + apply_plan reloads safely
        app.reload_columns_after_fs_change();
        app.active_buffer_mut().cursor_row = 1; // folder1
        app.ensure_child_preview();
        assert_eq!(app.columns.len(), 2);
        app.active_buffer_mut().lines[1].text = "folder_renamed".to_string();
        let plan = app.collect_all_diffs().unwrap();
        app.apply_plan(plan).unwrap();
        assert!(temp_dir.join("folder_renamed").exists());

        // Undo filesystem rename cleanly restores folder1 and updates columns
        assert!(app.undo().unwrap());
        assert!(temp_dir.join("folder1").exists());

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_four_column_sliding_and_ctrl_hl() {
        let temp_dir = std::env::temp_dir().join(format!("euler_slide_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        // Create 5 nested folders: temp_dir / d1 / d2 / d3 / d4 / d5
        let deepest = temp_dir.join("d1/d2/d3/d4/d5");
        fs::create_dir_all(&deepest).unwrap();

        let config = Config::default();
        let mut app = App::new(&temp_dir, config).unwrap();

        // Initially: [temp_dir, d1], active_col = 0, view_offset = 0
        assert_eq!(app.columns.len(), 2);
        assert_eq!(app.active_col, 0);
        assert_eq!(app.view_offset, 0);

        // Move into d1 (opens d2 -> 3 cols)
        app.active_col = 1;
        app.ensure_child_preview();
        assert_eq!(app.columns.len(), 3);
        assert_eq!(app.view_offset, 0);
        assert_eq!(app.active_col - app.view_offset, 1); // Column 2 (0-idx 1)

        // Move into d2 (opens d3 -> 4 cols)
        app.active_col = 2;
        app.ensure_child_preview();
        assert_eq!(app.columns.len(), 4);
        assert_eq!(app.view_offset, 0);
        assert_eq!(app.active_col - app.view_offset, 2); // Column 3 (0-idx 2)

        // Move into d3 (opens d4 -> 5 cols; 1st folder hides, cursor stays in Column 3!)
        app.active_col = 3;
        app.ensure_child_preview();
        assert_eq!(app.columns.len(), 5);
        assert_eq!(app.view_offset, 1); // temp_dir hidden, [d1, d2, d3, d4] visible
        assert_eq!(app.active_col - app.view_offset, 2); // Still Column 3!

        // Move back left with 'h' -> active_col = 2 (Slot 2), view_offset stays 1
        app.active_col = 2;
        app.adjust_viewport_for_active_col();
        assert_eq!(app.view_offset, 1);
        assert_eq!(app.active_col - app.view_offset, 1); // Column 2!

        // Move back left again with 'h' -> active_col = 1, view_offset shifts to 0
        app.active_col = 1;
        app.adjust_viewport_for_active_col();
        assert_eq!(app.view_offset, 0);
        assert_eq!(app.active_col - app.view_offset, 1); // Still Column 2!

        // Test Ctrl-h / Ctrl-l: moves active_col within visible columns WITHOUT changing view_offset or layout
        app.active_col = 3;
        app.ensure_child_preview();
        assert_eq!(app.view_offset, 1); // [d1(1), d2(2), d3(3), d4(4)] visible
        // Ctrl-h twice -> moves to d1 (index 1) without shifting view_offset!
        if app.active_col > app.view_offset {
            app.active_col -= 1;
        }
        if app.active_col > app.view_offset {
            app.active_col -= 1;
        }
        assert_eq!(app.active_col, 1);
        assert_eq!(app.view_offset, 1);
        assert_eq!(app.columns.len(), 5);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_opener_reports_error_on_failure() {
        let temp_dir = std::env::temp_dir().join(format!("euler_opener_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();
        fs::write(temp_dir.join("test.txt"), "hello").unwrap();

        // 1. Test missing opener binary reports immediate Error
        let config = Config {
            opener: "nonexistent_opener_bin_xyz".to_string(),
            ..Default::default()
        };
        let mut app = App::new(&temp_dir, config).unwrap();
        app.open_with_system_opener().unwrap();
        let msg = app.status_msg.as_ref().map(|(m, _)| m.as_str()).unwrap_or("");
        assert!(msg.starts_with("Error:"), "Expected Error status, got: {}", msg);

        // 2. Test opener exiting non-zero reports Error via background channel
        let config2 = Config {
            opener: "false".to_string(),
            ..Default::default()
        };
        let mut app2 = App::new(&temp_dir, config2).unwrap();
        app2.open_with_system_opener().unwrap();
        let err = app2
            .opener_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("Expected error notification from failing opener");
        assert!(err.starts_with("Error:"), "Expected Error message, got: {}", err);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_global_undo_redo_across_columns() {
        let temp_dir = std::env::temp_dir().join(format!("euler_global_undo_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(temp_dir.join("sub")).unwrap();
        fs::write(temp_dir.join("note.txt"), "important notes").unwrap();

        let config = Config::default();
        let mut app = App::new(&temp_dir, config).unwrap();
        // Col 0: [note.txt, sub], Col 1: sub (empty)
        let sub_pos = app.columns[0]
            .lines
            .iter()
            .position(|l| l.clean_name() == "sub")
            .unwrap();
        app.columns[0].cursor_row = sub_pos;
        app.ensure_child_preview();
        assert_eq!(app.columns.len(), 2);

        // Step 1: Cut 'note.txt' in Col 0
        let note_pos = app.columns[0]
            .lines
            .iter()
            .position(|l| l.clean_name() == "note.txt")
            .unwrap();
        app.columns[0].cursor_row = note_pos;
        app.push_undo_snapshot();
        let deleted = app.active_buffer_mut().delete_line().unwrap();
        app.clipboard = vec![ClipboardItem {
            line: deleted,
            is_cut: true,
        }];

        // Step 2: Switch to Col 1 (sub) and paste 'note.txt'
        app.active_col = 1;
        app.paste_clipboard(true);
        assert_eq!(app.columns[0].lines.len(), 1);
        assert_eq!(app.columns[1].lines.len(), 1);
        assert_eq!(app.columns[1].lines[0].clean_name(), "note.txt");

        // Step 3: Rename in Col 1 to 'moved_note.txt'
        app.push_undo_snapshot();
        app.active_buffer_mut().lines[0].text = "moved_note.txt".to_string();

        // Still standing in Col 1: press 'u' 3 times — must undo everything across ALL columns chronologically!
        assert!(app.undo().unwrap()); // Undoes rename in Col 1
        assert_eq!(app.columns[1].lines[0].clean_name(), "note.txt");

        assert!(app.undo().unwrap()); // Undoes paste in Col 1 (and restores clipboard cut item!)
        assert!(app.columns[1].lines.is_empty());
        assert_eq!(app.clipboard.len(), 1);
        assert!(app.clipboard[0].is_cut);

        assert!(app.undo().unwrap()); // Undoes dd in Col 0 (jumps focus back to Col 0 and restores note.txt!)
        assert_eq!(app.active_col, 0);
        assert_eq!(app.columns[0].lines.len(), 2);

        // Press Ctrl-r 3 times: global redo replays all steps across columns!
        assert!(app.redo().unwrap()); // Redoes dd in Col 0
        assert_eq!(app.columns[0].lines.len(), 1);
        assert!(app.redo().unwrap()); // Redoes paste in Col 1
        assert_eq!(app.active_col, 1);
        assert_eq!(app.columns[1].lines[0].clean_name(), "note.txt");
        assert!(app.redo().unwrap()); // Redoes rename in Col 1
        assert_eq!(app.columns[1].lines[0].clean_name(), "moved_note.txt");

        // Commit ':w', then test global undo & redo on disk!
        let plan = app.collect_all_diffs().unwrap();
        app.apply_plan(plan).unwrap();
        assert!(!temp_dir.join("note.txt").exists());
        assert!(temp_dir.join("sub/moved_note.txt").exists());

        assert!(app.undo().unwrap());
        assert!(temp_dir.join("note.txt").exists());
        assert!(!temp_dir.join("sub/moved_note.txt").exists());

        assert!(app.redo().unwrap());
        assert!(!temp_dir.join("note.txt").exists());
        assert!(temp_dir.join("sub/moved_note.txt").exists());

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_open_with_user_specified_program() {
        let temp_dir = std::env::temp_dir().join(format!("euler_go_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();
        fs::write(temp_dir.join("sample.txt"), "hello").unwrap();

        let config = Config::default();
        let mut app = App::new(&temp_dir, config).unwrap();

        // Terminal program detection
        assert!(app.is_terminal_program("vim"));
        assert!(app.is_terminal_program("/usr/bin/nvim"));
        assert!(app.is_terminal_program("less"));
        assert!(!app.is_terminal_program("gimp"));
        assert!(!app.is_terminal_program("vlc"));

        // Mode::OpenWith name check
        assert_eq!(
            Mode::OpenWith {
                input: "gimp".to_string()
            }
            .name(),
            "OPEN WITH"
        );

        // Missing program binary reports Error immediately
        let mut term_dummy_cmd_missing = "nonexistent_app_go_xyz".to_string();
        app.spawn_detached_program(
            &term_dummy_cmd_missing,
            &[],
            &temp_dir.join("sample.txt"),
        );
        let msg = app.status_msg.as_ref().map(|(m, _)| m.as_str()).unwrap_or("");
        assert!(msg.starts_with("Error:"), "Expected Error status, got: {}", msg);

        // Non-zero exit from user-specified GUI program reports asynchronously via opener_rx
        term_dummy_cmd_missing = "false".to_string();
        app.spawn_detached_program(&term_dummy_cmd_missing, &[], &temp_dir.join("sample.txt"));
        let err = app
            .opener_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("Expected error message from failing program");
        assert!(err.starts_with("Error:"), "Expected Error message, got: {}", err);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[cfg(unix)]
    #[test]
    fn test_symlink_resolves_to_original_and_reports_broken_link_error() {
        use std::os::unix::fs::symlink;

        let temp_dir = std::env::temp_dir().join(format!("euler_symlink_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(temp_dir.join("target_dir")).unwrap();
        let original_file = temp_dir.join("original.md");
        fs::write(&original_file, "hello world").unwrap();
        fs::write(temp_dir.join("target_dir/inside.txt"), "inside").unwrap();

        // Relative file symlink, chained symlink, directory symlink, and broken symlink
        symlink("./original.md", temp_dir.join("rel_link.md")).unwrap();
        symlink("rel_link.md", temp_dir.join("chained_link.md")).unwrap();
        symlink("target_dir", temp_dir.join("dir_link")).unwrap();
        symlink("missing_target.md", temp_dir.join("broken_link.md")).unwrap();

        let config = Config {
            trash_deletes: false,
            ..Default::default()
        };
        let mut app = App::new(&temp_dir, config).unwrap();

        let canonical_original = original_file.canonicalize().unwrap();
        let canonical_dir = temp_dir.join("target_dir").canonicalize().unwrap();

        // 1. Relative symlink resolves to original file
        let rel_pos = app.columns[0]
            .lines
            .iter()
            .position(|l| l.clean_name() == "rel_link.md")
            .unwrap();
        app.columns[0].cursor_row = rel_pos;
        assert_eq!(app.resolve_selected_target(), Some(canonical_original.clone()));

        // 2. Chained symlink resolves to original file
        let chain_pos = app.columns[0]
            .lines
            .iter()
            .position(|l| l.clean_name() == "chained_link.md")
            .unwrap();
        app.columns[0].cursor_row = chain_pos;
        assert_eq!(app.resolve_selected_target(), Some(canonical_original));

        // 3. Symlink to directory previews target directory and enters it cleanly
        let dir_pos = app.columns[0]
            .lines
            .iter()
            .position(|l| l.clean_name() == "dir_link")
            .unwrap();
        app.columns[0].cursor_row = dir_pos;
        app.ensure_child_preview();
        assert_eq!(app.columns.len(), 2);
        assert_eq!(app.columns[1].current_dir, canonical_dir);
        let resolved_dir = app.resolve_selected_target().unwrap();
        assert!(resolved_dir.is_dir());
        app.enter_child_dir(&resolved_dir);
        assert_eq!(app.active_col, 1);
        assert_eq!(app.active_buffer().current_dir, canonical_dir);
        app.active_col = 0;

        // 4. Broken symlink fails resolution and reports a clear error status
        let broken_pos = app.columns[0]
            .lines
            .iter()
            .position(|l| l.clean_name() == "broken_link.md")
            .unwrap();
        app.columns[0].cursor_row = broken_pos;
        assert_eq!(app.resolve_selected_target(), None);
        let msg = app.status_msg.as_ref().map(|(m, _)| m.as_str()).unwrap_or("");
        assert!(
            msg.starts_with("Error: cannot open link 'broken_link.md' -> 'missing_target.md'"),
            "Expected broken link error message, got: {}",
            msg
        );

        // 5. Deleting a broken symlink via diff + apply_plan succeeds cleanly
        let _ = app.active_buffer_mut().delete_line();
        let plan = app.collect_all_diffs().unwrap();
        app.apply_plan(plan).unwrap();
        assert!(fs::symlink_metadata(temp_dir.join("broken_link.md")).is_err());

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_paste_before_preserves_order_and_blank_line_not_dirty() {
        let temp_dir = std::env::temp_dir().join(format!("euler_paste_order_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();
        fs::write(temp_dir.join("a.txt"), "a").unwrap();
        fs::write(temp_dir.join("b.txt"), "b").unwrap();
        fs::write(temp_dir.join("c.txt"), "c").unwrap();

        let config = Config::default();
        let mut app = App::new(&temp_dir, config).unwrap();

        // Blank line alone must not make buffer dirty (consistent with compute_diff)
        assert!(!app.active_buffer().is_dirty());
        app.active_buffer_mut().insert_line_below();
        assert!(!app.active_buffer().is_dirty());
        let _ = app.active_buffer_mut().delete_line();

        // Yank [a.txt, b.txt] and paste above c.txt with 'P' (after = false)
        app.clipboard = vec![
            ClipboardItem {
                line: app.active_buffer().lines[0].clone(),
                is_cut: false,
            },
            ClipboardItem {
                line: app.active_buffer().lines[1].clone(),
                is_cut: false,
            },
        ];
        app.active_buffer_mut().cursor_row = 2; // c.txt
        app.paste_clipboard(false);

        let names: Vec<&str> = app
            .active_buffer()
            .lines
            .iter()
            .map(|l| l.clean_name())
            .collect();
        assert_eq!(names, vec!["a.txt", "b.txt", "a.txt", "b.txt", "c.txt"]);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_move_child_out_and_delete_parent_dir_in_same_commit() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_move_del_parent_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        let dir_a = temp_dir.join("dir_a");
        let dir_b = temp_dir.join("dir_b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        fs::write(dir_a.join("keep_me.txt"), "precious").unwrap();

        let config = Config {
            trash_deletes: false,
            ..Default::default()
        };
        let mut app = App::new(&temp_dir, config).unwrap();

        // Open dir_a in col 1 (dir_a is row 0 in col 0)
        app.columns[0].cursor_row = 0;
        app.ensure_child_preview();
        assert_eq!(app.columns.len(), 2);

        // Cut keep_me.txt from col 1 (dir_a)
        app.active_col = 1;
        let cut = app.active_buffer_mut().delete_line().unwrap();
        app.clipboard = vec![ClipboardItem {
            line: cut,
            is_cut: true,
        }];

        // Delete dir_a from col 0 AND paste keep_me.txt into col 0 (temp_dir)
        app.active_col = 0;
        let _ = app.active_buffer_mut().delete_line(); // deletes dir_a
        app.paste_clipboard(true);

        let plan = app.collect_all_diffs().unwrap();
        app.apply_plan(plan).unwrap();

        assert!(!dir_a.exists(), "dir_a should be deleted");
        assert_eq!(
            fs::read_to_string(temp_dir.join("keep_me.txt")).unwrap(),
            "precious"
        );

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_colon_bang_runs_shell_command_in_active_dir_and_reloads() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_shell_cmd_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();

        let config = Config::default();
        let mut app = App::new(&temp_dir, config).unwrap();
        let mut term = Terminal::headless();

        // Successful shell command creates a file in active dir, sets EULER_LEVEL, and reloads buffer
        app.execute_colon_command("!touch created_by_shell.txt; echo $EULER_LEVEL > level.txt", &mut term)
            .unwrap();
        assert!(temp_dir.join("created_by_shell.txt").exists());
        assert_eq!(
            fs::read_to_string(temp_dir.join("level.txt")).unwrap().trim(),
            "1"
        );
        assert!(app
            .active_buffer()
            .lines
            .iter()
            .any(|l| l.clean_name() == "created_by_shell.txt"));

        // Failing shell command sets an Error status
        app.execute_colon_command("!false", &mut term).unwrap();
        let msg = app.status_msg.as_ref().map(|(m, _)| m.as_str()).unwrap_or("");
        assert!(msg.starts_with("Error:"), "Expected Error status, got: {}", msg);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_copy_yank_paste_copies_file_and_dir_contents() {
        let temp_dir = std::env::temp_dir().join(format!("euler_copy_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        let src_dir = temp_dir.join("src_dir");
        let dst_dir = temp_dir.join("dst_dir");
        fs::create_dir_all(src_dir.join("nested")).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();
        fs::write(src_dir.join("nested/hello.txt"), "copied content").unwrap();

        let config = Config::default();
        let mut app = App::new(&temp_dir, config).unwrap();

        // Yank 'src_dir' (col 0)
        let src_pos = app.columns[0]
            .lines
            .iter()
            .position(|l| l.clean_name() == "src_dir")
            .unwrap();
        app.clipboard = vec![ClipboardItem {
            line: app.columns[0].lines[src_pos].clone(),
            is_cut: false,
        }];

        // Open dst_dir and paste
        let dst_pos = app.columns[0]
            .lines
            .iter()
            .position(|l| l.clean_name() == "dst_dir")
            .unwrap();
        app.columns[0].cursor_row = dst_pos;
        app.ensure_child_preview();
        app.active_col = 1;
        app.paste_clipboard(true);

        let plan = app.collect_all_diffs().unwrap();
        assert_eq!(plan.actions.len(), 1);
        assert!(matches!(plan.actions[0], FsAction::Copy { is_dir: true, .. }));
        app.apply_plan(plan).unwrap();

        // Both original and copy exist with full nested contents
        assert_eq!(
            fs::read_to_string(src_dir.join("nested/hello.txt")).unwrap(),
            "copied content"
        );
        assert_eq!(
            fs::read_to_string(dst_dir.join("src_dir/nested/hello.txt")).unwrap(),
            "copied content"
        );

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_extract_archive_by_rename_and_by_copy_across_dirs() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_extract_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        let src_dir = temp_dir.join("src");
        let dst_dir = temp_dir.join("dst");
        let payload = temp_dir.join("payload");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();
        fs::create_dir_all(&payload).unwrap();
        fs::write(payload.join("readme.txt"), "hello archive").unwrap();

        // Create bundle.tar.gz and bundle.zip using tar & zip
        let tar_path = src_dir.join("bundle.tar.gz");
        let zip_path = src_dir.join("bundle.zip");
        assert!(Command::new("tar")
            .args([
                "-czf",
                &tar_path.to_string_lossy(),
                "-C",
                &payload.to_string_lossy(),
                "readme.txt",
            ])
            .status()
            .unwrap()
            .success());
        assert!(Command::new("zip")
            .args(["-j", "-q", &zip_path.to_string_lossy(), &payload.join("readme.txt").to_string_lossy()])
            .status()
            .unwrap()
            .success());

        let config = Config {
            trash_deletes: false,
            ..Default::default()
        };
        let mut app = App::new(&temp_dir, config).unwrap();

        // Enter src dir
        let src_pos = app.columns[0]
            .lines
            .iter()
            .position(|l| l.clean_name() == "src")
            .unwrap();
        app.columns[0].cursor_row = src_pos;
        app.ensure_child_preview();

        // 1. Copy (yy+p) bundle.zip into dst and strip extension -> extracts & keeps original zip
        let zip_pos = app.columns[1]
            .lines
            .iter()
            .position(|l| l.clean_name() == "bundle.zip")
            .unwrap();
        app.clipboard = vec![ClipboardItem {
            line: app.columns[1].lines[zip_pos].clone(),
            is_cut: false,
        }];
        let dst_pos = app.columns[0]
            .lines
            .iter()
            .position(|l| l.clean_name() == "dst")
            .unwrap();
        app.columns[0].cursor_row = dst_pos;
        app.ensure_child_preview();
        app.active_col = 1;
        app.paste_clipboard(true);
        app.active_buffer_mut().lines[0].text = "bundle".to_string();

        let plan1 = app.collect_all_diffs().unwrap();
        app.apply_plan(plan1).unwrap();
        assert!(zip_path.exists(), "Original zip must remain after copy+extract");
        assert_eq!(
            fs::read_to_string(dst_dir.join("bundle/readme.txt")).unwrap(),
            "hello archive"
        );

        // 2. Rename bundle.tar.gz -> bundle in src -> extracts & removes original archive
        app.active_col = 0;
        app.columns[0].cursor_row = src_pos;
        app.ensure_child_preview();
        app.active_col = 1;
        let tar_pos = app.active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "bundle.tar.gz")
            .unwrap();
        app.active_buffer_mut().lines[tar_pos].text = "bundle".to_string();

        let plan2 = app.collect_all_diffs().unwrap();
        app.apply_plan(plan2).unwrap();
        assert!(!tar_path.exists(), "Renamed archive should be removed after extract");
        assert_eq!(
            fs::read_to_string(src_dir.join("bundle/readme.txt")).unwrap(),
            "hello archive"
        );

        // 3. Undo restores removed tar? Wait: when trash_deletes=false it's permanently unlinked;
        // CreatedDir undo removes extracted dir cleanly.
        assert!(app.undo().unwrap());
        assert!(!src_dir.join("bundle").exists());

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_compress_folder_by_rename_and_by_copy_across_dirs() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_compress_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        let folder = temp_dir.join("my_folder");
        let dst_dir = temp_dir.join("dst");
        fs::create_dir_all(&folder).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();
        fs::write(folder.join("hello.txt"), "compressed payload").unwrap();

        let config = Config {
            trash_deletes: false,
            ..Default::default()
        };
        let mut app = App::new(&temp_dir, config).unwrap();

        // 1. Copy (yy+p) my_folder into dst and rename to my_folder.zip -> keeps original folder
        let folder_pos = app.columns[0]
            .lines
            .iter()
            .position(|l| l.clean_name() == "my_folder")
            .unwrap();
        app.clipboard = vec![ClipboardItem {
            line: app.columns[0].lines[folder_pos].clone(),
            is_cut: false,
        }];
        let dst_pos = app.columns[0]
            .lines
            .iter()
            .position(|l| l.clean_name() == "dst")
            .unwrap();
        app.columns[0].cursor_row = dst_pos;
        app.ensure_child_preview();
        app.active_col = 1;
        app.paste_clipboard(true);
        app.active_buffer_mut().lines[0].text = "my_folder.zip".to_string();

        let plan1 = app.collect_all_diffs().unwrap();
        app.apply_plan(plan1).unwrap();
        assert!(folder.exists(), "Original folder must stay after copy+compress");
        assert!(dst_dir.join("my_folder.zip").exists());

        // Extract dst/my_folder.zip back to dst/my_folder to verify valid archive contents
        let out_check = temp_dir.join("check_zip");
        crate::engine::archive::extract_archive(
            &dst_dir.join("my_folder.zip"),
            &out_check,
            crate::engine::ArchiveFormat::Zip,
            None,
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(out_check.join("hello.txt")).unwrap(),
            "compressed payload"
        );

        // 2. Rename my_folder -> my_folder.tar.gz in temp_dir -> compresses & removes original folder
        app.active_col = 0;
        let folder_pos2 = app.active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "my_folder")
            .unwrap();
        app.active_buffer_mut().lines[folder_pos2].text = "my_folder.tar.gz".to_string();

        let plan2 = app.collect_all_diffs().unwrap();
        app.apply_plan(plan2).unwrap();
        assert!(!folder.exists(), "Renamed folder should be removed after compress");
        assert!(temp_dir.join("my_folder.tar.gz").exists());

        // 3. Rename dst/my_folder.zip -> folder_2 (without trailing '/') extracts into folder_2/ directly (no folder_2/my_folder/)
        app.active_col = 0;
        let dst_pos2 = app.columns[0]
            .lines
            .iter()
            .position(|l| l.clean_name() == "dst")
            .unwrap();
        app.columns[0].cursor_row = dst_pos2;
        app.ensure_child_preview();
        app.active_col = 1;
        app.active_buffer_mut().lines[0].text = "folder_2".to_string();
        let plan3 = app.collect_all_diffs().unwrap();
        assert!(matches!(plan3.actions[0], FsAction::Extract { .. }));
        app.apply_plan(plan3).unwrap();
        assert!(dst_dir.join("folder_2").is_dir());
        assert_eq!(
            fs::read_to_string(dst_dir.join("folder_2/hello.txt")).unwrap(),
            "compressed payload"
        );
        assert!(!dst_dir.join("folder_2/my_folder").exists());

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_archive_format_mismatch_prompts_and_supports_convert_or_wrap() {
        let temp_dir = std::env::temp_dir()
            .join(format!("euler_arch_mismatch_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        let payload = temp_dir.join("payload");
        fs::create_dir_all(&payload).unwrap();
        fs::write(payload.join("doc.txt"), "hello format").unwrap();

        let tar_path = temp_dir.join("f1.tar.gz");
        assert!(Command::new("tar")
            .args([
                "-czf",
                &tar_path.to_string_lossy(),
                "-C",
                &payload.to_string_lossy(),
                "doc.txt",
            ])
            .status()
            .unwrap()
            .success());
        fs::remove_dir_all(&payload).unwrap();

        let config = Config {
            trash_deletes: false,
            ..Default::default()
        };
        let mut app = App::new(&temp_dir, config).unwrap();
        let mut term = Terminal::headless();

        // 1. Rename f1.tar.gz -> f1.zip triggers ArchiveChoiceModal warning
        app.active_buffer_mut().lines[0].text = "f1.zip".to_string();
        app.execute_colon_command("w", &mut term).unwrap();
        assert!(matches!(app.mode, Mode::ArchiveChoiceModal { .. }));

        // Choose '1' (Convert): extracts f1.tar.gz contents and repacks into f1.zip
        app.handle_archive_choice_modal(
            KeyEvent::from(KeyCode::Char('1')),
            0,
            false,
            &mut term,
        )
        .unwrap();
        assert_eq!(app.mode, Mode::Normal);
        assert!(!tar_path.exists(), "Original f1.tar.gz should be removed after rename->convert");
        assert!(temp_dir.join("f1.zip").exists());

        let check1 = temp_dir.join("check_convert");
        crate::engine::archive::extract_archive(
            &temp_dir.join("f1.zip"),
            &check1,
            crate::engine::ArchiveFormat::Zip,
            None,
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(check1.join("doc.txt")).unwrap(),
            "hello format"
        );
        fs::remove_dir_all(&check1).unwrap();

        // 2. Rename f1.zip -> f1.7z and choose '2' (Wrap): packs f1.zip inside f1.7z
        let f1_pos = app.active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "f1.zip")
            .unwrap();
        app.active_buffer_mut().lines[f1_pos].text = "f1.7z".to_string();
        app.execute_colon_command("w", &mut term).unwrap();
        assert!(matches!(app.mode, Mode::ArchiveChoiceModal { .. }));

        app.handle_archive_choice_modal(
            KeyEvent::from(KeyCode::Char('2')),
            0,
            false,
            &mut term,
        )
        .unwrap();
        assert_eq!(app.mode, Mode::Normal);
        assert!(temp_dir.join("f1.7z").exists());

        let check2 = temp_dir.join("check_wrap");
        crate::engine::archive::extract_archive(
            &temp_dir.join("f1.7z"),
            &check2,
            crate::engine::ArchiveFormat::SevenZ,
            None,
        )
        .unwrap();
        assert!(
            check2.join("f1.zip").exists(),
            "Option 2 (Wrap) should store f1.zip inside f1.7z"
        );

        let _ = fs::remove_dir_all(&temp_dir);
    }
}
