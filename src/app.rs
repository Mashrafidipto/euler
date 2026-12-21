//! Application controller: owns multi-column directory state and handles user input.

#[cfg(not(test))]
use crate::bookmarks::default_bookmarks_path;
use crate::bookmarks::Bookmarks;
use crate::buffer::dir_buffer::normalize_lexical_path;
use crate::buffer::{compute_filtered_rows, BufferLine, DirectoryBuffer, FilteredRow};
use crate::config::{expand_tilde, resolve_home_dir, Config};
use crate::engine::executor::{
    execute_plan_with_trash_root, format_system_time_utc, resolve_trash_files_dir,
};
use crate::engine::{
    archive::{is_executable_file, strip_archive_extension},
    compute_diff_actions, finalize_plan_actions, ArchiveResolutionChoice, FindFilter, FindSession,
    FsAction, FsPlan, UndoAction,
};
use crate::input::{
    move_cursor_on_line, operator_motion_range, per_cursor_selection_range,
    visual_char_range_for_row, BookmarkTab, CharFind, CharFindKind,
    FileProperties, FlashMatch, LineMotion, Mode, PropertyRow, PropertyTone,
};
use crate::ui::{RenderGroup, Terminal};
use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

const MAX_COLUMNS: usize = 4;

/// Visible column budget allocated to group `group_idx` out of `total_groups` (at most 4 total panes).
pub fn group_pane_budget(group_idx: usize, total_groups: usize) -> usize {
    match total_groups {
        0 | 1 => MAX_COLUMNS,
        2 => 2,
        3 => usize::from(group_idx == 0) + 1,
        _ => 1,
    }
}

/// Directory column stack owned by one opened `:e` workspace group.
#[derive(Debug, Clone)]
pub struct PaneGroup {
    pub columns: Vec<DirectoryBuffer>,
    pub active_col: usize,
    pub view_offset: usize,
}

/// Which search mechanism (`f`/`F`/`t`/`T` vs. `/`) was invoked most recently for `n`/`N` repeat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepeatTarget {
    CharFind,
    Filter,
}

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
        group_slots: Vec<Option<PaneGroup>>,
        active_group: usize,
        stashed_buffers: BTreeMap<PathBuf, DirectoryBuffer>,
        active_col: usize,
        view_offset: usize,
        clipboard: Vec<ClipboardItem>,
        text_clipboard: Option<String>,
    },
    FsCommit {
        actions: Vec<UndoAction>,
    },
}

/// Top-level application state owning open directory columns, editing modes, clipboards, and global undo/redo history.
pub struct App {
    /// Active directory columns open side-by-side in the focused workspace group.
    pub columns: Vec<DirectoryBuffer>,

    /// All open `:e` workspace groups (`group_slots[active_group]` is `None` because its live state
    /// lives directly in `columns`, `active_col`, and `view_offset`).
    pub group_slots: Vec<Option<PaneGroup>>,

    /// Index of the focused workspace group in `group_slots`.
    pub active_group: usize,

    /// Dirty directory buffers closed/replaced during navigation, preserved in memory until `:w`.
    pub stashed_buffers: BTreeMap<PathBuf, DirectoryBuffer>,

    /// Index of the currently focused column (0 <= active_col < columns.len()).
    pub active_col: usize,

    /// Index of the leftmost visible column in the active group's pane viewport.
    pub view_offset: usize,

    pub config: Config,
    pub bookmarks: Bookmarks,
    pub(crate) bookmarks_path: Option<PathBuf>,
    pub mode: Mode,
    pub pending_plan: Option<FsPlan>,
    pub find_session: Option<FindSession>,
    pub undo_history: Vec<GlobalUndoEntry>,
    pub redo_history: Vec<GlobalUndoEntry>,
    pub clipboard: Vec<ClipboardItem>,
    pub text_clipboard: Option<String>,
    pub last_char_find: Option<CharFind>,
    pub search_query: Option<String>,
    pub last_repeat_target: Option<RepeatTarget>,
    pub active_filter: Option<String>,
    pub status_msg: Option<(String, Instant)>,
    pub opener_tx: Sender<String>,
    pub opener_rx: Receiver<String>,
    pub should_quit: bool,
    pub quit_after_confirm: bool,
    #[cfg(test)]
    pub(crate) trash_files_override: Option<PathBuf>,
}

impl App {
    /// Initialize Euler on a target directory, loading multi-column preview.
    pub fn new(path: &Path, config: Config) -> Result<Self> {
        Self::new_with_dirs(std::slice::from_ref(&path.to_path_buf()), config)
    }

    /// Initialize Euler on 1 to 4 target directories as split workspace groups.
    pub fn new_with_dirs(paths: &[PathBuf], config: Config) -> Result<Self> {
        if paths.is_empty() {
            anyhow::bail!("at least one directory path is required");
        }
        let mut buffers = Vec::with_capacity(paths.len().min(MAX_COLUMNS));
        for path in paths.iter().take(MAX_COLUMNS) {
            buffers.push(DirectoryBuffer::load(
                path,
                config.show_hidden,
                config.natural_sort,
            )?);
        }

        let mut iter = buffers.into_iter();
        let root_buffer = iter.next().expect("non-empty directory list");
        let (opener_tx, opener_rx) = mpsc::channel();
        #[cfg(not(test))]
        let (bookmarks_path, (bookmarks, bookmark_warning)) = {
            let path = default_bookmarks_path();
            let loaded = match path.as_deref() {
                Some(p) => match Bookmarks::load_from_path(p) {
                    Ok(b) => (b, None),
                    Err(e) => (Bookmarks::default(), Some(e)),
                },
                None => (Bookmarks::default(), None),
            };
            (path, loaded)
        };
        #[cfg(test)]
        let (bookmarks_path, bookmarks, bookmark_warning): (Option<PathBuf>, Bookmarks, Option<String>) =
            (None, Bookmarks::default(), None);

        let mut app = Self {
            columns: vec![root_buffer],
            group_slots: vec![None],
            active_group: 0,
            stashed_buffers: BTreeMap::new(),
            active_col: 0,
            view_offset: 0,
            config,
            bookmarks,
            bookmarks_path,
            mode: Mode::Normal,
            pending_plan: None,
            find_session: None,
            undo_history: Vec::new(),
            redo_history: Vec::new(),
            clipboard: Vec::new(),
            text_clipboard: None,
            last_char_find: None,
            search_query: None,
            last_repeat_target: None,
            active_filter: None,
            status_msg: bookmark_warning.map(|msg| (msg, Instant::now())),
            opener_tx,
            opener_rx,
            should_quit: false,
            quit_after_confirm: false,
            #[cfg(test)]
            trash_files_override: None,
        };

        // Open child directory in the next column if cursor is on a directory
        app.ensure_child_preview();

        for buf in iter {
            app.stash_active_group();
            app.push_focused_group(buf);
        }

        if app.group_slots.len() > 1 {
            app.focus_group(0);
            app.rebalance_all_group_viewports();
        }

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

    /// Clear `status_msg` once its 4-second TTL elapses, returning `true` only when cleared.
    fn expire_status_if_needed(&mut self) -> bool {
        if let Some((_, time)) = &self.status_msg
            && time.elapsed() >= Duration::from_secs(4)
        {
            self.status_msg = None;
            return true;
        }
        false
    }

    /// Compute the next `event::poll` timeout so Finder scans stream smoothly and status messages
    /// wake once when their 4-second TTL expires instead of forcing periodic redraws.
    fn next_poll_duration(&self) -> Duration {
        let mut timeout = Duration::from_secs(60);
        if self.find_session.as_ref().is_some_and(|s| s.scanning) {
            timeout = timeout.min(Duration::from_millis(50));
        }
        if let Some((_, time)) = &self.status_msg {
            let remaining = Duration::from_secs(4)
                .saturating_sub(time.elapsed())
                .max(Duration::from_millis(1));
            timeout = timeout.min(remaining);
        }
        timeout
    }

    /// Preserve a modified buffer in [`Self::stashed_buffers`] before closing or replacing its pane.
    fn stash_if_dirty(&mut self, buf: DirectoryBuffer) {
        if buf.is_dirty() {
            self.stashed_buffers.insert(buf.current_dir.clone(), buf);
        }
    }

    /// Restore a stashed dirty buffer for `path` if present, or load a fresh [`DirectoryBuffer`] from disk.
    fn load_or_unstash_buffer(&mut self, path: &Path) -> Result<DirectoryBuffer> {
        let canon = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if let Some(buf) = self.stashed_buffers.remove(&canon) {
            return Ok(buf);
        }
        DirectoryBuffer::load(&canon, self.config.show_hidden, self.config.natural_sort)
    }

    /// Iterate over all live open buffers across every open `:e` group.
    fn all_open_columns(&self) -> impl Iterator<Item = &DirectoryBuffer> {
        self.columns.iter().chain(
            self.group_slots
                .iter()
                .filter_map(|slot| slot.as_ref())
                .flat_map(|g| g.columns.iter()),
        )
    }

    /// Count unique dirty directories across all open groups and stashed background buffers.
    fn dirty_dir_count(&self) -> usize {
        let mut seen: HashSet<&PathBuf> = HashSet::new();
        for col in self.all_open_columns().chain(self.stashed_buffers.values()) {
            if col.is_dirty() {
                seen.insert(&col.current_dir);
            }
        }
        seen.len()
    }

    /// Pane budget currently allocated to the active workspace group.
    fn active_group_budget(&self) -> usize {
        group_pane_budget(self.active_group, self.group_slots.len())
    }

    /// Visible range `[start..end)` inside a column list given its viewport offset and budget.
    fn group_visible_range(
        len: usize,
        view_offset: usize,
        budget: usize,
    ) -> std::ops::Range<usize> {
        let max_visible = budget.min(len);
        let max_start = len.saturating_sub(max_visible);
        let start = view_offset.min(max_start);
        let end = (start + max_visible).min(len);
        start..end
    }

    /// Shared sliding-window offset helper; `slide_left_on_edge` pulls the parent column
    /// into slot 0 in `>= 3` pane viewports when retreating left via `h`.
    fn compute_view_offset_impl(
        len: usize,
        active_col: usize,
        cur_offset: usize,
        budget: usize,
        slide_left_on_edge: bool,
    ) -> usize {
        if budget <= 1 {
            return active_col.min(len.saturating_sub(1));
        }
        if len <= budget {
            return 0;
        }
        let max_offset = len - budget;
        if budget == 2 {
            // In a 2-pane viewport `offset` and `offset + 1` touch both edges with no
            // middle column; keeping `active_col` in slot 0 (or slot 1 at the deepest
            // column) prevents flip-flopping on reload or cursor moves.
            return active_col.min(max_offset);
        }
        let mut offset = cur_offset.min(max_offset);
        if active_col >= offset + budget - 1 && offset < max_offset {
            offset = (active_col + 2 - budget).min(max_offset);
        }
        if slide_left_on_edge && active_col <= offset && offset > 0 {
            offset = active_col.saturating_sub(1);
        }
        if active_col < offset {
            offset = active_col;
        } else if active_col >= offset + budget {
            offset = active_col + 1 - budget;
        }
        offset.min(max_offset)
    }

    /// Compute a valid sliding `view_offset` keeping `active_col` visible within `budget` panes.
    fn compute_view_offset(
        len: usize,
        active_col: usize,
        cur_offset: usize,
        budget: usize,
    ) -> usize {
        Self::compute_view_offset_impl(len, active_col, cur_offset, budget, true)
    }

    /// Preserve `cur_offset` when `active_col` is already visible within `budget` panes,
    /// otherwise compute a valid sliding `view_offset`.
    fn clamp_view_offset_in_place(
        len: usize,
        active_col: usize,
        cur_offset: usize,
        budget: usize,
    ) -> usize {
        if budget <= 2 || len <= budget {
            return Self::compute_view_offset(len, active_col, cur_offset, budget);
        }
        let max_offset = len - budget;
        let offset = cur_offset.min(max_offset);
        if active_col >= offset && active_col < offset + budget {
            return offset;
        }
        Self::compute_view_offset(len, active_col, cur_offset, budget)
    }

    /// Re-clamp `view_offset` on all open `:e` groups after budgets change.
    fn rebalance_all_group_viewports(&mut self) {
        let total = self.group_slots.len();
        let active_budget = group_pane_budget(self.active_group, total);
        self.view_offset = Self::clamp_view_offset_in_place(
            self.columns.len(),
            self.active_col,
            self.view_offset,
            active_budget,
        );
        for (g_idx, slot) in self.group_slots.iter_mut().enumerate() {
            if let Some(g) = slot {
                let budget = group_pane_budget(g_idx, total);
                g.view_offset = Self::clamp_view_offset_in_place(
                    g.columns.len(),
                    g.active_col,
                    g.view_offset,
                    budget,
                );
            }
        }
    }

    /// Switch focus to workspace group `target_idx`, swapping live state with `group_slots`.
    fn focus_group(&mut self, target_idx: usize) {
        if target_idx == self.active_group || target_idx >= self.group_slots.len() {
            return;
        }
        let outgoing = PaneGroup {
            columns: std::mem::take(&mut self.columns),
            active_col: self.active_col,
            view_offset: self.view_offset,
        };
        let Some(incoming) = self.group_slots[target_idx].take() else {
            self.columns = outgoing.columns;
            return;
        };
        self.group_slots[self.active_group] = Some(outgoing);
        self.columns = incoming.columns;
        self.active_col = incoming.active_col.min(self.columns.len().saturating_sub(1));
        self.view_offset = incoming.view_offset;
        self.active_group = target_idx;
        self.active_filter = None;
    }

    /// Move focus left (`right == false`, Ctrl-h) or right (`Ctrl-l`) across all currently visible panes
    /// on screen, crossing `:e` workspace group boundaries seamlessly without changing pane layouts.
    fn move_visible_pane_focus(&mut self, right: bool) {
        let total = self.group_slots.len();
        let mut flat: Vec<(usize, usize)> = Vec::new();
        for (g_idx, slot) in self.group_slots.iter().enumerate() {
            let budget = group_pane_budget(g_idx, total);
            let (len, offset) = match slot {
                Some(g) => (g.columns.len(), g.view_offset),
                None => (self.columns.len(), self.view_offset),
            };
            for c_idx in Self::group_visible_range(len, offset, budget) {
                flat.push((g_idx, c_idx));
            }
        }
        let Some(pos) = flat
            .iter()
            .position(|&(g, c)| g == self.active_group && c == self.active_col)
        else {
            return;
        };
        let target = if right {
            flat.get(pos + 1).copied()
        } else if pos > 0 {
            flat.get(pos - 1).copied()
        } else {
            None
        };
        if let Some((tg, tc)) = target {
            if tg == self.active_group {
                self.active_col = tc;
                self.active_filter = None;
            } else {
                self.focus_group(tg);
                self.active_col = tc;
            }
        }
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
                if !line.is_current_dir
                    && !name.is_empty()
                    && (line.is_dir() || line.is_symlink())
                {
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
            && child_path.is_dir()
        {
            let next_col = self.active_col + 1;
            if next_col < self.columns.len() {
                if self.columns[next_col].current_dir != child_path
                    && let Ok(buf) = self.load_or_unstash_buffer(&child_path)
                {
                    let removed: Vec<DirectoryBuffer> = self.columns.drain(next_col..).collect();
                    for old in removed {
                        self.stash_if_dirty(old);
                    }
                    self.columns.push(buf);
                }
            } else if let Ok(buf) = self.load_or_unstash_buffer(&child_path) {
                self.columns.push(buf);
            }
        }
        let budget = self.active_group_budget();
        self.view_offset = Self::compute_view_offset_impl(
            self.columns.len(),
            self.active_col,
            self.view_offset,
            budget,
            false,
        );
        // Note: When cursor is on a file (child_path_opt is None), do NOT close
        // or truncate adjacent columns. Keep open folders viewable side-by-side.
        // Adjacent columns are only updated when the cursor moves to a new folder.
    }

    /// Slide the active group's viewport (`view_offset`) within its allocated pane budget.
    fn adjust_viewport_for_active_col(&mut self) {
        let budget = self.active_group_budget();
        self.view_offset =
            Self::compute_view_offset(self.columns.len(), self.active_col, self.view_offset, budget);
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

            if let Some(session) = &mut self.find_session
                && let Mode::FindModal { query, filter, .. } = &self.mode
                && session.drain_messages(query, *filter)
            {
                needs_render = true;
            }

            // Clear expired status banner and trigger one redraw only when it transitions to None
            if self.expire_status_if_needed() {
                needs_render = true;
            }
            let status_msg = self.status_msg.as_ref().map(|(msg, _)| msg.clone());

            if needs_render {
                terminal.cursorline = self.config.cursorline;
                let total_dirty = self.dirty_dir_count();
                let trash_dir = self.active_trash_files_dir();
                let filter_view = self
                    .current_filter_query()
                    .map(str::to_string)
                    .zip(self.active_filtered_rows());
                let active_filter_ref = filter_view
                    .as_ref()
                    .map(|(q, rows)| (q.as_str(), rows.as_slice()));
                let total_groups = self.group_slots.len();
                let active_group = self.active_group;
                let active_col = self.active_col;
                let active_view_offset = self.view_offset;
                let mut active_cols_opt = Some(&mut self.columns);
                let mut render_groups: Vec<RenderGroup<'_>> = Vec::with_capacity(total_groups);
                for (g_idx, slot) in self.group_slots.iter_mut().enumerate() {
                    let budget = group_pane_budget(g_idx, total_groups);
                    match slot {
                        Some(g) => render_groups.push(RenderGroup {
                            columns: &mut g.columns,
                            active_col: g.active_col,
                            view_offset: g.view_offset,
                            budget,
                            is_active_group: false,
                        }),
                        None => {
                            if let Some(cols) = active_cols_opt.take() {
                                render_groups.push(RenderGroup {
                                    columns: cols,
                                    active_col,
                                    view_offset: active_view_offset,
                                    budget,
                                    is_active_group: g_idx == active_group,
                                });
                            }
                        }
                    }
                }
                terminal.render(
                    &mut render_groups,
                    active_group,
                    &self.mode,
                    self.pending_plan.as_ref(),
                    self.find_session.as_ref(),
                    &self.bookmarks,
                    &trash_dir,
                    active_filter_ref,
                    status_msg.as_deref(),
                    total_dirty,
                )?;
                needs_render = false;
            }

            let poll_duration = self.next_poll_duration();

            if event::poll(poll_duration)? {
                match event::read()? {
                    Event::Key(key) => {
                        if key.kind == KeyEventKind::Press {
                            if let Err(e) = self.handle_key(key, terminal) {
                                self.set_status(format!("Error: {}", e));
                                self.pending_plan = None;
                                self.find_session = None;
                                self.quit_after_confirm = false;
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
            Mode::MultiInsert {
                cursors,
                primary_idx,
            } => {
                let c = cursors.clone();
                let p = *primary_idx;
                self.handle_multi_insert_mode(key, c, p)?;
            }
            Mode::Visual {
                start_row,
                start_col,
                line_wise,
            } => {
                let (sr, sc, lw) = (*start_row, *start_col, *line_wise);
                self.handle_visual_mode(key, sr, sc, lw)?;
            }
            Mode::Multicursor {
                anchor_row,
                cursors,
                primary_idx,
                dollar_end,
                target_col,
            } => {
                let (ar, cur, pi, de, tc) = (
                    *anchor_row,
                    cursors.clone(),
                    *primary_idx,
                    *dollar_end,
                    *target_col,
                );
                self.handle_multicursor_mode(key, ar, cur, pi, de, tc)?;
            }
            Mode::Command { input } => {
                let input_str = input.clone();
                self.handle_command_mode(key, input_str, terminal)?;
            }
            Mode::Search { input } => {
                let input_str = input.clone();
                self.handle_search_mode(key, input_str)?;
            }
            Mode::Flash { input, matches } => {
                let (input_str, m) = (input.clone(), matches.clone());
                self.handle_flash_mode(key, input_str, m)?;
            }
            Mode::OpenWith { input } => {
                let input_str = input.clone();
                self.handle_open_with_mode(key, input_str, terminal)?;
            }
            Mode::ConfirmModal { scroll } => {
                let s = *scroll;
                self.handle_confirm_modal(key, s, terminal)?;
            }
            Mode::ConfirmCloseGroupModal {
                groups,
                target_dir,
                focus_entry,
                selected,
                active_idx,
            } => {
                let grps = groups.clone();
                let target = target_dir.clone();
                let focus = focus_entry.clone();
                let (sel, act) = (*selected, *active_idx);
                self.handle_confirm_close_group_modal(key, grps, &target, focus, sel, act)?;
            }
            Mode::ConfirmOpenModal {
                path,
                reason,
                editor,
                opener,
                selected,
            } => {
                let (p, r, ed, op, sel) = (
                    path.clone(),
                    reason.clone(),
                    editor.clone(),
                    opener.clone(),
                    *selected,
                );
                self.handle_confirm_open_modal(key, p, r, ed, op, sel, terminal)?;
            }
            Mode::DiffModal { scroll } => {
                let s = *scroll;
                self.handle_diff_modal(key, s, terminal)?;
            }
            Mode::ArchiveChoiceModal { selected, force } => {
                let (sel, f) = (*selected, *force);
                self.handle_archive_choice_modal(key, sel, f, terminal)?;
            }
            Mode::FindModal {
                query,
                filter,
                include_ignored,
                selected,
                scroll,
            } => {
                let (q, flt, inc, sel, sc) = (
                    query.clone(),
                    *filter,
                    *include_ignored,
                    *selected,
                    *scroll,
                );
                self.handle_find_modal(key, q, flt, inc, sel, sc, terminal)?;
            }
            Mode::HelpModal { scroll } => {
                let s = *scroll;
                self.handle_help_modal(key, s, terminal)?;
            }
            Mode::InfoModal { props, scroll } => {
                let (p, s) = (props.clone(), *scroll);
                self.handle_info_modal(key, p, s, terminal)?;
            }
            Mode::BookmarkModal {
                tab,
                selected,
                scroll,
                pending_prefix,
            } => {
                let (t, sel, sc, pend) = (*tab, *selected, *scroll, *pending_prefix);
                self.handle_bookmark_modal(key, t, sel, sc, pend, terminal)?;
            }
        }

        Ok(())
    }

    // --- Mode Handlers ---

    /// Normal Mode event dispatching.
    fn handle_normal_mode(&mut self, key: KeyEvent, terminal: &mut Terminal) -> Result<()> {
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
        {
            match key.code {
                // Ctrl-h / Ctrl-l: move cursor focus across visible panes (including split ':e' groups)
                KeyCode::Char('h') => {
                    self.move_visible_pane_focus(false);
                }
                KeyCode::Char('l') => {
                    self.move_visible_pane_focus(true);
                }
                // Ctrl-q: close active ':e' split group without quitting Euler
                KeyCode::Char('q') => {
                    self.close_group_at(self.active_group, false);
                }
                // Scrolling: Ctrl-d / Ctrl-u
                KeyCode::Char('d') => {
                    self.step_vertical_in_view(10, true);
                }
                KeyCode::Char('u') => {
                    self.step_vertical_in_view(-10, true);
                }
                // Enter Multicursor mode: Ctrl-v
                KeyCode::Char('v') => {
                    let buf = self.active_buffer();
                    let (ar, tc) = (buf.cursor_row, buf.cursor_col);
                    self.enter_multicursor(ar, tc);
                }
                // Global Redo: Ctrl-r
                KeyCode::Char('r') => {
                    self.redo_with_terminal(Some(terminal))?;
                }
                _ => {}
            }
            return Ok(());
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Ok(());
        }

        match key.code {
            // Esc in Normal mode clears any active '/' filter
            KeyCode::Esc => {
                if self.active_filter.take().is_some() {
                    self.active_buffer_mut().clamp_cursor_normal();
                    self.ensure_child_preview();
                    self.set_status("Filter cleared");
                }
            }

            // Move to previous / parent column (left) without requiring save!
            KeyCode::Char('h') => {
                if self.active_col > 0 {
                    // Move focus to left column; edits in current column are preserved in memory!
                    self.active_filter = None;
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

                        match self.load_or_unstash_buffer(&parent_path) {
                            Ok(mut parent_buf) => {
                                // Position cursor in parent onto the folder we just came from
                                if let Some(pos) = parent_buf
                                    .lines
                                    .iter()
                                    .position(|l| l.clean_name() == current_folder_name)
                                {
                                    parent_buf.cursor_row = pos;
                                    parent_buf.clamp_cursor_normal();
                                }

                                self.active_filter = None;
                                self.columns.insert(0, parent_buf);
                                self.active_col = 0;
                                self.view_offset = 0;
                            }
                            Err(e) => {
                                self.set_status(format!(
                                    "Error: cannot open parent '{}': {}",
                                    parent_path.display(),
                                    e
                                ));
                            }
                        }
                    } else {
                        self.set_status("Already at root directory.");
                    }
                }
            }

            // Move to child column (right) or open file in configured editor (or opener if unset)
            KeyCode::Char('l') => {
                self.open_selected_or_enter(true, terminal)?;
            }

            // Move to child column (right) or open file (or '.') with configured opener
            KeyCode::Enter => {
                self.open_selected_or_enter(false, terminal)?;
            }

            // Hyphen is disabled by specification
            KeyCode::Char('-') => {}

            // Delete character under cursor: 'x'
            KeyCode::Char('x') => {
                if self.reject_dot_mutation() {
                    return Ok(());
                }
                if self
                    .active_buffer()
                    .current_line()
                    .is_some_and(|l| !l.text.is_empty())
                {
                    self.push_undo_snapshot();
                    self.active_buffer_mut().delete_char_under();
                    self.sync_cursor_to_filtered_view(false);
                }
            }

            // 'g' prefix chords
            KeyCode::Char('g') => {
                if let Some(next) = Self::read_next_key_press()
                    && !next.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                {
                    self.handle_g_chord(next.code, terminal)?;
                }
            }

            // 'z' prefix chords: 'zk' activates Flash jump mode
            KeyCode::Char('z') => {
                if let Some(next) = Self::read_next_key_press()
                    && !next.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && next.code == KeyCode::Char('k')
                {
                    self.mode = Mode::Flash {
                        input: String::new(),
                        matches: Vec::new(),
                    };
                }
            }

            // Vertical Motions: 'j', 'k'
            KeyCode::Char('j') => {
                self.step_vertical_in_view(1, true);
            }
            KeyCode::Char('k') => {
                self.step_vertical_in_view(-1, true);
            }

            // Horizontal Motions: 'w', 'b', 'e', '0', '$', 'f', 'F', 't', 'T'
            code @ (KeyCode::Char('w')
            | KeyCode::Char('b')
            | KeyCode::Char('e')
            | KeyCode::Char('0')
            | KeyCode::Char('$')
            | KeyCode::Char('f')
            | KeyCode::Char('F')
            | KeyCode::Char('t')
            | KeyCode::Char('T')) => {
                self.apply_horizontal_motion(code);
            }

            KeyCode::Char('G') => {
                self.jump_vertical_edge_in_view(true, true);
            }

            // Entering Insert Mode
            KeyCode::Char('i') => {
                if self.reject_dot_mutation() {
                    return Ok(());
                }
                self.push_undo_snapshot();
                self.mode = Mode::Insert;
            }
            KeyCode::Char('a') => {
                if self.reject_dot_mutation() {
                    return Ok(());
                }
                self.push_undo_snapshot();
                if let Some(line) = self.active_buffer().current_line() {
                    let len = line.text.chars().count();
                    self.active_buffer_mut().cursor_col =
                        (self.active_buffer().cursor_col + 1).min(len);
                }
                self.mode = Mode::Insert;
            }
            KeyCode::Char('I') => {
                if self.reject_dot_mutation() {
                    return Ok(());
                }
                self.push_undo_snapshot();
                self.active_buffer_mut().cursor_col = 0;
                self.mode = Mode::Insert;
            }
            KeyCode::Char('A') => {
                if self.reject_dot_mutation() {
                    return Ok(());
                }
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

            // Change operations: 'c' prefix (`cc`, `cw`, `c$`, `c0`, `ce`, `cb`, `ch`, `cl`, `cf/F/t/T`, `cn/N`)
            KeyCode::Char('c') => {
                if let Some(next) = Self::read_next_key_press()
                    && !next.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                {
                    if next.code == KeyCode::Char('c') {
                        if self.reject_dot_mutation() {
                            return Ok(());
                        }
                        self.push_undo_snapshot();
                        if let Some(line) = self.active_buffer_mut().current_line_mut() {
                            line.text.clear();
                        }
                        self.active_buffer_mut().cursor_col = 0;
                        self.mode = Mode::Insert;
                    } else if let Some(motion) = self.read_line_motion(next.code, true) {
                        self.apply_normal_motion_operator(motion, true);
                    }
                }
            }
            KeyCode::Char('C') => {
                if self.reject_dot_mutation() {
                    return Ok(());
                }
                self.push_undo_snapshot();
                self.active_buffer_mut().delete_to_end_of_line();
                self.mode = Mode::Insert;
            }

            // Deletions: 'dd', 'D', and 'd<motion>' (`dw`, `d$`, `d0`, `de`, `db`, `dh`, `dl`, `df/F/t/T`, `dn/N`)
            KeyCode::Char('d') => {
                if let Some(next) = Self::read_next_key_press()
                    && !next.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                {
                    if next.code == KeyCode::Char('d') {
                        if self.reject_dot_mutation() {
                            return Ok(());
                        }
                        self.push_undo_snapshot();
                        if let Some(deleted) = self.active_buffer_mut().delete_line() {
                            self.clipboard = vec![ClipboardItem {
                                line: deleted,
                                is_cut: true,
                            }];
                            self.text_clipboard = None;
                            self.sync_cursor_to_filtered_view(false);
                        }
                    } else if let Some(motion) = self.read_line_motion(next.code, true) {
                        self.apply_normal_motion_operator(motion, false);
                    }
                }
            }
            KeyCode::Char('D') => {
                if self.reject_dot_mutation() {
                    return Ok(());
                }
                let has_tail = self.active_buffer().current_line().is_some_and(|l| {
                    self.active_buffer().cursor_col < l.text.chars().count()
                });
                if has_tail {
                    self.push_undo_snapshot();
                    self.active_buffer_mut().delete_to_end_of_line();
                    self.sync_cursor_to_filtered_view(false);
                }
            }

            // Yank & Paste: 'yy', 'p', 'P'
            KeyCode::Char('y') => {
                if let Some(next) = Self::read_next_key_press()
                    && !next.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && next.code == KeyCode::Char('y')
                {
                    if self.reject_dot_mutation() {
                        return Ok(());
                    }
                    if let Some(line) = self.active_buffer().current_line() {
                        self.clipboard = vec![ClipboardItem {
                            line: line.clone(),
                            is_cut: false,
                        }];
                        self.text_clipboard = None;
                        self.set_status("Line yanked");
                    }
                }
            }
            KeyCode::Char('p') => {
                self.paste_clipboard(true);
            }
            KeyCode::Char('P') => {
                self.paste_clipboard(false);
            }

            // Visual & Multicursor Modes: 'v' (char-wise), 'V' (line-wise)
            KeyCode::Char('v') => {
                let buf = self.active_buffer();
                self.mode = Mode::Visual {
                    start_row: buf.cursor_row,
                    start_col: buf.cursor_col,
                    line_wise: false,
                };
            }
            KeyCode::Char('V') => {
                let buf = self.active_buffer();
                self.mode = Mode::Visual {
                    start_row: buf.cursor_row,
                    start_col: buf.cursor_col,
                    line_wise: true,
                };
            }

            // Global Undo across all columns & filesystem transactions: 'u'
            KeyCode::Char('u') => {
                self.undo()?;
            }
            // Toggle bookmark for current file/folder ('.' bookmarks active folder): 'm'
            KeyCode::Char('m') => {
                self.toggle_bookmark_under_cursor();
            }
            KeyCode::Char('r') => {
                if let Some(next) = Self::read_next_key_press()
                    && !next
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && let KeyCode::Char(ch) = next.code
                    && !self.reject_dot_mutation()
                    && self
                        .active_buffer()
                        .current_line()
                        .is_some_and(|l| !l.text.is_empty())
                {
                    self.push_undo_snapshot();
                    self.active_buffer_mut().delete_char_under();
                    self.active_buffer_mut().insert_char(ch);
                    self.active_buffer_mut().clamp_cursor_normal();
                    self.sync_cursor_to_filtered_view(false);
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
                self.repeat_last_search_or_find(true);
            }
            KeyCode::Char('N') => {
                self.repeat_last_search_or_find(false);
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
                self.sync_cursor_to_filtered_view(false);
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
            KeyCode::Char('w')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.active_buffer_mut().delete_word_before();
            }
            KeyCode::Char('u')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.active_buffer_mut().clear_to_start();
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.active_buffer_mut().insert_char(c);
            }
            _ => {}
        }
        Ok(())
    }

    /// Multi-Cursor Insert Mode event dispatching: edits all tracked `(row, col)` cursors live.
    fn handle_multi_insert_mode(
        &mut self,
        key: KeyEvent,
        mut cursors: Vec<(usize, usize)>,
        primary_idx: usize,
    ) -> Result<()> {
        if cursors.is_empty() {
            self.mode = Mode::Normal;
            return Ok(());
        }
        let p_idx = primary_idx.min(cursors.len() - 1);

        match key.code {
            KeyCode::Esc | KeyCode::Enter => {
                let (p_row, p_col) = cursors[p_idx];
                let buf = self.active_buffer_mut();
                if p_row < buf.lines.len() {
                    buf.cursor_row = p_row;
                    buf.cursor_col = p_col;
                }
                buf.clamp_cursor_normal();
                self.mode = Mode::Normal;
                self.sync_cursor_to_filtered_view(false);
                return Ok(());
            }
            KeyCode::Backspace => {
                let buf = self.active_buffer_mut();
                for (r, col) in &mut cursors {
                    *col = buf.delete_char_before_at(*r, *col);
                }
            }
            KeyCode::Delete => {
                let buf = self.active_buffer_mut();
                for (r, col) in &mut cursors {
                    *col = buf.delete_char_under_at(*r, *col);
                }
            }
            KeyCode::Char('w')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                let buf = self.active_buffer_mut();
                for (r, col) in &mut cursors {
                    *col = buf.delete_word_before_at(*r, *col);
                }
            }
            KeyCode::Char('u')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                let buf = self.active_buffer_mut();
                for (r, col) in &mut cursors {
                    *col = buf.clear_to_start_at(*r, *col);
                }
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                let buf = self.active_buffer_mut();
                for (r, col) in &mut cursors {
                    *col = buf.insert_char_at(*r, *col, c);
                }
            }
            _ => {}
        }

        let (p_row, p_col) = cursors[p_idx];
        let buf = self.active_buffer_mut();
        if p_row < buf.lines.len() {
            buf.cursor_row = p_row;
            buf.cursor_col = p_col;
        }
        self.mode = Mode::MultiInsert {
            cursors,
            primary_idx: p_idx,
        };
        Ok(())
    }

    /// Apply vertical selection motions (`j`, `k`, `gg`, `G`, `Ctrl-d`, `Ctrl-u`).
    /// Returns `true` if `key` was consumed by a vertical motion.
    fn apply_selection_vertical_motion(&mut self, key: KeyEvent) -> bool {
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
        {
            match key.code {
                KeyCode::Char('d') => {
                    self.step_vertical_in_view(10, false);
                    return true;
                }
                KeyCode::Char('u') => {
                    self.step_vertical_in_view(-10, false);
                    return true;
                }
                _ => return false,
            }
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return false;
        }

        match key.code {
            KeyCode::Char('j') => {
                self.step_vertical_in_view(1, false);
                true
            }
            KeyCode::Char('k') => {
                self.step_vertical_in_view(-1, false);
                true
            }
            KeyCode::Char('g') => {
                if let Some(next) = Self::read_next_key_press()
                    && !next
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && next.code == KeyCode::Char('g')
                {
                    self.jump_vertical_edge_in_view(false, false);
                }
                true
            }
            KeyCode::Char('G') => {
                self.jump_vertical_edge_in_view(true, false);
                true
            }
            _ => false,
        }
    }

    /// Visual Mode (`v` char-wise and `V` line-wise) event dispatching.
    fn handle_visual_mode(
        &mut self,
        key: KeyEvent,
        mut start_row: usize,
        mut start_col: usize,
        line_wise: bool,
    ) -> Result<()> {
        if self.apply_selection_vertical_motion(key) {
            return Ok(());
        }

        if key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
            && key.code == KeyCode::Char('v')
        {
            let col = self.active_buffer().cursor_col;
            self.enter_multicursor(start_row, col);
            return Ok(());
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Ok(());
        }

        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Normal;
                self.ensure_child_preview();
            }
            KeyCode::Char('v') => {
                if !line_wise {
                    self.mode = Mode::Normal;
                    self.ensure_child_preview();
                } else {
                    self.mode = Mode::Visual {
                        start_row,
                        start_col,
                        line_wise: false,
                    };
                }
            }
            KeyCode::Char('V') => {
                if line_wise {
                    self.mode = Mode::Normal;
                    self.ensure_child_preview();
                } else {
                    self.mode = Mode::Visual {
                        start_row,
                        start_col,
                        line_wise: true,
                    };
                }
            }
            KeyCode::Char('o') => {
                std::mem::swap(&mut start_row, &mut self.active_buffer_mut().cursor_row);
                std::mem::swap(&mut start_col, &mut self.active_buffer_mut().cursor_col);
                self.active_buffer_mut().clamp_cursor_normal();
                self.mode = Mode::Visual {
                    start_row,
                    start_col,
                    line_wise,
                };
            }
            KeyCode::Char('h') if !line_wise => {
                let col = self.active_buffer().cursor_col;
                self.active_buffer_mut().cursor_col = col.saturating_sub(1);
            }
            KeyCode::Char('l') if !line_wise => {
                if let Some(line) = self.active_buffer().current_line() {
                    let max_c = line.text.chars().count().saturating_sub(1);
                    let next = (self.active_buffer().cursor_col + 1).min(max_c);
                    self.active_buffer_mut().cursor_col = next;
                }
            }
            code @ (KeyCode::Char('w')
            | KeyCode::Char('b')
            | KeyCode::Char('e')
            | KeyCode::Char('0')
            | KeyCode::Char('$')
            | KeyCode::Char('f')
            | KeyCode::Char('F')
            | KeyCode::Char('t')
            | KeyCode::Char('T')
            | KeyCode::Char('n')
            | KeyCode::Char('N'))
                if !line_wise =>
            {
                self.apply_horizontal_motion(code);
            }
            op @ (KeyCode::Char('d')
            | KeyCode::Char('x')
            | KeyCode::Char('c')
            | KeyCode::Char('s')
            | KeyCode::Char('y')) => {
                self.apply_visual_operator(op, start_row, start_col, line_wise);
            }
            _ => {}
        }
        Ok(())
    }

    /// Multicursor Mode (`Ctrl-v`): simultaneous independent cursors across rows, with optional
    /// per-cursor visual selection (`v`) and Vim motions/operators.
    fn handle_multicursor_mode(
        &mut self,
        key: KeyEvent,
        mut anchor_row: usize,
        mut cursors: Vec<(usize, usize, Option<usize>)>,
        mut primary_idx: usize,
        mut dollar_end: bool,
        mut target_col: usize,
    ) -> Result<()> {
        if self.apply_selection_vertical_motion(key) {
            let (new_cursors, new_primary) =
                self.sync_multicursor_rows(anchor_row, &cursors, dollar_end, target_col);
            let cur_row = self.active_buffer().cursor_row;
            if let Some(&(p_row, p_col, _)) = new_cursors.get(new_primary)
                && p_row == cur_row
            {
                self.active_buffer_mut().cursor_col = p_col;
            }
            self.mode = Mode::Multicursor {
                anchor_row,
                cursors: new_cursors,
                primary_idx: new_primary,
                dollar_end,
                target_col,
            };
            return Ok(());
        }

        let has_ctrl_alt = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);

        match key.code {
            KeyCode::Esc => {
                self.active_buffer_mut().clamp_cursor_normal();
                self.mode = Mode::Normal;
                self.sync_cursor_to_filtered_view(false);
                return Ok(());
            }
            KeyCode::Char('v')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.active_buffer_mut().clamp_cursor_normal();
                self.mode = Mode::Normal;
                self.sync_cursor_to_filtered_view(false);
                return Ok(());
            }
            KeyCode::Char('v') if !has_ctrl_alt => {
                if !cursors.is_empty() {
                    let any_selected = cursors.iter().any(|(_, _, a)| a.is_some());
                    for (_, col, sel_anchor) in &mut cursors {
                        *sel_anchor = if any_selected { None } else { Some(*col) };
                    }
                }
            }
            KeyCode::Char('V') if !has_ctrl_alt => {
                self.mode = Mode::Visual {
                    start_row: anchor_row,
                    start_col: target_col,
                    line_wise: true,
                };
                return Ok(());
            }
            KeyCode::Char('o') if !has_ctrl_alt => {
                let mut cur_row = self.active_buffer().cursor_row;
                std::mem::swap(&mut anchor_row, &mut cur_row);
                self.active_buffer_mut().cursor_row = cur_row;
                let any_selected = cursors.iter().any(|(_, _, a)| a.is_some());
                if any_selected {
                    for (_, col, sel_anchor) in &mut cursors {
                        if let Some(a) = sel_anchor {
                            std::mem::swap(col, a);
                        }
                    }
                }
                if let Some(idx) = cursors.iter().position(|&(r, _, _)| r == cur_row) {
                    primary_idx = idx;
                    self.sync_primary_multicursor(&cursors, primary_idx, &mut target_col);
                } else {
                    self.active_buffer_mut().clamp_cursor_normal();
                }
            }
            code @ (KeyCode::Char('h')
            | KeyCode::Char('l')
            | KeyCode::Char('w')
            | KeyCode::Char('b')
            | KeyCode::Char('e')
            | KeyCode::Char('0')
            | KeyCode::Char('$')
            | KeyCode::Char('f')
            | KeyCode::Char('F')
            | KeyCode::Char('t')
            | KeyCode::Char('T')
            | KeyCode::Char('n')
            | KeyCode::Char('N'))
                if !has_ctrl_alt =>
            {
                if let Some(motion) = self.read_line_motion(code, true) {
                    self.apply_multicursor_line_motion(
                        motion,
                        &mut cursors,
                        primary_idx,
                        &mut dollar_end,
                        &mut target_col,
                    );
                }
            }
            KeyCode::Char('r') if !has_ctrl_alt => {
                if let Some(next) = Self::read_next_key_press()
                    && !next
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && let KeyCode::Char(repl) = next.code
                {
                    self.apply_multicursor_replace(
                        anchor_row,
                        cursors,
                        primary_idx,
                        target_col,
                        repl,
                    );
                    return Ok(());
                }
            }
            op @ (KeyCode::Char('i')
            | KeyCode::Char('a')
            | KeyCode::Char('I')
            | KeyCode::Char('A'))
                if !has_ctrl_alt =>
            {
                self.apply_multicursor_insert_entry(op, &cursors, primary_idx);
                return Ok(());
            }
            op @ (KeyCode::Char('x') | KeyCode::Char('s')) if !has_ctrl_alt => {
                let is_change = op == KeyCode::Char('s');
                let any_selected = cursors.iter().any(|(_, _, a)| a.is_some());
                self.apply_multicursor_range_edit(
                    anchor_row,
                    &mut cursors,
                    primary_idx,
                    &mut target_col,
                    is_change,
                    |text, col, sel_anchor| {
                        if any_selected {
                            sel_anchor.map(|a| {
                                let r = per_cursor_selection_range(
                                    a,
                                    col,
                                    text.chars().count(),
                                );
                                (r.start, r.end)
                            })
                        } else {
                            Some((col, col + 1))
                        }
                    },
                );
                return Ok(());
            }
            op @ (KeyCode::Char('D') | KeyCode::Char('C')) if !has_ctrl_alt => {
                let is_change = op == KeyCode::Char('C');
                self.apply_multicursor_range_edit(
                    anchor_row,
                    &mut cursors,
                    primary_idx,
                    &mut target_col,
                    is_change,
                    |_text, col, sel_anchor| {
                        let start = sel_anchor.map_or(col, |a| a.min(col));
                        Some((start, usize::MAX))
                    },
                );
                return Ok(());
            }
            op @ (KeyCode::Char('d') | KeyCode::Char('c')) if !has_ctrl_alt => {
                let is_change = op == KeyCode::Char('c');
                if cursors.is_empty() {
                    self.set_status("Cannot modify '.' entry");
                    self.active_buffer_mut().clamp_cursor_normal();
                    self.mode = Mode::Normal;
                    return Ok(());
                }
                if cursors.iter().any(|(_, _, a)| a.is_some()) {
                    self.apply_multicursor_range_edit(
                        anchor_row,
                        &mut cursors,
                        primary_idx,
                        &mut target_col,
                        is_change,
                        |text, col, sel_anchor| {
                            sel_anchor.map(|a| {
                                let r = per_cursor_selection_range(
                                    a,
                                    col,
                                    text.chars().count(),
                                );
                                (r.start, r.end)
                            })
                        },
                    );
                    return Ok(());
                }
                if let Some(next) = Self::read_next_key_press()
                    && !next
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                {
                    if next.code == KeyCode::Char('d') && !is_change {
                        self.apply_multicursor_delete_lines(&cursors);
                        return Ok(());
                    }
                    if next.code == KeyCode::Char('c') && is_change {
                        self.apply_multicursor_range_edit(
                            anchor_row,
                            &mut cursors,
                            primary_idx,
                            &mut target_col,
                            true,
                            |_, _, _| Some((0, usize::MAX)),
                        );
                        return Ok(());
                    }
                    if let Some(motion) = self.read_line_motion(next.code, true) {
                        self.apply_multicursor_motion_operator(
                            anchor_row,
                            &mut cursors,
                            primary_idx,
                            &mut target_col,
                            is_change,
                            motion,
                        );
                        return Ok(());
                    }
                }
            }
            _ => {}
        }

        self.mode = Mode::Multicursor {
            anchor_row,
            cursors,
            primary_idx,
            dollar_end,
            target_col,
        };
        Ok(())
    }

    /// Enter `Mode::Multicursor` across all editable rows between `anchor_row` and the active row.
    fn enter_multicursor(&mut self, anchor_row: usize, target_col: usize) {
        let cur_row = self.active_buffer().cursor_row;
        let (rows, primary_idx) = self.collect_editable_span_rows(anchor_row, cur_row);
        let cursors: Vec<(usize, usize, Option<usize>)> = rows
            .into_iter()
            .map(|r| {
                let max_c = self.active_buffer().lines[r]
                    .text
                    .chars()
                    .count()
                    .saturating_sub(1);
                (r, target_col.min(max_c), None)
            })
            .collect();
        if let Some(&(p_row, p_col, _)) = cursors.get(primary_idx)
            && p_row == cur_row
        {
            self.active_buffer_mut().cursor_col = p_col;
        }
        self.mode = Mode::Multicursor {
            anchor_row,
            cursors,
            primary_idx,
            dollar_end: false,
            target_col,
        };
    }

    /// Rebuild `cursors` for the current `anchor_row..=cursor_row` span while preserving existing
    /// per-row cursor columns and initializing newly added rows from `target_col`/`dollar_end`.
    fn sync_multicursor_rows(
        &self,
        anchor_row: usize,
        existing: &[(usize, usize, Option<usize>)],
        dollar_end: bool,
        target_col: usize,
    ) -> (Vec<(usize, usize, Option<usize>)>, usize) {
        let cur_row = self.active_buffer().cursor_row;
        let (rows, primary_idx) = self.collect_editable_span_rows(anchor_row, cur_row);
        let selection_active = existing.iter().any(|(_, _, a)| a.is_some());
        let fallback_anchor = existing
            .iter()
            .find_map(|&(_, _, a)| a)
            .unwrap_or(target_col);

        let cursors = rows
            .into_iter()
            .map(|r| {
                if let Some(&prev) = existing.iter().find(|&&(er, _, _)| er == r) {
                    prev
                } else {
                    let max_c = self.active_buffer().lines[r]
                        .text
                        .chars()
                        .count()
                        .saturating_sub(1);
                    let col = if dollar_end {
                        max_c
                    } else {
                        target_col.min(max_c)
                    };
                    let sel_anchor = selection_active.then_some(fallback_anchor.min(max_c));
                    (r, col, sel_anchor)
                }
            })
            .collect();
        (cursors, primary_idx)
    }

    /// Sync the active buffer's cursor position and `target_col` with `cursors[primary_idx]`.
    fn sync_primary_multicursor(
        &mut self,
        cursors: &[(usize, usize, Option<usize>)],
        primary_idx: usize,
        target_col: &mut usize,
    ) {
        if let Some(&(p_row, p_col, _)) = cursors.get(primary_idx) {
            *target_col = p_col;
            if p_row < self.active_buffer().lines.len() {
                self.active_buffer_mut().cursor_row = p_row;
                self.active_buffer_mut().cursor_col = p_col;
            }
        }
    }

    /// Parse a single-line motion key (`w`, `e`, `b`, `0`, `$`, `f`/`F`/`t`/`T`, `n`, `N`,
    /// and optionally `h`/`l`), recording `f`/`F`/`t`/`T` targets for `n`/`N` repeats.
    fn read_line_motion(&mut self, code: KeyCode, allow_hl: bool) -> Option<LineMotion> {
        match code {
            KeyCode::Char('h') if allow_hl => Some(LineMotion::Left),
            KeyCode::Char('l') if allow_hl => Some(LineMotion::Right),
            KeyCode::Char('0') => Some(LineMotion::StartOfLine),
            KeyCode::Char('$') => Some(LineMotion::EndOfLine),
            KeyCode::Char('w') => Some(LineMotion::WordForward),
            KeyCode::Char('e') => Some(LineMotion::WordEnd),
            KeyCode::Char('b') => Some(LineMotion::WordBackward),
            KeyCode::Char(k @ ('f' | 'F' | 't' | 'T')) => {
                let next = Self::read_next_key_press()?;
                if next
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                {
                    return None;
                }
                let KeyCode::Char(target_ch) = next.code else {
                    return None;
                };
                let kind = match k {
                    'f' => CharFindKind::Forward,
                    'F' => CharFindKind::Backward,
                    't' => CharFindKind::TillForward,
                    'T' => CharFindKind::TillBackward,
                    _ => unreachable!(),
                };
                let find = CharFind {
                    kind,
                    ch: target_ch,
                };
                self.last_char_find = Some(find);
                self.last_repeat_target = Some(RepeatTarget::CharFind);
                Some(LineMotion::CharFind(find))
            }
            KeyCode::Char('n') => self.last_char_find.map(LineMotion::CharFind),
            KeyCode::Char('N') => self.last_char_find.map(|find| {
                LineMotion::CharFind(CharFind {
                    kind: find.kind.reversed(),
                    ch: find.ch,
                })
            }),
            _ => None,
        }
    }

    /// Apply `motion` independently to every tracked cursor in `Mode::Multicursor`.
    fn apply_multicursor_line_motion(
        &mut self,
        motion: LineMotion,
        cursors: &mut [(usize, usize, Option<usize>)],
        primary_idx: usize,
        dollar_end: &mut bool,
        target_col: &mut usize,
    ) {
        *dollar_end = matches!(motion, LineMotion::EndOfLine);
        let lines = &self.active_buffer().lines;
        for (r, col, _) in cursors.iter_mut() {
            if let Some(line) = lines.get(*r) {
                *col = move_cursor_on_line(&line.text, *col, motion);
            }
        }
        self.sync_primary_multicursor(cursors, primary_idx, target_col);
    }

    /// Enter `Mode::MultiInsert` for `i` (before cursor/selection), `a` (after cursor/selection),
    /// `I` (start of each line), or `A` (end of each line).
    fn apply_multicursor_insert_entry(
        &mut self,
        op: KeyCode,
        cursors: &[(usize, usize, Option<usize>)],
        primary_idx: usize,
    ) {
        if cursors.is_empty() {
            self.set_status("Cannot modify '.' entry");
            self.active_buffer_mut().clamp_cursor_normal();
            self.mode = Mode::Normal;
            return;
        }
        self.push_undo_snapshot();
        let insert_cursors: Vec<(usize, usize)> = cursors
            .iter()
            .map(|&(r, col, sel_anchor)| {
                let len = self.active_buffer().lines[r].text.chars().count();
                let insert_col = match op {
                    KeyCode::Char('I') => 0,
                    KeyCode::Char('A') => len,
                    KeyCode::Char('i') => sel_anchor.map_or(col, |a| a.min(col)).min(len),
                    KeyCode::Char('a') => {
                        let right = sel_anchor.map_or(col, |a| a.max(col));
                        (right + 1).min(len)
                    }
                    _ => col.min(len),
                };
                (r, insert_col)
            })
            .collect();
        self.enter_multi_insert(insert_cursors, primary_idx);
    }

    /// Transition into `Mode::MultiInsert` and synchronize buffer cursor with `primary_idx`.
    fn enter_multi_insert(&mut self, cursors: Vec<(usize, usize)>, primary_idx: usize) {
        let p_idx = primary_idx.min(cursors.len().saturating_sub(1));
        if let Some(&(p_row, p_col)) = cursors.get(p_idx) {
            self.active_buffer_mut().cursor_row = p_row;
            self.active_buffer_mut().cursor_col = p_col;
        }
        self.mode = Mode::MultiInsert {
            cursors,
            primary_idx: p_idx,
        };
    }

    /// Delete or change per-row character slices computed by `compute_range` across all cursors.
    fn apply_multicursor_range_edit<F>(
        &mut self,
        anchor_row: usize,
        cursors: &mut Vec<(usize, usize, Option<usize>)>,
        primary_idx: usize,
        target_col: &mut usize,
        is_change: bool,
        mut compute_range: F,
    ) where
        F: FnMut(&str, usize, Option<usize>) -> Option<(usize, usize)>,
    {
        if cursors.is_empty() {
            self.set_status("Cannot modify '.' entry");
            self.active_buffer_mut().clamp_cursor_normal();
            self.mode = Mode::Normal;
            return;
        }

        self.push_undo_snapshot();
        let mut insert_cursors = Vec::with_capacity(cursors.len());

        for (r, col, sel_anchor) in cursors.iter_mut() {
            if let Some(line) = self.active_buffer_mut().lines.get_mut(*r) {
                let chars: Vec<char> = line.text.chars().collect();
                let new_col = if let Some((s, e)) = compute_range(&line.text, *col, *sel_anchor) {
                    let start = s.min(chars.len());
                    let end = e.min(chars.len()).max(start);
                    if start < end {
                        let mut new_chars = chars[..start].to_vec();
                        new_chars.extend_from_slice(&chars[end..]);
                        line.text = new_chars.into_iter().collect();
                    }
                    let new_len = line.text.chars().count();
                    if is_change {
                        start.min(new_len)
                    } else {
                        start.min(new_len.saturating_sub(1))
                    }
                } else if is_change {
                    (*col).min(chars.len())
                } else {
                    (*col).min(chars.len().saturating_sub(1))
                };
                *col = new_col;
            }
            *sel_anchor = None;
            insert_cursors.push((*r, *col));
        }

        if is_change {
            self.enter_multi_insert(insert_cursors, primary_idx);
        } else {
            self.sync_primary_multicursor(cursors, primary_idx, target_col);
            self.mode = Mode::Multicursor {
                anchor_row,
                cursors: std::mem::take(cursors),
                primary_idx,
                dollar_end: false,
                target_col: *target_col,
            };
        }
    }

    /// Execute `d<motion>` or `c<motion>` on the active line in Normal mode,
    /// storing any removed text in `text_clipboard` for inline `p`/`P`.
    fn apply_normal_motion_operator(&mut self, motion: LineMotion, is_change: bool) {
        if self.reject_dot_mutation() {
            return;
        }
        let cursor_col = self.active_buffer().cursor_col;
        let range = {
            let Some(line) = self.active_buffer().current_line() else {
                return;
            };
            operator_motion_range(&line.text, cursor_col, is_change, motion)
        };
        let Some((start, end)) = range else {
            return;
        };
        if start == end {
            if is_change {
                self.mode = Mode::Insert;
            }
            return;
        }

        self.push_undo_snapshot();
        if let Some(line) = self.active_buffer_mut().current_line_mut() {
            let chars: Vec<char> = line.text.chars().collect();
            let removed: String = chars[start..end].iter().collect();
            let mut new_chars = chars[..start].to_vec();
            new_chars.extend_from_slice(&chars[end..]);
            line.text = new_chars.into_iter().collect();
            self.text_clipboard = Some(removed);
            self.active_buffer_mut().cursor_col = start;
        }
        if is_change {
            self.mode = Mode::Insert;
        } else {
            self.active_buffer_mut().clamp_cursor_normal();
            self.sync_cursor_to_filtered_view(false);
        }
    }

    /// Execute `d<motion>` or `c<motion>` independently across all tracked cursors.
    fn apply_multicursor_motion_operator(
        &mut self,
        anchor_row: usize,
        cursors: &mut Vec<(usize, usize, Option<usize>)>,
        primary_idx: usize,
        target_col: &mut usize,
        is_change: bool,
        motion: LineMotion,
    ) {
        self.apply_multicursor_range_edit(
            anchor_row,
            cursors,
            primary_idx,
            target_col,
            is_change,
            |text, col, _| operator_motion_range(text, col, is_change, motion),
        );
    }

    /// Delete every row owned by `cursors` (`dd` in `Multicursor`) into clipboard and return to Normal.
    fn apply_multicursor_delete_lines(&mut self, cursors: &[(usize, usize, Option<usize>)]) {
        if cursors.is_empty() {
            self.set_status("Cannot modify '.' entry");
            self.active_buffer_mut().clamp_cursor_normal();
            self.mode = Mode::Normal;
            return;
        }
        self.push_undo_snapshot();
        let mut deleted_items = Vec::with_capacity(cursors.len());
        let lines = &self.active_buffer().lines;
        for &(r, _, _) in cursors {
            if let Some(line) = lines.get(r) {
                deleted_items.push(ClipboardItem {
                    line: line.clone(),
                    is_cut: true,
                });
            }
        }
        let mut raw_rows: Vec<usize> = cursors.iter().map(|&(r, _, _)| r).collect();
        raw_rows.sort_unstable();
        raw_rows.dedup();
        let min_row = raw_rows[0];
        for r in raw_rows.into_iter().rev() {
            if r < self.active_buffer().lines.len() {
                self.active_buffer_mut().lines.remove(r);
            }
        }
        self.clipboard = deleted_items;
        self.text_clipboard = None;
        let max_row = self.active_buffer().lines.len().saturating_sub(1);
        self.active_buffer_mut().cursor_row = min_row.min(max_row);
        self.active_buffer_mut().clamp_cursor_normal();
        self.mode = Mode::Normal;
        self.sync_cursor_to_filtered_view(false);
    }

    /// Replace the character under each cursor (or all characters in active `v` selections) with `repl`.
    fn apply_multicursor_replace(
        &mut self,
        anchor_row: usize,
        mut cursors: Vec<(usize, usize, Option<usize>)>,
        primary_idx: usize,
        mut target_col: usize,
        repl: char,
    ) {
        if cursors.is_empty() {
            self.set_status("Cannot modify '.' entry");
            self.active_buffer_mut().clamp_cursor_normal();
            self.mode = Mode::Normal;
            return;
        }

        self.push_undo_snapshot();
        for (r, col, sel_anchor) in &mut cursors {
            if let Some(line) = self.active_buffer_mut().lines.get_mut(*r) {
                let mut chars: Vec<char> = line.text.chars().collect();
                if let Some(anchor) = sel_anchor.take() {
                    let range = per_cursor_selection_range(anchor, *col, chars.len());
                    if !range.is_empty() {
                        *col = range.start;
                        for ch in &mut chars[range] {
                            *ch = repl;
                        }
                        line.text = chars.into_iter().collect();
                    }
                } else if *col < chars.len() {
                    chars[*col] = repl;
                    line.text = chars.into_iter().collect();
                }
            }
        }

        self.sync_primary_multicursor(&cursors, primary_idx, &mut target_col);
        self.mode = Mode::Multicursor {
            anchor_row,
            cursors,
            primary_idx,
            dollar_end: false,
            target_col,
        };
    }

    /// Collect non-`.` row indices in display order spanning between `start_row` and `cur_row`,
    /// together with the index matching `cur_row` (default `0`). When filtered, only visible rows
    /// are included so hidden files are never touched.
    fn collect_editable_span_rows(&self, start_row: usize, cur_row: usize) -> (Vec<usize>, usize) {
        let lines = &self.active_buffer().lines;
        if lines.is_empty() {
            return (Vec::new(), 0);
        }
        let visible = self.active_visible_row_indices();
        let s_row = start_row.min(lines.len() - 1);
        let c_row = cur_row.min(lines.len() - 1);
        let rows: Vec<usize> = if let (Some(sp), Some(cp)) = (
            visible.iter().position(|&r| r == s_row),
            visible.iter().position(|&r| r == c_row),
        ) {
            let (low, high) = if sp <= cp { (sp, cp) } else { (cp, sp) };
            visible[low..=high]
                .iter()
                .copied()
                .filter(|&r| !lines[r].is_current_dir)
                .collect()
        } else {
            let (low_row, high_row) = if s_row <= c_row {
                (s_row, c_row)
            } else {
                (c_row, s_row)
            };
            (low_row..=high_row)
                .filter(|&r| !lines[r].is_current_dir)
                .collect()
        };
        let primary_idx = rows.iter().position(|&r| r == c_row).unwrap_or(0);
        (rows, primary_idx)
    }

    /// Execute `d`/`x`/`c`/`s`/`y` on the current Visual selection (char-wise or line-wise).
    fn apply_visual_operator(
        &mut self,
        op: KeyCode,
        start_row: usize,
        start_col: usize,
        line_wise: bool,
    ) {
        if self.active_buffer().lines.is_empty() {
            self.mode = Mode::Normal;
            return;
        }

        let max_row = self.active_buffer().lines.len() - 1;
        let cur_row = self.active_buffer().cursor_row.min(max_row);
        let cur_col = self.active_buffer().cursor_col;
        let s_row = start_row.min(max_row);
        let (low_row, high_row) = if s_row <= cur_row {
            (s_row, cur_row)
        } else {
            (cur_row, s_row)
        };

        let is_yank = op == KeyCode::Char('y');
        let is_change = matches!(op, KeyCode::Char('c') | KeyCode::Char('s'));

        // Single-line character-wise Visual mode edits/yanks the selected characters
        if !line_wise && low_row == high_row {
            if self.active_buffer().lines[low_row].is_current_dir {
                self.set_status("Cannot modify or yank '.' entry");
                self.mode = Mode::Normal;
                return;
            }
            let line_len = self.active_buffer().lines[low_row].text.chars().count();
            let range = visual_char_range_for_row(
                start_row,
                start_col,
                cur_row,
                cur_col,
                false,
                low_row,
                line_len,
            )
            .unwrap_or(0..0);

            if is_yank {
                let chars: Vec<char> = self.active_buffer().lines[low_row].text.chars().collect();
                let yanked: String = chars[range.clone()].iter().collect();
                let char_len = yanked.chars().count();
                self.text_clipboard = Some(yanked);
                self.active_buffer_mut().cursor_col = range.start;
                self.active_buffer_mut().clamp_cursor_normal();
                self.set_status(format!("Yanked {} chars", char_len));
                self.mode = Mode::Normal;
                self.ensure_child_preview();
            } else if range.is_empty() && !is_change {
                self.active_buffer_mut().clamp_cursor_normal();
                self.mode = Mode::Normal;
                self.ensure_child_preview();
            } else {
                self.push_undo_snapshot();
                let chars: Vec<char> = self.active_buffer().lines[low_row].text.chars().collect();
                let removed: String = chars[range.clone()].iter().collect();
                let mut new_chars = chars[..range.start].to_vec();
                new_chars.extend_from_slice(&chars[range.end..]);
                self.text_clipboard = Some(removed);
                self.active_buffer_mut().lines[low_row].text = new_chars.into_iter().collect();
                self.active_buffer_mut().cursor_col = range.start;
                if is_change {
                    self.mode = Mode::Insert;
                } else {
                    self.active_buffer_mut().clamp_cursor_normal();
                    self.mode = Mode::Normal;
                    self.sync_cursor_to_filtered_view(false);
                }
            }
            return;
        }

        // Line-wise or multi-line Visual mode operates on whole visible directory entries (excluding `.`)
        let (target_rows, _) = self.collect_editable_span_rows(s_row, cur_row);
        let Some(&first_row) = target_rows.first() else {
            self.set_status("Cannot modify or yank '.' entry");
            self.mode = Mode::Normal;
            self.ensure_child_preview();
            return;
        };

        if is_yank {
            self.clipboard = target_rows
                .iter()
                .map(|&r| ClipboardItem {
                    line: self.active_buffer().lines[r].clone(),
                    is_cut: false,
                })
                .collect();
            self.text_clipboard = None;
            self.active_buffer_mut().cursor_row = first_row;
            self.active_buffer_mut().clamp_cursor_normal();
            self.set_status(format!("{} lines yanked", self.clipboard.len()));
            self.mode = Mode::Normal;
            self.ensure_child_preview();
        } else {
            self.push_undo_snapshot();
            let deleted_items: Vec<ClipboardItem> = target_rows
                .iter()
                .map(|&r| ClipboardItem {
                    line: self.active_buffer().lines[r].clone(),
                    is_cut: true,
                })
                .collect();
            let mut del_rows = target_rows;
            del_rows.sort_unstable();
            del_rows.dedup();
            let min_raw_row = del_rows[0];
            for r in del_rows.into_iter().rev() {
                if r < self.active_buffer().lines.len() {
                    self.active_buffer_mut().lines.remove(r);
                }
            }
            self.clipboard = deleted_items;
            self.text_clipboard = None;

            if is_change {
                let insert_at = min_raw_row.min(self.active_buffer().lines.len());
                self.active_buffer_mut()
                    .lines
                    .insert(insert_at, BufferLine::new_empty());
                self.active_buffer_mut().cursor_row = insert_at;
                self.active_buffer_mut().cursor_col = 0;
                self.mode = Mode::Insert;
            } else {
                self.active_buffer_mut().cursor_row =
                    min_raw_row.min(self.active_buffer().lines.len().saturating_sub(1));
                self.mode = Mode::Normal;
                self.sync_cursor_to_filtered_view(false);
            }
        }
    }

    /// Command Mode (:w, :q, :d, :!cmd, :sh, etc.).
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
            KeyCode::Char('w')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                Self::pop_last_word(&mut input);
                self.mode = Mode::Command { input };
            }
            KeyCode::Char('u')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                input.clear();
                self.mode = Mode::Command { input };
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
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

    /// Collect diffs from ALL modified open and stashed directories and compute combined plan.
    fn collect_all_diffs(&self) -> Result<FsPlan> {
        let mut combined_actions = Vec::new();
        let mut seen_dirs: HashSet<PathBuf> = HashSet::new();

        for col in self.all_open_columns().chain(self.stashed_buffers.values()) {
            if col.is_dirty() {
                if !seen_dirs.insert(col.current_dir.clone()) {
                    anyhow::bail!(
                        "Error: directory '{}' has conflicting unsaved edits in multiple open panes; save or discard one first",
                        col.current_dir.display()
                    );
                }
                let actions = compute_diff_actions(&col.current_dir, &col.baseline, &col.lines)?;
                combined_actions.extend(actions);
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

        if trimmed == "e" || trimmed == "edit" {
            self.handle_edit_folder_command(None)?;
            return Ok(());
        }
        if let Some(arg) = trimmed
            .strip_prefix("e")
            .filter(|r| r.starts_with(char::is_whitespace))
            .or_else(|| {
                trimmed
                    .strip_prefix("edit")
                    .filter(|r| r.starts_with(char::is_whitespace))
            })
        {
            self.handle_edit_folder_command(Some(arg))?;
            return Ok(());
        }

        if trimmed == "trash" || trimmed == "tr" {
            self.handle_trash_command()?;
            return Ok(());
        }
        if trimmed
            .strip_prefix("trash")
            .is_some_and(|r| r.starts_with(char::is_whitespace))
            || trimmed
                .strip_prefix("tr")
                .is_some_and(|r| r.starts_with(char::is_whitespace))
        {
            self.set_status("Error: usage :trash (or :tr)");
            self.mode = Mode::Normal;
            return Ok(());
        }

        if matches!(trimmed, "bm" | "bookmarks" | "bookmark") {
            self.open_bookmark_modal();
            return Ok(());
        }
        if trimmed
            .strip_prefix("bm")
            .is_some_and(|r| r.starts_with(char::is_whitespace))
            || trimmed
                .strip_prefix("bookmarks")
                .is_some_and(|r| r.starts_with(char::is_whitespace))
            || trimmed
                .strip_prefix("bookmark")
                .is_some_and(|r| r.starts_with(char::is_whitespace))
        {
            self.set_status("Error: usage :bm");
            self.mode = Mode::Normal;
            return Ok(());
        }

        if let Some(res) = Self::parse_close_group_cmd(trimmed) {
            match res {
                Ok((target_num, force)) => {
                    let target_idx = match target_num {
                        Some(n) if n >= 1 && n <= self.group_slots.len() => n - 1,
                        Some(n) => {
                            self.set_status(format!(
                                "Error: invalid group number {} (open: 1..={})",
                                n,
                                self.group_slots.len()
                            ));
                            self.mode = Mode::Normal;
                            return Ok(());
                        }
                        None => self.active_group,
                    };
                    self.close_group_at(target_idx, force);
                }
                Err(msg) => {
                    self.set_status(msg);
                    self.mode = Mode::Normal;
                }
            }
            return Ok(());
        }

        if trimmed == "find" {
            self.open_find_modal(FindFilter::All, String::new());
            return Ok(());
        }
        if let Some(query_rest) = trimmed
            .strip_prefix("find")
            .filter(|r| r.starts_with(char::is_whitespace))
        {
            self.open_find_modal(FindFilter::All, query_rest.trim().to_string());
            return Ok(());
        }

        match trimmed {
            // :d / :diff to inspect pending filesystem changes without committing
            "d" | "diff" => {
                let plan = self.collect_all_diffs()?;
                if plan.is_empty() {
                    self.set_status("No pending changes across any directory");
                    self.mode = Mode::Normal;
                } else {
                    self.pending_plan = Some(plan);
                    self.mode = Mode::DiffModal { scroll: 0 };
                }
            }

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
                let dirty_count = self.dirty_dir_count();
                if dirty_count > 0 {
                    let noun = if dirty_count == 1 {
                        "directory has"
                    } else {
                        "directories have"
                    };
                    self.set_status(format!(
                        "{} {} unsaved edits! Use :w to save or :q! to force quit.",
                        dirty_count, noun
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

    /// Live active-pane filter Mode (`/pattern`): narrows visible rows on every keystroke.
    fn handle_search_mode(&mut self, key: KeyEvent, mut input: String) -> Result<()> {
        let on_dot = self
            .active_buffer()
            .current_line()
            .is_some_and(|l| l.is_current_dir);
        let mut updated = false;

        match key.code {
            KeyCode::Esc => {
                self.active_filter = None;
                self.mode = Mode::Normal;
                self.active_buffer_mut().clamp_cursor_normal();
                self.ensure_child_preview();
            }
            KeyCode::Backspace => {
                input.pop();
                updated = true;
            }
            KeyCode::Char('w')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                Self::pop_last_word(&mut input);
                updated = true;
            }
            KeyCode::Char('u')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                input.clear();
                updated = true;
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                input.push(c);
                updated = true;
            }
            KeyCode::Enter => {
                let pat = input.trim().to_string();
                if pat.is_empty() {
                    self.active_filter = None;
                    self.mode = Mode::Normal;
                    self.active_buffer_mut().clamp_cursor_normal();
                    self.ensure_child_preview();
                } else {
                    self.search_query = Some(pat.clone());
                    self.active_filter = Some(pat);
                    self.last_repeat_target = Some(RepeatTarget::Filter);
                    self.mode = Mode::Normal;
                    self.sync_cursor_to_filtered_view(on_dot);
                }
            }
            _ => {}
        }

        if updated {
            let prefer_first = !input.trim().is_empty();
            self.mode = Mode::Search { input };
            self.sync_cursor_to_filtered_view(prefer_first);
        }
        Ok(())
    }

    /// Flash Mode (`zk`): incremental screen-wide jump labels like flash.nvim.
    fn handle_flash_mode(
        &mut self,
        key: KeyEvent,
        mut input: String,
        matches: Vec<FlashMatch>,
    ) -> Result<()> {
        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Normal;
            }
            KeyCode::Backspace => {
                input.pop();
                let next_matches = self.build_flash_matches(&input);
                self.mode = Mode::Flash {
                    input,
                    matches: next_matches,
                };
            }
            KeyCode::Enter => {
                if let Some(first) = matches.first() {
                    self.jump_to_flash_match(first);
                }
                self.mode = Mode::Normal;
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                if let Some(target) = matches.iter().find(|m| m.label == Some(c)) {
                    self.jump_to_flash_match(target);
                    self.mode = Mode::Normal;
                } else {
                    input.push(c);
                    let next_matches = self.build_flash_matches(&input);
                    self.mode = Mode::Flash {
                        input,
                        matches: next_matches,
                    };
                }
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
            KeyCode::Char('w')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                Self::pop_last_word(&mut input);
                self.mode = Mode::OpenWith { input };
            }
            KeyCode::Char('u')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                input.clear();
                self.mode = Mode::OpenWith { input };
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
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

    /// Range of column indices currently visible in the active group's pane budget.
    pub fn visible_col_range(&self) -> std::ops::Range<usize> {
        Self::group_visible_range(
            self.columns.len(),
            self.view_offset,
            self.active_group_budget(),
        )
    }

    /// Fold a string with full Unicode case folding paired with original character indices.
    fn fold_unicode_with_offsets(text: &str) -> Vec<(usize, char)> {
        let mut folded = Vec::new();
        for (orig_idx, ch) in text.chars().enumerate() {
            for uc in ch.to_uppercase() {
                for lc in uc.to_lowercase() {
                    folded.push((orig_idx, lc));
                }
            }
        }
        folded
    }

    /// Collect all case-insensitive substring spans `(col_idx, row_idx, char_col, char_len)` across visible columns,
    /// supporting multi-character Unicode case-folding (e.g. `ß` / `SS`, `İ` / `i\u{0307}`).
    fn find_visible_matches(&self, query: &str) -> Vec<(usize, usize, usize, usize)> {
        let query_lower: Vec<char> = Self::fold_unicode_with_offsets(query)
            .into_iter()
            .map(|(_, c)| c)
            .collect();
        if query_lower.is_empty() {
            return Vec::new();
        }

        let mut results = Vec::new();
        for col_idx in self.visible_col_range() {
            let visible_rows: Vec<usize> = if col_idx == self.active_col
                && let Some(rows) = self.active_filtered_rows()
            {
                rows.into_iter().map(|r| r.line_idx).collect()
            } else {
                (0..self.columns[col_idx].lines.len()).collect()
            };
            for row_idx in visible_rows {
                let line = &self.columns[col_idx].lines[row_idx];
                if line.is_current_dir {
                    continue;
                }
                let folded = Self::fold_unicode_with_offsets(&line.text);
                let qlen = query_lower.len();
                if folded.len() < qlen {
                    continue;
                }
                let mut i = 0;
                while i + qlen <= folded.len() {
                    let at_char_boundary = i == 0 || folded[i].0 != folded[i - 1].0;
                    let matched = at_char_boundary
                        && folded[i..i + qlen]
                            .iter()
                            .zip(&query_lower)
                            .all(|((_, a), b)| a == b);
                    if matched {
                        let start = folded[i].0;
                        let end = folded[i + qlen - 1].0 + 1;
                        results.push((col_idx, row_idx, start, end - start));
                        i += qlen;
                        while i < folded.len() && folded[i].0 < end {
                            i += 1;
                        }
                    } else {
                        i += 1;
                    }
                }
            }
        }
        results
    }

    /// Build `FlashMatch` targets with jump labels that do not collide with any match's next character.
    fn build_flash_matches(&self, query: &str) -> Vec<FlashMatch> {
        const FLASH_LABELS: &str = "asdfjkl;ghqwertyuiopzxcvbnmASDFJKLGHQWERTYUIOPZXCVBNM";
        if query.is_empty() {
            return Vec::new();
        }

        let raw_matches = self.find_visible_matches(query);
        let mut forbidden: HashSet<char> = HashSet::new();

        for &(col_idx, row_idx, char_col, match_len) in &raw_matches {
            if let Some(next_ch) = self.columns[col_idx].lines[row_idx]
                .text
                .chars()
                .nth(char_col + match_len)
            {
                for lc in next_ch.to_lowercase() {
                    forbidden.insert(lc);
                }
                for uc in next_ch.to_uppercase() {
                    forbidden.insert(uc);
                }
            }
        }

        let mut label_iter = FLASH_LABELS.chars().filter(|c| !forbidden.contains(c));
        raw_matches
            .into_iter()
            .map(|(col_idx, row_idx, char_col, match_len)| FlashMatch {
                col_idx,
                row_idx,
                char_col,
                match_len,
                label: label_iter.next(),
            })
            .collect()
    }

    /// Move focus and cursor directly to the selected [`FlashMatch`] target and refresh child preview.
    fn jump_to_flash_match(&mut self, m: &FlashMatch) {
        if m.col_idx != self.active_col {
            self.active_filter = None;
        }
        self.active_col = m.col_idx;
        self.active_buffer_mut().cursor_row = m.row_idx;
        self.active_buffer_mut().cursor_col = m.char_col;
        self.active_buffer_mut().clamp_cursor_normal();
        self.set_status(format!(
            "⚡ Jumped to {}",
            self.active_buffer().lines[m.row_idx].text
        ));
        self.ensure_child_preview();
    }

    /// Active query string currently filtering `self.columns[self.active_col]`, if any.
    fn current_filter_query(&self) -> Option<&str> {
        if let Mode::Search { ref input } = self.mode {
            let trimmed = input.trim();
            (!trimmed.is_empty()).then_some(trimmed)
        } else {
            self.active_filter
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        }
    }

    /// Rows currently under active `Insert` / `MultiInsert` / `Multicursor` editing so they never vanish mid-editing.
    fn pinned_filter_rows(&self) -> Vec<usize> {
        match &self.mode {
            Mode::Insert => vec![self.active_buffer().cursor_row],
            Mode::MultiInsert { cursors, .. } => cursors.iter().map(|&(r, _)| r).collect(),
            Mode::Multicursor {
                anchor_row,
                cursors,
                ..
            } => {
                let mut rows: Vec<usize> = cursors.iter().map(|&(r, _, _)| r).collect();
                if !rows.contains(anchor_row) {
                    rows.push(*anchor_row);
                }
                rows
            }
            _ => Vec::new(),
        }
    }

    /// Compute the filtered, ranked row list for the active column if a filter is active.
    fn active_filtered_rows(&self) -> Option<Vec<FilteredRow>> {
        let query = self.current_filter_query()?;
        let pinned = self.pinned_filter_rows();
        Some(compute_filtered_rows(
            &self.active_buffer().lines,
            query,
            &pinned,
        ))
    }

    /// Return ordered buffer line indices visible in the active pane (`0..len` when unfiltered).
    fn active_visible_row_indices(&self) -> Vec<usize> {
        if let Some(rows) = self.active_filtered_rows() {
            rows.into_iter().map(|r| r.line_idx).collect()
        } else {
            (0..self.active_buffer().lines.len()).collect()
        }
    }

    /// Ensure cursor stays on a valid visible row in the active (possibly filtered) pane and refresh preview.
    fn sync_cursor_to_filtered_view(&mut self, prefer_first_match: bool) {
        let visible = self.active_visible_row_indices();
        if visible.is_empty() {
            self.active_buffer_mut().clamp_cursor_normal();
            self.ensure_child_preview();
            return;
        }
        let cur = self.active_buffer().cursor_row;
        if prefer_first_match || !visible.contains(&cur) {
            let target = visible
                .iter()
                .copied()
                .find(|&r| !self.active_buffer().lines[r].is_current_dir)
                .unwrap_or(visible[0]);
            self.active_buffer_mut().cursor_row = target;
        }
        self.active_buffer_mut().clamp_cursor_normal();
        self.ensure_child_preview();
    }

    /// Move cursor by `delta` steps inside `active_visible_row_indices()`.
    fn step_vertical_in_view(&mut self, delta: isize, update_preview: bool) {
        let visible = self.active_visible_row_indices();
        if visible.is_empty() {
            return;
        }
        let cur = self.active_buffer().cursor_row;
        let cur_pos = visible.iter().position(|&r| r == cur).unwrap_or(0);
        let next_pos = if delta >= 0 {
            (cur_pos + delta as usize).min(visible.len() - 1)
        } else {
            cur_pos.saturating_sub(delta.unsigned_abs())
        };
        self.active_buffer_mut().cursor_row = visible[next_pos];
        self.active_buffer_mut().clamp_cursor_normal();
        if update_preview {
            self.ensure_child_preview();
        }
    }

    /// Jump cursor to the top (`to_bottom == false`) or bottom (`true`) visible row.
    fn jump_vertical_edge_in_view(&mut self, to_bottom: bool, update_preview: bool) {
        let visible = self.active_visible_row_indices();
        let Some(&target) = (if to_bottom {
            visible.last()
        } else {
            visible.first()
        }) else {
            return;
        };
        self.active_buffer_mut().cursor_row = target;
        self.active_buffer_mut().clamp_cursor_normal();
        if update_preview {
            self.ensure_child_preview();
        }
    }

    /// Repeat whichever search was used most recently (`f`/`F`/`t`/`T` char-find vs. `/` filter).
    fn repeat_last_search_or_find(&mut self, forward: bool) {
        match self.last_repeat_target {
            Some(RepeatTarget::CharFind) => {
                self.apply_horizontal_motion(KeyCode::Char(if forward { 'n' } else { 'N' }));
            }
            Some(RepeatTarget::Filter) | None => {
                self.step_filtered_match(forward);
            }
        }
    }

    /// Step to next/prev matched entry in the filtered active pane (re-applying `search_query` if cleared).
    fn step_filtered_match(&mut self, forward: bool) {
        self.last_repeat_target = Some(RepeatTarget::Filter);
        let reapplied = self.active_filter.is_none();
        if reapplied {
            let Some(query) = self.search_query.clone() else {
                self.set_status("No previous search query");
                return;
            };
            self.active_filter = Some(query);
        }

        let visible = self.active_visible_row_indices();
        let matches_only: Vec<usize> = visible
            .into_iter()
            .filter(|&r| !self.active_buffer().lines[r].is_current_dir)
            .collect();
        if matches_only.is_empty() {
            self.active_buffer_mut().cursor_row = 0;
            self.active_buffer_mut().clamp_cursor_normal();
            self.ensure_child_preview();
            if let Some(q) = self.active_filter.as_deref() {
                self.set_status(format!("Pattern not found: {}", q));
            }
            return;
        }

        let cur = self.active_buffer().cursor_row;
        let next_row = if reapplied {
            if forward {
                matches_only[0]
            } else {
                *matches_only.last().unwrap()
            }
        } else if let Some(pos) = matches_only.iter().position(|&r| r == cur) {
            let next_pos = if forward {
                (pos + 1) % matches_only.len()
            } else if pos == 0 {
                matches_only.len() - 1
            } else {
                pos - 1
            };
            matches_only[next_pos]
        } else if forward {
            matches_only[0]
        } else {
            *matches_only.last().unwrap()
        };

        self.move_cursor_row(next_row);
    }

    /// Jump to the next (`forward = true`) or previous (`forward = false`) match across all visible columns.
    #[cfg_attr(not(test), allow(dead_code))]
    fn jump_to_match(&mut self, query: &str, forward: bool) {
        let raw = self.find_visible_matches(query);
        if raw.is_empty() {
            self.set_status(format!("Pattern not found: {}", query));
            return;
        }

        // Deduplicate to at most one entry per `(col_idx, row_idx)` keeping first char offset
        let mut line_matches: Vec<(usize, usize, usize)> = Vec::new();
        for (c, r, ch, _) in raw {
            if line_matches
                .last()
                .is_none_or(|&(lc, lr, _)| (lc, lr) != (c, r))
            {
                line_matches.push((c, r, ch));
            }
        }

        let cur = (self.active_col, self.active_buffer().cursor_row);
        let chosen = if forward {
            line_matches
                .iter()
                .find(|&&(c, r, _)| (c, r) > cur)
                .copied()
                .unwrap_or(line_matches[0])
        } else {
            line_matches
                .iter()
                .rfind(|&&(c, r, _)| (c, r) < cur)
                .copied()
                .unwrap_or(*line_matches.last().unwrap())
        };

        if chosen.0 != self.active_col {
            self.active_filter = None;
        }
        self.active_col = chosen.0;
        self.active_buffer_mut().cursor_row = chosen.1;
        self.active_buffer_mut().cursor_col = chosen.2;
        self.active_buffer_mut().clamp_cursor_normal();
        self.set_status(format!("Match: {}", self.active_buffer().lines[chosen.1].text));
        self.ensure_child_preview();
    }

    /// Route a pending `FsPlan` through archive mismatch prompts, deletion confirmation, or direct execution.
    /// Deletions inside XDG Trash `files/` are permanent and always prompt with the diff warning.
    fn commit_or_prompt_plan(
        &mut self,
        plan: FsPlan,
        force: bool,
        quit_after: bool,
        terminal: Option<&mut Terminal>,
    ) -> Result<()> {
        let trash_dir = self.active_trash_files_dir();
        let has_trash_deletions = plan.has_trash_deletions(&trash_dir);
        let has_perm_archive_removals =
            plan.has_permanent_archive_removals(self.config.trash_deletes, &trash_dir);
        if plan.is_empty() {
            self.quit_after_confirm = false;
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
        } else if has_trash_deletions
            || ((plan.has_deletions() || has_perm_archive_removals)
                && self.config.confirm_diff
                && !force)
        {
            self.pending_plan = Some(plan);
            self.quit_after_confirm = quit_after;
            self.mode = Mode::ConfirmModal { scroll: 0 };
        } else {
            self.quit_after_confirm = false;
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
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
        {
            match key.code {
                KeyCode::Char('n') => {
                    self.mode = Mode::ArchiveChoiceModal {
                        selected: (selected + 1) % 3,
                        force,
                    };
                    return Ok(());
                }
                KeyCode::Char('p') => {
                    let prev = if selected == 0 { 2 } else { selected - 1 };
                    self.mode = Mode::ArchiveChoiceModal {
                        selected: prev,
                        force,
                    };
                    return Ok(());
                }
                _ => return Ok(()),
            }
        }
        if key.modifiers.contains(KeyModifiers::ALT) {
            return Ok(());
        }
        let choice_opt = match key.code {
            KeyCode::Char('1') => Some(ArchiveResolutionChoice::Convert),
            KeyCode::Char('2') => Some(ArchiveResolutionChoice::Wrap),
            KeyCode::Char('r') => Some(ArchiveResolutionChoice::PlainRename),
            KeyCode::Char('j') | KeyCode::Down => {
                self.mode = Mode::ArchiveChoiceModal {
                    selected: (selected + 1) % 3,
                    force,
                };
                return Ok(());
            }
            KeyCode::Char('k') | KeyCode::Up => {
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
            plan.resolve_next_archive_mismatch(choice)?;
            let quit_after = self.quit_after_confirm;
            self.commit_or_prompt_plan(plan, force, quit_after, Some(terminal))?;
        }

        Ok(())
    }

    /// Clamp and advance a scroll offset by `delta` within `[0..=max_scroll]`.
    fn advance_scroll(scroll: usize, delta: isize, max_scroll: usize) -> usize {
        if delta >= 0 {
            scroll.saturating_add(delta as usize).min(max_scroll)
        } else {
            scroll.saturating_sub(delta.unsigned_abs()).min(max_scroll)
        }
    }

    /// Clamp and advance modal scroll offset by `delta` lines within `self.pending_plan`.
    fn scroll_plan_modal(&self, scroll: usize, delta: isize, terminal: &Terminal) -> usize {
        let Some(plan) = self.pending_plan.as_ref() else {
            return 0;
        };
        if plan.is_empty() {
            return 0;
        }
        let has_trash_warning = plan.has_trash_deletions(&self.active_trash_files_dir());
        let max_scroll = terminal.plan_modal_max_scroll_with_warning(plan.len(), has_trash_warning);
        Self::advance_scroll(scroll, delta, max_scroll)
    }

    /// Parse `:close[!] [num]`, `:clo[!] [num]`, or `:bd[!] [num]` split-close commands.
    fn parse_close_group_cmd(trimmed: &str) -> Option<std::result::Result<(Option<usize>, bool), String>> {
        for (cmd, force) in [
            ("close!", true),
            ("close", false),
            ("clo!", true),
            ("clo", false),
            ("bd!", true),
            ("bd", false),
        ] {
            if trimmed == cmd {
                return Some(Ok((None, force)));
            }
            if let Some(rest) = trimmed.strip_prefix(cmd)
                && rest.starts_with(char::is_whitespace)
            {
                let arg = rest.trim();
                if arg.is_empty() {
                    return Some(Ok((None, force)));
                }
                if !arg.chars().all(|c| c.is_ascii_digit()) {
                    return Some(Err(format!("Error: usage :{} [group_number]", cmd)));
                }
                return match arg.parse::<usize>() {
                    Ok(n) => Some(Ok((Some(n), force))),
                    Err(_) => Some(Err(format!(
                        "Error: usage :{} [group_number]",
                        cmd
                    ))),
                };
            }
        }
        None
    }

    /// Select which open `:e` folder group (`1..=4`) to close before opening a 5th split.
    fn handle_confirm_close_group_modal(
        &mut self,
        key: KeyEvent,
        groups: Vec<(String, usize)>,
        target_dir: &Path,
        focus_entry: Option<String>,
        selected: usize,
        active_idx: usize,
    ) -> Result<()> {
        if groups.is_empty() {
            self.mode = Mode::Normal;
            return Ok(());
        }
        let len = groups.len();
        let ctrl_n = key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
            && key.code == KeyCode::Char('n');
        let ctrl_p = key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
            && key.code == KeyCode::Char('p');
        let has_ctrl_alt = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);

        if matches!(key.code, KeyCode::Down) || ctrl_n || (!has_ctrl_alt && key.code == KeyCode::Char('j')) {
            self.mode = Mode::ConfirmCloseGroupModal {
                groups,
                target_dir: target_dir.to_path_buf(),
                focus_entry,
                selected: (selected + 1) % len,
                active_idx,
            };
            return Ok(());
        }
        if matches!(key.code, KeyCode::Up) || ctrl_p || (!has_ctrl_alt && key.code == KeyCode::Char('k')) {
            let prev = if selected == 0 { len - 1 } else { selected - 1 };
            self.mode = Mode::ConfirmCloseGroupModal {
                groups,
                target_dir: target_dir.to_path_buf(),
                focus_entry,
                selected: prev,
                active_idx,
            };
            return Ok(());
        }

        if has_ctrl_alt {
            return Ok(());
        }

        match key.code {
            KeyCode::Char(c @ '1'..='4') => {
                let idx = (c as usize) - ('1' as usize);
                if idx < len {
                    self.close_group_and_open(idx, target_dir, focus_entry.as_deref())?;
                }
            }
            KeyCode::Char('y') | KeyCode::Enter => {
                self.close_group_and_open(
                    selected.min(len - 1),
                    target_dir,
                    focus_entry.as_deref(),
                )?;
            }
            KeyCode::Char('n') | KeyCode::Esc | KeyCode::Char('q') => {
                self.mode = Mode::Normal;
                self.set_status("Cancelled opening split");
            }
            _ => {}
        }
        Ok(())
    }

    /// Confirmation Modal event dispatching before opening a binary, PDF, or non-text file with `l`.
    #[allow(clippy::too_many_arguments)]
    fn handle_confirm_open_modal(
        &mut self,
        key: KeyEvent,
        path: PathBuf,
        reason: String,
        editor: String,
        opener: String,
        selected: usize,
        terminal: &mut Terminal,
    ) -> Result<()> {
        let len = 3usize;
        let ctrl_n = key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
            && key.code == KeyCode::Char('n');
        let ctrl_p = key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
            && key.code == KeyCode::Char('p');
        let has_ctrl_alt = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);

        if matches!(key.code, KeyCode::Down) || ctrl_n || (!has_ctrl_alt && key.code == KeyCode::Char('j')) {
            self.mode = Mode::ConfirmOpenModal {
                path,
                reason,
                editor,
                opener,
                selected: (selected + 1) % len,
            };
            return Ok(());
        }
        if matches!(key.code, KeyCode::Up) || ctrl_p || (!has_ctrl_alt && key.code == KeyCode::Char('k')) {
            let prev = if selected == 0 { len - 1 } else { selected - 1 };
            self.mode = Mode::ConfirmOpenModal {
                path,
                reason,
                editor,
                opener,
                selected: prev,
            };
            return Ok(());
        }

        if has_ctrl_alt {
            return Ok(());
        }

        match key.code {
            KeyCode::Char('y') => {
                self.mode = Mode::Normal;
                self.open_in_editor_confirmed(&path, terminal)?;
            }
            KeyCode::Char('o') | KeyCode::Char('x') => {
                self.mode = Mode::Normal;
                self.open_path_with_system_opener(&path);
            }
            KeyCode::Enter => match selected {
                0 => {
                    self.mode = Mode::Normal;
                    self.open_in_editor_confirmed(&path, terminal)?;
                }
                1 => {
                    self.mode = Mode::Normal;
                    self.open_path_with_system_opener(&path);
                }
                _ => {
                    self.mode = Mode::Normal;
                    self.set_status("Cancelled opening file");
                }
            },
            KeyCode::Char('n') | KeyCode::Esc | KeyCode::Char('q') => {
                self.mode = Mode::Normal;
                self.set_status("Cancelled opening file");
            }
            _ => {}
        }
        Ok(())
    }

    /// Inspect columns belonging to group `g_idx`.
    fn group_columns(&self, g_idx: usize) -> &[DirectoryBuffer] {
        if g_idx == self.active_group {
            &self.columns
        } else if let Some(Some(g)) = self.group_slots.get(g_idx) {
            &g.columns
        } else {
            &[]
        }
    }

    /// Resolve `:e [folder]` argument (or folder under cursor when omitted) to a canonical directory path.
    fn resolve_edit_folder_target(&mut self, arg: Option<&str>) -> Option<PathBuf> {
        if let Some(raw_arg) = arg {
            let raw_trimmed = raw_arg.trim();
            if raw_trimmed.is_empty() {
                return self.resolve_edit_folder_target(None);
            }
            let parsed_words = split_command_words(raw_trimmed);
            let pat = if parsed_words.len() == 1 {
                parsed_words[0].as_str()
            } else {
                raw_trimmed
            };
            if pat.is_empty() {
                self.set_status("Error: folder path cannot be empty");
                return None;
            }
            let home = resolve_home_dir();
            let expanded = expand_tilde(pat, home.as_deref());
            let candidate = Path::new(&expanded);
            let joined = if candidate.is_absolute() {
                candidate.to_path_buf()
            } else {
                self.active_buffer().current_dir.join(candidate)
            };
            match std::fs::metadata(&joined) {
                Ok(meta) if meta.is_dir() => Some(joined.canonicalize().unwrap_or(joined)),
                Ok(_) => {
                    self.set_status(format!("Error: '{}' is not a directory", pat));
                    None
                }
                Err(e) => {
                    self.set_status(format!("Error: cannot open folder '{}': {}", pat, e));
                    None
                }
            }
        } else {
            if self
                .active_buffer()
                .current_line()
                .is_some_and(|l| l.is_current_dir)
            {
                return Some(self.active_buffer().current_dir.clone());
            }
            if !self
                .active_buffer()
                .current_line()
                .is_some_and(|l| l.is_dir() || l.is_symlink())
            {
                self.set_status("Error: usage :e <folder> (or place cursor on a folder)");
                return None;
            }
            let resolved = self.resolve_selected_target()?;
            if resolved.is_dir() {
                Some(resolved)
            } else {
                self.set_status("Error: usage :e <folder> (or place cursor on a folder)");
                None
            }
        }
    }

    /// Move the buffer cursor to `entry_name` when present in `buf`.
    fn focus_entry_in_buffer(buf: &mut DirectoryBuffer, entry_name: &str) -> bool {
        if let Some(pos) = buf.lines.iter().position(|l| l.clean_name() == entry_name) {
            buf.cursor_row = pos;
            buf.clamp_cursor_normal();
            true
        } else {
            false
        }
    }

    /// Open `target_dir` in a new split workspace group, or prompt to replace one of 4 open groups.
    fn open_dir_in_split_or_prompt(&mut self, target_dir: PathBuf) -> Result<()> {
        self.open_dir_in_split_or_prompt_and_focus(target_dir, None)
    }

    /// Open `target_dir` in a split workspace group (optionally focusing `focus_entry`),
    /// or prompt to replace one of 4 open groups.
    fn open_dir_in_split_or_prompt_and_focus(
        &mut self,
        target_dir: PathBuf,
        focus_entry: Option<String>,
    ) -> Result<()> {
        if self.group_slots.len() < MAX_COLUMNS {
            self.open_folder_in_new_group_and_focus(&target_dir, focus_entry.as_deref())?;
            self.mode = Mode::Normal;
        } else {
            let groups: Vec<(String, usize)> = (0..self.group_slots.len())
                .map(|g_idx| {
                    let cols = self.group_columns(g_idx);
                    let dirty = cols.iter().filter(|c| c.is_dirty()).count();
                    let dir = cols
                        .first()
                        .map(|c| c.current_dir.display().to_string())
                        .unwrap_or_else(|| format!("group {}", g_idx + 1));
                    (dir, dirty)
                })
                .collect();
            self.mode = Mode::ConfirmCloseGroupModal {
                groups,
                target_dir,
                focus_entry,
                selected: 0,
                active_idx: self.active_group,
            };
        }
        Ok(())
    }

    /// Handle `:e [folder]` / `:edit [folder]`: divide panes `[2, 2]` -> `[2, 1, 1]` -> `[1, 1, 1, 1]`,
    /// prompting to choose any of the 4 open groups to close when a 5th split is requested.
    fn handle_edit_folder_command(&mut self, arg: Option<&str>) -> Result<()> {
        let Some(target_dir) = self.resolve_edit_folder_target(arg) else {
            self.mode = Mode::Normal;
            return Ok(());
        };
        self.open_dir_in_split_or_prompt(target_dir)
    }

    /// Active XDG Trash `files/` directory (respecting `trash_files_override` in unit tests).
    fn active_trash_files_dir(&self) -> PathBuf {
        #[cfg(test)]
        if let Some(dir) = &self.trash_files_override {
            return dir.clone();
        }
        resolve_trash_files_dir()
    }

    /// Handle `:trash` / `:tr`: open `$XDG_DATA_HOME/Trash/files` (or `~/.local/share/Trash/files`)
    /// in a pane group so trashed entries behave like any regular directory.
    fn handle_trash_command(&mut self) -> Result<()> {
        let trash_files = self.active_trash_files_dir();
        if let Err(e) = std::fs::create_dir_all(&trash_files) {
            self.set_status(format!(
                "Error: cannot open trash '{}': {}",
                trash_files.display(),
                e
            ));
            self.mode = Mode::Normal;
            return Ok(());
        }
        let canon = trash_files.canonicalize().unwrap_or(trash_files);
        self.open_dir_in_split_or_prompt(canon)
    }

    /// Park the currently active group back into its slot before switching or removing a group.
    fn stash_active_group(&mut self) {
        let outgoing = PaneGroup {
            columns: std::mem::take(&mut self.columns),
            active_col: self.active_col,
            view_offset: self.view_offset,
        };
        self.group_slots[self.active_group] = Some(outgoing);
    }

    /// Append `new_buf` as the newly focused last workspace group and rebalance budgets.
    fn push_focused_group(&mut self, new_buf: DirectoryBuffer) {
        self.active_filter = None;
        self.columns = vec![new_buf];
        self.active_col = 0;
        self.view_offset = 0;
        self.group_slots.push(None);
        self.active_group = self.group_slots.len() - 1;
        self.ensure_child_preview();
        self.rebalance_all_group_viewports();
    }

    /// Append `dir` as a new `:e` workspace group and focus it cleanly.
    #[allow(dead_code)]
    fn open_folder_in_new_group(&mut self, dir: &Path) -> Result<()> {
        self.open_folder_in_new_group_and_focus(dir, None)
    }

    /// Append `dir` as a new workspace group, optionally placing the cursor on `focus_entry`.
    fn open_folder_in_new_group_and_focus(
        &mut self,
        dir: &Path,
        focus_entry: Option<&str>,
    ) -> Result<()> {
        if focus_entry.is_some_and(|n| n.starts_with('.')) && !self.config.show_hidden {
            self.config.show_hidden = true;
            self.reload_clean_columns();
        }
        let mut new_buf = self.load_or_unstash_buffer(dir)?;
        let missing_focus = focus_entry.filter(|name| !Self::focus_entry_in_buffer(&mut new_buf, name));
        self.stash_active_group();
        self.push_focused_group(new_buf);
        if let Some(missing) = missing_focus {
            self.set_status(format!(
                "Opened '{}' in group {}/{} ('{}' not present on disk)",
                dir.display(),
                self.active_group + 1,
                self.group_slots.len(),
                missing
            ));
        } else {
            self.set_status(format!(
                "Opened '{}' in group {}/{}",
                dir.display(),
                self.active_group + 1,
                self.group_slots.len()
            ));
        }
        Ok(())
    }

    /// Park active group and remove `remove_idx` without clobbering dirty stashed buffers
    /// that may belong to another open group.
    fn remove_group_slot(&mut self, remove_idx: usize) {
        self.stash_active_group();
        let _ = self.group_slots.remove(remove_idx);
    }

    /// Close workspace group `target_idx` without quitting Euler (`Ctrl-q`, `:close[!]`, `:bd[!]`).
    fn close_group_at(&mut self, target_idx: usize, force: bool) {
        self.mode = Mode::Normal;
        if self.group_slots.len() <= 1 {
            self.set_status("Only one workspace group is open; use :q to quit Euler");
            return;
        }
        if target_idx >= self.group_slots.len() {
            return;
        }
        let dirty_panes = self
            .group_columns(target_idx)
            .iter()
            .filter(|c| c.is_dirty())
            .count();
        if dirty_panes > 0 && !force {
            self.set_status(format!(
                "Group {} has {} unsaved pane(s)! Use :w to save or :close! / :bd! to force close.",
                target_idx + 1,
                dirty_panes
            ));
            return;
        }

        let prev_active = self.active_group;
        self.remove_group_slot(target_idx);
        let next_active = if prev_active == target_idx {
            target_idx.min(self.group_slots.len() - 1)
        } else if target_idx < prev_active {
            prev_active - 1
        } else {
            prev_active
        };

        if let Some(next_group) = self.group_slots[next_active].take() {
            self.columns = next_group.columns;
            self.active_col = next_group
                .active_col
                .min(self.columns.len().saturating_sub(1));
            self.view_offset = next_group.view_offset;
        }
        self.active_group = next_active;
        if target_idx == prev_active {
            self.active_filter = None;
        }
        self.rebalance_all_group_viewports();
        self.set_status(format!(
            "Closed group {} ({}/{} remaining)",
            target_idx + 1,
            self.active_group + 1,
            self.group_slots.len()
        ));
    }

    /// Close group `remove_idx` (dropping its dirty panes unless shared) and open `dir`.
    fn close_group_and_open(
        &mut self,
        remove_idx: usize,
        dir: &Path,
        focus_entry: Option<&str>,
    ) -> Result<()> {
        // Validate/load the target directory before mutating open groups so a load failure
        // (e.g., folder deleted or unreadable after confirmation opened) preserves all groups intact.
        let canon = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        let reveal_hidden = focus_entry.is_some_and(|n| n.starts_with('.')) && !self.config.show_hidden;
        let preloaded = if let Some(buf) = self.stashed_buffers.get(&canon).cloned() {
            buf
        } else {
            DirectoryBuffer::load(
                &canon,
                self.config.show_hidden || reveal_hidden,
                self.config.natural_sort,
            )?
        };
        if reveal_hidden {
            self.config.show_hidden = true;
            self.reload_clean_columns();
        }
        self.stashed_buffers.remove(&canon);

        self.remove_group_slot(remove_idx);

        let mut new_buf = preloaded;
        let missing_focus = focus_entry.filter(|name| !Self::focus_entry_in_buffer(&mut new_buf, name));

        self.push_focused_group(new_buf);
        self.mode = Mode::Normal;
        if let Some(missing) = missing_focus {
            self.set_status(format!(
                "Closed group {} and opened '{}' ('{}' not present on disk)",
                remove_idx + 1,
                dir.display(),
                missing
            ));
        } else {
            self.set_status(format!(
                "Closed group {} and opened '{}'",
                remove_idx + 1,
                dir.display()
            ));
        }
        Ok(())
    }

    /// Diff Confirmation Modal event dispatching.
    fn handle_confirm_modal(
        &mut self,
        key: KeyEvent,
        scroll: usize,
        terminal: &mut Terminal,
    ) -> Result<()> {
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
        {
            match key.code {
                KeyCode::Char('d') => {
                    self.mode = Mode::ConfirmModal {
                        scroll: self.scroll_plan_modal(scroll, 10, terminal),
                    };
                }
                KeyCode::Char('u') => {
                    self.mode = Mode::ConfirmModal {
                        scroll: self.scroll_plan_modal(scroll, -10, terminal),
                    };
                }
                _ => {}
            }
            return Ok(());
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Ok(());
        }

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
                self.mode = Mode::ConfirmModal {
                    scroll: self.scroll_plan_modal(scroll, 1, terminal),
                };
            }
            KeyCode::Char('k') => {
                self.mode = Mode::ConfirmModal {
                    scroll: self.scroll_plan_modal(scroll, -1, terminal),
                };
            }
            _ => {}
        }
        Ok(())
    }

    /// Pending Diff Preview Modal (`:d` / `:diff`) event dispatching.
    fn handle_diff_modal(
        &mut self,
        key: KeyEvent,
        scroll: usize,
        terminal: &mut Terminal,
    ) -> Result<()> {
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
        {
            match key.code {
                KeyCode::Char('d') => {
                    self.mode = Mode::DiffModal {
                        scroll: self.scroll_plan_modal(scroll, 10, terminal),
                    };
                }
                KeyCode::Char('u') => {
                    self.mode = Mode::DiffModal {
                        scroll: self.scroll_plan_modal(scroll, -10, terminal),
                    };
                }
                _ => {}
            }
            return Ok(());
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Ok(());
        }

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => {
                self.pending_plan = None;
                self.quit_after_confirm = false;
                self.mode = Mode::Normal;
            }
            KeyCode::Char('w') => {
                if let Some(plan) = self.pending_plan.take() {
                    self.commit_or_prompt_plan(plan, false, false, Some(terminal))?;
                } else {
                    self.mode = Mode::Normal;
                }
            }
            KeyCode::Char('j') => {
                self.mode = Mode::DiffModal {
                    scroll: self.scroll_plan_modal(scroll, 1, terminal),
                };
            }
            KeyCode::Char('k') => {
                self.mode = Mode::DiffModal {
                    scroll: self.scroll_plan_modal(scroll, -1, terminal),
                };
            }
            _ => {}
        }
        Ok(())
    }

    /// Help Modal event dispatching.
    fn handle_help_modal(
        &mut self,
        key: KeyEvent,
        scroll: usize,
        terminal: &Terminal,
    ) -> Result<()> {
        let max_scroll = terminal.help_modal_max_scroll();
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
        {
            match key.code {
                KeyCode::Char('d') => {
                    self.mode = Mode::HelpModal {
                        scroll: Self::advance_scroll(scroll, 5, max_scroll),
                    };
                }
                KeyCode::Char('u') => {
                    self.mode = Mode::HelpModal {
                        scroll: Self::advance_scroll(scroll, -5, max_scroll),
                    };
                }
                _ => {}
            }
            return Ok(());
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Ok(());
        }

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => {
                self.mode = Mode::Normal;
            }
            KeyCode::Char('j') => {
                self.mode = Mode::HelpModal {
                    scroll: Self::advance_scroll(scroll, 1, max_scroll),
                };
            }
            KeyCode::Char('k') => {
                self.mode = Mode::HelpModal {
                    scroll: Self::advance_scroll(scroll, -1, max_scroll),
                };
            }
            KeyCode::Char('g') => {
                self.mode = Mode::HelpModal { scroll: 0 };
            }
            KeyCode::Char('G') => {
                self.mode = Mode::HelpModal { scroll: max_scroll };
            }
            _ => {}
        }
        Ok(())
    }

    /// Dispatch a second key after `g` in Normal mode (`gg`, `g.`, `gb`, `gi`, `gx`, `go`, `gt`, `gf`, `gd`, `gs`).
    fn handle_g_chord(&mut self, code: KeyCode, terminal: &mut Terminal) -> Result<()> {
        match code {
            KeyCode::Char('g') => {
                self.jump_vertical_edge_in_view(false, true);
            }
            KeyCode::Char('.') => {
                self.config.show_hidden = !self.config.show_hidden;
                self.reload_clean_columns();
                let state = if self.config.show_hidden {
                    "visible"
                } else {
                    "hidden"
                };
                self.set_status(format!("Dotfiles are now {}", state));
            }
            KeyCode::Char('b') => {
                self.open_bookmark_modal();
            }
            KeyCode::Char('i') => {
                self.open_info_modal();
            }
            KeyCode::Char('x') => {
                self.open_with_system_opener()?;
            }
            KeyCode::Char('o') => {
                if self
                    .active_buffer()
                    .current_line()
                    .is_some_and(|l| l.is_current_dir || !l.clean_name().is_empty())
                {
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
            KeyCode::Char('f') => {
                self.open_find_modal(FindFilter::Files, String::new());
            }
            KeyCode::Char('d') => {
                self.open_find_modal(FindFilter::Folders, String::new());
            }
            KeyCode::Char('s') => {
                self.open_find_modal(FindFilter::All, String::new());
            }
            _ => {}
        }
        Ok(())
    }

    /// Configure a custom bookmarks file path (used by tests to isolate from `~/.config`).
    #[cfg(test)]
    pub(crate) fn set_bookmarks_path_for_test(&mut self, path: PathBuf) -> Result<(), String> {
        self.bookmarks = Bookmarks::load_from_path(&path)?;
        self.bookmarks_path = Some(path);
        Ok(())
    }

    /// Persist `self.bookmarks` to `self.bookmarks_path` when configured, setting status on error.
    fn save_bookmarks(&mut self) -> bool {
        let Some(path) = self.bookmarks_path.as_ref() else {
            return true;
        };
        if let Err(err) = self.bookmarks.save_to_path(path) {
            self.set_status(err);
            return false;
        }
        true
    }

    /// Toggle bookmark for the item under the active cursor (or active directory on `.`).
    fn toggle_bookmark_under_cursor(&mut self) {
        let Some(target) = self.resolve_selected_target_for("bookmark") else {
            return;
        };
        let is_dir = std::fs::metadata(&target).map_or_else(|_| target.is_dir(), |m| m.is_dir());
        let prev_bookmarks = self.bookmarks.clone();
        let (kind, added) = if is_dir {
            ("folder", self.bookmarks.toggle_folder(&target))
        } else {
            ("file", self.bookmarks.toggle_file(&target))
        };
        if !self.save_bookmarks() {
            self.bookmarks = prev_bookmarks;
            return;
        }
        let action = if added {
            format!("Bookmarked {}", kind)
        } else {
            format!("Removed {} bookmark", kind)
        };
        self.set_status(format!("{}: {}", action, target.display()));
    }

    /// Open the Bookmark Menu (`gb` / `:bm`), keeping Folders and Files separated.
    fn open_bookmark_modal(&mut self) {
        let tab = if self.bookmarks.folders.is_empty() && !self.bookmarks.files.is_empty() {
            BookmarkTab::Files
        } else {
            BookmarkTab::Folders
        };
        self.mode = Mode::BookmarkModal {
            tab,
            selected: 0,
            scroll: 0,
            pending_prefix: None,
        };
    }

    /// Clamp `selected` and adjust `scroll` so `selected` remains visible in `list_h` rows.
    fn sync_bookmark_viewport(
        selected: usize,
        scroll: usize,
        len: usize,
        list_h: usize,
    ) -> (usize, usize) {
        if len == 0 {
            return (0, 0);
        }
        let sel = selected.min(len - 1);
        let max_scroll = len.saturating_sub(list_h);
        let mut sc = scroll.min(max_scroll);
        if sel < sc {
            sc = sel;
        } else if sel >= sc + list_h {
            sc = sel + 1 - list_h;
        }
        (sel, sc)
    }

    /// Resolve an existing filesystem path from a stored bookmark (resolving symlinks cleanly).
    fn resolve_bookmark_disk_target(&mut self, raw: &Path) -> Option<PathBuf> {
        match std::fs::symlink_metadata(raw) {
            Ok(sym) if sym.file_type().is_symlink() => match std::fs::canonicalize(raw) {
                Ok(resolved) => Some(resolved),
                Err(e) => {
                    self.set_status(format!("Error: cannot open link '{}': {}", raw.display(), e));
                    None
                }
            },
            Ok(_) => Some(raw.to_path_buf()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.set_status(format!(
                    "Error: cannot open '{}' (does not exist on disk — press dd to remove)",
                    raw.display()
                ));
                None
            }
            Err(e) => {
                self.set_status(format!("Error: cannot open '{}': {}", raw.display(), e));
                None
            }
        }
    }

    /// Open a folder bookmark in a split pane according to `:e` / group-limit rules.
    fn open_folder_bookmark_in_pane(&mut self, selected: usize) -> Result<()> {
        let Some(raw) = self.bookmarks.folders.get(selected).cloned() else {
            return Ok(());
        };
        let Some(resolved) = self.resolve_bookmark_disk_target(&raw) else {
            return Ok(());
        };
        if !std::fs::metadata(&resolved).is_ok_and(|m| m.is_dir()) {
            self.set_status(format!("Error: bookmark '{}' is not a directory", raw.display()));
            return Ok(());
        }
        let canon = resolved.canonicalize().unwrap_or(resolved);
        self.open_dir_in_split_or_prompt_and_focus(canon, None)
    }

    /// Open a file bookmark's parent directory in a split pane and focus that file.
    fn open_file_bookmark_parent_in_pane(&mut self, selected: usize) -> Result<()> {
        let Some(raw) = self.bookmarks.files.get(selected).cloned() else {
            return Ok(());
        };
        let Some(_resolved) = self.resolve_bookmark_disk_target(&raw) else {
            return Ok(());
        };
        let Some(parent) = raw
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.to_path_buf())
        else {
            self.set_status(format!(
                "Error: bookmark '{}' has no parent directory",
                raw.display()
            ));
            return Ok(());
        };
        match std::fs::metadata(&parent) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                self.set_status(format!(
                    "Error: parent path '{}' is not a directory",
                    parent.display()
                ));
                return Ok(());
            }
            Err(e) => {
                self.set_status(format!(
                    "Error: cannot open parent folder '{}': {}",
                    parent.display(),
                    e
                ));
                return Ok(());
            }
        }
        let file_name = raw.file_name().map(|n| n.to_string_lossy().into_owned());
        let parent_canon = parent.canonicalize().unwrap_or(parent);
        self.open_dir_in_split_or_prompt_and_focus(parent_canon, file_name)
    }

    /// Open a file bookmark directly in `$EDITOR` (with binary/PDF confirmation check).
    fn open_file_bookmark_in_editor(
        &mut self,
        selected: usize,
        terminal: &mut Terminal,
    ) -> Result<()> {
        let Some(raw) = self.bookmarks.files.get(selected).cloned() else {
            return Ok(());
        };
        let Some(resolved) = self.resolve_bookmark_disk_target(&raw) else {
            return Ok(());
        };
        if std::fs::metadata(&resolved).is_ok_and(|m| m.is_dir()) {
            let canon = resolved.canonicalize().unwrap_or(resolved);
            return self.open_dir_in_split_or_prompt_and_focus(canon, None);
        }
        self.mode = Mode::Normal;
        self.open_in_editor(&resolved, terminal)
    }

    /// Open the selected folder or file bookmark with `config.opener` (`gx` inside Bookmark Menu).
    fn open_bookmark_with_opener(&mut self, tab: BookmarkTab, selected: usize) -> bool {
        let Some(raw) = self.bookmarks.list(tab).get(selected).cloned() else {
            return false;
        };
        let Some(resolved) = self.resolve_bookmark_disk_target(&raw) else {
            return false;
        };
        self.mode = Mode::Normal;
        self.open_path_with_system_opener(&resolved);
        true
    }

    /// Remove the currently highlighted bookmark inside `tab`, save, and clamp selection/scroll.
    fn remove_selected_bookmark(
        &mut self,
        tab: BookmarkTab,
        selected: usize,
        scroll: usize,
        list_h: usize,
    ) {
        let prev_bookmarks = self.bookmarks.clone();
        if let Some(removed) = self.bookmarks.remove_at(tab, selected) {
            if self.save_bookmarks() {
                self.set_status(format!(
                    "Removed {} bookmark: {}",
                    tab.item_kind(),
                    removed.display()
                ));
            } else {
                self.bookmarks = prev_bookmarks;
            }
        }
        let len = self.bookmarks.list(tab).len();
        let (sel, sc) = Self::sync_bookmark_viewport(selected, scroll, len, list_h);
        self.mode = Mode::BookmarkModal {
            tab,
            selected: sel,
            scroll: sc,
            pending_prefix: None,
        };
    }

    /// Bookmark Menu (`gb` / `:bm`) event dispatching.
    fn handle_bookmark_modal(
        &mut self,
        key: KeyEvent,
        mut tab: BookmarkTab,
        mut selected: usize,
        mut scroll: usize,
        pending_prefix: Option<char>,
        terminal: &mut Terminal,
    ) -> Result<()> {
        let list_h = terminal.bookmark_modal_list_height();
        let len = self.bookmarks.list(tab).len();
        let has_ctrl_alt = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);

        if let Some(prefix) = pending_prefix {
            if !has_ctrl_alt {
                match (prefix, key.code) {
                    ('g', KeyCode::Char('g')) => {
                        let (sel, sc) = Self::sync_bookmark_viewport(0, 0, len, list_h);
                        self.mode = Mode::BookmarkModal {
                            tab,
                            selected: sel,
                            scroll: sc,
                            pending_prefix: None,
                        };
                        return Ok(());
                    }
                    ('g', KeyCode::Char('x')) => {
                        if self.open_bookmark_with_opener(tab, selected) {
                            return Ok(());
                        }
                    }
                    ('d', KeyCode::Char('d')) => {
                        self.remove_selected_bookmark(tab, selected, scroll, list_h);
                        return Ok(());
                    }
                    _ => {}
                }
            }
            let (sel, sc) = Self::sync_bookmark_viewport(selected, scroll, len, list_h);
            self.mode = Mode::BookmarkModal {
                tab,
                selected: sel,
                scroll: sc,
                pending_prefix: None,
            };
            return Ok(());
        }

        if key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
        {
            match key.code {
                KeyCode::Char('n') => {
                    selected = selected.saturating_add(1);
                }
                KeyCode::Char('p') => {
                    selected = selected.saturating_sub(1);
                }
                KeyCode::Char('d') => {
                    selected = selected.saturating_add(10);
                }
                KeyCode::Char('u') => {
                    selected = selected.saturating_sub(10);
                }
                _ => return Ok(()),
            }
            let (sel, sc) = Self::sync_bookmark_viewport(selected, scroll, len, list_h);
            self.mode = Mode::BookmarkModal {
                tab,
                selected: sel,
                scroll: sc,
                pending_prefix: None,
            };
            return Ok(());
        }

        if has_ctrl_alt {
            return Ok(());
        }

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.mode = Mode::Normal;
                return Ok(());
            }
            KeyCode::Tab | KeyCode::BackTab => {
                tab = tab.toggle();
                selected = 0;
                scroll = 0;
            }
            KeyCode::Char('1') | KeyCode::Left | KeyCode::Char('H') => {
                if tab != BookmarkTab::Folders {
                    tab = BookmarkTab::Folders;
                    selected = 0;
                    scroll = 0;
                }
            }
            KeyCode::Char('2') | KeyCode::Right | KeyCode::Char('L') => {
                if tab != BookmarkTab::Files {
                    tab = BookmarkTab::Files;
                    selected = 0;
                    scroll = 0;
                }
            }
            KeyCode::Char('j') | KeyCode::Down => {
                selected = selected.saturating_add(1);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                selected = selected.saturating_sub(1);
            }
            KeyCode::Char('G') => {
                selected = len.saturating_sub(1);
            }
            KeyCode::Char('g') => {
                let (sel, sc) = Self::sync_bookmark_viewport(selected, scroll, len, list_h);
                self.mode = Mode::BookmarkModal {
                    tab,
                    selected: sel,
                    scroll: sc,
                    pending_prefix: Some('g'),
                };
                return Ok(());
            }
            KeyCode::Char('d') => {
                let (sel, sc) = Self::sync_bookmark_viewport(selected, scroll, len, list_h);
                self.mode = Mode::BookmarkModal {
                    tab,
                    selected: sel,
                    scroll: sc,
                    pending_prefix: if len > 0 { Some('d') } else { None },
                };
                return Ok(());
            }
            KeyCode::Char('D') | KeyCode::Delete | KeyCode::Backspace => {
                self.remove_selected_bookmark(tab, selected, scroll, list_h);
                return Ok(());
            }
            KeyCode::Enter => {
                match tab {
                    BookmarkTab::Folders => self.open_folder_bookmark_in_pane(selected)?,
                    BookmarkTab::Files => self.open_file_bookmark_parent_in_pane(selected)?,
                }
                return Ok(());
            }
            KeyCode::Char('l') => {
                match tab {
                    BookmarkTab::Folders => self.open_folder_bookmark_in_pane(selected)?,
                    BookmarkTab::Files => self.open_file_bookmark_in_editor(selected, terminal)?,
                }
                return Ok(());
            }
            _ => {}
        }

        let new_len = self.bookmarks.list(tab).len();
        let (sel, sc) = Self::sync_bookmark_viewport(selected, scroll, new_len, list_h);
        self.mode = Mode::BookmarkModal {
            tab,
            selected: sel,
            scroll: sc,
            pending_prefix: None,
        };
        Ok(())
    }

    /// Open the File/Folder Properties modal (`gi`) for the item under the cursor.
    fn open_info_modal(&mut self) {
        if let Some(props) = self.collect_selected_properties() {
            self.mode = Mode::InfoModal { props, scroll: 0 };
        } else {
            self.set_status("No item under cursor to inspect");
        }
    }

    /// Properties Modal (`gi`) event dispatching.
    fn handle_info_modal(
        &mut self,
        key: KeyEvent,
        props: FileProperties,
        scroll: usize,
        terminal: &Terminal,
    ) -> Result<()> {
        let max_scroll = terminal.info_modal_max_scroll(&props);
        let has_ctrl_alt = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);

        if key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
        {
            match key.code {
                KeyCode::Char('d') => {
                    self.mode = Mode::InfoModal {
                        props,
                        scroll: Self::advance_scroll(scroll, 5, max_scroll),
                    };
                }
                KeyCode::Char('u') => {
                    self.mode = Mode::InfoModal {
                        props,
                        scroll: Self::advance_scroll(scroll, -5, max_scroll),
                    };
                }
                _ => {}
            }
            return Ok(());
        }

        if has_ctrl_alt {
            return Ok(());
        }

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => {
                self.mode = Mode::Normal;
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.mode = Mode::InfoModal {
                    props,
                    scroll: Self::advance_scroll(scroll, 1, max_scroll),
                };
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.mode = Mode::InfoModal {
                    props,
                    scroll: Self::advance_scroll(scroll, -1, max_scroll),
                };
            }
            KeyCode::Char('g') => {
                self.mode = Mode::InfoModal { props, scroll: 0 };
            }
            KeyCode::Char('G') => {
                self.mode = Mode::InfoModal {
                    props,
                    scroll: max_scroll,
                };
            }
            _ => {}
        }
        Ok(())
    }

    /// Inspect filesystem metadata and pending buffer state for the item under the active cursor.
    fn collect_selected_properties(&self) -> Option<FileProperties> {
        let buf = self.active_buffer();
        let line = buf.current_line()?;
        let clean_name = line.clean_name();
        if !line.is_current_dir && clean_name.is_empty() {
            return None;
        }

        let target_path = if line.is_current_dir {
            buf.current_dir.clone()
        } else {
            normalize_lexical_path(&buf.current_dir.join(clean_name))
        };

        let (display_name, disk_path, pending_note) = if line.is_current_dir {
            let folder_label = buf
                .current_dir
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "/".to_string());
            (
                format!(". ({})", folder_label),
                buf.current_dir.clone(),
                None,
            )
        } else if let Some(ref src) = line.source_path {
            let norm_src = normalize_lexical_path(src);
            let pending = (norm_src != target_path).then(|| {
                (
                    format!("Pending move/rename -> {}", target_path.display()),
                    PropertyTone::Warning,
                )
            });
            (clean_name.to_string(), src.clone(), pending)
        } else if let Some(ref src) = line.copy_source {
            let pending = Some((
                format!("Pending copy -> {}", target_path.display()),
                PropertyTone::Accent,
            ));
            (clean_name.to_string(), src.clone(), pending)
        } else {
            (clean_name.to_string(), target_path.clone(), None)
        };

        let sym_meta = match std::fs::symlink_metadata(&disk_path) {
            Ok(m) => m,
            Err(_) if line.source_path.is_none() && line.copy_source.is_none() && !line.is_current_dir => {
                let kind_label = if line.is_dir() {
                    "Directory (uncommitted)"
                } else {
                    "File (uncommitted)"
                };
                return Some(FileProperties {
                    title: " Pending Entry Properties ".to_string(),
                    rows: vec![
                        PropertyRow {
                            label: "Name".to_string(),
                            value: line.text.clone(),
                            tone: if line.is_dir() {
                                PropertyTone::Dir
                            } else {
                                PropertyTone::Normal
                            },
                        },
                        PropertyRow {
                            label: "Path".to_string(),
                            value: target_path.display().to_string(),
                            tone: PropertyTone::Normal,
                        },
                        PropertyRow {
                            label: "Type".to_string(),
                            value: kind_label.to_string(),
                            tone: PropertyTone::Warning,
                        },
                        PropertyRow {
                            label: "Status".to_string(),
                            value: "Not yet created on disk (press :w to apply)".to_string(),
                            tone: PropertyTone::Warning,
                        },
                    ],
                });
            }
            Err(err) => {
                return Some(FileProperties {
                    title: " Item Properties ".to_string(),
                    rows: vec![
                        PropertyRow {
                            label: "Name".to_string(),
                            value: display_name,
                            tone: PropertyTone::Normal,
                        },
                        PropertyRow {
                            label: "Path".to_string(),
                            value: disk_path.display().to_string(),
                            tone: PropertyTone::Normal,
                        },
                        PropertyRow {
                            label: "Status".to_string(),
                            value: format!("Unavailable on disk ({})", err),
                            tone: PropertyTone::Error,
                        },
                    ],
                });
            }
        };

        let is_symlink = sym_meta.file_type().is_symlink();
        let raw_link_target = is_symlink
            .then(|| std::fs::read_link(&disk_path).ok())
            .flatten();
        let target_meta = if is_symlink {
            std::fs::metadata(&disk_path).ok()
        } else {
            None
        };
        let resolved_link_path = if is_symlink {
            std::fs::canonicalize(&disk_path).ok()
        } else {
            None
        };
        let effective_meta = target_meta.as_ref().unwrap_or(&sym_meta);
        let is_effective_dir = effective_meta.is_dir();

        let (title, type_label, type_tone) = if is_symlink {
            if let Some(ref tmeta) = target_meta {
                let target_kind = if tmeta.is_dir() { "directory" } else { "file" };
                (
                    " Symlink Properties ".to_string(),
                    format!("Symbolic link (to {})", target_kind),
                    PropertyTone::Symlink,
                )
            } else {
                (
                    " Symlink Properties ".to_string(),
                    "Symbolic link (broken)".to_string(),
                    PropertyTone::Error,
                )
            }
        } else if sym_meta.is_dir() {
            (
                " Directory Properties ".to_string(),
                "Directory".to_string(),
                PropertyTone::Dir,
            )
        } else {
            #[cfg(unix)]
            let special_kind = {
                use std::os::unix::fs::FileTypeExt;
                let ft = sym_meta.file_type();
                if ft.is_fifo() {
                    Some("FIFO / named pipe")
                } else if ft.is_socket() {
                    Some("Unix socket")
                } else if ft.is_block_device() {
                    Some("Block device")
                } else if ft.is_char_device() {
                    Some("Character device")
                } else {
                    None
                }
            };
            #[cfg(not(unix))]
            let special_kind: Option<&str> = None;

            if let Some(kind) = special_kind {
                (
                    " File Properties ".to_string(),
                    kind.to_string(),
                    PropertyTone::Warning,
                )
            } else {
                #[cfg(unix)]
                let is_exec = sym_meta.permissions().mode() & 0o111 != 0;
                #[cfg(not(unix))]
                let is_exec = false;

                let mut tags = Vec::new();
                if is_exec {
                    tags.push("executable");
                }
                let is_disk_archive = disk_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| crate::engine::archive::strip_archive_extension(name).is_some());
                if is_disk_archive {
                    tags.push("archive");
                }
                if sym_meta.len() == 0 {
                    tags.push("empty");
                }
                let label = if tags.is_empty() {
                    "Regular file".to_string()
                } else {
                    format!("Regular file ({})", tags.join(", "))
                };
                let tone = if is_exec {
                    PropertyTone::Success
                } else {
                    PropertyTone::Normal
                };
                (" File Properties ".to_string(), label, tone)
            }
        };

        let name_tone = if is_symlink {
            PropertyTone::Symlink
        } else if is_effective_dir {
            PropertyTone::Dir
        } else {
            PropertyTone::Normal
        };

        let mut rows = vec![
            PropertyRow {
                label: "Name".to_string(),
                value: display_name,
                tone: name_tone,
            },
            PropertyRow {
                label: "Path".to_string(),
                value: disk_path.display().to_string(),
                tone: PropertyTone::Normal,
            },
            PropertyRow {
                label: "Type".to_string(),
                value: type_label,
                tone: type_tone,
            },
        ];

        if let Some(raw_target) = raw_link_target {
            let link_text = match resolved_link_path {
                Some(ref canon) if canon != &raw_target => {
                    format!("{}  (-> {})", raw_target.display(), canon.display())
                }
                _ => raw_target.display().to_string(),
            };
            rows.push(PropertyRow {
                label: "Link Target".to_string(),
                value: link_text,
                tone: if target_meta.is_some() {
                    PropertyTone::Symlink
                } else {
                    PropertyTone::Error
                },
            });
        }

        let size_val = if is_symlink && target_meta.is_none() {
            format!("{} (broken target)", format_size_human(sym_meta.len()))
        } else {
            format_size_human(effective_meta.len())
        };
        rows.push(PropertyRow {
            label: "Size".to_string(),
            value: size_val,
            tone: PropertyTone::Normal,
        });

        if is_effective_dir {
            let summary_path = resolved_link_path.as_deref().unwrap_or(&disk_path);
            let (contents_val, contents_tone) = inspect_dir_summary(summary_path);
            rows.push(PropertyRow {
                label: "Contents".to_string(),
                value: contents_val,
                tone: contents_tone,
            });
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let mut perm_str =
                format_unix_permissions(sym_meta.permissions().mode(), &sym_meta.file_type());
            if let Some(ref tmeta) = target_meta {
                perm_str.push_str(&format!(
                    " · target: {}",
                    format_unix_permissions(tmeta.permissions().mode(), &tmeta.file_type())
                ));
            }
            if effective_meta.permissions().readonly() {
                perm_str.push_str(" [read-only]");
            }
            rows.push(PropertyRow {
                label: "Permissions".to_string(),
                value: perm_str,
                tone: PropertyTone::Accent,
            });
            rows.push(PropertyRow {
                label: "Owner".to_string(),
                value: resolve_unix_owner_group(sym_meta.uid(), sym_meta.gid()),
                tone: PropertyTone::Normal,
            });
            let nlink = sym_meta.nlink();
            rows.push(PropertyRow {
                label: "Links/Inode".to_string(),
                value: format!(
                    "{} link{} · inode {}",
                    nlink,
                    if nlink == 1 { "" } else { "s" },
                    sym_meta.ino()
                ),
                tone: PropertyTone::Muted,
            });
        }
        #[cfg(not(unix))]
        {
            rows.push(PropertyRow {
                label: "Read-only".to_string(),
                value: if effective_meta.permissions().readonly() {
                    "Yes".to_string()
                } else {
                    "No".to_string()
                },
                tone: PropertyTone::Accent,
            });
        }

        if let Ok(mtime) = effective_meta.modified() {
            rows.push(PropertyRow {
                label: "Modified".to_string(),
                value: format_system_time_utc(mtime),
                tone: PropertyTone::Normal,
            });
        }
        if let Ok(ctime) = effective_meta.created() {
            rows.push(PropertyRow {
                label: "Created".to_string(),
                value: format_system_time_utc(ctime),
                tone: PropertyTone::Muted,
            });
        }
        if let Ok(atime) = effective_meta.accessed() {
            rows.push(PropertyRow {
                label: "Accessed".to_string(),
                value: format_system_time_utc(atime),
                tone: PropertyTone::Muted,
            });
        }

        if !line.is_current_dir && clean_name.starts_with('.') {
            rows.push(PropertyRow {
                label: "Hidden".to_string(),
                value: "Yes (dotfile)".to_string(),
                tone: PropertyTone::Muted,
            });
        }

        if let Some((note, tone)) = pending_note {
            rows.push(PropertyRow {
                label: "Buffer".to_string(),
                value: note,
                tone,
            });
        }

        Some(FileProperties { title, rows })
    }

    /// Launch the recursive Finder modal (`gf`, `gd`, `gs`, `:find`) rooted at the active directory.
    fn open_find_modal(&mut self, filter: FindFilter, initial_query: String) {
        let root = self.active_buffer().current_dir.clone();
        self.find_session = Some(FindSession::start(
            root,
            self.config.show_hidden,
            true,
            &initial_query,
            filter,
        ));
        self.mode = Mode::FindModal {
            query: initial_query,
            filter,
            include_ignored: false,
            selected: 0,
            scroll: 0,
        };
    }

    /// Remove trailing whitespace and the preceding word from `s` (for `Ctrl-w` in Finder).
    fn pop_last_word(s: &mut String) {
        while s.chars().last().is_some_and(char::is_whitespace) {
            s.pop();
        }
        while s.chars().last().is_some_and(|c| !c.is_whitespace()) {
            s.pop();
        }
    }

    /// Confirm the highlighted Finder selection, navigate columns to it (and open if `open == true`).
    fn confirm_find_selection(
        &mut self,
        selected: usize,
        open: bool,
        terminal: &mut Terminal,
    ) -> Result<bool> {
        let target = self.find_session.as_ref().and_then(|s| {
            let idx = selected.min(s.matches.len().saturating_sub(1));
            s.matches
                .get(idx)
                .map(|m| s.entries[m.entry_idx].abs_path.clone())
        });
        let Some(abs_path) = target else {
            return Ok(false);
        };
        self.find_session = None;
        self.mode = Mode::Normal;
        let landed = self.navigate_to_found_path(&abs_path);
        if !landed {
            self.set_status(format!(
                "Error: could not select '{}' (unavailable in uncommitted buffer edits)",
                abs_path.display()
            ));
        } else if open {
            self.open_selected_or_enter(true, terminal)?;
        }
        Ok(true)
    }

    /// Finder Modal event dispatching: live typing, `Ctrl-n`/`Ctrl-p`, `Tab`, `Ctrl-h`, `Enter`/`Ctrl-o`.
    #[allow(clippy::too_many_arguments)]
    fn handle_find_modal(
        &mut self,
        key: KeyEvent,
        mut query: String,
        mut filter: FindFilter,
        mut include_ignored: bool,
        mut selected: usize,
        mut scroll: usize,
        terminal: &mut Terminal,
    ) -> Result<()> {
        let is_confirm_key = matches!(key.code, KeyCode::Enter)
            || (matches!(key.code, KeyCode::Char('o'))
                && key.modifiers.contains(KeyModifiers::CONTROL)
                && !key.modifiers.contains(KeyModifiers::ALT));
        if !is_confirm_key
            && let Some(session) = &mut self.find_session
        {
            session.drain_messages(&query, filter);
        }

        let total_matches = self.find_session.as_ref().map_or(0, |s| s.matches.len());
        let visible_h = terminal.find_modal_list_height();

        let mut refilter = false;
        let has_ctrl = key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT);

        match key.code {
            KeyCode::Esc => {
                self.find_session = None;
                self.mode = Mode::Normal;
                return Ok(());
            }
            KeyCode::Enter => {
                if self.confirm_find_selection(selected, false, terminal)? {
                    return Ok(());
                }
            }
            KeyCode::Char('o') if has_ctrl => {
                if self.confirm_find_selection(selected, true, terminal)? {
                    return Ok(());
                }
            }
            KeyCode::Down => {
                if total_matches > 0 {
                    selected = (selected + 1).min(total_matches - 1);
                }
            }
            KeyCode::Char('n') if has_ctrl => {
                if total_matches > 0 {
                    selected = (selected + 1).min(total_matches - 1);
                }
            }
            KeyCode::Up => {
                selected = selected.saturating_sub(1);
            }
            KeyCode::Char('p') if has_ctrl => {
                selected = selected.saturating_sub(1);
            }
            KeyCode::Tab => {
                filter = filter.next();
                refilter = true;
            }
            KeyCode::Char('t') if has_ctrl => {
                filter = filter.next();
                refilter = true;
            }
            KeyCode::Char('h') if has_ctrl => {
                include_ignored = !include_ignored;
                let root = self
                    .find_session
                    .as_ref()
                    .map(|s| s.root.clone())
                    .unwrap_or_else(|| self.active_buffer().current_dir.clone());
                let show_hidden = include_ignored || self.config.show_hidden;
                let respect_ignore = !include_ignored;
                self.find_session = Some(FindSession::start(
                    root,
                    show_hidden,
                    respect_ignore,
                    &query,
                    filter,
                ));
                selected = 0;
                scroll = 0;
            }
            KeyCode::Backspace => {
                if query.pop().is_some() {
                    refilter = true;
                }
            }
            KeyCode::Char('w') if has_ctrl => {
                if !query.is_empty() {
                    Self::pop_last_word(&mut query);
                    refilter = true;
                }
            }
            KeyCode::Char('u') if has_ctrl => {
                if !query.is_empty() {
                    query.clear();
                    refilter = true;
                }
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                query.push(c);
                refilter = true;
            }
            _ => {}
        }

        if refilter {
            if let Some(session) = &mut self.find_session {
                session.refilter(&query, filter);
            }
            selected = 0;
            scroll = 0;
        }

        let new_total = self.find_session.as_ref().map_or(0, |s| s.matches.len());
        if new_total == 0 {
            selected = 0;
            scroll = 0;
        } else {
            selected = selected.min(new_total - 1);
            if selected < scroll {
                scroll = selected;
            } else if selected >= scroll + visible_h {
                scroll = selected + 1 - visible_h;
            }
        }

        self.mode = Mode::FindModal {
            query,
            filter,
            include_ignored,
            selected,
            scroll,
        };
        Ok(())
    }

    /// Navigate Euler's multi-column panes cleanly to a file or folder selected in Finder,
    /// stashing any replaced dirty panes and loading/unstashing intermediate directories.
    /// Returns `true` only when the exact target entry was selected in the active column.
    fn navigate_to_found_path(&mut self, abs_path: &Path) -> bool {
        let root = self.active_buffer().current_dir.clone();
        let Ok(rel) = abs_path.strip_prefix(&root) else {
            return false;
        };
        let comps: Vec<String> = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_string())
            .collect();
        if comps.is_empty() {
            return false;
        }

        let reveal_hidden = comps.iter().any(|c| c.starts_with('.')) && !self.config.show_hidden;
        let show_hidden = self.config.show_hidden || reveal_hidden;
        let natural_sort = self.config.natural_sort;

        // Pre-validate and load every intermediate column before mutating live state so a
        // failed navigation leaves `show_hidden`, `active_filter`, and open panes intact.
        let mut root_buf = self.columns[self.active_col].clone();
        if reveal_hidden && !root_buf.is_dirty() {
            let _ = root_buf.reload(show_hidden, natural_sort);
        }
        let mut loaded_chain: Vec<DirectoryBuffer> = vec![root_buf];
        for (idx, comp) in comps.iter().enumerate() {
            let Some(pos) = loaded_chain[idx]
                .lines
                .iter()
                .position(|l| l.clean_name() == comp)
            else {
                return false;
            };
            loaded_chain[idx].cursor_row = pos;
            loaded_chain[idx].clamp_cursor_normal();

            if idx + 1 < comps.len() {
                let next_dir = loaded_chain[idx].current_dir.join(comp);
                let canon = next_dir.canonicalize().unwrap_or_else(|_| next_dir.clone());
                let mut next_buf = if let Some(buf) = self.stashed_buffers.get(&canon).cloned() {
                    buf
                } else if let Ok(buf) = DirectoryBuffer::load(&canon, show_hidden, natural_sort) {
                    buf
                } else {
                    return false;
                };
                if reveal_hidden && !next_buf.is_dirty() {
                    let _ = next_buf.reload(show_hidden, natural_sort);
                }
                loaded_chain.push(next_buf);
            }
        }

        self.active_filter = None;
        if reveal_hidden {
            self.config.show_hidden = true;
            self.reload_clean_columns();
        }
        if comps.len() > 1 && self.active_col + 1 < self.columns.len() {
            let removed: Vec<DirectoryBuffer> =
                self.columns.drain((self.active_col + 1)..).collect();
            for old in removed {
                self.stash_if_dirty(old);
            }
        }

        let start_col = self.active_col;
        for (idx, buf) in loaded_chain.into_iter().enumerate() {
            let canon = buf.current_dir.clone();
            if idx == 0 {
                self.columns[start_col] = buf;
            } else {
                self.stashed_buffers.remove(&canon);
                self.columns.push(buf);
                self.active_col += 1;
            }
        }

        self.ensure_child_preview();
        true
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

    /// Move cursor vertically to `new_row`, clamp column, and update child directory preview.
    fn move_cursor_row(&mut self, new_row: usize) {
        self.active_buffer_mut().cursor_row = new_row;
        self.active_buffer_mut().clamp_cursor_normal();
        self.ensure_child_preview();
    }

    /// Apply a single-line `LineMotion` to the active buffer line and record `CharFind` repeats.
    #[cfg_attr(not(test), allow(dead_code))]
    fn apply_active_line_motion(&mut self, motion: LineMotion) {
        self.apply_active_line_motion_inner(motion, true);
    }

    /// Apply a single-line `LineMotion`, optionally recording `CharFind` targets without clobbering on repeats.
    fn apply_active_line_motion_inner(&mut self, motion: LineMotion, record_find: bool) {
        if record_find && let LineMotion::CharFind(find) = motion {
            self.last_char_find = Some(find);
            self.last_repeat_target = Some(RepeatTarget::CharFind);
        }
        let col = self.active_buffer().cursor_col;
        if let Some(text) = self.active_buffer().current_line().map(|l| l.text.clone()) {
            let new_col = move_cursor_on_line(&text, col, motion);
            self.active_buffer_mut().cursor_col = new_col;
            self.active_buffer_mut().clamp_cursor_normal();
        }
    }

    /// Apply horizontal line motions (`w`, `b`, `e`, `0`, `$`, `f`/`F`/`t`/`T`, `n`/`N`).
    fn apply_horizontal_motion(&mut self, code: KeyCode) {
        let is_repeat = matches!(code, KeyCode::Char('n' | 'N'));
        if let Some(motion) = self.read_line_motion(code, false) {
            self.apply_active_line_motion_inner(motion, !is_repeat);
        }
    }

    /// Return `true` (and show a status warning) if the active cursor is on the synthetic `.` entry.
    fn reject_dot_mutation(&mut self) -> bool {
        if self
            .active_buffer()
            .current_line()
            .is_some_and(|l| l.is_current_dir)
        {
            self.set_status("Cannot modify or yank '.' entry");
            true
        } else {
            false
        }
    }

    /// Open directory on the right (`l`/`Enter`), open files with `$EDITOR` (`l`) or
    /// `xdg-open` (`Enter`), and treat `l` on the current directory `.` entry as a no-op.
    fn open_selected_or_enter(&mut self, use_editor: bool, terminal: &mut Terminal) -> Result<()> {
        let is_current_dir = self
            .active_buffer()
            .current_line()
            .is_some_and(|l| l.is_current_dir);
        if is_current_dir && use_editor {
            return Ok(());
        }
        if let Some(target_path) = self.resolve_selected_target() {
            if is_current_dir {
                self.open_path_with_system_opener(&target_path);
            } else if target_path.is_dir() {
                self.enter_child_dir(&target_path);
            } else if use_editor {
                self.open_in_editor(&target_path, terminal)?;
            } else {
                self.open_path_with_system_opener(&target_path);
            }
        }
        Ok(())
    }

    /// Reload clean panes in one group, truncating invalidated child columns and walking up if root vanished.
    fn reload_clean_group(
        cols: &mut Vec<DirectoryBuffer>,
        active_col: &mut usize,
        view_offset: &mut usize,
        budget: usize,
        show_hidden: bool,
        natural_sort: bool,
    ) {
        let mut valid_len = cols.len();
        for (idx, col) in cols.iter_mut().enumerate() {
            if !col.is_dirty() && col.reload(show_hidden, natural_sort).is_err() {
                valid_len = idx;
                break;
            }
        }
        if valid_len == 0 && !cols.is_empty() {
            let mut probe = cols[0].current_dir.clone();
            while !probe.exists() {
                if let Some(parent) = probe.parent() {
                    probe = parent.to_path_buf();
                } else {
                    probe = PathBuf::from("/");
                    break;
                }
            }
            if let Ok(fresh) = DirectoryBuffer::load(&probe, show_hidden, natural_sort) {
                *cols = vec![fresh];
                *active_col = 0;
            }
        } else {
            cols.truncate(valid_len);
            if !cols.is_empty() {
                *active_col = (*active_col).min(cols.len() - 1);
            }
        }
        *view_offset = Self::clamp_view_offset_in_place(cols.len(), *active_col, *view_offset, budget);
    }

    /// Reload all unmodified columns across all open groups, pruning deleted child panes and refreshing preview.
    fn reload_clean_columns(&mut self) {
        let show_hidden = self.config.show_hidden;
        let natural_sort = self.config.natural_sort;
        let total = self.group_slots.len();
        let active_budget = self.active_group_budget();
        Self::reload_clean_group(
            &mut self.columns,
            &mut self.active_col,
            &mut self.view_offset,
            active_budget,
            show_hidden,
            natural_sort,
        );
        for (g_idx, slot) in self.group_slots.iter_mut().enumerate() {
            if let Some(g) = slot {
                let budget = group_pane_budget(g_idx, total);
                Self::reload_clean_group(
                    &mut g.columns,
                    &mut g.active_col,
                    &mut g.view_offset,
                    budget,
                    show_hidden,
                    natural_sort,
                );
            }
        }
        self.sync_cursor_to_filtered_view(false);
    }

    /// Focus or load the child directory column on the right, stashing any closed dirty panes.
    fn enter_child_dir(&mut self, target_path: &Path) {
        let next_col = self.active_col + 1;
        if next_col < self.columns.len() && self.columns[next_col].current_dir == target_path {
            self.active_filter = None;
            self.active_col += 1;
            self.ensure_child_preview();
        } else {
            match self.load_or_unstash_buffer(target_path) {
                Ok(buf) => {
                    if next_col < self.columns.len() {
                        let removed: Vec<DirectoryBuffer> = self.columns.drain(next_col..).collect();
                        for old in removed {
                            self.stash_if_dirty(old);
                        }
                    }
                    self.active_filter = None;
                    self.columns.push(buf);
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

    /// Save current global state (all columns, stashed buffers, focus, viewport, clipboard) onto the global undo timeline.
    fn push_undo_snapshot(&mut self) {
        self.undo_history.push(self.capture_buffer_snapshot());
        self.redo_history.clear();
    }

    /// Capture a full snapshot of columns, split groups, stashed buffers, focus, and clipboards.
    fn capture_buffer_snapshot(&self) -> GlobalUndoEntry {
        GlobalUndoEntry::BufferEdit {
            columns: self.columns.clone(),
            group_slots: self.group_slots.clone(),
            active_group: self.active_group,
            stashed_buffers: self.stashed_buffers.clone(),
            active_col: self.active_col,
            view_offset: self.view_offset,
            clipboard: self.clipboard.clone(),
            text_clipboard: self.text_clipboard.clone(),
        }
    }

    /// Restore a saved [`GlobalUndoEntry::BufferEdit`] snapshot, returning the pre-restore snapshot for redo/undo.
    fn restore_buffer_snapshot(&mut self, entry: GlobalUndoEntry) -> GlobalUndoEntry {
        let current = self.capture_buffer_snapshot();
        if let GlobalUndoEntry::BufferEdit {
            columns,
            group_slots,
            active_group,
            stashed_buffers,
            active_col,
            view_offset,
            clipboard,
            text_clipboard,
        } = entry
        {
            self.columns = columns;
            self.group_slots = group_slots;
            self.active_group = active_group;
            self.stashed_buffers = stashed_buffers;
            self.active_col = active_col;
            self.view_offset = view_offset;
            self.clipboard = clipboard;
            self.text_clipboard = text_clipboard;
            self.rebalance_all_group_viewports();
        }
        current
    }

    /// Global undo across all columns (uncommitted edits first, then committed filesystem changes).
    fn undo(&mut self) -> Result<bool> {
        let prev_loc = self
            .columns
            .get(self.active_col)
            .map(|c| (self.active_group, self.active_col, c.current_dir.clone()));
        match self.undo_history.pop() {
            Some(entry @ GlobalUndoEntry::BufferEdit { .. }) => {
                let prev = self.restore_buffer_snapshot(entry);
                self.redo_history.push(prev);
                let cur_loc = self
                    .columns
                    .get(self.active_col)
                    .map(|c| (self.active_group, self.active_col, c.current_dir.clone()));
                if prev_loc != cur_loc {
                    self.active_filter = None;
                } else {
                    self.sync_cursor_to_filtered_view(false);
                }
                self.set_status("Undid edit");
                Ok(true)
            }
            Some(GlobalUndoEntry::FsCommit { actions }) => {
                for (rev_idx, action) in actions.iter().enumerate().rev() {
                    if let Err(e) = action.revert() {
                        let remaining = actions[..=rev_idx].to_vec();
                        let reverted = actions[rev_idx + 1..].to_vec();
                        if !remaining.is_empty() {
                            self.undo_history
                                .push(GlobalUndoEntry::FsCommit { actions: remaining });
                        }
                        if !reverted.is_empty() {
                            self.redo_history
                                .push(GlobalUndoEntry::FsCommit { actions: reverted });
                        }
                        self.reload_columns_after_fs_change();
                        return Err(e);
                    }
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
    #[cfg_attr(not(test), allow(dead_code))]
    fn redo(&mut self) -> Result<bool> {
        self.redo_with_terminal(None)
    }

    /// Global redo with optional interactive terminal access for encrypted archive redo.
    fn redo_with_terminal(&mut self, mut terminal: Option<&mut Terminal>) -> Result<bool> {
        let prev_loc = self
            .columns
            .get(self.active_col)
            .map(|c| (self.active_group, self.active_col, c.current_dir.clone()));
        match self.redo_history.pop() {
            Some(entry @ GlobalUndoEntry::BufferEdit { .. }) => {
                let prev = self.restore_buffer_snapshot(entry);
                self.undo_history.push(prev);
                let cur_loc = self
                    .columns
                    .get(self.active_col)
                    .map(|c| (self.active_group, self.active_col, c.current_dir.clone()));
                if prev_loc != cur_loc {
                    self.active_filter = None;
                } else {
                    self.sync_cursor_to_filtered_view(false);
                }
                self.set_status("Redid edit");
                Ok(true)
            }
            Some(GlobalUndoEntry::FsCommit { actions }) => {
                for (idx, action) in actions.iter().enumerate() {
                    if let Err(e) = action.reapply_with_terminal(terminal.as_deref_mut()) {
                        let applied = actions[..idx].to_vec();
                        let remaining = actions[idx..].to_vec();
                        if !applied.is_empty() {
                            self.undo_history
                                .push(GlobalUndoEntry::FsCommit { actions: applied });
                        }
                        if !remaining.is_empty() {
                            self.redo_history
                                .push(GlobalUndoEntry::FsCommit { actions: remaining });
                        }
                        self.reload_columns_after_fs_change();
                        return Err(e);
                    }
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
        let trash_dir = self.active_trash_files_dir();
        let undo_batch = match execute_plan_with_trash_root(
            &plan,
            self.config.trash_deletes,
            terminal,
            &trash_dir,
        ) {
            Ok(batch) => batch,
            Err(err) => {
                if let Some(partial) = err.downcast_ref::<crate::engine::PartialExecutionError>()
                    && (!partial.remaining_undo.is_empty() || partial.had_permanent_removal)
                {
                    self.undo_history
                        .retain(|e| matches!(e, GlobalUndoEntry::FsCommit { .. }));
                    if !partial.remaining_undo.is_empty() {
                        self.undo_history.push(GlobalUndoEntry::FsCommit {
                            actions: partial.remaining_undo.clone(),
                        });
                    }
                    self.redo_history.clear();
                    self.stashed_buffers.clear();
                    self.reload_columns_after_fs_change();
                }
                return Err(err);
            }
        };
        if count > 0 {
            // Materialized uncommitted buffer edits are now represented by the applied commit
            // (even for non-undoable permanent deletions so `u` cannot resurrect deleted entries).
            self.undo_history
                .retain(|e| matches!(e, GlobalUndoEntry::FsCommit { .. }));
            self.redo_history.clear();
            if !undo_batch.is_empty() {
                self.undo_history
                    .push(GlobalUndoEntry::FsCommit { actions: undo_batch });
            }
        }

        self.stashed_buffers.clear();
        self.reload_columns_after_fs_change();
        let noun = if count == 1 { "change" } else { "changes" };
        self.set_status(format!(
            "Successfully applied {} {} across directories",
            count, noun
        ));
        Ok(())
    }

    /// Reload one group's column chain after disk changes, walking up to an existing parent if col 0 disappeared.
    /// Returns `true` when col 0 fell back to an ancestor directory.
    fn reload_group_after_fs_change(
        cols: &mut Vec<DirectoryBuffer>,
        active_col: &mut usize,
        view_offset: &mut usize,
        budget: usize,
        show_hidden: bool,
        natural_sort: bool,
    ) -> bool {
        let mut valid_len = 0;
        for col in cols.iter_mut() {
            if col.reload(show_hidden, natural_sort).is_ok() {
                valid_len += 1;
            } else {
                break;
            }
        }

        let mut fell_back = false;
        if valid_len == 0 && !cols.is_empty() {
            fell_back = true;
            let mut probe = cols[0].current_dir.clone();
            while !probe.is_dir() {
                if let Some(p) = probe.parent() {
                    probe = p.to_path_buf();
                } else {
                    break;
                }
            }
            if let Ok(buf) = DirectoryBuffer::load(&probe, show_hidden, natural_sort) {
                *cols = vec![buf];
            }
        } else if valid_len < cols.len() {
            cols.truncate(valid_len);
        }

        if !cols.is_empty() {
            *active_col = (*active_col).min(cols.len() - 1);
        }
        *view_offset = Self::clamp_view_offset_in_place(cols.len(), *active_col, *view_offset, budget);
        fell_back
    }

    /// Reload open directory columns across all open `:e` groups after a disk transaction (`:w`, `u`, `Ctrl-r`),
    /// pruning any child columns whose directories were deleted or renamed.
    fn reload_columns_after_fs_change(&mut self) {
        let show_hidden = self.config.show_hidden;
        let natural_sort = self.config.natural_sort;
        let total = self.group_slots.len();
        let active_budget = self.active_group_budget();

        if Self::reload_group_after_fs_change(
            &mut self.columns,
            &mut self.active_col,
            &mut self.view_offset,
            active_budget,
            show_hidden,
            natural_sort,
        ) {
            self.active_filter = None;
        }
        for (g_idx, slot) in self.group_slots.iter_mut().enumerate() {
            if let Some(g) = slot {
                let budget = group_pane_budget(g_idx, total);
                Self::reload_group_after_fs_change(
                    &mut g.columns,
                    &mut g.active_col,
                    &mut g.view_offset,
                    budget,
                    show_hidden,
                    natural_sort,
                );
            }
        }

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

        self.sync_cursor_to_filtered_view(false);
    }

    /// Safely paste clipboard items (or inline text from char-wise Visual yank/cut)
    /// after (`after == true`, 'p') or before ('P') the cursor.
    fn paste_clipboard(&mut self, after: bool) {
        if let Some(inline_text) = self.text_clipboard.clone() {
            if self.active_buffer().current_line().is_none() || self.reject_dot_mutation() {
                return;
            }
            self.push_undo_snapshot();
            let cur_col = self.active_buffer().cursor_col;
            if let Some(line) = self.active_buffer_mut().current_line_mut() {
                let mut chars: Vec<char> = line.text.chars().collect();
                let insert_pos = if after && !chars.is_empty() {
                    (cur_col + 1).min(chars.len())
                } else {
                    cur_col.min(chars.len())
                };
                let ins_chars: Vec<char> = inline_text.chars().collect();
                let ins_len = ins_chars.len();
                chars.splice(insert_pos..insert_pos, ins_chars);
                line.text = chars.into_iter().collect();
                if ins_len > 0 {
                    self.active_buffer_mut().cursor_col = insert_pos + ins_len - 1;
                }
            }
            self.active_buffer_mut().clamp_cursor_normal();
            self.sync_cursor_to_filtered_view(false);
            return;
        }

        if self.clipboard.is_empty() {
            return;
        }

        let items = self.clipboard.clone();
        let min_before_idx = usize::from(
            self.active_buffer()
                .lines
                .first()
                .is_some_and(|l| l.is_current_dir),
        );
        let mut before_insert_idx = self
            .active_buffer()
            .cursor_row
            .max(min_before_idx)
            .min(self.active_buffer().lines.len());

        let mut first_inserted_row: Option<usize> = None;
        let mut consumed_cut_indices: Vec<usize> = Vec::new();
        let mut skipped_msg: Option<String> = None;
        let mut snapshot_taken = false;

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
                if let Some(ref src) = pasted_line.source_path {
                    let source_exists = src.symlink_metadata().is_ok();
                    if !source_exists {
                        consumed_cut_indices.push(idx);
                        skipped_msg = Some(format!(
                            "Error: cut item '{}' no longer exists on disk",
                            pasted_line.clean_name()
                        ));
                        continue;
                    }

                    let is_same_dir = src
                        .parent()
                        .map(|p| p == self.active_buffer().current_dir)
                        .unwrap_or(false);

                    // Skip re-inserting a disk item already present in this buffer
                    let already_in_buf = self
                        .active_buffer()
                        .lines
                        .iter()
                        .any(|l| l.source_path.as_ref() == Some(src));
                    if already_in_buf {
                        consumed_cut_indices.push(idx);
                        skipped_msg = Some(format!(
                            "Item '{}' is already in this directory",
                            pasted_line.clean_name()
                        ));
                        continue;
                    }

                    if !is_same_dir {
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
                    } else {
                        // Recover EntryId if this item was cut from here, moved elsewhere, and cut+pasted back
                        pasted_line.entry_id = self
                            .active_buffer()
                            .baseline
                            .iter()
                            .find(|(id, (name, _))| {
                                Some(self.active_buffer().current_dir.join(name))
                                    == pasted_line.source_path
                                    && !self
                                        .active_buffer()
                                        .lines
                                        .iter()
                                        .any(|l| l.entry_id == Some(**id))
                            })
                            .map(|(id, _)| *id);
                    }
                }
            } else {
                pasted_line.entry_id = None;
                pasted_line.copy_source = pasted_line
                    .source_path
                    .take()
                    .or(pasted_line.copy_source);
            }

            if !snapshot_taken {
                self.push_undo_snapshot();
                snapshot_taken = true;
            }
            self.active_buffer_mut().lines.insert(insert_idx, pasted_line);
            if first_inserted_row.is_none() {
                first_inserted_row = Some(insert_idx);
            }
            if after {
                self.active_buffer_mut().cursor_row = insert_idx;
            } else {
                before_insert_idx = insert_idx + 1;
            }

            // Consume cut items so pressing `p` again does not create phantom empty files;
            // yanked (`yy`) items retain their `source_path` for repeated pastes.
            if item.is_cut {
                consumed_cut_indices.push(idx);
            }
        }

        for idx in consumed_cut_indices.into_iter().rev() {
            if idx < self.clipboard.len() {
                self.clipboard.remove(idx);
            }
        }
        if let Some(first_row) = first_inserted_row {
            self.active_buffer_mut().cursor_row = first_row;
        }
        if let Some(msg) = skipped_msg {
            self.set_status(msg);
        }

        self.sync_cursor_to_filtered_view(false);
    }

    /// Resolve the currently selected entry to its real filesystem path.
    /// Symbolic links are resolved to their original target; broken or missing
    /// targets record an error status and return `None`.
    fn resolve_selected_target(&mut self) -> Option<PathBuf> {
        self.resolve_selected_target_for("open")
    }

    /// Resolve the currently selected entry to its real filesystem path using `action`
    /// (`"open"` or `"bookmark"`) in error messages.
    fn resolve_selected_target_for(&mut self, action: &str) -> Option<PathBuf> {
        let (raw_path, clean_name, is_dot) = self.columns.get(self.active_col).and_then(|c| {
            c.current_line().map(|l| {
                (
                    c.current_dir.join(l.clean_name()),
                    l.clean_name().to_string(),
                    l.is_current_dir,
                )
            })
        })?;

        if is_dot {
            return Some(self.columns[self.active_col].current_dir.clone());
        }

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
                                "Error: cannot {} link '{}' -> '{}': {}",
                                action,
                                clean_name,
                                target.display(),
                                e
                            ),
                            Err(_) => {
                                format!("Error: cannot {} link '{}': {}", action, clean_name, e)
                            }
                        };
                        self.set_status(detail);
                        None
                    }
                }
            }
            Ok(_) => Some(raw_path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.set_status(format!(
                    "Error: cannot {} '{}' (does not exist on disk)",
                    action, clean_name
                ));
                None
            }
            Err(e) => {
                self.set_status(format!("Error: cannot {} '{}': {}", action, clean_name, e));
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
        let next_level = current_level.saturating_add(1);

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
        self.reload_clean_columns();
        Ok(())
    }

    /// Resolve configured editor binary + args, returning `None` if `default_editor` is empty
    /// or reporting an error if the configured editor binary cannot be found.
    fn resolve_editor_launch(&mut self) -> Option<(String, Vec<String>, String)> {
        let parts = split_command_words(&self.config.default_editor);
        let (bin, args) = parts.split_first()?;
        let home = resolve_home_dir();
        let path_env = std::env::var_os("PATH");
        if let Some(resolved_bin) =
            resolve_command_bin(bin, home.as_deref(), path_env.as_deref())
        {
            Some((resolved_bin, args.to_vec(), bin.clone()))
        } else {
            let hint = if bin.eq_ignore_ascii_case("neovim") {
                " (also tried 'nvim')"
            } else {
                ""
            };
            self.set_status(format!(
                "Error: configured editor '{}'{} was not found (check default_editor / $EDITOR / $VISUAL)",
                bin, hint
            ));
            None
        }
    }

    /// Open a file in the user's configured editor, falling back to `opener`
    /// only when no editor is configured (`default_editor` / `$EDITOR` / `$VISUAL` are empty).
    /// Prompts for confirmation when the target is a binary file, PDF, or other non-text file.
    /// Directories are never launched in `$EDITOR`.
    fn open_in_editor(&mut self, path: &Path, terminal: &mut Terminal) -> Result<()> {
        if path.is_dir() {
            return Ok(());
        }
        let parts = split_command_words(&self.config.default_editor);
        if parts.is_empty() || parts[0].trim().is_empty() {
            self.open_path_with_system_opener(path);
            return Ok(());
        }

        let Some((resolved_bin, args, editor_name)) = self.resolve_editor_launch() else {
            return Ok(());
        };

        if let Some(reason) = detect_non_text_file(path) {
            self.mode = Mode::ConfirmOpenModal {
                path: path.to_path_buf(),
                reason,
                editor: editor_name,
                opener: self.config.opener.clone(),
                selected: 0,
            };
            return Ok(());
        }

        self.launch_terminal_program(&resolved_bin, &args, path, terminal)
    }

    /// Launch `path` in the configured editor after the user confirmed opening a non-text file.
    fn open_in_editor_confirmed(&mut self, path: &Path, terminal: &mut Terminal) -> Result<()> {
        if path.is_dir() {
            return Ok(());
        }
        if split_command_words(&self.config.default_editor).is_empty() {
            self.open_path_with_system_opener(path);
            return Ok(());
        }
        let Some((resolved_bin, args, _)) = self.resolve_editor_launch() else {
            return Ok(());
        };
        self.launch_terminal_program(&resolved_bin, &args, path, terminal)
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

        let parts = split_command_words(program_cmd);
        let Some((bin, args)) = parts.split_first() else {
            return Ok(());
        };

        let home = resolve_home_dir();
        let path_env = std::env::var_os("PATH");
        let launch_bin = resolve_command_bin(bin, home.as_deref(), path_env.as_deref())
            .unwrap_or_else(|| expand_tilde(bin, home.as_deref()));

        if self.is_terminal_program(&launch_bin) || self.is_terminal_program(bin) {
            self.launch_terminal_program(&launch_bin, args, &target, terminal)?;
        } else {
            self.spawn_detached_program(&launch_bin, args, &target);
        }
        Ok(())
    }

    /// Heuristic to detect interactive terminal programs that require suspending the TUI.
    fn is_terminal_program(&self, bin: &str) -> bool {
        let bin_name = Path::new(bin)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(bin)
            .to_ascii_lowercase();

        let configured_words = split_command_words(&self.config.default_editor);
        let configured_editor = configured_words
            .first()
            .and_then(|s| Path::new(s).file_name().and_then(|n| n.to_str()))
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();

        let is_known_gui = matches!(
            bin_name.as_str(),
            "code"
                | "codium"
                | "subl"
                | "zed"
                | "kate"
                | "gedit"
                | "gnome-text-editor"
                | "mousepad"
                | "geany"
                | "gvim"
                | "neovide"
                | "emacs"
        );
        (!is_known_gui && !configured_editor.is_empty() && bin_name == configured_editor)
            || (configured_editor == "neovim" && bin_name == "nvim")
            || matches!(
                bin_name.as_str(),
                "vi" | "vim"
                    | "nvim"
                    | "neovim"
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
    fn launch_terminal_program(
        &mut self,
        bin: &str,
        args: &[String],
        path: &Path,
        terminal: &mut Terminal,
    ) -> Result<()> {
        let cwd = self.active_buffer().current_dir.clone();
        let was_active = terminal.is_active();
        let current_level: usize = std::env::var("EULER_LEVEL")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0);
        let next_level = current_level.saturating_add(1);

        terminal.suspend()?;

        let mut cmd = Command::new(bin);
        cmd.current_dir(&cwd)
            .env("EULER_LEVEL", next_level.to_string());
        cmd.args(args);
        cmd.arg(path);
        cmd.stdin(std::process::Stdio::inherit());
        cmd.stdout(std::process::Stdio::inherit());
        cmd.stderr(std::process::Stdio::inherit());

        let status = cmd.status();

        if was_active {
            terminal.resume()?;
        }

        match status {
            Ok(s) if !s.success() => {
                self.set_status(format!("Error: '{}' exited with {}", bin, s));
            }
            Err(e) => {
                self.set_status(format!("Error: failed to run '{}': {}", bin, e));
            }
            _ => {}
        }
        self.reload_clean_columns();

        Ok(())
    }

    /// Parse a command string and launch the target item detached in background.
    fn launch_detached_from_cmd(&mut self, cmd_str: &str, default_bin: &str, target: &Path) {
        let parts = split_command_words(cmd_str);
        let home = resolve_home_dir();
        let path_env = std::env::var_os("PATH");
        let (bin, args): (String, &[String]) = match parts.split_first() {
            Some((b, a)) if !b.trim().is_empty() => {
                let expanded = expand_tilde(b, home.as_deref());
                let resolved =
                    resolve_command_bin(&expanded, home.as_deref(), path_env.as_deref())
                        .unwrap_or(expanded);
                (resolved, a)
            }
            _ => (default_bin.to_string(), &[][..]),
        };

        self.spawn_detached_program(&bin, args, target);
    }

    /// Spawn a program detached in background and report stderr/non-zero failures asynchronously.
    fn spawn_detached_program(&mut self, bin: &str, args: &[String], target: &Path) {
        let cwd = self.active_buffer().current_dir.clone();
        let res = Command::new(bin)
            .current_dir(&cwd)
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
                        let detail = stderr
                            .lines()
                            .find(|l| !l.trim().is_empty())
                            .unwrap_or("")
                            .trim();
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

/// Format an unsigned integer with ASCII thousand separators (e.g. `1536` -> `"1,536"`).
fn format_with_commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, ch) in s.chars().enumerate() {
        if idx > 0 && (s.len() - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Format a byte count into a human-readable IEC size string with exact bytes.
fn format_size_human(bytes: u64) -> String {
    if bytes < 1024 {
        return if bytes == 1 {
            "1 byte".to_string()
        } else {
            format!("{} bytes", bytes)
        };
    }
    const UNITS: &[&str] = &["KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut val = bytes as f64 / 1024.0;
    let mut unit_idx = 0usize;
    while val >= 1024.0 && unit_idx + 1 < UNITS.len() {
        val /= 1024.0;
        unit_idx += 1;
    }
    format!(
        "{:.2} {} ({} bytes)",
        val,
        UNITS[unit_idx],
        format_with_commas(bytes)
    )
}

/// Summarize immediate child count (files and folders) for a directory without recursive traversal.
fn inspect_dir_summary(path: &Path) -> (String, PropertyTone) {
    let entries = match std::fs::read_dir(path) {
        Ok(rd) => rd,
        Err(e) => return (format!("Unreadable ({})", e), PropertyTone::Error),
    };
    let mut files = 0usize;
    let mut dirs = 0usize;
    for entry in entries.flatten() {
        let is_dir = std::fs::metadata(entry.path()).is_ok_and(|m| m.is_dir());
        if is_dir {
            dirs += 1;
        } else {
            files += 1;
        }
    }
    let total = files + dirs;
    if total == 0 {
        return ("Empty directory".to_string(), PropertyTone::Muted);
    }
    let item_s = if total == 1 { "" } else { "s" };
    let file_s = if files == 1 { "" } else { "s" };
    let dir_s = if dirs == 1 { "" } else { "s" };
    (
        format!(
            "{} item{} ({} file{}, {} folder{})",
            total, item_s, files, file_s, dirs, dir_s
        ),
        PropertyTone::Normal,
    )
}

/// Format Unix permission bits and file type into `drwxr-xr-x (0755)` notation.
#[cfg(unix)]
fn format_unix_permissions(mode: u32, ft: &std::fs::FileType) -> String {
    use std::os::unix::fs::FileTypeExt;
    let kind_ch = if ft.is_dir() {
        'd'
    } else if ft.is_symlink() {
        'l'
    } else if ft.is_fifo() {
        'p'
    } else if ft.is_socket() {
        's'
    } else if ft.is_block_device() {
        'b'
    } else if ft.is_char_device() {
        'c'
    } else {
        '-'
    };
    let bit = |mask: u32, ch: char| if mode & mask != 0 { ch } else { '-' };
    let u_x = match (mode & 0o100 != 0, mode & 0o4000 != 0) {
        (true, true) => 's',
        (false, true) => 'S',
        (true, false) => 'x',
        (false, false) => '-',
    };
    let g_x = match (mode & 0o010 != 0, mode & 0o2000 != 0) {
        (true, true) => 's',
        (false, true) => 'S',
        (true, false) => 'x',
        (false, false) => '-',
    };
    let o_x = match (mode & 0o001 != 0, mode & 0o1000 != 0) {
        (true, true) => 't',
        (false, true) => 'T',
        (true, false) => 'x',
        (false, false) => '-',
    };
    format!(
        "{}{}{}{}{}{}{}{}{}{} ({:04o})",
        kind_ch,
        bit(0o400, 'r'),
        bit(0o200, 'w'),
        u_x,
        bit(0o040, 'r'),
        bit(0o020, 'w'),
        g_x,
        bit(0o004, 'r'),
        bit(0o002, 'w'),
        o_x,
        mode & 0o7777
    )
}

/// Look up a numeric UID or GID name from `/etc/passwd` or `/etc/group`.
#[cfg(unix)]
fn lookup_etc_id_name(path: &str, target_id: u32) -> Option<String> {
    let contents = std::fs::read_to_string(path).ok()?;
    for line in contents.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split(':');
        let (Some(name), Some(_pw), Some(id_str)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if id_str.trim().parse::<u32>().ok() == Some(target_id) {
            return Some(name.to_string());
        }
    }
    None
}

/// Format Unix owner and group names (falling back to numeric IDs when unmapped).
#[cfg(unix)]
fn resolve_unix_owner_group(uid: u32, gid: u32) -> String {
    let user = lookup_etc_id_name("/etc/passwd", uid)
        .map_or_else(|| uid.to_string(), |n| format!("{} ({})", n, uid));
    let group = lookup_etc_id_name("/etc/group", gid)
        .map_or_else(|| gid.to_string(), |n| format!("{} ({})", n, gid));
    format!("{} : {}", user, group)
}

/// Classify known non-text / non-editor file extensions (PDF, media, archives, binaries, office docs).
fn classify_non_text_extension(path: &Path) -> Option<String> {
    let file_name = path.file_name()?.to_str()?;
    if let Some((_, fmt)) = strip_archive_extension(file_name) {
        return Some(format!("Archive file ({})", fmt.label()));
    }
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let kind = match ext.as_str() {
        "pdf" => return Some("PDF document (.pdf)".to_string()),
        "ps" | "eps" | "dvi" | "djvu" | "epub" | "mobi" | "azw3" => "Document / eBook",
        "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "ods" | "odp" => {
            "Office document"
        }
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "ico" | "icns" | "tiff" | "tif"
        | "psd" | "xcf" | "heic" | "heif" | "avif" | "raw" | "cr2" | "nef" => "Image file",
        "mp4" | "mkv" | "avi" | "mov" | "webm" | "flv" | "wmv" | "m4v" | "mpeg" | "mpg" => {
            "Video file"
        }
        "mp3" | "wav" | "flac" | "ogg" | "opus" | "aac" | "m4a" | "wma" | "mid" | "midi" => {
            "Audio file"
        }
        "ttf" | "otf" | "woff" | "woff2" | "eot" => "Font file",
        "exe" | "dll" | "so" | "dylib" | "a" | "o" | "obj" | "bin" | "elf" | "class" | "pyc"
        | "pyo" | "wasm" | "pdb" | "rlib" | "rmeta" | "ko" => "Binary / compiled file",
        "sqlite" | "sqlite3" | "db" => "Database file",
        "iso" | "img" | "dmg" | "deb" | "rpm" | "apk" | "jar" | "war" | "ear" | "whl"
        | "appimage" | "cab" | "bz2" | "lz4" => "Binary package / image",
        _ => return None,
    };
    Some(format!("{} (.{})", kind, ext))
}

/// Detect whether `path` is a binary file, PDF, media/archive file, or non-regular special file
/// that should ask confirmation before launching in Neovim / `$EDITOR`.
fn detect_non_text_file(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.is_dir() {
        return None;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        let ft = meta.file_type();
        if ft.is_fifo() {
            return Some("Named pipe (FIFO)".to_string());
        }
        if ft.is_socket() {
            return Some("Unix socket".to_string());
        }
        if ft.is_block_device() {
            return Some("Block device".to_string());
        }
        if ft.is_char_device() {
            return Some("Character device".to_string());
        }
    }

    if let Some(ext_reason) = classify_non_text_extension(path) {
        return Some(ext_reason);
    }

    let mut file = std::fs::File::open(path).ok()?;
    let mut buf = [0u8; 8192];
    let mut len = 0usize;
    while len < buf.len() {
        use std::io::Read;
        match file.read(&mut buf[len..]) {
            Ok(0) => break,
            Ok(n) => len += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    if len == 0 {
        return None;
    }

    let slice = &buf[..len];
    let hit_read_cap = len == buf.len();

    if slice.starts_with(b"%PDF-") {
        return Some("PDF document".to_string());
    }
    if slice.starts_with(b"\x7fELF") {
        return Some("ELF binary / executable".to_string());
    }
    if slice.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("PNG image".to_string());
    }
    if slice.starts_with(b"GIF87a") || slice.starts_with(b"GIF89a") {
        return Some("GIF image".to_string());
    }
    if slice.starts_with(b"\xff\xd8\xff") {
        return Some("JPEG image".to_string());
    }
    if slice.starts_with(b"PK\x03\x04") || slice.starts_with(b"PK\x05\x06") {
        return Some("ZIP / packaged archive".to_string());
    }
    if slice.starts_with(b"\x1f\x8b\x08") {
        return Some("GZIP compressed data".to_string());
    }
    if slice.starts_with(b"SQLite format 3\0") {
        return Some("SQLite database".to_string());
    }
    if slice.starts_with(b"\x00asm") {
        return Some("WebAssembly binary".to_string());
    }
    if slice.starts_with(b"\xfe\xed\xfa\xce")
        || slice.starts_with(b"\xfe\xed\xfa\xcf")
        || slice.starts_with(b"\xcf\xfa\xed\xfe")
        || slice.starts_with(b"\xce\xfa\xed\xfe")
    {
        return Some("Mach-O binary".to_string());
    }

    if slice.contains(&0) {
        return Some("Binary file (contains NUL bytes)".to_string());
    }

    let valid_utf8_len = match std::str::from_utf8(slice) {
        Ok(_) => len,
        Err(err) => {
            let truncated_at_cap = hit_read_cap && err.error_len().is_none();
            if !truncated_at_cap {
                return Some("Binary file (non-UTF-8 bytes)".to_string());
            }
            err.valid_up_to()
        }
    };

    let ctrl_count = slice[..valid_utf8_len]
        .iter()
        .filter(|&&b| (b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r' | 0x0c | 0x1b)) || b == 0x7f)
        .count();
    if ctrl_count > 2 || ctrl_count * 20 > valid_utf8_len {
        return Some("Binary file (control bytes)".to_string());
    }

    None
}

/// Split a shell-like command string into executable tokens, respecting quotes and escapes.
fn split_command_words(cmd: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut escaped = false;

    for ch in cmd.chars() {
        if escaped {
            current.push(ch);
            in_token = true;
            escaped = false;
            continue;
        }

        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            Some(q) => {
                if ch == '\\' {
                    escaped = true;
                } else if ch == q {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            None => match ch {
                '\\' => {
                    escaped = true;
                    in_token = true;
                }
                '\'' | '"' => {
                    quote = Some(ch);
                    in_token = true;
                }
                c if c.is_whitespace() => {
                    if in_token {
                        words.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                c => {
                    current.push(c);
                    in_token = true;
                }
            },
        }
    }

    if escaped {
        current.push('\\');
        in_token = true;
    }
    if in_token {
        words.push(current);
    }

    words
}

/// Resolve an editor/program binary by expanding `~/`, checking `$PATH` and standard user bin
/// folders, and mapping `"neovim"` to `"nvim"` when no `neovim` binary exists.
fn resolve_command_bin(
    bin: &str,
    home_dir: Option<&Path>,
    path_env: Option<&OsStr>,
) -> Option<String> {
    let expanded = expand_tilde(bin, home_dir);
    if expanded.contains('/') {
        return is_executable_file(Path::new(&expanded)).then_some(expanded);
    }

    let mut candidates = vec![expanded.as_str()];
    if expanded.eq_ignore_ascii_case("neovim") {
        candidates.push("nvim");
    }

    for candidate in &candidates {
        if let Some(paths) = path_env {
            for dir in std::env::split_paths(paths) {
                let full = dir.join(candidate);
                if is_executable_file(&full) {
                    return Some(full.to_string_lossy().into_owned());
                }
            }
        }

        if let Some(home) = home_dir {
            let user_bin_dirs = [
                home.join(".local/share/bob/nvim-bin"),
                home.join(".local/bin"),
                home.join(".cargo/bin"),
            ];
            for dir in &user_bin_dirs {
                let full = dir.join(candidate);
                if is_executable_file(&full) {
                    return Some(full.to_string_lossy().into_owned());
                }
            }
        }
    }

    None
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
            group_slots: vec![None],
            active_group: 0,
            stashed_buffers: BTreeMap::new(),
            active_col: 0,
            view_offset: 0,
            config,
            bookmarks: Bookmarks::default(),
            bookmarks_path: None,
            mode: Mode::Normal,
            pending_plan: None,
            find_session: None,
            undo_history: Vec::new(),
            redo_history: Vec::new(),
            clipboard: Vec::new(),
            text_clipboard: None,
            last_char_find: None,
            search_query: None,
            last_repeat_target: None,
            active_filter: None,
            status_msg: None,
            opener_tx,
            opener_rx,
            should_quit: false,
            quit_after_confirm: false,
            #[cfg(test)]
            trash_files_override: None,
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
        // At start, cursor is at row 1 ("alpha.txt") below "." (row 0)
        assert_eq!(app.active_buffer().cursor_row, 1);

        // Next match 'n': advances to next match at row 2 ("alphabet.txt")
        app.jump_to_match("alpha", true);
        assert_eq!(app.active_buffer().cursor_row, 2);

        // Next match 'n' again: wraps around to row 1 ("alpha.txt")
        app.jump_to_match("alpha", true);
        assert_eq!(app.active_buffer().cursor_row, 1);

        // Previous match 'N': moves backward to row 2 ("alphabet.txt")
        app.jump_to_match("alpha", false);
        assert_eq!(app.active_buffer().cursor_row, 2);

        // Previous match 'N' again: moves backward to row 1 ("alpha.txt")
        app.jump_to_match("alpha", false);
        assert_eq!(app.active_buffer().cursor_row, 1);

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
        app.active_buffer_mut().lines[1].text = "folder2".to_string();

        // 3. Pressing undo ('u') first undoes ONLY the rename, NOT the delete!
        assert!(app.undo().unwrap());
        assert_eq!(app.active_buffer().lines.len(), 2);
        assert_eq!(app.active_buffer().lines[1].clean_name(), "folder1");

        // 4. Pressing undo ('u') a second time undoes the delete!
        assert!(app.undo().unwrap());
        assert_eq!(app.active_buffer().lines.len(), 3);

        // 5. Redo rename? Actually 1st redo redoes delete, then redo rename or delete remaining line:
        assert!(app.redo().unwrap()); // Redoes dd
        app.push_undo_snapshot();
        let _ = app.active_buffer_mut().delete_line();
        assert_eq!(app.active_buffer().lines.len(), 1);
        assert!(app.active_buffer().lines[0].is_current_dir);

        // Pasting into a buffer containing only "." with 'p' or 'P' must never panic
        app.paste_clipboard(true);
        assert_eq!(app.active_buffer().lines.len(), 2);
        assert_eq!(app.active_buffer().lines[1].clean_name(), "a_file.txt");

        // 6. Test renaming an open child column folder + apply_plan reloads safely
        app.reload_columns_after_fs_change();
        app.active_buffer_mut().cursor_row = 2; // folder1
        app.ensure_child_preview();
        assert_eq!(app.columns.len(), 2);
        app.active_buffer_mut().lines[2].text = "folder_renamed".to_string();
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
        assert_eq!(app.columns[0].lines.len(), 2);
        assert_eq!(app.columns[1].lines.len(), 2);
        assert_eq!(app.columns[1].lines[1].clean_name(), "note.txt");

        // Step 3: Rename in Col 1 to 'moved_note.txt'
        app.push_undo_snapshot();
        app.active_buffer_mut().lines[1].text = "moved_note.txt".to_string();

        // Still standing in Col 1: press 'u' 3 times — must undo everything across ALL columns chronologically!
        assert!(app.undo().unwrap()); // Undoes rename in Col 1
        assert_eq!(app.columns[1].lines[1].clean_name(), "note.txt");

        assert!(app.undo().unwrap()); // Undoes paste in Col 1 (and restores clipboard cut item!)
        assert_eq!(app.columns[1].lines.len(), 1);
        assert!(app.columns[1].lines[0].is_current_dir);
        assert_eq!(app.clipboard.len(), 1);
        assert!(app.clipboard[0].is_cut);

        assert!(app.undo().unwrap()); // Undoes dd in Col 0 (jumps focus back to Col 0 and restores note.txt!)
        assert_eq!(app.active_col, 0);
        assert_eq!(app.columns[0].lines.len(), 3);

        // Press Ctrl-r 3 times: global redo replays all steps across columns!
        assert!(app.redo().unwrap()); // Redoes dd in Col 0
        assert_eq!(app.columns[0].lines.len(), 2);
        assert!(app.redo().unwrap()); // Redoes paste in Col 1
        assert_eq!(app.active_col, 1);
        assert_eq!(app.columns[1].lines[1].clean_name(), "note.txt");
        assert!(app.redo().unwrap()); // Redoes rename in Col 1
        assert_eq!(app.columns[1].lines[1].clean_name(), "moved_note.txt");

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
                line: app.active_buffer().lines[1].clone(),
                is_cut: false,
            },
            ClipboardItem {
                line: app.active_buffer().lines[2].clone(),
                is_cut: false,
            },
        ];
        app.active_buffer_mut().cursor_row = 3; // c.txt
        app.paste_clipboard(false);

        let names: Vec<&str> = app
            .active_buffer()
            .lines
            .iter()
            .map(|l| l.clean_name())
            .collect();
        assert_eq!(
            names,
            vec![".", "a.txt", "b.txt", "a.txt", "b.txt", "c.txt"]
        );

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

        // Open dir_a in col 1 (dir_a is row 1 in col 0)
        app.columns[0].cursor_row = 1;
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

        // Successful shell command creates a file in active dir, increments EULER_LEVEL, and reloads buffer
        let expected_level = std::env::var("EULER_LEVEL")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(0)
            .saturating_add(1)
            .to_string();
        app.execute_colon_command("!touch created_by_shell.txt; echo $EULER_LEVEL > level.txt", &mut term)
            .unwrap();
        assert!(temp_dir.join("created_by_shell.txt").exists());
        assert_eq!(
            fs::read_to_string(temp_dir.join("level.txt")).unwrap().trim(),
            expected_level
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
        app.active_buffer_mut().lines[1].text = "bundle".to_string();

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

        // 3. When trash_deletes=false the original archive was permanently removed, so undo must
        // NOT delete the sole remaining extracted directory (only plan1's copy+extract was undoable).
        assert!(app.undo().unwrap());
        assert!(src_dir.join("bundle").exists());
        assert!(!app.undo().unwrap());
        assert!(src_dir.join("bundle").exists());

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
        app.active_buffer_mut().lines[1].text = "my_folder.zip".to_string();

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
        app.active_buffer_mut().lines[1].text = "folder_2".to_string();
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
        app.active_buffer_mut().lines[1].text = "f1.zip".to_string();
        app.execute_colon_command("w", &mut term).unwrap();
        assert!(matches!(app.mode, Mode::ArchiveChoiceModal { .. }));

        // Choose '1' (Convert): because trash_deletes=false and confirm_diff=true, ConfirmModal warns first
        app.handle_archive_choice_modal(
            KeyEvent::from(KeyCode::Char('1')),
            0,
            false,
            &mut term,
        )
        .unwrap();
        assert!(matches!(app.mode, Mode::ConfirmModal { .. }));
        app.handle_confirm_modal(KeyEvent::from(KeyCode::Char('y')), 0, &mut term)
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
        assert!(matches!(app.mode, Mode::ConfirmModal { .. }));
        app.handle_confirm_modal(KeyEvent::from(KeyCode::Char('y')), 0, &mut term)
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

    #[test]
    fn test_word_end_e_and_char_find_repeat_motions() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_motions_app_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();
        fs::write(temp_dir.join("foo_bar-baz.txt"), "").unwrap();

        let mut app = App::new(&temp_dir, Config::default()).unwrap();
        assert_eq!(app.active_buffer().cursor_col, 0);

        // 'e' walks to the end of each word/symbol run: "foo_bar" (6) -> '-' (7) -> "baz" (10) -> '.' (11) -> "txt" (14)
        app.apply_horizontal_motion(KeyCode::Char('e'));
        assert_eq!(app.active_buffer().cursor_col, 6);
        app.apply_horizontal_motion(KeyCode::Char('e'));
        assert_eq!(app.active_buffer().cursor_col, 7);
        app.apply_horizontal_motion(KeyCode::Char('e'));
        assert_eq!(app.active_buffer().cursor_col, 10);
        app.apply_horizontal_motion(KeyCode::Char('e'));
        assert_eq!(app.active_buffer().cursor_col, 11);
        app.apply_horizontal_motion(KeyCode::Char('e'));
        assert_eq!(app.active_buffer().cursor_col, 14);

        // Reset to col 0; apply f't' then repeat with 'n' / 'N' (without mutating saved direction)
        app.apply_horizontal_motion(KeyCode::Char('0'));
        assert_eq!(app.active_buffer().cursor_col, 0);
        app.apply_active_line_motion(LineMotion::CharFind(CharFind {
            kind: CharFindKind::Forward,
            ch: 't',
        }));
        assert_eq!(app.active_buffer().cursor_col, 12); // first 't' in "txt"

        let mut term = Terminal::headless();
        app.handle_key(KeyEvent::from(KeyCode::Char('n')), &mut term)
            .unwrap();
        assert_eq!(app.active_buffer().cursor_col, 14); // second 't' in "txt"

        app.handle_key(KeyEvent::from(KeyCode::Char('N')), &mut term)
            .unwrap();
        assert_eq!(app.active_buffer().cursor_col, 12); // back to first 't'
        // Pressing 'n' after 'N' still repeats original Forward direction (14)
        app.handle_key(KeyEvent::from(KeyCode::Char('n')), &mut term)
            .unwrap();
        assert_eq!(app.active_buffer().cursor_col, 14);

        // Old ';' and ',' keys no longer move cursor
        let col_before = app.active_buffer().cursor_col;
        app.handle_key(KeyEvent::from(KeyCode::Char(';')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char(',')), &mut term)
            .unwrap();
        assert_eq!(app.active_buffer().cursor_col, col_before);

        // Visual & Multicursor modes also repeat CharFind via 'n' / 'N' and ignore ';' / ','
        app.apply_horizontal_motion(KeyCode::Char('0'));
        app.handle_key(KeyEvent::from(KeyCode::Char('v')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('n')), &mut term)
            .unwrap();
        assert_eq!(app.active_buffer().cursor_col, 12);
        app.handle_key(KeyEvent::from(KeyCode::Char('n')), &mut term)
            .unwrap();
        assert_eq!(app.active_buffer().cursor_col, 14);
        app.handle_key(KeyEvent::from(KeyCode::Char('N')), &mut term)
            .unwrap();
        assert_eq!(app.active_buffer().cursor_col, 12);
        app.handle_key(KeyEvent::from(KeyCode::Esc), &mut term)
            .unwrap();

        app.apply_horizontal_motion(KeyCode::Char('0'));
        app.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('n')), &mut term)
            .unwrap();
        assert_eq!(app.active_buffer().cursor_col, 12);
        app.handle_key(KeyEvent::from(KeyCode::Esc), &mut term)
            .unwrap();

        // Reverse CharFind ('F' / 't' / 'T') on "foo_bar_baz.txt"
        app.apply_active_line_motion(LineMotion::CharFind(CharFind {
            kind: CharFindKind::TillBackward,
            ch: 'f',
        }));
        assert_eq!(app.active_buffer().cursor_col, 1); // just right of 'f' at index 0

        // Using '/' filter shifts n/N to filtered file stepping; another CharFind shifts n/N back
        fs::write(temp_dir.join("notes.txt"), "").unwrap();
        app.reload_clean_columns();
        app.handle_key(KeyEvent::from(KeyCode::Char('/')), &mut term)
            .unwrap();
        for ch in "*.txt".chars() {
            app.handle_key(KeyEvent::from(KeyCode::Char(ch)), &mut term)
                .unwrap();
        }
        app.handle_key(KeyEvent::from(KeyCode::Enter), &mut term)
            .unwrap();
        assert_eq!(app.last_repeat_target, Some(RepeatTarget::Filter));
        let first_file = app
            .active_buffer()
            .current_line()
            .unwrap()
            .clean_name()
            .to_string();
        app.handle_key(KeyEvent::from(KeyCode::Char('n')), &mut term)
            .unwrap();
        let next_file = app
            .active_buffer()
            .current_line()
            .unwrap()
            .clean_name()
            .to_string();
        assert_ne!(first_file, next_file);

        // Selecting a CharFind while filter is active switches n/N back to char-find repeat
        app.apply_horizontal_motion(KeyCode::Char('0'));
        app.apply_active_line_motion(LineMotion::CharFind(CharFind {
            kind: CharFindKind::Forward,
            ch: 't',
        }));
        assert_eq!(app.last_repeat_target, Some(RepeatTarget::CharFind));
        app.handle_key(KeyEvent::from(KeyCode::Char('n')), &mut term)
            .unwrap();
        assert!(app.active_buffer().cursor_col > 0);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_screen_wide_search_across_visible_columns() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_screen_search_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        let sub_dir = temp_dir.join("alpha_dir");
        fs::create_dir_all(&sub_dir).unwrap();
        fs::write(temp_dir.join("beta_root.txt"), "").unwrap();
        fs::write(sub_dir.join("beta_child.txt"), "").unwrap();
        fs::write(sub_dir.join("other.txt"), "").unwrap();

        let mut app = App::new(&temp_dir, Config::default()).unwrap();
        // Files sort before folders: row 1 is "beta_root.txt", row 2 is "alpha_dir"
        app.move_cursor_row(2);
        assert_eq!(app.columns.len(), 2);
        assert_eq!(app.active_col, 0);
        assert_eq!(app.active_buffer().cursor_row, 2);

        // Forward search for "beta" from row 2 advances to visible col 1 row 1 ("beta_child.txt")
        app.jump_to_match("beta", true);
        assert_eq!(app.active_col, 1);
        assert_eq!(app.active_buffer().cursor_row, 1);
        assert_eq!(
            app.active_buffer().current_line().unwrap().clean_name(),
            "beta_child.txt"
        );

        // Calling next ('n') wraps around to col 0 row 1 ("beta_root.txt")
        app.jump_to_match("beta", true);
        assert_eq!(app.active_col, 0);
        assert_eq!(app.active_buffer().cursor_row, 1);

        // Calling next ('n') advances again into col 1 row 1 ("beta_child.txt")
        app.jump_to_match("beta", true);
        assert_eq!(app.active_col, 1);
        assert_eq!(app.active_buffer().cursor_row, 1);

        // Calling prev ('N') wraps backward into col 0 row 1 ("beta_root.txt")
        app.jump_to_match("beta", false);
        assert_eq!(app.active_col, 0);
        assert_eq!(app.active_buffer().cursor_row, 1);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_flash_mode_labels_avoid_continuation_chars_and_jump_across_columns() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_flash_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        let dir_a = temp_dir.join("al_dir");
        fs::create_dir_all(&dir_a).unwrap();
        fs::write(temp_dir.join("al_root.txt"), "").unwrap();
        fs::write(dir_a.join("al_child.txt"), "").unwrap();
        fs::write(dir_a.join("alp_child.txt"), "").unwrap();

        let mut app = App::new(&temp_dir, Config::default()).unwrap();
        // Open child preview for "al_dir" (which sorts at row 2 after file "al_root.txt")
        app.move_cursor_row(2);
        assert_eq!(app.columns.len(), 2);

        // Build matches for "al": occurs in col 0 ("al_dir/", "al_root.txt") and col 1 ("al_child.txt", "alp_child.txt")
        // Note: '_' and 'p' follow "al", so 'p' and 'P' must be excluded from assigned labels!
        let matches = app.build_flash_matches("al");
        assert!(matches.len() >= 4);
        assert!(matches.iter().any(|m| m.col_idx == 1));
        assert!(
            matches
                .iter()
                .all(|m| !matches!(m.label, Some('p') | Some('P'))),
            "Label collided with continuation character 'p': {:?}",
            matches
        );

        // Pick a match residing in column 1 and jump via handle_flash_mode pressing its label
        let target = matches
            .iter()
            .find(|m| m.col_idx == 1 && m.label.is_some())
            .expect("Expected labeled flash match in col 1")
            .clone();
        let label = target.label.unwrap();

        app.mode = Mode::Flash {
            input: "al".to_string(),
            matches: matches.clone(),
        };
        app.handle_flash_mode(KeyEvent::from(KeyCode::Char(label)), "al".to_string(), matches)
            .unwrap();

        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.active_col, target.col_idx);
        assert_eq!(app.active_buffer().cursor_row, target.row_idx);
        assert_eq!(app.active_buffer().cursor_col, target.char_col);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_visual_char_and_line_mode_yank_delete_change_paste_and_undo() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_visual_mode_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();
        fs::write(temp_dir.join("alpha_beta.txt"), "").unwrap();
        fs::write(temp_dir.join("second.txt"), "").unwrap();

        let mut app = App::new(&temp_dir, Config::default()).unwrap();
        assert_eq!(
            app.active_buffer().lines[1].clean_name(),
            "alpha_beta.txt"
        );

        // 1. Char-wise Visual yank of "alpha" (cols 0..=4) and inline paste after/before
        app.active_buffer_mut().cursor_row = 1;
        app.active_buffer_mut().cursor_col = 4;
        app.handle_visual_mode(KeyEvent::from(KeyCode::Char('y')), 1, 0, false)
            .unwrap();
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.text_clipboard.as_deref(), Some("alpha"));
        assert_eq!(app.active_buffer().cursor_col, 0);

        // Move to 'b' (col 6) and paste 'p' (after 'b') -> "alpha_balphaeta.txt"
        app.active_buffer_mut().cursor_col = 6;
        app.paste_clipboard(true);
        assert_eq!(app.active_buffer().lines[1].text, "alpha_balphaeta.txt");

        // Undo inline paste -> back to "alpha_beta.txt"
        assert!(app.undo().unwrap());
        assert_eq!(app.active_buffer().lines[1].text, "alpha_beta.txt");

        // 2. Char-wise Visual change ('c') on "beta" (cols 6..=9) enters Insert mode cleanly
        app.active_buffer_mut().cursor_col = 9;
        app.handle_visual_mode(KeyEvent::from(KeyCode::Char('c')), 1, 6, false)
            .unwrap();
        assert_eq!(app.mode, Mode::Insert);
        assert_eq!(app.text_clipboard.as_deref(), Some("beta"));
        assert_eq!(app.active_buffer().lines[1].text, "alpha_.txt");
        assert_eq!(app.active_buffer().cursor_col, 6);

        // Undo char-wise change -> restores "alpha_beta.txt"
        app.mode = Mode::Normal;
        assert!(app.undo().unwrap());
        assert_eq!(app.active_buffer().lines[1].text, "alpha_beta.txt");

        // 3. Char-wise selection spanning two rows OR Line-wise Visual mode deletes full lines
        app.active_buffer_mut().cursor_row = 2;
        app.handle_visual_mode(KeyEvent::from(KeyCode::Char('d')), 1, 0, true)
            .unwrap();
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.text_clipboard.is_none());
        assert_eq!(app.clipboard.len(), 2);
        assert_eq!(app.active_buffer().lines.len(), 1);
        assert!(app.active_buffer().lines[0].is_current_dir);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_colon_diff_shows_pending_changes_and_closes_or_applies() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_colon_diff_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();
        fs::write(temp_dir.join("old.txt"), "hello").unwrap();

        let mut app = App::new(&temp_dir, Config::default()).unwrap();
        let mut term = Terminal::headless();

        // 1. Clean workspace -> :d reports no pending changes and stays in Normal mode
        app.execute_colon_command("d", &mut term).unwrap();
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.pending_plan.is_none());
        let msg = app.status_msg.as_ref().map(|(m, _)| m.as_str()).unwrap_or("");
        assert!(msg.contains("No pending changes"), "Got: {}", msg);

        // 2. Rename old.txt -> new.txt and add extra.txt -> :d opens DiffModal with 2 pending actions
        app.active_buffer_mut().lines[1].text = "new.txt".to_string();
        let mut created = crate::buffer::BufferLine::new_empty();
        created.text = "extra.txt".to_string();
        app.active_buffer_mut().lines.push(created);

        app.execute_colon_command("d", &mut term).unwrap();
        assert_eq!(app.mode, Mode::DiffModal { scroll: 0 });
        assert_eq!(app.pending_plan.as_ref().map(|p| p.len()), Some(2));

        // Both pending actions already fit on screen, so scroll stays clamped at 0
        app.handle_diff_modal(KeyEvent::from(KeyCode::Char('j')), 0, &mut term)
            .unwrap();
        assert_eq!(app.mode, Mode::DiffModal { scroll: 0 });
        app.handle_diff_modal(KeyEvent::from(KeyCode::Char('k')), 0, &mut term)
            .unwrap();
        assert_eq!(app.mode, Mode::DiffModal { scroll: 0 });

        // Closing DiffModal with 'q' preserves uncommitted edits without touching disk
        app.handle_diff_modal(KeyEvent::from(KeyCode::Char('q')), 0, &mut term)
            .unwrap();
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.pending_plan.is_none());
        assert!(temp_dir.join("old.txt").exists());
        assert!(!temp_dir.join("new.txt").exists());

        // 3. Open :diff alias and apply via 'w'
        app.execute_colon_command("diff", &mut term).unwrap();
        assert_eq!(app.mode, Mode::DiffModal { scroll: 0 });
        app.handle_diff_modal(KeyEvent::from(KeyCode::Char('w')), 0, &mut term)
            .unwrap();
        assert_eq!(app.mode, Mode::Normal);
        assert!(!temp_dir.join("old.txt").exists());
        assert!(temp_dir.join("new.txt").exists());
        assert!(temp_dir.join("extra.txt").exists());

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_dirty_state_consistent_with_diff_for_trailing_slash_clear_and_roundtrip_cut() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_dirty_consistency_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        let sub_dir = temp_dir.join("sub");
        fs::create_dir_all(&sub_dir).unwrap();
        fs::write(temp_dir.join("note.txt"), "hello").unwrap();

        let mut app = App::new(&temp_dir, Config::default()).unwrap();

        // 1. Adding a trailing slash to an existing entry must match compute_diff (no changes -> not dirty)
        let sub_pos = app.columns[0]
            .lines
            .iter()
            .position(|l| l.clean_name() == "sub")
            .unwrap();
        app.columns[0].lines[sub_pos].text = "sub/".to_string();
        assert!(!app.columns[0].is_dirty());
        assert!(app.collect_all_diffs().unwrap().is_empty());
        app.columns[0].lines[sub_pos].text = "sub".to_string();

        // 2. Clearing an existing line's text (like cc + Esc) must be dirty AND emit Delete
        let note_pos = app.columns[0]
            .lines
            .iter()
            .position(|l| l.clean_name() == "note.txt")
            .unwrap();
        app.columns[0].lines[note_pos].text.clear();
        assert!(app.columns[0].is_dirty());
        let plan_del = app.collect_all_diffs().unwrap();
        assert_eq!(plan_del.actions.len(), 1);
        assert!(matches!(plan_del.actions[0], FsAction::Delete { .. }));
        app.columns[0].lines[note_pos].text = "note.txt".to_string();
        assert!(!app.columns[0].is_dirty());

        // 3. Cut note.txt from col 0 -> paste in col 1 (sub) -> cut from col 1 -> paste back in col 0
        app.columns[0].cursor_row = sub_pos;
        app.ensure_child_preview();
        app.columns[0].cursor_row = note_pos;
        let cut1 = app.active_buffer_mut().delete_line().unwrap();
        app.clipboard = vec![ClipboardItem {
            line: cut1,
            is_cut: true,
        }];

        app.active_col = 1;
        app.paste_clipboard(true);
        assert!(app.columns[1].is_dirty());

        let cut2 = app.active_buffer_mut().delete_line().unwrap();
        app.clipboard = vec![ClipboardItem {
            line: cut2,
            is_cut: true,
        }];
        assert!(!app.columns[1].is_dirty());

        app.active_col = 0;
        app.paste_clipboard(true);
        assert!(!app.columns[0].is_dirty());
        assert!(app.collect_all_diffs().unwrap().is_empty());

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_dirty_subcolumn_stashes_on_switch_and_modifier_input_filtering() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_stash_mod_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        let dir_a = temp_dir.join("dir_a");
        let dir_b = temp_dir.join("dir_b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        fs::write(dir_a.join("inside.txt"), "hello").unwrap();
        fs::write(dir_a.join("trash_me.txt"), "bye").unwrap();

        let config = Config {
            trash_deletes: false,
            ..Default::default()
        };
        let mut app = App::new(&temp_dir, config).unwrap();
        let mut term = Terminal::headless();

        // Open dir_a in col 1, rename inside.txt and delete trash_me.txt
        app.columns[0].cursor_row = 1; // dir_a
        app.ensure_child_preview();
        app.active_col = 1;
        app.active_buffer_mut().lines[1].text = "renamed.txt".to_string();
        app.active_buffer_mut().cursor_row = 2;
        let _ = app.active_buffer_mut().delete_line(); // deletes trash_me.txt
        assert!(app.columns[1].is_dirty());

        // Switching to dir_b via enter_child_dir succeeds, closes dir_a pane, and preserves edits in memory
        app.active_col = 0;
        app.enter_child_dir(&dir_b);
        assert_eq!(app.active_col, 1);
        assert_eq!(app.columns[1].current_dir, dir_b);
        assert_eq!(app.dirty_dir_count(), 1);
        assert!(app.stashed_buffers.contains_key(&dir_a));

        // Re-entering dir_a restores the exact dirty buffer
        app.active_col = 0;
        app.enter_child_dir(&dir_a);
        assert_eq!(app.active_col, 1);
        assert_eq!(app.active_buffer().lines[1].text, "renamed.txt");
        assert!(!app.stashed_buffers.contains_key(&dir_a));

        // Ctrl-c / Alt-x in Insert mode must not insert characters into filename
        app.mode = Mode::Insert;
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT), &mut term)
            .unwrap();
        assert_eq!(app.active_buffer().lines[1].text, "renamed.txt");

        // Ctrl-x in Normal mode must not delete characters
        app.mode = Mode::Normal;
        app.active_buffer_mut().cursor_col = 0;
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL), &mut term)
            .unwrap();
        assert_eq!(app.active_buffer().lines[1].text, "renamed.txt");

        // Switch back to dir_b again and commit :w! from dir_b — stashed dir_a changes still apply!
        app.active_col = 0;
        app.enter_child_dir(&dir_b);
        app.execute_colon_command("w!", &mut term).unwrap();
        assert!(dir_a.join("renamed.txt").exists());
        assert!(!dir_a.join("trash_me.txt").exists());
        assert_eq!(app.dirty_dir_count(), 0);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_cursor_stays_on_created_folder_after_save_and_sort() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_cursor_sort_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();
        fs::create_dir_all(temp_dir.join("zebra_dir")).unwrap();
        fs::write(temp_dir.join("beta.txt"), "b").unwrap();
        fs::write(temp_dir.join("zeta.txt"), "z").unwrap();

        let mut app = App::new(&temp_dir, Config::default()).unwrap();
        let mut term = Terminal::headless();

        // Create "alpha_dir/" at the bottom of the buffer (index 4)
        app.active_buffer_mut().cursor_row = 3; // zebra_dir
        app.active_buffer_mut().insert_line_below();
        for ch in "alpha_dir/".chars() {
            app.active_buffer_mut().insert_char(ch);
        }
        app.active_buffer_mut().clamp_cursor_normal();
        assert_eq!(app.active_buffer().cursor_row, 4);

        // Save with :w -> "alpha_dir" sorts after files ("beta.txt", "zeta.txt") and before "zebra_dir" (index 3),
        // and cursor must follow it!
        app.execute_colon_command("w", &mut term).unwrap();
        assert!(temp_dir.join("alpha_dir").is_dir());
        assert_eq!(
            app.active_buffer().current_line().unwrap().clean_name(),
            "alpha_dir"
        );
        assert_eq!(app.active_buffer().cursor_row, 3);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_dot_entry_opens_current_dir_and_is_protected_from_edits() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_dot_entry_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        let empty_dir = temp_dir.join("empty_sub");
        let work_dir = temp_dir.join("work");
        fs::create_dir_all(&empty_dir).unwrap();
        fs::create_dir_all(work_dir.join("child_sub")).unwrap();
        fs::write(work_dir.join("note.txt"), "hi").unwrap();

        // 1. Even an empty directory contains "." at row 0 and places cursor on it.
        let empty_app = App::new(&empty_dir, Config::default()).unwrap();
        assert_eq!(empty_app.active_buffer().lines.len(), 1);
        assert!(empty_app.active_buffer().lines[0].is_current_dir);
        assert_eq!(empty_app.active_buffer().lines[0].clean_name(), ".");
        assert_eq!(empty_app.active_buffer().cursor_row, 0);

        // 2. Non-empty directory starts cursor on row 1 (first real entry) below ".".
        let mut app = App::new(&work_dir, Config::default()).unwrap();
        let mut term = Terminal::headless();
        assert!(app.active_buffer().lines[0].is_current_dir);
        assert_eq!(app.active_buffer().cursor_row, 1);
        // Move to row 2 ("child_sub") so col 1 preview is open.
        app.move_cursor_row(2);
        assert_eq!(app.columns.len(), 2); // preview open for child_sub
        assert!(app.columns[1].lines[0].is_current_dir);

        // 3. Moving to "." does NOT open work_dir recursively in col 1 (keeps existing child_sub preview),
        //    resolves target to current_dir, and blocks Normal/Insert/Visual edits cleanly.
        app.active_buffer_mut().cursor_row = 0;
        app.ensure_child_preview();
        assert_eq!(app.columns.len(), 2);
        assert_ne!(app.columns[1].current_dir, work_dir);
        assert_eq!(app.resolve_selected_target(), Some(work_dir.clone()));
        assert!(app.reject_dot_mutation());

        let orig_len = app.active_buffer().lines.len();
        app.handle_key(KeyEvent::from(KeyCode::Char('i')), &mut term)
            .unwrap();
        assert_eq!(app.mode, Mode::Normal);
        app.handle_key(KeyEvent::from(KeyCode::Char('x')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('D')), &mut term)
            .unwrap();
        assert!(app.active_buffer_mut().delete_line().is_none());
        app.active_buffer_mut().insert_char('a');
        assert_eq!(app.active_buffer().lines.len(), orig_len);
        assert_eq!(app.active_buffer().lines[0].text, ".");

        // Visual delete spanning 0..=1 must keep "." and only delete row 1.
        app.active_buffer_mut().cursor_row = 1;
        app.handle_visual_mode(KeyEvent::from(KeyCode::Char('d')), 0, 0, true)
            .unwrap();
        assert!(app.active_buffer().lines[0].is_current_dir);
        assert_eq!(app.active_buffer().lines.len(), orig_len - 1);

        // Undo Visual delete -> clean buffer with zero pending diffs.
        assert!(app.undo().unwrap());
        assert!(!app.active_buffer().is_dirty());
        assert!(app.collect_all_diffs().unwrap().actions.is_empty());

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[cfg(unix)]
    #[test]
    fn test_editor_command_resolution_and_l_no_silent_xdg_fallback() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_editor_fix_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        let work_dir = temp_dir.join("work");
        let fake_home = temp_dir.join("home");
        let bob_bin = fake_home.join(".local/share/bob/nvim-bin");
        let path_dir = temp_dir.join("path_bin");
        fs::create_dir_all(&work_dir).unwrap();
        fs::create_dir_all(&bob_bin).unwrap();
        fs::create_dir_all(&path_dir).unwrap();

        let sample_file = work_dir.join("hello.txt");
        fs::write(&sample_file, "hello").unwrap();

        let mark_executable = |p: &Path| {
            let mut perms = fs::metadata(p).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(p, perms).unwrap();
        };

        // 1. "neovim" resolves cleanly to ~/.local/share/bob/nvim-bin/nvim when `neovim` is absent
        let bob_nvim = bob_bin.join("nvim");
        let editor_log = temp_dir.join("editor_opened.log");
        let opener_log = temp_dir.join("opener_opened.log");
        fs::write(
            &bob_nvim,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" > '{}'\n",
                editor_log.display()
            ),
        )
        .unwrap();
        mark_executable(&bob_nvim);

        let resolved_bob =
            resolve_command_bin("neovim", Some(&fake_home), Some(path_dir.as_os_str()));
        assert_eq!(resolved_bob, Some(bob_nvim.to_string_lossy().into_owned()));

        // Quoted command + flags split cleanly and ~/ expands
        assert_eq!(
            split_command_words("'nvim' --clean \"arg with space\""),
            vec!["nvim", "--clean", "arg with space"]
        );
        assert_eq!(
            resolve_command_bin("~/.local/share/bob/nvim-bin/nvim", Some(&fake_home), None),
            Some(bob_nvim.to_string_lossy().into_owned())
        );

        // If a binary genuinely named `neovim` exists in PATH, prefer it directly
        let exact_neovim = path_dir.join("neovim");
        fs::write(&exact_neovim, "#!/bin/sh\nexit 0\n").unwrap();
        mark_executable(&exact_neovim);
        let resolved_exact =
            resolve_command_bin("neovim", Some(&fake_home), Some(path_dir.as_os_str()));
        assert_eq!(
            resolved_exact,
            Some(exact_neovim.to_string_lossy().into_owned())
        );

        // Trap opener script to verify `l` does NOT fall back to xdg-open when an editor is set
        let trap_opener = temp_dir.join("trap_opener.sh");
        fs::write(
            &trap_opener,
            format!(
                "#!/bin/sh\nprintf 'OPENER:%s\\n' \"$*\" > '{}'\n",
                opener_log.display()
            ),
        )
        .unwrap();
        mark_executable(&trap_opener);

        // 2. Pressing `l` with configured editor launches editor on files (never xdg-open),
        //    but does nothing when cursor is on `.` (a directory).
        let mut term = Terminal::headless();
        let config_editor = Config {
            default_editor: format!("'{}' --flag", bob_nvim.display()),
            opener: trap_opener.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let mut app = App::new(&work_dir, config_editor).unwrap();
        assert!(app.is_terminal_program("neovim"));
        app.handle_key(KeyEvent::from(KeyCode::Char('l')), &mut term)
            .unwrap();
        assert_eq!(
            fs::read_to_string(&editor_log).unwrap().trim(),
            format!("--flag {}", sample_file.canonicalize().unwrap().display())
        );
        assert!(!opener_log.exists());

        // `l` on `.` must do nothing (never opens work_dir in Neovim/$EDITOR or xdg-open).
        let _ = fs::remove_file(&editor_log);
        let cols_before = app.columns.len();
        app.active_buffer_mut().cursor_row = 0;
        app.handle_key(KeyEvent::from(KeyCode::Char('l')), &mut term)
            .unwrap();
        assert!(!editor_log.exists());
        assert!(!opener_log.exists());
        assert_eq!(app.columns.len(), cols_before);
        assert_eq!(app.active_col, 0);

        // 3. Explicit missing editor reports clear Error status instead of silently opening xdg-open
        let config_missing = Config {
            default_editor: "nonexistent_neovim_bin_xyz".to_string(),
            opener: trap_opener.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let mut app_missing = App::new(&work_dir, config_missing).unwrap();
        app_missing
            .handle_key(KeyEvent::from(KeyCode::Char('l')), &mut term)
            .unwrap();
        let msg = app_missing
            .status_msg
            .as_ref()
            .map(|(m, _)| m.as_str())
            .unwrap_or("");
        assert!(msg.starts_with("Error:"), "Expected Error status, got: {}", msg);
        assert!(!opener_log.exists());

        // 4. Empty default_editor legitimately falls back to `opener`
        let config_empty = Config {
            default_editor: "".to_string(),
            opener: trap_opener.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let mut app_empty = App::new(&work_dir, config_empty).unwrap();
        app_empty
            .handle_key(KeyEvent::from(KeyCode::Char('l')), &mut term)
            .unwrap();
        // Wait briefly for detached opener thread or check file creation
        for _ in 0..40 {
            if opener_log.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(opener_log.exists(), "Expected empty default_editor to invoke opener");

        // Pressing `l` on `.` with empty default_editor also does nothing (no fallback opener).
        let _ = fs::remove_file(&opener_log);
        app_empty.active_buffer_mut().cursor_row = 0;
        app_empty
            .handle_key(KeyEvent::from(KeyCode::Char('l')), &mut term)
            .unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert!(!opener_log.exists());

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_ctrl_v_multicursor_motions_selection_and_operators() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_ctrl_v_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();
        fs::write(temp_dir.join("a.txt"), "").unwrap();
        fs::write(temp_dir.join("notes_v1.txt"), "").unwrap();
        fs::write(temp_dir.join("report_v1.txt"), "").unwrap();

        let mut app = App::new(&temp_dir, Config::default()).unwrap();
        let mut term = Terminal::headless();
        // Rows: 0='.', 1='a.txt', 2='notes_v1.txt', 3='report_v1.txt'
        assert_eq!(app.active_buffer().cursor_row, 1);

        // 1. Ctrl-v enters MULTICURSOR; pressing 'l' clamps safely per line without opening files
        app.handle_key(
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL),
            &mut term,
        )
        .unwrap();
        assert_eq!(app.mode.name(), "MULTICURSOR");
        for _ in 0..15 {
            app.handle_key(KeyEvent::from(KeyCode::Char('l')), &mut term)
                .unwrap();
        }
        assert_eq!(app.mode.name(), "MULTICURSOR");
        assert_eq!(app.active_buffer().cursor_col, 4); // clamped to last char of "a.txt"

        // Return cursors to col 0, extend across rows 1..=3, and press 'w':
        // each cursor must jump independently to '.' on its OWN filename (no selection box!)
        app.handle_key(KeyEvent::from(KeyCode::Char('0')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('j')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('j')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('w')), &mut term)
            .unwrap();
        assert_eq!(
            app.mode,
            Mode::Multicursor {
                anchor_row: 1,
                cursors: vec![(1, 1, None), (2, 8, None), (3, 9, None)],
                primary_idx: 2,
                dollar_end: false,
                target_col: 9,
            }
        );

        // 'i' inserts before each cursor (right before '.txt' on all three files)
        app.handle_key(KeyEvent::from(KeyCode::Char('i')), &mut term)
            .unwrap();
        assert_eq!(app.mode.name(), "MULTI INSERT");
        for ch in ".min".chars() {
            app.handle_key(KeyEvent::from(KeyCode::Char(ch)), &mut term)
                .unwrap();
        }
        app.handle_key(KeyEvent::from(KeyCode::Enter), &mut term)
            .unwrap();
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.active_buffer().lines[1].text, "a.min.txt");
        assert_eq!(app.active_buffer().lines[2].text, "notes_v1.min.txt");
        assert_eq!(app.active_buffer().lines[3].text, "report_v1.min.txt");
        assert!(app.undo().unwrap());
        assert_eq!(app.active_buffer().lines[1].text, "a.txt");
        assert_eq!(app.active_buffer().lines[2].text, "notes_v1.txt");
        assert_eq!(app.active_buffer().lines[3].text, "report_v1.txt");

        // 2. Independent 'e' moves to end of first word per file, then 'a' appends right after it
        app.active_buffer_mut().cursor_row = 2;
        app.active_buffer_mut().cursor_col = 0;
        app.handle_key(
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL),
            &mut term,
        )
        .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('j')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('e')), &mut term)
            .unwrap();
        assert_eq!(
            app.mode,
            Mode::Multicursor {
                anchor_row: 2,
                cursors: vec![(2, 7, None), (3, 8, None)],
                primary_idx: 1,
                dollar_end: false,
                target_col: 8,
            }
        );
        app.handle_key(KeyEvent::from(KeyCode::Char('a')), &mut term)
            .unwrap();
        for ch in "_rev".chars() {
            app.handle_key(KeyEvent::from(KeyCode::Char(ch)), &mut term)
                .unwrap();
        }
        app.handle_key(KeyEvent::from(KeyCode::Esc), &mut term)
            .unwrap();
        assert_eq!(app.active_buffer().lines[1].text, "a.txt");
        assert_eq!(app.active_buffer().lines[2].text, "notes_v1_rev.txt");
        assert_eq!(app.active_buffer().lines[3].text, "report_v1_rev.txt");
        assert!(app.undo().unwrap());

        // 3. 'I' inserts at col 0 and 'A' appends at end of every selected line regardless of cursor col,
        // and dragging across row 0 ('.') protects '.' cleanly
        app.active_buffer_mut().cursor_row = 3;
        app.active_buffer_mut().cursor_col = 4;
        app.handle_key(
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL),
            &mut term,
        )
        .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('k')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('k')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('k')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('I')), &mut term)
            .unwrap();
        for ch in "PRE_".chars() {
            app.handle_key(KeyEvent::from(KeyCode::Char(ch)), &mut term)
                .unwrap();
        }
        app.handle_key(KeyEvent::from(KeyCode::Esc), &mut term)
            .unwrap();
        assert_eq!(app.active_buffer().lines[0].text, ".");
        assert_eq!(app.active_buffer().lines[1].text, "PRE_a.txt");
        assert_eq!(app.active_buffer().lines[2].text, "PRE_notes_v1.txt");
        assert_eq!(app.active_buffer().lines[3].text, "PRE_report_v1.txt");
        assert!(app.undo().unwrap());

        app.active_buffer_mut().cursor_row = 1;
        app.active_buffer_mut().cursor_col = 1;
        app.handle_key(
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL),
            &mut term,
        )
        .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('j')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('j')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('A')), &mut term)
            .unwrap();
        for ch in ".bak".chars() {
            app.handle_key(KeyEvent::from(KeyCode::Char(ch)), &mut term)
                .unwrap();
        }
        app.handle_key(KeyEvent::from(KeyCode::Esc), &mut term)
            .unwrap();
        assert_eq!(app.active_buffer().lines[1].text, "a.txt.bak");
        assert_eq!(app.active_buffer().lines[2].text, "notes_v1.txt.bak");
        assert_eq!(app.active_buffer().lines[3].text, "report_v1.txt.bak");
        assert!(app.undo().unwrap());

        // 4. Optional 'v' toggles per-cursor selection; 'o' swaps ends; 'd'/'c' act on each cursor's own slice
        app.active_buffer_mut().cursor_row = 1;
        app.active_buffer_mut().cursor_col = 0;
        app.handle_key(
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL),
            &mut term,
        )
        .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('j')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('j')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('v')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('l')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('c')), &mut term)
            .unwrap();
        for ch in "XX_".chars() {
            app.handle_key(KeyEvent::from(KeyCode::Char(ch)), &mut term)
                .unwrap();
        }
        app.handle_key(KeyEvent::from(KeyCode::Esc), &mut term)
            .unwrap();
        assert_eq!(app.active_buffer().lines[1].text, "XX_txt");
        assert_eq!(app.active_buffer().lines[2].text, "XX_tes_v1.txt");
        assert_eq!(app.active_buffer().lines[3].text, "XX_port_v1.txt");
        assert!(app.undo().unwrap());

        // Per-cursor 'v' + 'e' + 'o' + 'd' selects and deletes each line's own word cleanly
        app.active_buffer_mut().cursor_row = 2;
        app.active_buffer_mut().cursor_col = 0;
        app.handle_key(
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL),
            &mut term,
        )
        .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('j')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('v')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('e')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('o')), &mut term)
            .unwrap();
        assert_eq!(
            app.mode,
            Mode::Multicursor {
                anchor_row: 3,
                cursors: vec![(2, 0, Some(7)), (3, 0, Some(8))],
                primary_idx: 0,
                dollar_end: false,
                target_col: 0,
            }
        );
        app.handle_key(KeyEvent::from(KeyCode::Char('d')), &mut term)
            .unwrap();
        assert_eq!(app.mode.name(), "MULTICURSOR");
        assert_eq!(app.active_buffer().lines[2].text, ".txt");
        assert_eq!(app.active_buffer().lines[3].text, ".txt");
        app.handle_key(KeyEvent::from(KeyCode::Esc), &mut term)
            .unwrap();
        assert!(app.undo().unwrap());

        // 5. Cursor-mode 'x', 'D', 'C', and 'k' preserving independent cursor cols after 'w'
        app.active_buffer_mut().cursor_row = 1;
        app.active_buffer_mut().cursor_col = 0;
        app.handle_key(
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL),
            &mut term,
        )
        .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('j')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('j')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('w')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('k')), &mut term)
            .unwrap();
        // Shrinking span drops row 3 while preserving row 1 (col 1) and row 2 (col 8)
        assert_eq!(
            app.mode,
            Mode::Multicursor {
                anchor_row: 1,
                cursors: vec![(1, 1, None), (2, 8, None)],
                primary_idx: 1,
                dollar_end: false,
                target_col: 9,
            }
        );
        assert_eq!(app.active_buffer().cursor_col, 8);
        app.handle_key(KeyEvent::from(KeyCode::Char('x')), &mut term)
            .unwrap();
        assert_eq!(app.mode.name(), "MULTICURSOR");
        assert_eq!(app.active_buffer().lines[1].text, "atxt");
        assert_eq!(app.active_buffer().lines[2].text, "notes_v1txt");
        app.handle_key(KeyEvent::from(KeyCode::Char('C')), &mut term)
            .unwrap();
        for ch in ".md".chars() {
            app.handle_key(KeyEvent::from(KeyCode::Char(ch)), &mut term)
                .unwrap();
        }
        app.handle_key(KeyEvent::from(KeyCode::Esc), &mut term)
            .unwrap();
        assert_eq!(app.active_buffer().lines[1].text, "a.md");
        assert_eq!(app.active_buffer().lines[2].text, "notes_v1.md");
        assert!(app.undo().unwrap());
        assert!(app.undo().unwrap());

        // 6. Motion operators ('ct.' and 'dw'), 'r<ch>', and '.'-only guard
        let mut dw_cursors = vec![(1, 0, None), (2, 0, None)];
        let mut dw_target = 0;
        app.apply_multicursor_motion_operator(
            1,
            &mut dw_cursors,
            0,
            &mut dw_target,
            false,
            LineMotion::WordForward,
        );
        assert_eq!(app.active_buffer().lines[1].text, ".txt");
        assert_eq!(app.active_buffer().lines[2].text, ".txt");
        assert!(app.undo().unwrap());

        let mut cursors = vec![(1, 0, None), (2, 0, None), (3, 0, None)];
        let mut target_col = 0;
        app.apply_multicursor_motion_operator(
            1,
            &mut cursors,
            0,
            &mut target_col,
            true,
            LineMotion::CharFind(CharFind {
                kind: CharFindKind::TillForward,
                ch: '.',
            }),
        );
        assert_eq!(app.mode.name(), "MULTI INSERT");
        for ch in "doc".chars() {
            app.handle_key(KeyEvent::from(KeyCode::Char(ch)), &mut term)
                .unwrap();
        }
        app.handle_key(KeyEvent::from(KeyCode::Esc), &mut term)
            .unwrap();
        assert_eq!(app.active_buffer().lines[1].text, "doc.txt");
        assert_eq!(app.active_buffer().lines[2].text, "doc.txt");
        assert_eq!(app.active_buffer().lines[3].text, "doc.txt");
        assert!(app.undo().unwrap());

        let sel_cursors = vec![(1, 1, Some(0))];
        app.apply_multicursor_replace(1, sel_cursors, 0, 1, 'Z');
        assert_eq!(app.mode.name(), "MULTICURSOR");
        assert_eq!(app.active_buffer().lines[1].text, "ZZtxt");
        assert!(app.undo().unwrap());

        app.active_buffer_mut().cursor_row = 0;
        app.apply_multicursor_insert_entry(KeyCode::Char('I'), &[], 0);
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.active_buffer().lines[0].text, ".");

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[cfg(unix)]
    #[test]
    fn test_editor_reload_refreshes_child_preview() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_editor_preview_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        let work_dir = temp_dir.join("work");
        let sub_dir = work_dir.join("sub_folder");
        fs::create_dir_all(&sub_dir).unwrap();
        fs::write(work_dir.join("note.txt"), "note").unwrap();
        fs::write(sub_dir.join("before.txt"), "1").unwrap();

        // Mock editor lives outside work_dir and creates a new file inside sub_folder while editing
        let editor_script = temp_dir.join("edit_sub.sh");
        fs::write(
            &editor_script,
            format!(
                "#!/bin/sh\ntouch '{}'\n",
                sub_dir.join("created_in_editor.txt").display()
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(&editor_script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&editor_script, perms).unwrap();

        let cfg = Config {
            default_editor: editor_script.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let mut app = App::new(&work_dir, cfg).unwrap();
        let mut term = Terminal::headless();
        let sub_pos = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "sub_folder")
            .unwrap();
        app.move_cursor_row(sub_pos);
        assert_eq!(app.columns.len(), 2); // sub_folder preview open at col 1

        // Open note.txt in col 0 with `l` while col 1 keeps sub_folder preview open;
        // child preview col 1 must refresh cleanly after the editor exits.
        let note_pos = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "note.txt")
            .unwrap();
        app.move_cursor_row(note_pos);
        app.handle_key(KeyEvent::from(KeyCode::Char('l')), &mut term)
            .unwrap();
        assert!(app.columns[1]
            .lines
            .iter()
            .any(|l| l.clean_name() == "created_in_editor.txt"));

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_modal_scroll_clamps_to_viewport_height() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_modal_scroll_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();

        let mut app = App::new(&temp_dir, Config::default()).unwrap();
        let term = Terminal::headless();
        let actions: Vec<FsAction> = (0..30)
            .map(|i| FsAction::CreateFile {
                path: temp_dir.join(format!("f_{}.txt", i)),
            })
            .collect();
        app.pending_plan = Some(FsPlan { actions });

        let max_scroll = term.plan_modal_max_scroll(30);
        assert!(max_scroll < 29);
        assert_eq!(app.scroll_plan_modal(0, 100, &term), max_scroll);
        assert_eq!(
            app.scroll_plan_modal(max_scroll, -1, &term),
            max_scroll.saturating_sub(1)
        );

        // HelpModal (:h) covers all major features and scrolls cleanly within help_modal_max_scroll()
        let mut term_mut = Terminal::headless();
        app.execute_colon_command("h", &mut term_mut).unwrap();
        assert_eq!(app.mode, Mode::HelpModal { scroll: 0 });
        let help_max = term_mut.help_modal_max_scroll();
        assert!(help_max > 0);
        app.handle_key(KeyEvent::from(KeyCode::Char('G')), &mut term_mut)
            .unwrap();
        assert_eq!(app.mode, Mode::HelpModal { scroll: help_max });
        app.handle_key(KeyEvent::from(KeyCode::Char('g')), &mut term_mut)
            .unwrap();
        assert_eq!(app.mode, Mode::HelpModal { scroll: 0 });
        app.handle_key(KeyEvent::from(KeyCode::Char('q')), &mut term_mut)
            .unwrap();
        assert_eq!(app.mode, Mode::Normal);

        let help_joined = crate::ui::terminal::HELP_LINES.join("\n");
        for topic in [
            "Ctrl-h / Ctrl-l",
            ":e [dir]",
            ":trash / :tr",
            ":close",
            "Ctrl-q",
            "f<c>/F<c>/t<c>/T",
            "n / N",
            "/pattern",
            "zk",
            "gf / gd / gs",
            "g. / gi / gx / go",
            "MultiInsert",
            "Archives",
            ":wq / :x",
            ":set [no]cul",
        ] {
            assert!(
                help_joined.contains(topic),
                "Expected HELP_LINES to document '{}'",
                topic
            );
        }

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_unicode_case_folding_search_matches_expansion() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_unicode_search_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();
        fs::write(temp_dir.join("Straße.txt"), "").unwrap();
        fs::write(temp_dir.join("WEISS.txt"), "").unwrap();
        fs::write(temp_dir.join("İzmir.txt"), "").unwrap();

        let app = App::new(&temp_dir, Config::default()).unwrap();
        let ss_matches = app.find_visible_matches("ss");
        assert_eq!(ss_matches.len(), 2);
        // WEISS sorts before Straße (ASCII 'W' < UTF-8 'S'+'t'? No, 'S'<'W': row 1 = Straße.txt, row 2 = WEISS.txt)
        assert_eq!(ss_matches[0], (0, 1, 4, 1));
        assert_eq!(ss_matches[1], (0, 2, 3, 2));

        let eszett_matches = app.find_visible_matches("ß");
        assert_eq!(eszett_matches.len(), 2);
        let flash = app.build_flash_matches("ß");
        assert_eq!(flash[0].char_col, 4);
        assert_eq!(flash[0].match_len, 1);

        let izmir_matches = app.find_visible_matches("i\u{0307}z");
        assert_eq!(izmir_matches, vec![(0, 3, 0, 2)]);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_finder_modal_filters_navigation_ignore_toggle_and_stashed_preservation() {
        use crate::engine::{FindEntry, FindEntryKind, FindSession};

        let temp_dir =
            std::env::temp_dir().join(format!("euler_finder_app_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(temp_dir.join(".git")).unwrap();
        fs::create_dir_all(temp_dir.join("dirty_sub")).unwrap();
        fs::create_dir_all(temp_dir.join("src/ui")).unwrap();
        fs::create_dir_all(temp_dir.join("ignored_dir")).unwrap();
        fs::write(temp_dir.join(".gitignore"), "ignored_dir/\n").unwrap();
        fs::write(temp_dir.join(".secret_cfg"), "k=v\n").unwrap();
        fs::write(temp_dir.join("dirty_sub/existing.txt"), "").unwrap();
        fs::write(temp_dir.join("src/app.rs"), "").unwrap();
        fs::write(temp_dir.join("src/ui/terminal.rs"), "").unwrap();
        fs::write(temp_dir.join("ignored_dir/cache.bin"), "").unwrap();

        let cfg = Config {
            show_hidden: false,
            ..Default::default()
        };
        let mut app = App::new(&temp_dir, cfg).unwrap();
        let mut term = Terminal::headless();

        // Make a dirty edit inside dirty_sub (row 2 after src? sorted: dirty_sub, src), then go back to col 0
        let dirty_idx = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "dirty_sub")
            .unwrap();
        app.move_cursor_row(dirty_idx);
        app.handle_key(KeyEvent::from(KeyCode::Char('l')), &mut term)
            .unwrap();
        app.active_buffer_mut().insert_line_below();
        for ch in "unsaved_file.txt".chars() {
            app.active_buffer_mut().insert_char(ch);
        }
        assert!(app.active_buffer().is_dirty());
        app.handle_key(KeyEvent::from(KeyCode::Char('h')), &mut term)
            .unwrap();
        assert_eq!(app.active_col, 0);

        // 1. :find ui opens FIND modal pre-filled with "ui"; attach deterministic entries and test Tab/Ctrl-n/p/w/u
        app.execute_colon_command("find term", &mut term).unwrap();
        assert_eq!(app.mode.name(), "FIND");
        app.find_session = Some(FindSession::from_entries(
            temp_dir.clone(),
            vec![
                FindEntry {
                    rel_path: "src/app.rs".to_string(),
                    abs_path: temp_dir.join("src/app.rs"),
                    kind: FindEntryKind::File,
                    depth: 1,
                },
                FindEntry {
                    rel_path: "src/ui/terminal.rs".to_string(),
                    abs_path: temp_dir.join("src/ui/terminal.rs"),
                    kind: FindEntryKind::File,
                    depth: 2,
                },
                FindEntry {
                    rel_path: "src/ui".to_string(),
                    abs_path: temp_dir.join("src/ui"),
                    kind: FindEntryKind::Directory,
                    depth: 1,
                },
            ],
            "term",
            FindFilter::All,
        ));
        assert_eq!(app.find_session.as_ref().unwrap().matches.len(), 1);

        // Ctrl-u clears query -> all 3 entries match; Ctrl-n / Ctrl-p move selection
        app.handle_key(
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
            &mut term,
        )
        .unwrap();
        assert_eq!(app.find_session.as_ref().unwrap().matches.len(), 3);
        app.handle_key(
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
            &mut term,
        )
        .unwrap();
        if let Mode::FindModal { selected, .. } = app.mode {
            assert_eq!(selected, 1);
        } else {
            panic!("expected FindModal");
        }
        app.handle_key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
            &mut term,
        )
        .unwrap();
        if let Mode::FindModal { selected, .. } = app.mode {
            assert_eq!(selected, 0);
        } else {
            panic!("expected FindModal");
        }

        // Arrow keys remain ignored while disable_arrow_keys: true
        app.handle_key(KeyEvent::from(KeyCode::Down), &mut term)
            .unwrap();
        if let Mode::FindModal { selected, .. } = app.mode {
            assert_eq!(selected, 0);
        }

        // Ctrl-j / Ctrl-k should NOT navigate results (type into query or no-op, not move selection)
        app.handle_key(
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
            &mut term,
        )
        .unwrap();
        if let Mode::FindModal { selected, .. } = app.mode {
            assert_eq!(selected, 0);
        }

        // Tab cycles [All] -> [Files] -> [Folders]; 'src' + Ctrl-w clears word
        app.handle_key(KeyEvent::from(KeyCode::Tab), &mut term)
            .unwrap();
        if let Mode::FindModal { filter, .. } = app.mode {
            assert_eq!(filter, FindFilter::Files);
        }
        app.handle_key(KeyEvent::from(KeyCode::Tab), &mut term)
            .unwrap();
        if let Mode::FindModal { filter, .. } = app.mode {
            assert_eq!(filter, FindFilter::Folders);
            assert_eq!(app.find_session.as_ref().unwrap().matches.len(), 1);
        }
        app.handle_key(KeyEvent::from(KeyCode::Char('u')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('i')), &mut term)
            .unwrap();
        app.handle_key(
            KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
            &mut term,
        )
        .unwrap();
        if let Mode::FindModal { ref query, .. } = app.mode {
            assert_eq!(query, "");
        }

        // Backspace + Tab back to Files + type "terminal" + Enter jumps columns to src/ui/terminal.rs
        // while keeping dirty_sub stashed in memory
        app.handle_key(KeyEvent::from(KeyCode::Tab), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Tab), &mut term)
            .unwrap();
        for ch in "terminal".chars() {
            app.handle_key(KeyEvent::from(KeyCode::Char(ch)), &mut term)
                .unwrap();
        }
        app.handle_key(KeyEvent::from(KeyCode::Enter), &mut term)
            .unwrap();
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.find_session.is_none());
        assert_eq!(app.active_col, 2);
        assert_eq!(
            app.active_buffer().current_line().unwrap().clean_name(),
            "terminal.rs"
        );
        assert_eq!(app.dirty_dir_count(), 1);
        assert!(app
            .stashed_buffers
            .contains_key(&temp_dir.join("dirty_sub").canonicalize().unwrap()));

        // 2. Ctrl-o on a nested directory jumps to it and immediately enters it
        app.active_col = 0;
        app.open_find_modal(FindFilter::Folders, "src/ui".to_string());
        app.find_session = Some(FindSession::from_entries(
            temp_dir.clone(),
            vec![FindEntry {
                rel_path: "src/ui".to_string(),
                abs_path: temp_dir.join("src/ui"),
                kind: FindEntryKind::Directory,
                depth: 1,
            }],
            "src/ui",
            FindFilter::Folders,
        ));
        app.handle_key(
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
            &mut term,
        )
        .unwrap();
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(
            app.active_buffer().current_dir,
            temp_dir.join("src/ui").canonicalize().unwrap()
        );

        // 3. Ctrl-h toggles hidden/.gitignore inclusion and jumping to a hidden dotfile enables show_hidden
        app.active_col = 0;
        app.open_find_modal(FindFilter::All, String::new());
        app.handle_key(
            KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL),
            &mut term,
        )
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while app.find_session.as_ref().is_some_and(|s| s.scanning)
            && std::time::Instant::now() < deadline
        {
            if let Some(s) = &mut app.find_session {
                s.drain_messages("", FindFilter::All);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if let Some(s) = &mut app.find_session {
            s.drain_messages("", FindFilter::All);
        }
        for ch in "secret_cfg".chars() {
            app.handle_key(KeyEvent::from(KeyCode::Char(ch)), &mut term)
                .unwrap();
        }
        app.handle_key(KeyEvent::from(KeyCode::Enter), &mut term)
            .unwrap();
        assert!(app.config.show_hidden);
        assert_eq!(
            app.active_buffer().current_line().unwrap().clean_name(),
            ".secret_cfg"
        );

        // 4. Esc cancels Finder modal cleanly without moving cursor
        let saved_row = app.active_buffer().cursor_row;
        app.open_find_modal(FindFilter::Files, "app".to_string());
        app.handle_key(KeyEvent::from(KeyCode::Esc), &mut term)
            .unwrap();
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.find_session.is_none());
        assert_eq!(app.active_buffer().cursor_row, saved_row);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_bug_fixes_colon_e_validation_guards_multicursor_dot_o_and_finder_ctrl_o() {
        use crate::engine::{FindEntry, FindEntryKind, FindSession};

        let temp_dir =
            std::env::temp_dir().join(format!("euler_bugfixes_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();
        fs::write(temp_dir.join("alpha.txt"), "a").unwrap();
        fs::write(temp_dir.join("beta.txt"), "b").unwrap();

        let cfg = Config {
            default_editor: "false".to_string(),
            ..Default::default()
        };
        let mut app = App::new(&temp_dir, cfg).unwrap();
        let mut term = Terminal::headless();

        // 1. :e and :edit validate folder targets and do not discard dirty edits
        app.active_buffer_mut().lines[1].text = "alpha_edited.txt".to_string();
        assert!(app.active_buffer().is_dirty());
        app.execute_colon_command("e", &mut term).unwrap();
        assert_eq!(
            app.status_msg.as_ref().map(|(s, _)| s.as_str()),
            Some("Error: usage :e <folder> (or place cursor on a folder)")
        );
        app.execute_colon_command("edit alpha.txt", &mut term).unwrap();
        assert_eq!(
            app.status_msg.as_ref().map(|(s, _)| s.as_str()),
            Some("Error: 'alpha.txt' is not a directory")
        );
        app.execute_colon_command("e missing_dir", &mut term).unwrap();
        assert!(app
            .status_msg
            .as_ref()
            .is_some_and(|(s, _)| s.starts_with("Error: cannot open folder 'missing_dir'")));
        assert_eq!(app.group_slots.len(), 1);
        assert_eq!(app.active_buffer().lines[1].text, "alpha_edited.txt");
        app.active_buffer_mut().lines[1].text = "alpha.txt".to_string();

        // 2. Unhandled Ctrl/Alt chords in Normal and Visual do not edit, paste, or block
        app.clipboard = vec![ClipboardItem {
            line: BufferLine::new_empty(),
            is_cut: false,
        }];
        let line_count_before = app.active_buffer().lines.len();
        app.handle_key(
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
            &mut term,
        )
        .unwrap();
        app.handle_key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
            &mut term,
        )
        .unwrap();
        app.handle_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut term,
        )
        .unwrap();
        app.handle_key(
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::ALT),
            &mut term,
        )
        .unwrap();
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.active_buffer().lines.len(), line_count_before);

        app.handle_key(KeyEvent::from(KeyCode::Char('v')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('j')), &mut term)
            .unwrap();
        let vis_row = app.active_buffer().cursor_row;
        app.handle_key(
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
            &mut term,
        )
        .unwrap();
        assert_eq!(app.active_buffer().cursor_row, vis_row);
        app.handle_key(KeyEvent::from(KeyCode::Esc), &mut term)
            .unwrap();

        // 3. Multicursor 'o' preserves anchor/cursor endpoints across row 0 ('.')
        app.active_buffer_mut().cursor_row = 0;
        app.handle_key(
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL),
            &mut term,
        )
        .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('j')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('j')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('o')), &mut term)
            .unwrap();
        assert_eq!(app.active_buffer().cursor_row, 0);
        if let Mode::Multicursor { anchor_row, .. } = app.mode {
            assert_eq!(anchor_row, 2);
        } else {
            panic!("expected Multicursor mode");
        }
        // Flipping back with 'o' restores cursor_row == 2 and anchor_row == 0
        app.handle_key(KeyEvent::from(KeyCode::Char('o')), &mut term)
            .unwrap();
        assert_eq!(app.active_buffer().cursor_row, 2);
        if let Mode::Multicursor {
            anchor_row,
            cursors,
            ..
        } = &app.mode
        {
            assert_eq!(*anchor_row, 0);
            assert_eq!(cursors.len(), 2);
        }
        app.handle_key(KeyEvent::from(KeyCode::Esc), &mut term)
            .unwrap();

        // 4. Finder Ctrl-o refuses to open an unrelated entry if target was removed in dirty buffer
        app.active_buffer_mut().cursor_row = 1; // alpha.txt
        let beta_pos = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "beta.txt")
            .unwrap();
        app.active_buffer_mut().lines.remove(beta_pos);
        app.open_find_modal(FindFilter::Files, "beta".to_string());
        app.find_session = Some(FindSession::from_entries(
            temp_dir.clone(),
            vec![FindEntry {
                rel_path: "beta.txt".to_string(),
                abs_path: temp_dir.join("beta.txt"),
                kind: FindEntryKind::File,
                depth: 0,
            }],
            "beta",
            FindFilter::Files,
        ));
        app.handle_key(
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
            &mut term,
        )
        .unwrap();
        assert_eq!(app.mode, Mode::Normal);
        assert!(app
            .status_msg
            .as_ref()
            .is_some_and(|(s, _)| s.contains("unavailable in uncommitted buffer edits")));

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_slash_live_filter_glob_name_part_and_safety() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_slash_filter_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        let sub_dir = temp_dir.join("sub_dir");
        fs::create_dir_all(&sub_dir).unwrap();
        fs::write(sub_dir.join("child.txt"), "c").unwrap();
        fs::write(temp_dir.join("alpha.txt"), "a").unwrap();
        fs::write(temp_dir.join("notes.md"), "n").unwrap();
        fs::write(temp_dir.join("z_2025_01.md"), "z").unwrap();
        fs::write(temp_dir.join("a_2025_10.md"), "x").unwrap();
        fs::write(temp_dir.join("guide.rs"), "g").unwrap();

        let mut app = App::new(&temp_dir, Config::default()).unwrap();
        let mut term = Terminal::headless();
        let total_lines = app.active_buffer().lines.len();

        // 1. Live typing '/ *.md' trims leading space and filters active pane only (no phantom deletions)
        app.handle_key(KeyEvent::from(KeyCode::Char('/')), &mut term)
            .unwrap();
        for ch in " *.md".chars() {
            app.handle_key(KeyEvent::from(KeyCode::Char(ch)), &mut term)
                .unwrap();
        }
        let live_names: Vec<String> = app
            .active_visible_row_indices()
            .into_iter()
            .map(|r| app.active_buffer().lines[r].clean_name().to_string())
            .collect();
        assert_eq!(
            live_names,
            vec![".", "a_2025_10.md", "notes.md", "z_2025_01.md"]
        );
        assert!(!app.active_buffer().is_dirty());
        assert!(app.collect_all_diffs().unwrap().is_empty());

        // Enter keeps filter active in Normal mode; j/k and n/N navigate matched items
        app.handle_key(KeyEvent::from(KeyCode::Enter), &mut term)
            .unwrap();
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.active_filter.as_deref(), Some("*.md"));
        assert_eq!(
            app.active_buffer().current_line().unwrap().clean_name(),
            "a_2025_10.md"
        );
        app.handle_key(KeyEvent::from(KeyCode::Char('j')), &mut term)
            .unwrap();
        assert_eq!(
            app.active_buffer().current_line().unwrap().clean_name(),
            "notes.md"
        );
        app.handle_key(KeyEvent::from(KeyCode::Char('n')), &mut term)
            .unwrap();
        assert_eq!(
            app.active_buffer().current_line().unwrap().clean_name(),
            "z_2025_01.md"
        );
        app.handle_key(KeyEvent::from(KeyCode::Char('N')), &mut term)
            .unwrap();
        assert_eq!(
            app.active_buffer().current_line().unwrap().clean_name(),
            "notes.md"
        );

        // Esc clears filter while keeping cursor on selected item; n re-applies last filter
        app.handle_key(KeyEvent::from(KeyCode::Esc), &mut term)
            .unwrap();
        assert!(app.active_filter.is_none());
        assert_eq!(app.active_visible_row_indices().len(), total_lines);
        assert_eq!(
            app.active_buffer().current_line().unwrap().clean_name(),
            "notes.md"
        );
        app.handle_key(KeyEvent::from(KeyCode::Char('n')), &mut term)
            .unwrap();
        assert_eq!(app.active_filter.as_deref(), Some("*.md"));
        assert_eq!(
            app.active_buffer().current_line().unwrap().clean_name(),
            "a_2025_10.md"
        );

        // 2. '/2025' ranks by matched name part ('2025_01' before '2025_10') and Visual delete only removes visible items
        app.handle_key(KeyEvent::from(KeyCode::Char('/')), &mut term)
            .unwrap();
        for ch in "2025".chars() {
            app.handle_key(KeyEvent::from(KeyCode::Char(ch)), &mut term)
                .unwrap();
        }
        app.handle_key(KeyEvent::from(KeyCode::Enter), &mut term)
            .unwrap();
        let part_names: Vec<String> = app
            .active_visible_row_indices()
            .into_iter()
            .map(|r| app.active_buffer().lines[r].clean_name().to_string())
            .collect();
        assert_eq!(part_names, vec![".", "z_2025_01.md", "a_2025_10.md"]);

        app.handle_key(KeyEvent::from(KeyCode::Char('V')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('j')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('d')), &mut term)
            .unwrap();
        assert_eq!(app.clipboard.len(), 2);
        // Hidden items like guide.rs and notes.md remain untouched in lines!
        assert!(app
            .active_buffer()
            .lines
            .iter()
            .any(|l| l.clean_name() == "guide.rs"));
        assert!(app
            .active_buffer()
            .lines
            .iter()
            .any(|l| l.clean_name() == "notes.md"));
        assert!(app.undo().unwrap());

        // 3. Clearing via Esc in Normal restores full view and zk Flash remains unchanged across visible columns
        app.handle_key(KeyEvent::from(KeyCode::Esc), &mut term)
            .unwrap();
        let sub_pos = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "sub_dir")
            .unwrap();
        app.move_cursor_row(sub_pos);
        assert_eq!(app.columns.len(), 2);
        let flash = app.build_flash_matches("txt");
        assert!(flash.iter().any(|m| m.col_idx == 0));
        assert!(flash.iter().any(|m| m.col_idx == 1));

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_colon_e_multi_group_pane_budgets_ctrl_hl_and_fifth_confirm() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_colon_e_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        let root = temp_dir.join("g1_root");
        let g2 = temp_dir.join("g 2");
        let g3 = temp_dir.join("g3");
        let g4 = temp_dir.join("g4");
        let g5 = temp_dir.join("g5");
        for dir in [&root, &g2, &g3, &g4, &g5] {
            let sub = dir.join("aaa_sub");
            fs::create_dir_all(&sub).unwrap();
            fs::write(sub.join("inside.txt"), "inside").unwrap();
            fs::write(dir.join("item.txt"), "item").unwrap();
        }
        let cursor_sub = root.join("bbb_cursor_dir");
        fs::create_dir_all(&cursor_sub).unwrap();
        fs::write(cursor_sub.join("nested.txt"), "nested").unwrap();

        let mut app = App::new(&root, Config::default()).unwrap();
        let mut term = Terminal::headless();

        // 1 group open -> budget is [4]; select aaa_sub so child preview col exists
        assert_eq!(app.group_slots.len(), 1);
        assert_eq!(group_pane_budget(0, 1), 4);
        let root_sub_pos = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "aaa_sub")
            .unwrap();
        app.move_cursor_row(root_sub_pos);
        assert_eq!(app.columns.len(), 2);
        assert_eq!(app.visible_col_range(), 0..2);

        // 2 groups -> :edit relative quoted path `"../g 2"` splits [2, 2]
        app.execute_colon_command(r#"edit "../g 2""#, &mut term).unwrap();
        assert_eq!(app.group_slots.len(), 2);
        assert_eq!(app.active_group, 1);
        assert_eq!((group_pane_budget(0, 2), group_pane_budget(1, 2)), (2, 2));
        assert_eq!(
            app.active_buffer().current_dir,
            g2.canonicalize().unwrap_or_else(|_| g2.clone())
        );
        let g2_sub_pos = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "aaa_sub")
            .unwrap();
        app.move_cursor_row(g2_sub_pos);
        assert_eq!(app.columns.len(), 2);
        assert_eq!(app.visible_col_range(), 0..2);

        // Ctrl-l / Ctrl-h traverse across visible panes AND group boundaries
        app.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL), &mut term)
            .unwrap();
        assert_eq!((app.active_group, app.active_col), (1, 1));
        app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL), &mut term)
            .unwrap();
        assert_eq!((app.active_group, app.active_col), (1, 0));
        app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL), &mut term)
            .unwrap();
        assert_eq!((app.active_group, app.active_col), (0, 1));
        app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL), &mut term)
            .unwrap();
        assert_eq!((app.active_group, app.active_col), (0, 0));

        // 3 groups -> bare `:e` with cursor on bbb_cursor_dir opens [2, 1, 1]
        let cursor_pos = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "bbb_cursor_dir")
            .unwrap();
        app.move_cursor_row(cursor_pos);
        app.execute_colon_command("e", &mut term).unwrap();
        assert_eq!(app.group_slots.len(), 3);
        assert_eq!(app.active_group, 2);
        assert_eq!(
            (
                group_pane_budget(0, 3),
                group_pane_budget(1, 3),
                group_pane_budget(2, 3)
            ),
            (2, 1, 1)
        );
        assert_eq!(
            app.active_buffer().current_dir,
            cursor_sub.canonicalize().unwrap_or_else(|_| cursor_sub.clone())
        );

        // 4 groups -> `:e <abs path>` splits [1, 1, 1, 1]
        let g4_cmd = format!("e {}", g4.display());
        app.execute_colon_command(&g4_cmd, &mut term).unwrap();
        assert_eq!(app.group_slots.len(), 4);
        assert_eq!(app.active_group, 3);
        assert_eq!(
            (0..4)
                .map(|i| group_pane_budget(i, 4))
                .collect::<Vec<_>>(),
            vec![1, 1, 1, 1]
        );
        // Active group has budget 1 so only 1 pane is visible in its viewport
        assert_eq!(app.visible_col_range().len(), 1);

        // Ctrl-h moves backward across all 4 groups; Ctrl-l advances back
        app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL), &mut term)
            .unwrap();
        assert_eq!(app.active_group, 2);
        app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL), &mut term)
            .unwrap();
        assert_eq!(app.active_group, 1);
        app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL), &mut term)
            .unwrap();
        assert_eq!(app.active_group, 0);

        // Dirty an entry in group 0 (active) AND group 1 to verify warning + :d aggregation
        let item_pos_0 = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "item.txt")
            .unwrap();
        app.active_buffer_mut().lines[item_pos_0].text = "item_g0_renamed.txt".to_string();

        app.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL), &mut term)
            .unwrap();
        assert_eq!(app.active_group, 1);
        let item_pos_1 = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "item.txt")
            .unwrap();
        app.active_buffer_mut().lines[item_pos_1].text = "item_g1_renamed.txt".to_string();
        assert_eq!(app.dirty_dir_count(), 2);

        // Opening 5th folder triggers ConfirmCloseGroupModal offering every opened folder (1..=4)
        let g5_cmd = format!("e {}", g5.display());
        app.execute_colon_command(&g5_cmd, &mut term).unwrap();
        match &app.mode {
            Mode::ConfirmCloseGroupModal {
                groups,
                selected,
                active_idx,
                ..
            } => {
                assert_eq!(groups.len(), 4);
                assert!(groups[0].0.contains("g1_root"));
                assert_eq!(groups[0].1, 1);
                assert_eq!(groups[1].1, 1);
                assert_eq!(groups[2].1, 0);
                assert_eq!(groups[3].1, 0);
                assert_eq!(*selected, 0);
                assert_eq!(*active_idx, 1);
            }
            other => panic!("Expected ConfirmCloseGroupModal, got {:?}", other),
        }

        // Pressing 'j' moves selection to group 2, 'n' aborts leaving all 4 groups intact
        app.handle_key(KeyEvent::from(KeyCode::Char('j')), &mut term)
            .unwrap();
        assert!(matches!(
            app.mode,
            Mode::ConfirmCloseGroupModal { selected: 1, .. }
        ));
        app.handle_key(KeyEvent::from(KeyCode::Char('n')), &mut term)
            .unwrap();
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.group_slots.len(), 4);
        assert_eq!(app.dirty_dir_count(), 2);

        // Trigger again and press '3' to close the 3rd group (bbb_cursor_dir) and keep groups 1, 2, 4 + g5!
        app.execute_colon_command(&g5_cmd, &mut term).unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('3')), &mut term)
            .unwrap();
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.group_slots.len(), 4);
        assert_eq!(app.active_group, 3);
        assert_eq!(
            app.active_buffer().current_dir,
            g5.canonicalize().unwrap_or_else(|_| g5.clone())
        );
        assert!(app.group_columns(0)[0].current_dir.ends_with("g1_root"));
        // Groups g1_root and g2 both retained their dirty panes (2 total)
        assert_eq!(app.dirty_dir_count(), 2);
        app.execute_colon_command("d", &mut term).unwrap();
        assert!(matches!(app.mode, Mode::DiffModal { .. }));
        app.handle_key(KeyEvent::from(KeyCode::Esc), &mut term)
            .unwrap();

        // Ctrl-q / :close / :bd close individual split groups without quitting Euler
        app.handle_key(
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL),
            &mut term,
        )
        .unwrap();
        assert!(!app.should_quit);
        assert_eq!(app.group_slots.len(), 3);
        // Remaining 3 groups have budgets [2, 1, 1]
        assert_eq!(
            (
                group_pane_budget(0, 3),
                group_pane_budget(1, 3),
                group_pane_budget(2, 3)
            ),
            (2, 1, 1)
        );

        // Closing dirty active group (group 2 = g2, index 1) via :close or Ctrl-q warns instead of discarding
        app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL), &mut term)
            .unwrap();
        assert_eq!(app.active_group, 1);
        app.execute_colon_command("close", &mut term).unwrap();
        assert_eq!(app.group_slots.len(), 3);
        assert!(app
            .status_msg
            .as_ref()
            .is_some_and(|(s, _)| s.contains("unsaved pane(s)")));

        // Force close via :bd! drops dirty group 1 and shrinks to [2, 2]
        app.execute_colon_command("bd!", &mut term).unwrap();
        assert_eq!(app.group_slots.len(), 2);
        assert_eq!(app.dirty_dir_count(), 1);
        assert_eq!((group_pane_budget(0, 2), group_pane_budget(1, 2)), (2, 2));

        // Close active clean group (g4, now index 1) via :clo -> down to 1 group [4]
        app.execute_colon_command("clo", &mut term).unwrap();
        assert_eq!(app.group_slots.len(), 1);
        assert_eq!(group_pane_budget(0, 1), 4);

        // Closing the final remaining group via Ctrl-q / :close! does NOT quit Euler
        app.execute_colon_command("close!", &mut term).unwrap();
        assert!(!app.should_quit);
        assert_eq!(app.group_slots.len(), 1);
        assert!(app
            .status_msg
            .as_ref()
            .is_some_and(|(s, _)| s.contains("use :q to quit Euler")));

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_flash_respects_active_filter_dotfile_reload_sync_and_failed_5th_split_preserves_group0()
    {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_audit_fixes_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        let root = temp_dir.join("root");
        let sub = root.join("sub_folder");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("sub_target.txt"), "sub").unwrap();
        fs::write(root.join("alpha.txt"), "a").unwrap();
        fs::write(root.join("notes.md"), "n").unwrap();
        fs::write(root.join(".secret_file"), "s").unwrap();

        let g2 = temp_dir.join("g2");
        let g3 = temp_dir.join("g3");
        let g4 = temp_dir.join("g4");
        let g5 = temp_dir.join("g5");
        for dir in [&g2, &g3, &g4, &g5] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("f.txt"), "f").unwrap();
        }

        let mut app = App::new(&root, Config::default()).unwrap();
        let mut term = Terminal::headless();

        // 1. Focus sub_folder so child preview column exists in col 1, apply '/.md' in col 0
        let sub_pos = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "sub_folder")
            .unwrap();
        app.move_cursor_row(sub_pos);
        assert_eq!(app.columns.len(), 2);

        app.handle_key(KeyEvent::from(KeyCode::Char('/')), &mut term)
            .unwrap();
        for ch in "*.md".chars() {
            app.handle_key(KeyEvent::from(KeyCode::Char(ch)), &mut term)
                .unwrap();
        }
        app.handle_key(KeyEvent::from(KeyCode::Enter), &mut term)
            .unwrap();
        assert_eq!(app.active_filter.as_deref(), Some("*.md"));

        // Flash search in filtered pane only matches visible filtered rows in col 0 (never hidden 'alpha.txt')
        let txt_flash = app.build_flash_matches("alpha");
        assert!(txt_flash.iter().all(|m| m.col_idx != 0));
        let sub_flash = app.build_flash_matches("sub_target");
        assert!(sub_flash.iter().any(|m| m.col_idx == 1));
        app.jump_to_flash_match(&sub_flash[0]);
        assert_eq!(app.active_col, 1);
        assert!(app.active_filter.is_none());

        // 2. Filtering '.secret_file' then toggling dotfiles ('g.') syncs cursor back to visible '.'
        app.handle_key(KeyEvent::from(KeyCode::Char('h')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('/')), &mut term)
            .unwrap();
        for ch in "secret".chars() {
            app.handle_key(KeyEvent::from(KeyCode::Char(ch)), &mut term)
                .unwrap();
        }
        app.handle_key(KeyEvent::from(KeyCode::Enter), &mut term)
            .unwrap();
        assert_eq!(
            app.active_buffer().current_line().unwrap().clean_name(),
            ".secret_file"
        );
        app.config.show_hidden = false;
        app.reload_clean_columns();
        assert_eq!(app.active_buffer().cursor_row, 0);
        assert!(app.active_buffer().current_line().unwrap().is_current_dir);
        app.handle_key(KeyEvent::from(KeyCode::Esc), &mut term)
            .unwrap();

        // 3. Failing 5th ':e' after ConfirmCloseGroupModal opened preserves Group 0 and its dirty edit
        let alpha_pos = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "alpha.txt")
            .unwrap();
        app.active_buffer_mut().lines[alpha_pos].text = "alpha_dirty.txt".to_string();
        for dir in [&g2, &g3, &g4] {
            let cmd = format!("e {}", dir.display());
            app.execute_colon_command(&cmd, &mut term).unwrap();
        }
        assert_eq!(app.group_slots.len(), 4);

        let g5_cmd = format!("e {}", g5.display());
        app.execute_colon_command(&g5_cmd, &mut term).unwrap();
        assert!(matches!(app.mode, Mode::ConfirmCloseGroupModal { .. }));

        // Remove g5 externally before pressing 'y' -> error must keep Group 0 intact
        fs::remove_dir_all(&g5).unwrap();
        let res = app.handle_key(KeyEvent::from(KeyCode::Char('y')), &mut term);
        assert!(res.is_err());
        assert_eq!(app.group_slots.len(), 4);
        assert_eq!(app.dirty_dir_count(), 1);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_colon_write_preserves_split_pane_nested_folder_viewport() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_write_viewport_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        let root = temp_dir.join("root");
        let a_dir = temp_dir.join("a");
        let b_dir = a_dir.join("b");
        let c_dir = b_dir.join("c");
        let d_dir = c_dir.join("d");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&d_dir).unwrap();
        fs::write(a_dir.join("file_a.txt"), "a").unwrap();
        fs::write(b_dir.join("file_b.txt"), "b").unwrap();
        fs::write(c_dir.join("file_c.txt"), "c").unwrap();
        fs::write(d_dir.join("file_d.txt"), "d").unwrap();

        let mut app = App::new(&root, Config::default()).unwrap();
        let mut term = Terminal::headless();

        // Open `:e a/` -> 2 groups with `[2, 2]` pane budgets, active group = 1 (`budget = 2`).
        app.execute_colon_command(&format!("e {}", a_dir.display()), &mut term)
            .unwrap();
        assert_eq!(app.group_slots.len(), 2);
        assert_eq!(app.active_group, 1);
        assert_eq!(app.active_group_budget(), 2);

        // Move into `a/b/` and select `c/` so `columns = [a, b, c]` and viewport shows `[b, c]`.
        let b_pos = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "b")
            .unwrap();
        app.move_cursor_row(b_pos);
        app.handle_key(KeyEvent::from(KeyCode::Char('l')), &mut term)
            .unwrap();
        let c_pos = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "c")
            .unwrap();
        app.move_cursor_row(c_pos);
        assert_eq!(app.columns.len(), 3);
        assert_eq!(app.active_col, 1);
        assert_eq!(app.view_offset, 1);
        assert_eq!(app.visible_col_range(), 1..3);

        // Edit inside `a/b/` (active_col = 1) and write with `:w` -> must keep `[b, c]`, never revert to `a`.
        let fb_pos = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "file_b.txt")
            .unwrap();
        app.move_cursor_row(fb_pos);
        app.active_buffer_mut().lines[fb_pos].text = "file_b_v2.txt".to_string();
        app.execute_colon_command("w", &mut term).unwrap();
        assert!(b_dir.join("file_b_v2.txt").exists());
        assert_eq!(app.active_col, 1);
        assert_eq!(app.columns[app.active_col].current_dir, b_dir);
        assert_eq!(app.view_offset, 1);
        assert_eq!(app.visible_col_range(), 1..3);
        assert_eq!(app.columns[app.visible_col_range().start].current_dir, b_dir);

        // Enter `a/b/c/` and select `d/` -> `columns = [a, b, c, d]`, viewport shows `[c, d]`.
        let c_pos = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "c")
            .unwrap();
        app.move_cursor_row(c_pos);
        app.handle_key(KeyEvent::from(KeyCode::Char('l')), &mut term)
            .unwrap();
        let d_pos = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "d")
            .unwrap();
        app.move_cursor_row(d_pos);
        assert_eq!(app.columns.len(), 4);
        assert_eq!(app.active_col, 2);
        assert_eq!(app.view_offset, 2);
        assert_eq!(app.visible_col_range(), 2..4);

        // Edit inside `a/b/c/` and write with `:w` -> must keep `[c, d]`, not slide backward.
        let fc_pos = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "file_c.txt")
            .unwrap();
        app.move_cursor_row(fc_pos);
        app.active_buffer_mut().lines[fc_pos].text = "file_c_v2.txt".to_string();
        app.execute_colon_command("w", &mut term).unwrap();
        assert!(c_dir.join("file_c_v2.txt").exists());
        assert_eq!(app.active_col, 2);
        assert_eq!(app.columns[app.active_col].current_dir, c_dir);
        assert_eq!(app.view_offset, 2);
        assert_eq!(app.visible_col_range(), 2..4);

        // Close `:e` split (`:q` / `:bd`) back to single 4-col pane and test `:w` in 4-col window after Ctrl-h.
        app.execute_colon_command("bd", &mut term).unwrap();
        assert_eq!(app.group_slots.len(), 1);
        assert_eq!(app.active_group_budget(), 4);

        // Open `temp_dir` -> `a` -> `b` -> `c` -> `d` (`5` columns, `view_offset = 1`, showing `[a, b, c, d]`).
        let mut app4 = App::new(&temp_dir, Config::default()).unwrap();
        for dir_name in ["a", "b", "c", "d"] {
            let pos = app4
                .active_buffer()
                .lines
                .iter()
                .position(|l| l.clean_name() == dir_name)
                .unwrap();
            app4.move_cursor_row(pos);
            app4.handle_key(KeyEvent::from(KeyCode::Char('l')), &mut term)
                .unwrap();
        }
        assert_eq!(app4.columns.len(), 5);
        assert_eq!(app4.active_col, 4);
        assert_eq!(app4.view_offset, 1);

        // Move active focus back to col 1 (`a/`, slot 0 of viewport) via Ctrl-h repeatedly.
        // Verify `:w` on a file in slot 0 of `[a, b, c, d]` keeps `view_offset = 1` instead of sliding to `0`.
        for _ in 0..3 {
            app4.handle_key(
                KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL),
                &mut term,
            )
            .unwrap();
        }
        assert_eq!(app4.active_col, 1);
        assert_eq!(app4.view_offset, 1);
        let fa_pos = app4
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "file_a.txt")
            .unwrap();
        app4.move_cursor_row(fa_pos);
        app4.active_buffer_mut().lines[fa_pos].text = "file_a_v2.txt".to_string();
        app4.execute_colon_command("w", &mut term).unwrap();
        assert!(a_dir.join("file_a_v2.txt").exists());
        assert_eq!(app4.active_col, 1);
        assert_eq!(app4.view_offset, 1);
        assert_eq!(app4.visible_col_range(), 1..5);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_gi_file_properties_modal_and_multi_folder_cli_startup() {
        let temp_dir = std::env::temp_dir().join(format!(
            "euler_gi_and_multi_cli_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp_dir);
        let dir_a = temp_dir.join("dir_a");
        let dir_b = temp_dir.join("dir_b");
        let dir_c = temp_dir.join("dir_c");
        let dir_d = temp_dir.join("dir_d");
        let sub_a = dir_a.join("sub_a");
        for d in [&sub_a, &dir_b, &dir_c, &dir_d] {
            fs::create_dir_all(d).unwrap();
        }
        let sample_file = dir_a.join("hello.txt");
        fs::write(&sample_file, "hello world!").unwrap();
        let exec_file = dir_a.join("run.sh");
        fs::write(&exec_file, "#!/bin/sh\necho ok\n").unwrap();
        #[cfg(unix)]
        {
            fs::set_permissions(&exec_file, fs::Permissions::from_mode(0o755)).unwrap();
            std::os::unix::fs::symlink(&sample_file, dir_a.join("link_ok.txt")).unwrap();
            std::os::unix::fs::symlink(dir_a.join("missing.txt"), dir_a.join("link_broken.txt"))
                .unwrap();
        }
        fs::write(sub_a.join("inside.md"), "md").unwrap();

        let mut term = Terminal::headless();

        // 1. Multi-folder startup opens 2..=4 folders as split groups with focus starting on group 0
        let mut app2 = App::new_with_dirs(&[dir_a.clone(), dir_b.clone()], Config::default()).unwrap();
        assert_eq!(app2.group_slots.len(), 2);
        assert_eq!(app2.active_group, 0);
        assert_eq!(group_pane_budget(0, 2), 2);
        assert_eq!(group_pane_budget(1, 2), 2);
        assert_eq!(
            app2.active_buffer().current_dir,
            dir_a.canonicalize().unwrap()
        );

        // Ctrl-l switches through dir_a's panes into group 1 (dir_b)
        app2.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL), &mut term)
            .unwrap();
        assert_eq!(app2.active_group, 1);
        assert_eq!(
            app2.active_buffer().current_dir,
            dir_b.canonicalize().unwrap()
        );

        // 4-folder startup allocates [1, 1, 1, 1] budgets and focuses group 0
        let app4 = App::new_with_dirs(
            &[dir_a.clone(), dir_b.clone(), dir_c.clone(), dir_d.clone()],
            Config::default(),
        )
        .unwrap();
        assert_eq!(app4.group_slots.len(), 4);
        assert_eq!(app4.active_group, 0);
        assert_eq!(
            (0..4).map(|i| group_pane_budget(i, 4)).collect::<Vec<_>>(),
            vec![1, 1, 1, 1]
        );

        // Passing a missing directory fails cleanly in App::new_with_dirs
        assert!(App::new_with_dirs(&[dir_a.clone(), temp_dir.join("nope")], Config::default()).is_err());

        // 2. Inspecting regular file with `gi` opens InfoModal with size, permissions, modified time
        let mut app = App::new(&dir_a, Config::default()).unwrap();
        let hello_pos = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "hello.txt")
            .unwrap();
        app.move_cursor_row(hello_pos);
        app.handle_g_chord(KeyCode::Char('i'), &mut term).unwrap();
        match &app.mode {
            Mode::InfoModal { props, scroll } => {
                assert_eq!(props.title, " File Properties ");
                assert_eq!(*scroll, 0);
                let row_val = |lbl: &str| {
                    props
                        .rows
                        .iter()
                        .find(|r| r.label == lbl)
                        .map(|r| r.value.as_str())
                        .unwrap_or("")
                };
                assert_eq!(row_val("Name"), "hello.txt");
                assert!(row_val("Size").contains("12 bytes"));
                assert!(row_val("Type").contains("Regular file"));
                assert!(row_val("Modified").contains("UTC"));
                #[cfg(unix)]
                assert!(row_val("Permissions").contains('('));
            }
            other => panic!("Expected InfoModal, got {:?}", other),
        }

        // Scroll/close InfoModal cleanly with j/k/G/g/q
        app.handle_key(KeyEvent::from(KeyCode::Char('G')), &mut term)
            .unwrap();
        assert!(matches!(app.mode, Mode::InfoModal { .. }));
        app.handle_key(KeyEvent::from(KeyCode::Char('g')), &mut term)
            .unwrap();
        assert!(matches!(app.mode, Mode::InfoModal { scroll: 0, .. }));
        app.handle_key(KeyEvent::from(KeyCode::Char('q')), &mut term)
            .unwrap();
        assert_eq!(app.mode, Mode::Normal);

        // 3. Executable file flags executable in Type
        let exec_pos = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "run.sh")
            .unwrap();
        app.move_cursor_row(exec_pos);
        app.handle_g_chord(KeyCode::Char('i'), &mut term).unwrap();
        if let Mode::InfoModal { props, .. } = &app.mode {
            let ty = &props.rows.iter().find(|r| r.label == "Type").unwrap().value;
            #[cfg(unix)]
            assert!(ty.contains("executable"), "got: {}", ty);
        } else {
            panic!("Expected InfoModal");
        }
        app.handle_key(KeyEvent::from(KeyCode::Esc), &mut term)
            .unwrap();

        // 4. '.' entry and subdirectory inspect directory contents summary
        app.move_cursor_row(0);
        app.handle_g_chord(KeyCode::Char('i'), &mut term).unwrap();
        if let Mode::InfoModal { props, .. } = &app.mode {
            assert_eq!(props.title, " Directory Properties ");
            let name = &props.rows.iter().find(|r| r.label == "Name").unwrap().value;
            assert!(name.starts_with(". (dir_a)"), "got: {}", name);
            let contents = &props.rows.iter().find(|r| r.label == "Contents").unwrap().value;
            assert!(contents.contains("1 folder"), "got: {}", contents);
        } else {
            panic!("Expected InfoModal");
        }
        app.handle_key(KeyEvent::from(KeyCode::Enter), &mut term)
            .unwrap();
        assert_eq!(app.mode, Mode::Normal);

        // 5. Symlink (valid + broken) inspection
        #[cfg(unix)]
        {
            let link_ok_pos = app
                .active_buffer()
                .lines
                .iter()
                .position(|l| l.clean_name() == "link_ok.txt")
                .unwrap();
            app.move_cursor_row(link_ok_pos);
            app.handle_g_chord(KeyCode::Char('i'), &mut term).unwrap();
            if let Mode::InfoModal { props, .. } = &app.mode {
                assert_eq!(props.title, " Symlink Properties ");
                let ty = &props.rows.iter().find(|r| r.label == "Type").unwrap().value;
                assert!(ty.contains("to file"), "got: {}", ty);
                assert!(props.rows.iter().any(|r| r.label == "Link Target"));
            } else {
                panic!("Expected InfoModal");
            }
            app.handle_key(KeyEvent::from(KeyCode::Esc), &mut term)
                .unwrap();

            let broken_pos = app
                .active_buffer()
                .lines
                .iter()
                .position(|l| l.clean_name() == "link_broken.txt")
                .unwrap();
            app.move_cursor_row(broken_pos);
            app.handle_g_chord(KeyCode::Char('i'), &mut term).unwrap();
            if let Mode::InfoModal { props, .. } = &app.mode {
                let ty = &props.rows.iter().find(|r| r.label == "Type").unwrap().value;
                assert!(ty.contains("broken"), "got: {}", ty);
            } else {
                panic!("Expected InfoModal");
            }
            app.handle_key(KeyEvent::from(KeyCode::Esc), &mut term)
                .unwrap();
        }

        // 6. Uncommitted renamed file and brand-new uncommitted line
        let hello_pos = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "hello.txt")
            .unwrap();
        app.move_cursor_row(hello_pos);
        app.active_buffer_mut().lines[hello_pos].text = "renamed_hello.txt".to_string();
        app.handle_g_chord(KeyCode::Char('i'), &mut term).unwrap();
        if let Mode::InfoModal { props, .. } = &app.mode {
            let buf_row = &props.rows.iter().find(|r| r.label == "Buffer").unwrap().value;
            assert!(buf_row.contains("Pending move/rename"), "got: {}", buf_row);
        } else {
            panic!("Expected InfoModal");
        }
        app.handle_key(KeyEvent::from(KeyCode::Esc), &mut term)
            .unwrap();

        app.active_buffer_mut().insert_line_below();
        app.active_buffer_mut()
            .current_line_mut()
            .unwrap()
            .text = "brand_new/".to_string();
        app.handle_g_chord(KeyCode::Char('i'), &mut term).unwrap();
        if let Mode::InfoModal { props, .. } = &app.mode {
            assert_eq!(props.title, " Pending Entry Properties ");
            let ty = &props.rows.iter().find(|r| r.label == "Type").unwrap().value;
            assert!(ty.contains("Directory (uncommitted)"), "got: {}", ty);
        } else {
            panic!("Expected InfoModal");
        }
        app.handle_key(KeyEvent::from(KeyCode::Esc), &mut term)
            .unwrap();

        // Blank uncommitted line warns cleanly instead of opening empty modal
        app.active_buffer_mut().insert_line_below();
        app.handle_g_chord(KeyCode::Char('i'), &mut term).unwrap();
        assert_eq!(app.mode, Mode::Normal);
        assert!(app
            .status_msg
            .as_ref()
            .is_some_and(|(s, _)| s.contains("No item under cursor")));

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_colon_trash_and_tr_open_trash_pane_and_behave_like_dir() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_colon_trash_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        let work_dir = temp_dir.join("work");
        let trash_root = temp_dir.join("xdg_data/Trash");
        let trash_files = trash_root.join("files");
        let trash_info = trash_root.join("info");
        fs::create_dir_all(&work_dir).unwrap();
        fs::write(work_dir.join("readme.md"), "hello").unwrap();

        let mut term = Terminal::headless();
        let mut app = App::new(&work_dir, Config::default()).unwrap();
        app.trash_files_override = Some(trash_files.clone());

        // 1. Invalid argument reports usage error
        app.execute_colon_command("trash extra", &mut term).unwrap();
        assert!(app
            .status_msg
            .as_ref()
            .is_some_and(|(s, _)| s.contains("usage :trash")));
        assert_eq!(app.group_slots.len(), 1);

        // 2. ':trash' creates missing Trash/files directory and opens it in split group 2
        assert!(!trash_files.exists());
        app.execute_colon_command("trash", &mut term).unwrap();
        assert!(trash_files.is_dir());
        assert_eq!(app.group_slots.len(), 2);
        assert_eq!(app.active_group, 1);
        assert_eq!(
            app.active_buffer().current_dir,
            trash_files.canonicalize().unwrap()
        );

        // Populate a trashed file & folder inside Trash/files, close and reopen with ':tr'
        fs::create_dir_all(trash_files.join("old_dir")).unwrap();
        fs::write(trash_files.join("old_dir/nested.txt"), "nested").unwrap();
        fs::write(trash_files.join("deleted.txt"), "recover me").unwrap();
        fs::create_dir_all(&trash_info).unwrap();

        app.execute_colon_command("close", &mut term).unwrap();
        assert_eq!(app.group_slots.len(), 1);

        app.execute_colon_command("tr", &mut term).unwrap();
        assert_eq!(app.group_slots.len(), 2);
        assert_eq!(app.active_group, 1);

        // 3. Behaves like a normal directory: can enter child folder and restore file via dd + p + :w
        let old_dir_pos = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "old_dir")
            .unwrap();
        app.move_cursor_row(old_dir_pos);
        app.handle_key(KeyEvent::from(KeyCode::Char('l')), &mut term)
            .unwrap();
        assert_eq!(
            app.active_buffer().current_dir,
            trash_files.join("old_dir").canonicalize().unwrap()
        );
        app.handle_key(KeyEvent::from(KeyCode::Char('h')), &mut term)
            .unwrap();

        let del_pos = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "deleted.txt")
            .unwrap();
        app.move_cursor_row(del_pos);
        let deleted_line = app.active_buffer_mut().delete_line().unwrap();
        app.clipboard = vec![ClipboardItem {
            line: deleted_line,
            is_cut: true,
        }];
        // Switch back to work_dir (group 0), paste and save
        app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL), &mut term)
            .unwrap();
        assert_eq!(app.active_group, 0);
        app.paste_clipboard(true);
        app.execute_colon_command("w", &mut term).unwrap();
        assert_eq!(
            fs::read_to_string(work_dir.join("deleted.txt")).unwrap(),
            "recover me"
        );
        assert!(!trash_files.join("deleted.txt").exists());

        // 4. When 4 groups are already open, ':tr' prompts ConfirmCloseGroupModal just like ':e'
        let extra1 = temp_dir.join("e1");
        let extra2 = temp_dir.join("e2");
        fs::create_dir_all(&extra1).unwrap();
        fs::create_dir_all(&extra2).unwrap();
        app.execute_colon_command(&format!("e {}", extra1.display()), &mut term)
            .unwrap();
        app.execute_colon_command(&format!("e {}", extra2.display()), &mut term)
            .unwrap();
        assert_eq!(app.group_slots.len(), 4);

        app.execute_colon_command("tr", &mut term).unwrap();
        assert!(matches!(app.mode, Mode::ConfirmCloseGroupModal { .. }));
        app.handle_key(KeyEvent::from(KeyCode::Esc), &mut term)
            .unwrap();
        assert_eq!(app.mode, Mode::Normal);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_l_confirms_binary_pdf_and_non_text_files() {
        let temp_dir = std::env::temp_dir().join(format!(
            "euler_confirm_open_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp_dir);
        let work_dir = temp_dir.join("work");
        fs::create_dir_all(&work_dir).unwrap();

        let text_file = work_dir.join("notes.md");
        fs::write(&text_file, "# Hello\nPlain text\n").unwrap();
        let empty_file = work_dir.join("empty.txt");
        fs::write(&empty_file, "").unwrap();

        // Large UTF-8 file where a 4-byte emoji straddles the 8192-byte sniff cap
        let mut split_utf8 = vec![b'a'; 8190];
        split_utf8.extend_from_slice("🦀".as_bytes());
        split_utf8.extend_from_slice(b" tail\n");
        let utf8_boundary_file = work_dir.join("unicode_big.md");
        fs::write(&utf8_boundary_file, &split_utf8).unwrap();

        let pdf_file = work_dir.join("manual.pdf");
        fs::write(&pdf_file, b"%PDF-1.7\n1 0 obj\n").unwrap();
        let magic_pdf = work_dir.join("extensionless_pdf");
        fs::write(&magic_pdf, b"%PDF-1.4\n").unwrap();
        let elf_bin = work_dir.join("compiled_bin");
        fs::write(&elf_bin, b"\x7fELF\x02\x01\x01\x00").unwrap();
        let nul_txt = work_dir.join("sneaky.txt");
        fs::write(&nul_txt, b"hello\x00world").unwrap();
        let invalid_utf8_txt = work_dir.join("bad_bytes.txt");
        fs::write(&invalid_utf8_txt, [0x61, 0xff, 0xfe, 0x80]).unwrap();
        let png_file = work_dir.join("img.png");
        fs::write(&png_file, b"\x89PNG\r\n\x1a\n").unwrap();
        let zip_file = work_dir.join("pkg.zip");
        fs::write(&zip_file, b"PK\x03\x04").unwrap();

        #[cfg(unix)]
        std::os::unix::fs::symlink(&pdf_file, work_dir.join("link_to_pdf")).unwrap();

        // 1. Unit checks for detect_non_text_file
        assert_eq!(detect_non_text_file(&text_file), None);
        assert_eq!(detect_non_text_file(&empty_file), None);
        assert_eq!(detect_non_text_file(&utf8_boundary_file), None);
        assert!(detect_non_text_file(&pdf_file).unwrap().contains("PDF"));
        assert!(detect_non_text_file(&magic_pdf).unwrap().contains("PDF"));
        assert!(detect_non_text_file(&elf_bin).unwrap().contains("ELF"));
        assert!(detect_non_text_file(&nul_txt).unwrap().contains("NUL"));
        assert!(detect_non_text_file(&invalid_utf8_txt).unwrap().contains("non-UTF-8"));
        assert!(detect_non_text_file(&png_file).unwrap().contains("Image"));
        assert!(detect_non_text_file(&zip_file).unwrap().contains("Archive"));

        // Setup mock editor and mock system opener scripts
        let editor_log = temp_dir.join("editor.log");
        let opener_log = temp_dir.join("opener.log");
        let fake_editor = temp_dir.join("fake_nvim.sh");
        let fake_opener = temp_dir.join("fake_xdg.sh");
        fs::write(
            &fake_editor,
            format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n", editor_log.display()),
        )
        .unwrap();
        fs::write(
            &fake_opener,
            format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n", opener_log.display()),
        )
        .unwrap();
        #[cfg(unix)]
        {
            for p in [&fake_editor, &fake_opener] {
                let mut perms = fs::metadata(p).unwrap().permissions();
                perms.set_mode(0o755);
                fs::set_permissions(p, perms).unwrap();
            }
        }

        let cfg = Config {
            default_editor: fake_editor.to_string_lossy().into_owned(),
            opener: fake_opener.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let mut app = App::new(&work_dir, cfg).unwrap();
        let mut term = Terminal::headless();

        let select_name = |app: &mut App, name: &str| {
            let pos = app
                .active_buffer()
                .lines
                .iter()
                .position(|l| l.clean_name() == name)
                .unwrap();
            app.move_cursor_row(pos);
        };

        // 2. Pressing 'l' on plain text file opens editor directly without prompt
        select_name(&mut app, "notes.md");
        app.handle_key(KeyEvent::from(KeyCode::Char('l')), &mut term)
            .unwrap();
        assert_eq!(app.mode, Mode::Normal);
        assert!(
            fs::read_to_string(&editor_log)
                .unwrap()
                .contains("notes.md")
        );
        let _ = fs::remove_file(&editor_log);

        // 3. Pressing 'l' on PDF asks confirmation; 'n' cancels cleanly
        select_name(&mut app, "manual.pdf");
        app.handle_key(KeyEvent::from(KeyCode::Char('l')), &mut term)
            .unwrap();
        assert!(matches!(
            &app.mode,
            Mode::ConfirmOpenModal { reason, selected: 0, .. } if reason.contains("PDF")
        ));
        assert!(!editor_log.exists());
        app.handle_key(KeyEvent::from(KeyCode::Char('n')), &mut term)
            .unwrap();
        assert_eq!(app.mode, Mode::Normal);
        assert!(!editor_log.exists());
        assert!(!opener_log.exists());

        // 4. Pressing 'l' on binary and confirming with 'y' opens in editor
        select_name(&mut app, "compiled_bin");
        app.handle_key(KeyEvent::from(KeyCode::Char('l')), &mut term)
            .unwrap();
        assert!(matches!(
            &app.mode,
            Mode::ConfirmOpenModal { reason, .. } if reason.contains("ELF")
        ));
        app.handle_key(KeyEvent::from(KeyCode::Char('y')), &mut term)
            .unwrap();
        assert_eq!(app.mode, Mode::Normal);
        assert!(
            fs::read_to_string(&editor_log)
                .unwrap()
                .contains("compiled_bin")
        );
        let _ = fs::remove_file(&editor_log);

        // 5. Navigating option 1 ('j' + Enter) or pressing 'o' opens via system opener (xdg-open)
        #[cfg(unix)]
        select_name(&mut app, "link_to_pdf");
        #[cfg(not(unix))]
        select_name(&mut app, "manual.pdf");
        app.handle_key(KeyEvent::from(KeyCode::Char('l')), &mut term)
            .unwrap();
        assert!(matches!(app.mode, Mode::ConfirmOpenModal { selected: 0, .. }));
        app.handle_key(KeyEvent::from(KeyCode::Char('j')), &mut term)
            .unwrap();
        assert!(matches!(app.mode, Mode::ConfirmOpenModal { selected: 1, .. }));
        app.handle_key(KeyEvent::from(KeyCode::Enter), &mut term)
            .unwrap();
        assert_eq!(app.mode, Mode::Normal);
        for _ in 0..40 {
            if opener_log.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(opener_log.exists());
        assert!(fs::read_to_string(&opener_log).unwrap().contains("manual.pdf"));
        assert!(!editor_log.exists());

        // 6. Pressing <Enter> on PDF still opens xdg-open directly without editor prompt
        let _ = fs::remove_file(&opener_log);
        select_name(&mut app, "manual.pdf");
        app.handle_key(KeyEvent::from(KeyCode::Enter), &mut term)
            .unwrap();
        assert_eq!(app.mode, Mode::Normal);
        for _ in 0..40 {
            if opener_log.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(opener_log.exists());

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_bookmarks_toggle_menu_split_pane_parent_dir_and_gx() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_bookmarks_app_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        let root = temp_dir.join("root");
        let dir_alpha = temp_dir.join("alpha");
        let dir_beta = temp_dir.join("beta");
        let dir_gamma = temp_dir.join("gamma");
        let dir_delta = temp_dir.join("delta");
        let parent_docs = temp_dir.join("docs/sub");
        let note_file = parent_docs.join("readme.md");
        let dot_file = parent_docs.join(".secret.txt");
        let pdf_file = parent_docs.join("paper.pdf");
        let bin_dir = temp_dir.join("bin");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&dir_alpha).unwrap();
        fs::create_dir_all(&dir_beta).unwrap();
        fs::create_dir_all(&dir_gamma).unwrap();
        fs::create_dir_all(&dir_delta).unwrap();
        fs::create_dir_all(&parent_docs).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();
        fs::write(&note_file, "# hello\n").unwrap();
        fs::write(&dot_file, "secret\n").unwrap();
        fs::write(&pdf_file, b"%PDF-1.7\n").unwrap();

        let opener_log = temp_dir.join("opener.log");
        let editor_log = temp_dir.join("editor.log");
        let fake_opener = bin_dir.join("fake_open.sh");
        let fake_editor = bin_dir.join("fake_edit.sh");
        fs::write(
            &fake_opener,
            format!("#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"{}\"\n", opener_log.display()),
        )
        .unwrap();
        fs::write(
            &fake_editor,
            format!("#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"{}\"\n", editor_log.display()),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_opener, fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(&fake_editor, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let bm_path = temp_dir.join("cfg/euler/bookmarks.yaml");
        let cfg = Config {
            opener: fake_opener.to_string_lossy().into_owned(),
            default_editor: fake_editor.to_string_lossy().into_owned(),
            ..Config::default()
        };

        let select_name = |app: &mut App, target: &str| {
            let pos = app
                .active_buffer()
                .lines
                .iter()
                .position(|l| l.clean_name() == target)
                .expect("target entry in active buffer");
            app.move_cursor_row(pos);
        };

        let mut term = Terminal::headless();
        let mut app = App::new(&temp_dir, cfg.clone()).unwrap();
        app.set_bookmarks_path_for_test(bm_path.clone()).unwrap();

        // 1. Pressing 'm' on folder toggles bookmark into separated 'folders' list and persists YAML
        select_name(&mut app, "alpha");
        app.handle_key(KeyEvent::from(KeyCode::Char('m')), &mut term)
            .unwrap();
        assert_eq!(
            app.bookmarks.folders,
            vec![dir_alpha.canonicalize().unwrap()]
        );
        assert!(app.bookmarks.files.is_empty());

        // Toggle off with second 'm', then toggle '.' inside beta + alpha again
        app.handle_key(KeyEvent::from(KeyCode::Char('m')), &mut term)
            .unwrap();
        assert!(app.bookmarks.folders.is_empty());
        app.handle_key(KeyEvent::from(KeyCode::Char('m')), &mut term)
            .unwrap();
        assert_eq!(app.bookmarks.folders.len(), 1);

        // Enter docs/sub and bookmark readme.md + .secret.txt + paper.pdf into 'files'
        select_name(&mut app, "docs");
        app.handle_key(KeyEvent::from(KeyCode::Char('l')), &mut term)
            .unwrap();
        select_name(&mut app, "sub");
        app.handle_key(KeyEvent::from(KeyCode::Char('l')), &mut term)
            .unwrap();
        select_name(&mut app, "readme.md");
        app.handle_key(KeyEvent::from(KeyCode::Char('m')), &mut term)
            .unwrap();
        select_name(&mut app, ".secret.txt");
        app.handle_key(KeyEvent::from(KeyCode::Char('m')), &mut term)
            .unwrap();
        select_name(&mut app, "paper.pdf");
        app.handle_key(KeyEvent::from(KeyCode::Char('m')), &mut term)
            .unwrap();
        assert_eq!(app.bookmarks.folders.len(), 1);
        assert_eq!(app.bookmarks.files.len(), 3);

        // Reloading from bookmarks.yaml in a fresh App restores separated lists
        let mut app2 = App::new(&root, cfg).unwrap();
        app2.set_bookmarks_path_for_test(bm_path.clone()).unwrap();
        app2.config.show_hidden = false;
        app2.reload_clean_columns();
        assert_eq!(app2.bookmarks.folders, app.bookmarks.folders);
        assert_eq!(app2.bookmarks.files, app.bookmarks.files);

        // 2. 'gb' opens BookmarkModal cleanly; Enter on folder bookmark opens split group per :e rules
        app2.handle_g_chord(KeyCode::Char('b'), &mut term).unwrap();
        assert!(matches!(
            app2.mode,
            Mode::BookmarkModal {
                tab: BookmarkTab::Folders,
                selected: 0,
                ..
            }
        ));
        app2.handle_key(KeyEvent::from(KeyCode::Enter), &mut term)
            .unwrap();
        assert_eq!(app2.mode, Mode::Normal);
        assert_eq!(app2.group_slots.len(), 2);
        assert_eq!(app2.active_group, 1);
        assert_eq!(
            app2.active_buffer().current_dir,
            dir_alpha.canonicalize().unwrap()
        );

        // 3. ':bm' opens BookmarkModal; Tab switches to Files; Enter opens file's parent dir & focuses file
        app2.execute_colon_command("bm", &mut term).unwrap();
        assert!(matches!(
            app2.mode,
            Mode::BookmarkModal {
                tab: BookmarkTab::Folders,
                ..
            }
        ));
        app2.handle_key(KeyEvent::from(KeyCode::Tab), &mut term)
            .unwrap();
        assert!(matches!(
            app2.mode,
            Mode::BookmarkModal {
                tab: BookmarkTab::Files,
                selected: 0,
                ..
            }
        ));
        // Move to hidden .secret.txt (row 1) and press Enter -> opens docs/sub in group 3 with cursor on .secret.txt
        app2.handle_key(KeyEvent::from(KeyCode::Char('j')), &mut term)
            .unwrap();
        app2.handle_key(KeyEvent::from(KeyCode::Enter), &mut term)
            .unwrap();
        assert_eq!(app2.mode, Mode::Normal);
        assert_eq!(app2.group_slots.len(), 3);
        assert_eq!(
            app2.active_buffer().current_dir,
            parent_docs.canonicalize().unwrap()
        );
        assert_eq!(
            app2.active_buffer().current_line().unwrap().clean_name(),
            ".secret.txt"
        );

        // 4. Fill 4th split group via ':e', then test 5th split rule from BookmarkModal (folder & file parent)
        app2.execute_colon_command(&format!("e {}", dir_beta.display()), &mut term)
            .unwrap();
        assert_eq!(app2.group_slots.len(), 4);

        app2.execute_colon_command("bm", &mut term).unwrap();
        app2.handle_key(KeyEvent::from(KeyCode::Char('2')), &mut term)
            .unwrap();
        // row 0 = readme.md -> Enter triggers ConfirmCloseGroupModal targeting parent_docs + focus readme.md
        app2.handle_key(KeyEvent::from(KeyCode::Enter), &mut term)
            .unwrap();
        assert!(matches!(
            app2.mode,
            Mode::ConfirmCloseGroupModal {
                focus_entry: Some(ref f),
                ..
            } if f == "readme.md"
        ));
        app2.handle_key(KeyEvent::from(KeyCode::Char('2')), &mut term)
            .unwrap();
        assert_eq!(app2.mode, Mode::Normal);
        assert_eq!(app2.group_slots.len(), 4);
        assert_eq!(
            app2.active_buffer().current_line().unwrap().clean_name(),
            "readme.md"
        );

        // 5. Inside BookmarkModal, 'gx' on a bookmarked file opens via config.opener (xdg-open)
        app2.handle_g_chord(KeyCode::Char('b'), &mut term).unwrap();
        app2.handle_key(KeyEvent::from(KeyCode::Char('2')), &mut term)
            .unwrap();
        app2.handle_key(KeyEvent::from(KeyCode::Char('G')), &mut term)
            .unwrap(); // index 2 = paper.pdf
        app2.handle_key(KeyEvent::from(KeyCode::Char('g')), &mut term)
            .unwrap();
        app2.handle_key(KeyEvent::from(KeyCode::Char('x')), &mut term)
            .unwrap();
        assert_eq!(app2.mode, Mode::Normal);
        for _ in 0..40 {
            if opener_log.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(fs::read_to_string(&opener_log).unwrap().contains("paper.pdf"));

        // 6. 'l' inside BookmarkModal opens plain text in $EDITOR, and PDF prompts ConfirmOpenModal
        app2.handle_g_chord(KeyCode::Char('b'), &mut term).unwrap();
        app2.handle_key(KeyEvent::from(KeyCode::Char('2')), &mut term)
            .unwrap();
        app2.handle_key(KeyEvent::from(KeyCode::Char('l')), &mut term)
            .unwrap();
        assert_eq!(app2.mode, Mode::Normal);
        assert!(fs::read_to_string(&editor_log).unwrap().contains("readme.md"));

        app2.handle_g_chord(KeyCode::Char('b'), &mut term).unwrap();
        app2.handle_key(KeyEvent::from(KeyCode::Char('2')), &mut term)
            .unwrap();
        app2.handle_key(KeyEvent::from(KeyCode::Char('G')), &mut term)
            .unwrap();
        app2.handle_key(KeyEvent::from(KeyCode::Char('l')), &mut term)
            .unwrap();
        assert!(matches!(app2.mode, Mode::ConfirmOpenModal { .. }));
        app2.handle_key(KeyEvent::from(KeyCode::Char('n')), &mut term)
            .unwrap();

        // 7. 'dd' removes a bookmark from the active tab and persists to disk
        app2.handle_g_chord(KeyCode::Char('b'), &mut term).unwrap();
        app2.handle_key(KeyEvent::from(KeyCode::Char('2')), &mut term)
            .unwrap();
        app2.handle_key(KeyEvent::from(KeyCode::Char('d')), &mut term)
            .unwrap();
        app2.handle_key(KeyEvent::from(KeyCode::Char('d')), &mut term)
            .unwrap();
        assert_eq!(app2.bookmarks.files.len(), 2);
        assert_eq!(Bookmarks::load_from_path(&bm_path).unwrap().files.len(), 2);

        app2.handle_key(KeyEvent::from(KeyCode::Char('q')), &mut term)
            .unwrap();
        assert_eq!(app2.mode, Mode::Normal);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_confirm_open_modal_reopen_no_spurious_status_redraw_loop() {
        let temp_dir = std::env::temp_dir().join(format!(
            "euler_confirm_flicker_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();
        let bin_file = temp_dir.join("program.bin");
        fs::write(&bin_file, b"\x7fELF\x02\x01\x01\x00").unwrap();

        let fake_editor = temp_dir.join("fake_nvim");
        fs::write(&fake_editor, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_editor, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let cfg = Config {
            default_editor: fake_editor.to_string_lossy().into_owned(),
            ..Config::default()
        };
        let mut term = Terminal::headless();
        let mut app = App::new(&temp_dir, cfg).unwrap();

        let bin_pos = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "program.bin")
            .unwrap();
        app.move_cursor_row(bin_pos);

        // Open binary warning modal -> cancel ('n') sets a 4-second status message -> re-open warning modal
        for _ in 0..3 {
            app.handle_key(KeyEvent::from(KeyCode::Char('l')), &mut term)
                .unwrap();
            assert!(matches!(app.mode, Mode::ConfirmOpenModal { .. }));
            app.handle_key(KeyEvent::from(KeyCode::Char('n')), &mut term)
                .unwrap();
            assert_eq!(app.mode, Mode::Normal);
        }

        // Open warning modal again while "Cancelled opening file" toast is still active
        app.handle_key(KeyEvent::from(KeyCode::Char('l')), &mut term)
            .unwrap();
        assert!(matches!(app.mode, Mode::ConfirmOpenModal { .. }));
        assert!(app.status_msg.is_some());

        // Polling waits until the 4s TTL (not 150ms!) and expire_status_if_needed returns false while active
        assert!(!app.expire_status_if_needed());
        assert!(app.status_msg.is_some());
        assert!(app.next_poll_duration() > Duration::from_millis(2000));

        // Simulate 4s elapsed: expire_status_if_needed clears ONCE and returns true, then false thereafter
        if let Some((msg, _)) = app.status_msg.take() {
            app.status_msg = Some((msg, Instant::now() - Duration::from_secs(5)));
        }
        assert!(app.expire_status_if_needed());
        assert!(app.status_msg.is_none());
        assert!(!app.expire_status_if_needed());
        assert_eq!(app.next_poll_duration(), Duration::from_secs(60));

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_trash_deletion_always_shows_diff_and_permanent_warning() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_trash_perm_confirm_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        let work_dir = temp_dir.join("work");
        let trash_root = temp_dir.join("xdg_data/Trash");
        let trash_files = trash_root.join("files");
        let trash_info = trash_root.join("info");
        fs::create_dir_all(&work_dir).unwrap();
        fs::create_dir_all(&trash_files).unwrap();
        fs::create_dir_all(&trash_info).unwrap();

        let trashed_a = trash_files.join("alpha.txt");
        let trashed_b = trash_files.join("beta.txt");
        let info_a = trash_info.join("alpha.txt.trashinfo");
        let info_b = trash_info.join("beta.txt.trashinfo");
        fs::write(&trashed_a, "bye a").unwrap();
        fs::write(&trashed_b, "bye b").unwrap();
        fs::write(&info_a, "[Trash Info]\nPath=/tmp/alpha.txt\n").unwrap();
        fs::write(&info_b, "[Trash Info]\nPath=/tmp/beta.txt\n").unwrap();

        let mut term = Terminal::headless();
        // Disable confirm_diff intentionally to verify Trash deletions ALWAYS prompt
        let cfg = Config {
            confirm_diff: false,
            ..Config::default()
        };
        let mut app = App::new(&work_dir, cfg).unwrap();
        app.trash_files_override = Some(trash_files.clone());

        // Non-Trash deletion with confirm_diff: false still commits immediately on :w
        let work_file = work_dir.join("normal.txt");
        fs::write(&work_file, "work").unwrap();
        app.reload_clean_columns();
        let norm_pos = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "normal.txt")
            .unwrap();
        app.move_cursor_row(norm_pos);
        app.active_buffer_mut().delete_line();
        app.execute_colon_command("w", &mut term).unwrap();
        assert_eq!(app.mode, Mode::Normal);

        // Open Trash pane via :trash and delete alpha.txt
        app.execute_colon_command("trash", &mut term).unwrap();
        let a_pos = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "alpha.txt")
            .unwrap();
        app.move_cursor_row(a_pos);
        app.active_buffer_mut().delete_line();

        // 1. Even with confirm_diff: false, ':w' MUST show ConfirmModal with permanent Trash warning
        app.execute_colon_command("w", &mut term).unwrap();
        assert!(matches!(app.mode, Mode::ConfirmModal { scroll: 0 }));
        let plan = app.pending_plan.as_ref().unwrap();
        assert!(plan.has_trash_deletions(&app.active_trash_files_dir()));
        assert!(trashed_a.exists());

        // Aborting leaves trashed file + .trashinfo intact
        app.handle_key(KeyEvent::from(KeyCode::Char('n')), &mut term)
            .unwrap();
        assert_eq!(app.mode, Mode::Normal);
        assert!(trashed_a.exists());
        assert!(info_a.exists());

        // 2. Even ':w!' MUST show ConfirmModal before permanently deleting from Trash
        app.execute_colon_command("w!", &mut term).unwrap();
        assert!(matches!(app.mode, Mode::ConfirmModal { scroll: 0 }));
        assert!(trashed_a.exists());

        // Confirming 'y' permanently deletes file + .trashinfo (not moved back to Trash, not restorable)
        app.handle_key(KeyEvent::from(KeyCode::Char('y')), &mut term)
            .unwrap();
        assert_eq!(app.mode, Mode::Normal);
        assert!(!trashed_a.exists());
        assert!(!info_a.exists());
        assert!(trashed_b.exists());

        // 3. ':wq' on Trash deletion with confirm_diff: false also prompts ConfirmModal before quitting
        let b_pos = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "beta.txt")
            .unwrap();
        app.move_cursor_row(b_pos);
        app.active_buffer_mut().delete_line();
        app.execute_colon_command("wq", &mut term).unwrap();
        assert!(matches!(app.mode, Mode::ConfirmModal { scroll: 0 }));
        assert!(!app.should_quit);
        assert!(trashed_b.exists());
        app.handle_key(KeyEvent::from(KeyCode::Char('y')), &mut term)
            .unwrap();
        assert!(app.should_quit);
        assert!(!trashed_b.exists());
        assert!(!info_b.exists());

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_permanent_delete_clears_buffer_undo_modal_modifiers_bookmark_gx_and_filter_cursor_sync() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_audit_app_fixes_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        let work_dir = temp_dir.join("work");
        let trash_files = temp_dir.join("Trash/files");
        let dir_b = temp_dir.join("dir_b");
        let dir_c = temp_dir.join("dir_c");
        let dir_d = temp_dir.join("dir_d");
        fs::create_dir_all(&work_dir).unwrap();
        fs::create_dir_all(&trash_files).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        fs::create_dir_all(&dir_c).unwrap();
        fs::create_dir_all(&dir_d).unwrap();
        fs::write(work_dir.join("keep.txt"), "k").unwrap();
        fs::write(work_dir.join("victim.txt"), "v").unwrap();
        fs::write(work_dir.join("other.rs"), "o").unwrap();

        let cfg = Config {
            confirm_diff: false,
            trash_deletes: false,
            default_editor: "true".to_string(),
            opener: "true".to_string(),
            ..Config::default()
        };
        let mut app = App::new(&work_dir, cfg).unwrap();
        app.trash_files_override = Some(trash_files);
        let mut term = Terminal::headless_with_size(100, 28);

        // 1. Permanent deletion (empty undo_batch) clears prior BufferEdit snapshots & redo_history so 'u' cannot resurrect deleted item
        let victim_pos = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "victim.txt")
            .unwrap();
        app.move_cursor_row(victim_pos);
        app.push_undo_snapshot();
        app.active_buffer_mut().delete_line();
        app.execute_colon_command("w", &mut term).unwrap();
        assert!(!work_dir.join("victim.txt").exists());
        assert!(!app.undo().unwrap(), "Permanent delete must not leave BufferEdit on undo stack");
        assert!(
            app.active_buffer()
                .lines
                .iter()
                .all(|l| l.clean_name() != "victim.txt")
        );

        // 2. Modal modifier guards reject Ctrl-y / Ctrl-w / Ctrl-1 / Ctrl-q
        let keep_path = work_dir.join("keep.txt");
        app.pending_plan = Some(crate::engine::FsPlan {
            actions: vec![FsAction::Delete {
                path: keep_path.clone(),
                is_dir: false,
            }],
        });
        app.mode = Mode::ConfirmModal { scroll: 0 };
        app.handle_key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            &mut term,
        )
        .unwrap();
        assert!(matches!(app.mode, Mode::ConfirmModal { .. }));
        assert!(keep_path.exists());

        app.mode = Mode::DiffModal { scroll: 0 };
        app.handle_key(
            KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
            &mut term,
        )
        .unwrap();
        assert!(matches!(app.mode, Mode::DiffModal { .. }));
        app.handle_key(
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL),
            &mut term,
        )
        .unwrap();
        assert!(matches!(app.mode, Mode::DiffModal { .. }));

        app.pending_plan = Some(crate::engine::FsPlan {
            actions: vec![FsAction::ArchiveMismatch {
                from: work_dir.join("a.zip"),
                to: work_dir.join("a.tar.gz"),
                from_format: crate::engine::ArchiveFormat::Zip,
                to_format: crate::engine::ArchiveFormat::TarGz,
                remove_source: true,
            }],
        });
        app.mode = Mode::ArchiveChoiceModal {
            selected: 0,
            force: false,
        };
        app.handle_key(
            KeyEvent::new(KeyCode::Char('1'), KeyModifiers::CONTROL),
            &mut term,
        )
        .unwrap();
        assert!(matches!(app.mode, Mode::ArchiveChoiceModal { .. }));

        app.mode = Mode::HelpModal { scroll: 0 };
        app.handle_key(
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL),
            &mut term,
        )
        .unwrap();
        assert!(matches!(app.mode, Mode::HelpModal { .. }));
        app.mode = Mode::Normal;
        app.pending_plan = None;

        // 3. BookmarkModal 'gx' on empty list or missing target clears pending_prefix instead of remaining stuck
        app.mode = Mode::BookmarkModal {
            tab: crate::bookmarks::BookmarkTab::Files,
            selected: 0,
            scroll: 0,
            pending_prefix: None,
        };
        app.handle_key(KeyEvent::from(KeyCode::Char('g')), &mut term)
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('x')), &mut term)
            .unwrap();
        assert_eq!(
            app.mode,
            Mode::BookmarkModal {
                tab: crate::bookmarks::BookmarkTab::Files,
                selected: 0,
                scroll: 0,
                pending_prefix: None,
            }
        );
        app.handle_key(KeyEvent::from(KeyCode::Char('q')), &mut term)
            .unwrap();
        assert_eq!(app.mode, Mode::Normal);

        // 4. Filter stays synchronized across x, D, and Multicursor Esc when edit stops matching active filter
        app.handle_key(KeyEvent::from(KeyCode::Char('/')), &mut term)
            .unwrap();
        for ch in "keep".chars() {
            app.handle_key(KeyEvent::from(KeyCode::Char(ch)), &mut term)
                .unwrap();
        }
        app.handle_key(KeyEvent::from(KeyCode::Enter), &mut term)
            .unwrap();
        assert!(app.active_filter.is_some());
        let rows = app.active_filtered_rows().unwrap();
        assert!(rows.len() >= 2);
        app.move_cursor_row(rows[1].line_idx);
        // Removing first char turns 'keep.txt' into 'eep.txt' which no longer matches 'keep',
        // so sync_cursor_to_filtered_view keeps cursor on a visible row ('.') or drops empty filter cleanly
        app.handle_key(KeyEvent::from(KeyCode::Char('x')), &mut term)
            .unwrap();
        let cur_row = app.active_buffer().cursor_row;
        if let Some(vis_rows) = app.active_filtered_rows() {
            assert!(
                vis_rows.iter().any(|r| r.line_idx == cur_row),
                "Cursor row {} must stay inside filtered rows",
                cur_row
            );
        }

        // Clear any leftover filter and verify advance_scroll clamps down on terminal height growth
        app.active_filter = None;
        app.reload_clean_columns();
        assert_eq!(App::advance_scroll(50, -1, 5), 5);

        // 5. close_group_and_open preserves pre-stashed dirty buffer for target directory
        app.open_folder_in_new_group_and_focus(&dir_b, None).unwrap();
        app.open_folder_in_new_group_and_focus(&dir_c, None).unwrap();
        app.open_folder_in_new_group_and_focus(&dir_d, None).unwrap();
        let mut dirty_work = DirectoryBuffer::load(&work_dir, true, true).unwrap();
        let mut new_line = crate::buffer::BufferLine::new_empty();
        new_line.text = "unsaved_stashed.txt".to_string();
        dirty_work.lines.push(new_line);
        app.stashed_buffers
            .insert(work_dir.canonicalize().unwrap(), dirty_work);
        app.close_group_and_open(0, &work_dir, None).unwrap();
        assert!(app.active_buffer().is_dirty());
        assert!(app
            .active_buffer()
            .lines
            .iter()
            .any(|l| l.text == "unsaved_stashed.txt"));

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_app_consistency_regressions() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_app_consistency_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        let dir_a = temp_dir.join("dir_a");
        let dir_b = temp_dir.join("dir_b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        fs::write(dir_a.join("foo1.txt"), "1").unwrap();
        fs::write(dir_a.join("bar.txt"), "bar").unwrap();
        fs::write(dir_a.join("foo2.txt"), "2").unwrap();
        fs::write(dir_a.join("foo3.txt"), "3").unwrap();
        fs::write(dir_b.join("only.txt"), "only").unwrap();

        let mut app = App::new(&dir_a, Config::default()).unwrap();
        let mut term = Terminal::headless();

        // 1. Multicursor rows stay pinned during active '/' filter so hidden 'bar.txt' is untouched
        app.active_filter = Some("foo".to_string());
        app.active_buffer_mut().cursor_row = 1; // bar.txt is row 1? Find foo1.txt dynamically
        let foo1 = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "foo1.txt")
            .unwrap();
        let foo2 = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "foo2.txt")
            .unwrap();
        app.active_buffer_mut().cursor_row = foo1;
        app.mode = Mode::Multicursor {
            anchor_row: foo1,
            cursors: vec![(foo1, 0, None), (foo2, 0, None)],
            primary_idx: 1,
            dollar_end: false,
            target_col: 0,
        };
        app.handle_key(KeyEvent::from(KeyCode::Char('x')), &mut term)
            .unwrap();
        assert_eq!(app.active_buffer().lines[foo1].text, "oo1.txt");
        assert_eq!(app.active_buffer().lines[foo2].text, "oo2.txt");
        assert!(app.pinned_filter_rows().contains(&foo1));
        assert!(app.pinned_filter_rows().contains(&foo2));
        app.handle_key(KeyEvent::from(KeyCode::Char('j')), &mut term)
            .unwrap();
        if let Mode::Multicursor { cursors, .. } = &app.mode {
            let bar_idx = app
                .active_buffer()
                .lines
                .iter()
                .position(|l| l.clean_name() == "bar.txt")
                .unwrap();
            assert!(
                cursors.iter().all(|&(r, _, _)| r != bar_idx),
                "hidden non-matching row 'bar.txt' must not receive a multicursor"
            );
        } else {
            panic!("expected Multicursor mode");
        }
        app.mode = Mode::Normal;
        app.active_filter = None;

        // 2. Closing a clean group displaying dir_a must NOT wipe another group's dirty stashed dir_a
        let mut app2 = App::new(&dir_a, Config::default()).unwrap();
        app2.open_folder_in_new_group_and_focus(&dir_b, None).unwrap();
        let mut dirty_a = DirectoryBuffer::load(&dir_a, true, true).unwrap();
        let mut added = crate::buffer::BufferLine::new_empty();
        added.text = "keep_stashed.txt".to_string();
        dirty_a.lines.push(added);
        let canon_a = dir_a.canonicalize().unwrap();
        app2.stashed_buffers.insert(canon_a.clone(), dirty_a);
        app2.close_group_at(0, false);
        assert!(app2.stashed_buffers.contains_key(&canon_a));

        // 3. Conflicting dirty edits for the same directory across two open groups error instead of dropping one
        let mut app3 = App::new_with_dirs(&[dir_a.clone(), dir_a.clone()], Config::default()).unwrap();
        app3.columns[0].lines[1].text = "edit_in_group1.txt".to_string();
        app3.group_slots[1].as_mut().unwrap().columns[0].lines[1].text =
            "edit_in_group2.txt".to_string();
        assert!(app3.collect_all_diffs().is_err());

        // 4. Double paste after cut does NOT create a phantom empty file; missing cut source skips with error
        let mut app4 = App::new(&dir_b, Config::default()).unwrap();
        let cut_line = app4.active_buffer().lines[1].clone();
        app4.clipboard = vec![ClipboardItem {
            line: cut_line,
            is_cut: true,
        }];
        let _ = app4.active_buffer_mut().delete_line();
        app4.paste_clipboard(true);
        assert_eq!(app4.active_buffer().lines.len(), 2);
        app4.paste_clipboard(true);
        assert_eq!(app4.active_buffer().lines.len(), 2);

        let mut missing_line = crate::buffer::BufferLine::new_empty();
        missing_line.text = "gone.txt".to_string();
        missing_line.source_path = Some(dir_b.join("does_not_exist.txt"));
        app4.clipboard = vec![ClipboardItem {
            line: missing_line,
            is_cut: true,
        }];
        app4.paste_clipboard(true);
        assert_eq!(app4.active_buffer().lines.len(), 2);
        assert!(app4
            .status_msg
            .as_ref()
            .is_some_and(|(s, _)| s.starts_with("Error:")));

        // 5. Undo/redo retains FsCommit on mid-batch failure
        let f1 = dir_b.join("u1.txt");
        let f2 = dir_b.join("u2.txt");
        let f3 = dir_b.join("u3.txt");
        fs::write(&f1, "one").unwrap();
        fs::write(&f2, "two").unwrap();
        fs::write(&f3, "collide").unwrap();
        app4.undo_history.clear();
        app4.redo_history.clear();
        app4.undo_history.push(GlobalUndoEntry::FsCommit {
            actions: vec![
                crate::engine::UndoAction::Renamed {
                    from: f3.clone(), // occupied -> fails during reverse revert!
                    to: f1.clone(),
                    trash_info: None,
                },
                crate::engine::UndoAction::CreatedFile(f2.clone()),
            ],
        });
        assert!(app4.undo().is_err());
        assert_eq!(app4.undo_history.len(), 1);
        assert_eq!(app4.redo_history.len(), 1);

        // 6. Duplicate entry_id + deletion reports dirty
        let mut dup_buf = DirectoryBuffer::load(&dir_a, true, true).unwrap();
        let dup_line = dup_buf.lines[1].clone();
        dup_buf.lines[2] = dup_line;
        assert!(dup_buf.is_dirty());

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_move_inner_folder_out_and_delete_outer_via_app() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_app_replace_outer_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        let outer = temp_dir.join("bundle");
        let inner = outer.join("bundle");
        fs::create_dir_all(&inner).unwrap();
        fs::write(inner.join("readme.txt"), "hello").unwrap();

        let cfg = Config {
            trash_deletes: false,
            confirm_diff: false,
            ..Default::default()
        };
        let mut app = App::new(&temp_dir, cfg).unwrap();
        let mut term = Terminal::headless();

        // Enter outer `bundle/`
        let outer_pos = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "bundle")
            .unwrap();
        app.active_buffer_mut().cursor_row = outer_pos;
        app.ensure_child_preview();
        app.active_col = 1;

        // Cut inner `bundle` (dd)
        let inner_pos = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "bundle")
            .unwrap();
        app.active_buffer_mut().cursor_row = inner_pos;
        let cut_inner = app.active_buffer_mut().delete_line().unwrap();
        app.clipboard = vec![ClipboardItem {
            line: cut_inner,
            is_cut: true,
        }];

        // Return to parent, delete outer `bundle`, paste inner `bundle`, and commit (:w)
        app.active_col = 0;
        let _ = app.active_buffer_mut().delete_line();
        app.paste_clipboard(true);
        app.execute_colon_command("w", &mut term).unwrap();

        assert_eq!(fs::read_to_string(outer.join("readme.txt")).unwrap(), "hello");
        assert!(!outer.join("bundle").exists());

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_normal_mode_delete_and_change_motions() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_normal_ops_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();
        fs::write(temp_dir.join("foo bar.txt"), "hello").unwrap();

        let mut app = App::new(&temp_dir, Config::default()).unwrap();
        let row = app
            .active_buffer()
            .lines
            .iter()
            .position(|l| l.clean_name() == "foo bar.txt")
            .unwrap();
        app.active_buffer_mut().cursor_row = row;

        // 1. dw removes keyword + trailing whitespace, saves to text_clipboard, stays in Normal
        app.active_buffer_mut().cursor_col = 0;
        app.apply_normal_motion_operator(LineMotion::WordForward, false);
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.active_buffer().lines[row].text, "bar.txt");
        assert_eq!(app.text_clipboard.as_deref(), Some("foo "));

        // Inline P restores original filename
        app.paste_clipboard(false);
        assert_eq!(app.active_buffer().lines[row].text, "foo bar.txt");

        // 2. d$ deletes through end of line, clamps cursor, and inline p restores
        app.active_buffer_mut().cursor_col = 3;
        app.apply_normal_motion_operator(LineMotion::EndOfLine, false);
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.active_buffer().lines[row].text, "foo");
        assert_eq!(app.active_buffer().cursor_col, 2);
        assert_eq!(app.text_clipboard.as_deref(), Some(" bar.txt"));
        app.paste_clipboard(true);
        assert_eq!(app.active_buffer().lines[row].text, "foo bar.txt");

        // 3. c$ deletes through end of line and enters Insert mode at deletion start
        app.active_buffer_mut().cursor_col = 7;
        app.apply_normal_motion_operator(LineMotion::EndOfLine, true);
        assert_eq!(app.mode, Mode::Insert);
        assert_eq!(app.active_buffer().lines[row].text, "foo bar");
        assert_eq!(app.active_buffer().cursor_col, 7);
        assert_eq!(app.text_clipboard.as_deref(), Some(".txt"));

        // Undo restores "foo bar.txt"
        app.mode = Mode::Normal;
        assert!(app.undo().unwrap());
        assert_eq!(app.active_buffer().lines[row].text, "foo bar.txt");

        // 4. cw keeps trailing whitespace (Vim cw behavior) and enters Insert
        app.active_buffer_mut().cursor_col = 0;
        app.apply_normal_motion_operator(LineMotion::WordForward, true);
        assert_eq!(app.mode, Mode::Insert);
        assert_eq!(app.active_buffer().lines[row].text, " bar.txt");
        assert_eq!(app.text_clipboard.as_deref(), Some("foo"));

        // 5. Undo then test de, d0, dt., df., db, dl, dh, and missing CharFind no-op
        app.mode = Mode::Normal;
        assert!(app.undo().unwrap());
        assert_eq!(app.active_buffer().lines[row].text, "foo bar.txt");

        app.active_buffer_mut().cursor_col = 0;
        app.apply_normal_motion_operator(LineMotion::WordEnd, false);
        assert_eq!(app.active_buffer().lines[row].text, " bar.txt");
        assert!(app.undo().unwrap());

        app.active_buffer_mut().cursor_col = 4;
        app.apply_normal_motion_operator(LineMotion::StartOfLine, false);
        assert_eq!(app.active_buffer().lines[row].text, "bar.txt");
        assert!(app.undo().unwrap());

        app.active_buffer_mut().cursor_col = 4;
        app.apply_normal_motion_operator(
            LineMotion::CharFind(CharFind {
                kind: CharFindKind::TillForward,
                ch: '.',
            }),
            false,
        );
        assert_eq!(app.active_buffer().lines[row].text, "foo .txt");
        assert!(app.undo().unwrap());

        app.active_buffer_mut().cursor_col = 4;
        app.apply_normal_motion_operator(
            LineMotion::CharFind(CharFind {
                kind: CharFindKind::Forward,
                ch: '.',
            }),
            false,
        );
        assert_eq!(app.active_buffer().lines[row].text, "foo txt");
        assert!(app.undo().unwrap());

        // Missing target char is a no-op (no undo entry, stays in Normal even for c)
        let undo_len_before = app.undo_history.len();
        app.active_buffer_mut().cursor_col = 0;
        app.apply_normal_motion_operator(
            LineMotion::CharFind(CharFind {
                kind: CharFindKind::Forward,
                ch: 'z',
            }),
            true,
        );
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.active_buffer().lines[row].text, "foo bar.txt");
        assert_eq!(app.undo_history.len(), undo_len_before);

        // d0 at col 0 is a no-op; c0 at col 0 enters Insert without pushing undo
        app.apply_normal_motion_operator(LineMotion::StartOfLine, false);
        assert_eq!(app.undo_history.len(), undo_len_before);
        app.apply_normal_motion_operator(LineMotion::StartOfLine, true);
        assert_eq!(app.mode, Mode::Insert);
        assert_eq!(app.undo_history.len(), undo_len_before);

        // '.' entry is protected
        app.mode = Mode::Normal;
        app.active_buffer_mut().cursor_row = 0;
        app.apply_normal_motion_operator(LineMotion::EndOfLine, false);
        assert_eq!(app.active_buffer().lines[0].text, ".");
        assert!(app
            .status_msg
            .as_ref()
            .is_some_and(|(s, _)| s.contains("'.'")));

        let _ = fs::remove_dir_all(&temp_dir);
    }
}
