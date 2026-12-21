//! Terminal lifecycle and multi-column buffered rendering engine.

use super::theme::Theme;
use crate::bookmarks::Bookmarks;
use crate::buffer::{DirectoryBuffer, FilteredRow};
use crate::engine::{
    archive::strip_archive_extension, FindEntryKind, FindFilter, FindSession, FsAction, FsPlan,
};
use crate::input::{
    per_cursor_selection_range, visual_char_range_for_row, BookmarkTab, FileProperties, FlashMatch,
    Mode, PropertyTone,
};
use anyhow::Result;
use crossterm::{
    cursor::{Hide, MoveTo, Show},
    execute, queue,
    style::{Attribute, Color, Print, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor},
    terminal::{
        disable_raw_mode, enable_raw_mode, BeginSynchronizedUpdate, Clear, ClearType,
        EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
    },
};
use std::io::{stdout, Stdout, Write};

pub(crate) const HELP_LINES: &[&str] = &[
    " Navigation & Column Panes",
    "   h / l / Enter     Parent / dir or $EDITOR (confirms bin/PDF) / xdg-open",
    "   j / k / gg / G    Move cursor down / up / top / bottom",
    "   Ctrl-d / Ctrl-u   Jump 10 lines down / up",
    "   Ctrl-h / Ctrl-l   Switch visible pane focus (crosses :e split groups)",
    "",
    " Split Workspaces (:e / :close / :bd / Ctrl-q)",
    "   :e [dir] / :edit  Open dir (or cursor dir) in split ([2,2]->[2,1,1]->[1;4])",
    "   5th :e Split      Choose group 1-4 (j/k/Ctrl-n/p + Enter/y) to replace",
    "   Ctrl-q            Close active :e split group without quitting Euler",
    "   :close[!] [n]     Close active/numbered split (:clo, :bd; ! force dirty)",
    "",
    " Line Motions & Character Find",
    "   w / e / b / 0 / $ Word forward / word end / backward / line start / end",
    "   f<c>/F<c>/t<c>/T  Jump onto or till <c> forward / backward on line",
    "   n / N             Repeat most recent f/F/t/T char-find OR / filter step",
    "",
    " Live Filter (/), Flash (zk) & Recursive Finder",
    "   /pattern          Live filter active pane (e.g. *.md or name part)",
    "   Enter / Esc       Keep filter active in Normal / Cancel or clear filter",
    "   zk                Flash jump in active group (<Enter>=1st, Esc=cancel)",
    "   gf / gd / gs      Fuzzy find Files / Folders / All (:find [query])",
    "   Finder Keys       Ctrl-n/p move, Tab/C-t filter, Ctrl-h ignore, Enter/C-o",
    "",
    " Editing, Clipboard & Global Undo",
    "   i / a / I / A     Insert before / after / start / end of filename",
    "   o / O             New blank line below / above (trailing / creates dir)",
    "   c<m> / cc / C / r Change motion (cw, c$, ...) / line / to end / replace",
    "   dd / d<m> / D / x Cut line / delete motion (dw, d$, ...) / to end / char",
    "   yy / p / P        Yank line / paste below (or after) / paste above (before)",
    "   u / Ctrl-r        Global Undo / Redo across panes, edits & disk commits",
    "   Insert Keys       Backspace, Del, Enter (newline), Ctrl-w, Ctrl-u, Esc",
    "",
    " Visual (v / V) & Multicursor (Ctrl-v / MultiInsert)",
    "   v / V             Char-wise slice (single line) / Line-wise selection",
    "   Visual Keys       j/k/gg/G/C-d/u, h/l/w/e/b/0/$/f/F/t/T/n/N (v), o, C-v",
    "   Ctrl-v            Independent per-row cursors (j/k/gg/G, v sel, o swap)",
    "   Multicursor Ops   w/e/b/0/$/h/l/f/F/t/T/n/N, i/a/I/A, dd/cc/d/c/s/r/x/D/C",
    "   MultiInsert       Chars/BS/Del/Ctrl-w/Ctrl-u edit all; Enter/Esc exits",
    "",
    " Openers, Archives & Subshells",
    "   m / gb / :bm      Toggle bookmark (dir/file) / Open separated Bookmark Menu",
    "   g. / gi / gx / go Dotfiles / properties / system opener / custom program",
    "   gt / :sh / :shell Open interactive $SHELL in active dir (sets EULER_LEVEL)",
    "   :!<cmd> / :!      Run shell command in active dir / open interactive shell",
    "   Archives          Extract/compress/convert archives by ext ([1/2/r] modal)",
    "",
    " Commands (:) & Modals",
    "   :trash / :tr      Open XDG Trash (Trash/files) in a split workspace pane",
    "   :d / :diff        Preview pending filesystem plan (j/k scroll, w apply)",
    "   :w / :write / :w! Apply edits (! skips delete confirm except Trash/arch)",
    "   :wq / :x          Save all dirty directories and quit",
    "   :q / :quit / :q!  Quit Euler (warns if dirty) / Force quit discarding edits",
    "   :set [no]cul      Toggle cursorline highlight (:set [no]cursorline)",
    "   :h / :help        Open cheatsheet (j/k/C-d/u/g/G scroll, Esc/q/Enter close)",
    "   Notes             Arrow keys disabled by default; '-' inert; '.' read-only",
];

/// Borrowed view of one open `:e` workspace group for multi-pane rendering.
pub struct RenderGroup<'a> {
    pub columns: &'a mut [DirectoryBuffer],
    pub active_col: usize,
    pub view_offset: usize,
    pub budget: usize,
    pub is_active_group: bool,
}

/// Terminal wrapper managing raw mode, alternate screen, atomic synchronized frame output, and modal rendering.
pub struct Terminal {
    tty: Stdout,
    stdout: Vec<u8>,
    pub theme: Theme,
    is_active: bool,
    is_headless: bool,
    pub cursorline: bool,
    last_size: (u16, u16),
}

impl Terminal {
    /// Initialize the terminal into raw mode, alternate screen, and reusable atomic frame buffer.
    pub fn init() -> Result<Self> {
        enable_raw_mode()?;
        let mut raw_stdout = stdout();
        execute!(raw_stdout, EnterAlternateScreen, Hide, Clear(ClearType::All))?;
        raw_stdout.flush()?;

        let size = crossterm::terminal::size().unwrap_or((80, 24));

        Ok(Self {
            tty: raw_stdout,
            stdout: Vec::with_capacity(64 * 1024),
            theme: Theme::default(),
            is_active: true,
            is_headless: false,
            cursorline: true,
            last_size: size,
        })
    }

    /// Create an inactive headless `Terminal` instance for unit tests.
    #[cfg(test)]
    pub fn headless() -> Self {
        Self::headless_with_size(80, 24)
    }

    /// Create an inactive headless `Terminal` instance at fixed dimensions `(width, height)`.
    #[cfg(test)]
    pub fn headless_with_size(width: u16, height: u16) -> Self {
        Self {
            tty: stdout(),
            stdout: Vec::with_capacity(16 * 1024),
            theme: Theme::default(),
            is_active: false,
            is_headless: true,
            cursorline: true,
            last_size: (width, height),
        }
    }

    /// Inspect ANSI bytes queued during the most recent headless/rendered frame.
    #[cfg(test)]
    pub(crate) fn last_frame_bytes(&self) -> &[u8] {
        &self.stdout
    }

    /// Return `true` when raw mode and the alternate screen are currently active.
    pub fn is_active(&self) -> bool {
        self.is_active
    }

    /// Suspend terminal raw mode and alternate screen to yield control to an external CLI tool.
    pub fn suspend(&mut self) -> Result<()> {
        if self.is_headless {
            return Ok(());
        }
        if self.is_active {
            self.is_active = false;
            let _ = disable_raw_mode();
            let _ = execute!(self.tty, Show, LeaveAlternateScreen);
            let _ = self.tty.flush();
        }
        Ok(())
    }

    /// Resume terminal raw mode and alternate screen after an external tool exits.
    pub fn resume(&mut self) -> Result<()> {
        if self.is_headless {
            return Ok(());
        }
        if !self.is_active {
            enable_raw_mode()?;
            execute!(self.tty, EnterAlternateScreen, Hide, Clear(ClearType::All))?;
            self.tty.flush()?;
            self.is_active = true;
        }
        Ok(())
    }

    /// Restore terminal to normal settings on exit.
    pub fn restore(&mut self) -> Result<()> {
        if self.is_active {
            self.is_active = false;
            let _ = disable_raw_mode();
            let _ = execute!(self.tty, Show, LeaveAlternateScreen);
            let _ = self.tty.flush();
        }
        Ok(())
    }

    /// Get current terminal dimensions (width, height).
    pub fn size(&self) -> (u16, u16) {
        if self.is_headless {
            return self.last_size;
        }
        crossterm::terminal::size().unwrap_or((80, 24))
    }

    /// Maximum valid scroll offset for the diff/confirm modal at the current terminal height.
    pub fn plan_modal_max_scroll(&self, item_count: usize) -> usize {
        self.plan_modal_max_scroll_with_warning(item_count, false)
    }

    /// Maximum valid scroll offset for the diff/confirm modal, accounting for the permanent-deletion banner.
    pub fn plan_modal_max_scroll_with_warning(
        &self,
        item_count: usize,
        has_trash_warning: bool,
    ) -> usize {
        let (_, height) = self.size();
        let box_h = (height.saturating_sub(6)).min(24) as usize;
        let warning_rows = plan_modal_warning_rows(box_h, has_trash_warning);
        let list_h = box_h.saturating_sub(4 + warning_rows).max(1);
        item_count.saturating_sub(list_h)
    }

    /// Maximum valid scroll offset for the help modal at the current terminal height.
    pub fn help_modal_max_scroll(&self) -> usize {
        let (_, height) = self.size();
        let box_h = 24usize.min(height as usize);
        let inner_h = box_h.saturating_sub(2).max(1);
        HELP_LINES.len().saturating_sub(inner_h)
    }

    /// Maximum valid scroll offset for the properties (`gi`) modal at the current terminal size.
    pub fn info_modal_max_scroll(&self, props: &FileProperties) -> usize {
        let (width, height) = self.size();
        let Some(layout) = info_modal_layout(props, width, height) else {
            return 0;
        };
        layout.lines.len().saturating_sub(layout.inner_h)
    }

    /// Number of visible result rows inside standard 22-row list modals (`FindModal`, `BookmarkModal`).
    fn modal_list_height(&self) -> usize {
        let (_, height) = self.size();
        let box_h = 22usize.min(height.saturating_sub(2) as usize);
        box_h.saturating_sub(6).max(1)
    }

    /// Number of visible result rows inside the Finder modal at the current terminal height.
    pub fn find_modal_list_height(&self) -> usize {
        self.modal_list_height()
    }

    /// Number of visible rows inside the Bookmark Menu at the current terminal height.
    pub fn bookmark_modal_list_height(&self) -> usize {
        self.modal_list_height()
    }

    /// Render multi-column view and active overlay in a single atomic synchronized update.
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        groups: &mut [RenderGroup<'_>],
        active_group: usize,
        mode: &Mode,
        pending_plan: Option<&FsPlan>,
        find_session: Option<&FindSession>,
        bookmarks: &Bookmarks,
        trash_files_dir: &std::path::Path,
        active_filter: Option<(&str, &[FilteredRow])>,
        status_msg: Option<&str>,
        total_dirty: usize,
    ) -> Result<()> {
        self.stdout.clear();
        queue!(
            self.stdout,
            BeginSynchronizedUpdate,
            Hide,
            SetAttribute(Attribute::Reset),
            ResetColor
        )?;

        self.render_frame(
            groups,
            active_group,
            mode,
            pending_plan,
            find_session,
            bookmarks,
            trash_files_dir,
            active_filter,
            status_msg,
            total_dirty,
        )?;

        queue!(self.stdout, EndSynchronizedUpdate)?;
        if !self.is_headless {
            self.tty.write_all(&self.stdout)?;
            self.tty.flush()?;
        }
        Ok(())
    }

    /// Populate `self.stdout` with all panes, bars, modals, and final cursor placement.
    #[allow(clippy::too_many_arguments)]
    fn render_frame(
        &mut self,
        groups: &mut [RenderGroup<'_>],
        active_group: usize,
        mode: &Mode,
        pending_plan: Option<&FsPlan>,
        find_session: Option<&FindSession>,
        bookmarks: &Bookmarks,
        trash_files_dir: &std::path::Path,
        active_filter: Option<(&str, &[FilteredRow])>,
        status_msg: Option<&str>,
        total_dirty: usize,
    ) -> Result<()> {
        let (width, height) = self.size();
        if (width, height) != self.last_size {
            self.last_size = (width, height);
            queue!(self.stdout, Clear(ClearType::All))?;
        }
        if width < 30
            || height < 6
            || groups.is_empty()
            || groups.get(active_group).is_none_or(|g| g.columns.is_empty())
        {
            return Ok(());
        }

        let header_row = 0;
        let content_start_row = 1;
        let content_height = height.saturating_sub(3) as usize;
        let status_row = height.saturating_sub(2);
        let cmd_row = height.saturating_sub(1);

        let total_groups = groups.len();
        let active_col_in_group = groups[active_group]
            .active_col
            .min(groups[active_group].columns.len() - 1);
        let active_group_total_cols = groups[active_group].columns.len();
        let active_dir = groups[active_group].columns[active_col_in_group]
            .current_dir
            .clone();
        let modal_rect = active_modal_rect(mode, pending_plan, width, height);

        // 1. Draw Global Top Header
        self.draw_global_header(
            &active_dir,
            active_group,
            total_groups,
            active_col_in_group,
            active_group_total_cols,
            total_dirty,
            width,
            header_row,
        )?;

        // 2. Draw Multi-Group / Multi-Column Panes (skipping cells occluded by active modals)
        let (
            active_col_x,
            active_prefix_cols,
            active_h_scroll,
            active_max_text_cols,
            active_cursor_vis_row,
        ) = self.draw_columns(
            groups,
            mode,
            active_filter,
            modal_rect,
            width,
            content_start_row,
            content_height,
        )?;

        let active_buf = &groups[active_group].columns[active_col_in_group];

        // 3. Draw Status Bar
        self.draw_status_bar(
            active_buf,
            active_group,
            total_groups,
            active_col_in_group,
            active_group_total_cols,
            mode,
            active_filter,
            active_cursor_vis_row,
            width,
            status_row,
        )?;

        // 4. Draw Command Line / Message Bar
        self.draw_command_line(
            active_buf,
            mode,
            active_filter,
            status_msg,
            width,
            cmd_row,
        )?;

        // 5. Draw Overlays / Modals (if active)
        let mut find_cursor_pos: Option<(u16, u16)> = None;
        match mode {
            Mode::ConfirmModal { scroll } => {
                if let Some(plan) = pending_plan {
                    let has_trash_warning = plan.has_trash_deletions(trash_files_dir);
                    let title = if has_trash_warning {
                        " WARNING: Permanent Deletion from Trash (:w) "
                    } else {
                        " Confirm Filesystem Changes Across Directories (:w) "
                    };
                    self.draw_plan_modal(
                        plan,
                        *scroll,
                        title,
                        " [y / Enter] Apply all changes     [n / Esc] Cancel ",
                        trash_files_dir,
                        width,
                        height,
                    )?;
                }
            }
            Mode::ConfirmCloseGroupModal {
                groups,
                target_dir,
                selected,
                active_idx,
                ..
            } => {
                self.draw_confirm_close_group_modal(
                    groups,
                    target_dir,
                    *selected,
                    *active_idx,
                    width,
                    height,
                )?;
            }
            Mode::ConfirmOpenModal {
                path,
                reason,
                editor,
                opener,
                selected,
            } => {
                self.draw_confirm_open_modal(
                    path,
                    reason,
                    editor,
                    opener,
                    *selected,
                    width,
                    height,
                )?;
            }
            Mode::DiffModal { scroll } => {
                if let Some(plan) = pending_plan {
                    let plural = if plan.len() == 1 { "" } else { "s" };
                    let has_trash_warning = plan.has_trash_deletions(trash_files_dir);
                    let title = if has_trash_warning {
                        format!(
                            " Pending Diff (:d) — {} action{} [PERMANENT TRASH DELETE] ",
                            plan.len(),
                            plural
                        )
                    } else {
                        format!(
                            " Pending Diff & Changes (:d) — {} action{} ",
                            plan.len(),
                            plural
                        )
                    };
                    self.draw_plan_modal(
                        plan,
                        *scroll,
                        &title,
                        " [j/k] Scroll   [w] Apply (:w)   [q / Esc / Enter] Close ",
                        trash_files_dir,
                        width,
                        height,
                    )?;
                }
            }
            Mode::ArchiveChoiceModal { selected, .. } => {
                if let Some(plan) = pending_plan
                    && let Some(mismatch) = plan.next_archive_mismatch()
                {
                    self.draw_archive_choice_modal(mismatch, *selected, width, height)?;
                }
            }
            Mode::FindModal {
                query,
                filter,
                include_ignored,
                selected,
                scroll,
            } => {
                find_cursor_pos = self.draw_find_modal(
                    query,
                    *filter,
                    *include_ignored,
                    *selected,
                    *scroll,
                    find_session,
                    width,
                    height,
                )?;
            }
            Mode::HelpModal { scroll } => {
                self.draw_help_modal(*scroll, width, height)?;
            }
            Mode::InfoModal { props, scroll } => {
                self.draw_info_modal(props, *scroll, width, height)?;
            }
            Mode::BookmarkModal {
                tab,
                selected,
                scroll,
                pending_prefix,
            } => {
                self.draw_bookmark_modal(
                    bookmarks,
                    *tab,
                    *selected,
                    *scroll,
                    *pending_prefix,
                    width,
                    height,
                )?;
            }
            _ => {}
        }

        // Hardware cursor positioning for Insert / MultiInsert / Command / Search / Flash / OpenWith / FindModal modes
        match mode {
            Mode::Insert | Mode::MultiInsert { .. } => {
                let active = &groups[active_group].columns[active_col_in_group];
                let visible_chars = active
                    .lines
                    .get(active.cursor_row)
                    .map(|l| {
                        let chars: Vec<char> = l.text.chars().collect();
                        chars[active_h_scroll.min(chars.len())..active.cursor_col.min(chars.len())]
                            .iter()
                            .map(|&c| char_display_width(sanitize_display_char(c)))
                            .sum::<usize>()
                    })
                    .unwrap_or(0);
                let max_col_x = if active_max_text_cols == 0 {
                    active_col_x as usize + active_prefix_cols.saturating_sub(1)
                } else {
                    active_col_x as usize + active_prefix_cols + active_max_text_cols - 1
                };
                let cursor_x = (active_col_x as usize + active_prefix_cols + visible_chars)
                    .min(max_col_x)
                    .min(width.saturating_sub(1) as usize) as u16;
                let cursor_y = content_start_row
                    + 1
                    + (active_cursor_vis_row.saturating_sub(active.scroll_offset)) as u16;
                queue!(self.stdout, Show, MoveTo(cursor_x, cursor_y))?;
            }
            Mode::Command { input } => {
                let clean = sanitize_display_str(input);
                let cursor_x =
                    (1 + str_display_width(&clean)).min(width.saturating_sub(1) as usize) as u16;
                queue!(self.stdout, Show, MoveTo(cursor_x, cmd_row))?;
            }
            Mode::Search { input } => {
                let clean = sanitize_display_str(input);
                let cursor_x =
                    (1 + str_display_width(&clean)).min(width.saturating_sub(1) as usize) as u16;
                queue!(self.stdout, Show, MoveTo(cursor_x, cmd_row))?;
            }
            Mode::Flash { input, .. } => {
                let prompt_len = "Flash: ".len();
                let clean = sanitize_display_str(input);
                let cursor_x = (prompt_len + str_display_width(&clean))
                    .min(width.saturating_sub(1) as usize) as u16;
                queue!(self.stdout, Show, MoveTo(cursor_x, cmd_row))?;
            }
            Mode::OpenWith { input } => {
                let prompt_len = "Open with: ".len();
                let clean = sanitize_display_str(input);
                let cursor_x = (prompt_len + str_display_width(&clean))
                    .min(width.saturating_sub(1) as usize) as u16;
                queue!(self.stdout, Show, MoveTo(cursor_x, cmd_row))?;
            }
            Mode::FindModal { .. } => {
                if let Some((cx, cy)) = find_cursor_pos {
                    queue!(self.stdout, Show, MoveTo(cx, cy))?;
                }
            }
            _ => {}
        }

        Ok(())
    }

    /// Draw global header.
    #[allow(clippy::too_many_arguments)]
    fn draw_global_header(
        &mut self,
        active_dir: &std::path::Path,
        active_group: usize,
        total_groups: usize,
        active_col: usize,
        total_cols: usize,
        total_dirty: usize,
        width: u16,
        row: u16,
    ) -> Result<()> {
        queue!(
            self.stdout,
            MoveTo(0, row),
            SetBackgroundColor(Color::DarkBlue),
            SetForegroundColor(Color::White)
        )?;

        let dirty_str = if total_dirty > 0 {
            format!(" [{} modified]", total_dirty)
        } else {
            String::new()
        };

        let active_dir_raw = active_dir.display().to_string();
        let clean_dir = sanitize_display_str(&active_dir_raw);
        let title = format!(" 📁 {}{}", clean_dir, dirty_str);
        let pane_info = if total_groups > 1 {
            format!(
                "Group {}/{} · Column {}/{} ",
                active_group + 1,
                total_groups,
                active_col + 1,
                total_cols
            )
        } else {
            format!("Column {}/{} ", active_col + 1, total_cols)
        };

        let w = width as usize;
        let pane_cols = str_display_width(&pane_info);
        let max_title_cols = w.saturating_sub(pane_cols + 1);
        let truncated_title = safe_truncate(&title, max_title_cols);
        let title_cols = str_display_width(truncated_title);
        let space = w.saturating_sub(title_cols + pane_cols);
        let full = format!("{}{}{}", truncated_title, " ".repeat(space), pane_info);

        queue!(self.stdout, Print(safe_pad_truncate(&full, w)), ResetColor)?;
        Ok(())
    }

    /// Render directory panes side-by-side across all open `:e` workspace groups (up to 4 panes total).
    /// Returns `(active_screen_x, active_prefix_cols, active_h_scroll, active_max_text_cols, active_cursor_vis_row)`.
    #[allow(clippy::too_many_arguments)]
    fn draw_columns(
        &mut self,
        groups: &mut [RenderGroup<'_>],
        mode: &Mode,
        active_filter: Option<(&str, &[FilteredRow])>,
        modal_rect: Option<ModalRect>,
        width: u16,
        start_row: u16,
        content_height: usize,
    ) -> Result<(u16, usize, usize, usize, usize)> {
        let total_groups = groups.len();
        let mut flat_panes: Vec<(usize, usize, bool)> = Vec::new();
        for (g_idx, group) in groups.iter().enumerate() {
            let len = group.columns.len();
            if len == 0 {
                continue;
            }
            let max_visible = group.budget.max(1).min(len);
            let max_start = len.saturating_sub(max_visible);
            let visible_start = group.view_offset.min(max_start);
            let visible_end = (visible_start + max_visible).min(len);
            for (offset_idx, col_idx) in (visible_start..visible_end).enumerate() {
                flat_panes.push((g_idx, col_idx, offset_idx == 0));
            }
        }

        let num_visible = flat_panes.len();
        if num_visible == 0 {
            return Ok((0, 7, 0, 0, 0));
        }

        let total_sep_width = (num_visible as u16).saturating_sub(1);
        let base_col_width = (width.saturating_sub(total_sep_width)) / (num_visible as u16);

        let mut active_screen_x = 0;
        let mut active_prefix_cols = 7;
        let mut active_h_scroll = 0;
        let mut active_max_text_cols = 0;
        let mut active_cursor_vis_row = 0;

        for (v_idx, &(g_idx, col_idx, first_in_group)) in flat_panes.iter().enumerate() {
            let col_x = v_idx as u16 * (base_col_width + 1);
            let col_width = if v_idx + 1 == num_visible {
                width.saturating_sub(col_x)
            } else {
                base_col_width
            };

            let is_active_group = groups[g_idx].is_active_group;
            let group_active_col = groups[g_idx].active_col;
            let is_active = is_active_group && col_idx == group_active_col;

            if is_active {
                active_screen_x = col_x;
            }

            let buf = &mut groups[g_idx].columns[col_idx];
            let filtered_slice = if is_active {
                active_filter.map(|(_, rows)| rows)
            } else {
                None
            };
            let cursor_vis_row = if let Some(rows) = filtered_slice {
                rows.iter()
                    .position(|r| r.line_idx == buf.cursor_row)
                    .unwrap_or(0)
            } else {
                buf.cursor_row
            };
            if is_active {
                active_cursor_vis_row = cursor_vis_row;
            }

            // Adjust vertical scroll offset for this buffer
            let list_height = content_height.saturating_sub(1); // 1 row for pane header
            if cursor_vis_row < buf.scroll_offset {
                buf.scroll_offset = cursor_vis_row;
            } else if list_height > 0 && cursor_vis_row >= buf.scroll_offset + list_height {
                buf.scroll_offset = cursor_vis_row + 1 - list_height;
            }

            // 1. Draw Column Title Row
            let folder_name = buf
                .current_dir
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "/".to_string());

            let group_tag = if total_groups > 1 && first_in_group {
                format!(" [G{}]", g_idx + 1)
            } else {
                String::new()
            };
            let filter_badge = if is_active && let Some((pat, rows)) = active_filter {
                let matched = rows
                    .iter()
                    .filter(|r| !buf.lines[r.line_idx].is_current_dir)
                    .count();
                format!(" [/{} {}/{}]", pat, matched, buf.lines.iter().filter(|l| !l.is_current_dir).count())
            } else {
                String::new()
            };
            let dirty_mark = if buf.is_dirty() { " [+]" } else { "" };
            let title = format!("{} 📂 {}{}{}", group_tag, folder_name, filter_badge, dirty_mark);
            let title_style = LineStyle {
                fg: Some(Color::White),
                bg: Some(if is_active {
                    Color::DarkCyan
                } else {
                    Color::DarkGrey
                }),
                bold: false,
                underline: false,
            };
            let padded_title = safe_pad_truncate(&title, col_width as usize);
            let mut title_writer = ClippedRowWriter::new(
                &mut self.stdout,
                col_x as usize,
                start_row,
                row_clip_for_span(modal_rect, col_x as usize, col_width as usize, start_row),
            );
            title_writer.write_str(&padded_title, title_style)?;
            title_writer.finish()?;

            let visual_start_vis = if let (Some(rows), Mode::Visual { start_row, .. }) =
                (filtered_slice, mode)
            {
                rows.iter().position(|r| r.line_idx == *start_row)
            } else if let Mode::Visual { start_row, .. } = mode {
                Some(*start_row)
            } else {
                None
            };

            let visible_len = filtered_slice.map_or(buf.lines.len(), |r| r.len());

            // 2. Draw Column Buffer Lines
            for row_idx in 0..list_height {
                let vis_idx = buf.scroll_offset + row_idx;
                let screen_y = start_row + 1 + row_idx as u16;
                let row_clip =
                    row_clip_for_span(modal_rect, col_x as usize, col_width as usize, screen_y);

                if vis_idx >= visible_len {
                    let empty_style = LineStyle {
                        fg: Some(Color::DarkGrey),
                        bg: None,
                        bold: false,
                        underline: false,
                    };
                    let mut row_writer =
                        ClippedRowWriter::new(&mut self.stdout, col_x as usize, screen_y, row_clip);
                    row_writer.write_str("~", empty_style)?;
                    row_writer.write_spaces((col_width as usize).saturating_sub(1), empty_style)?;
                    row_writer.finish()?;
                    continue;
                }

                let (line_idx, filter_hits): (usize, &[usize]) = if let Some(rows) = filtered_slice {
                    (rows[vis_idx].line_idx, rows[vis_idx].matched_indices.as_slice())
                } else {
                    (vis_idx, &[])
                };

                let line = &buf.lines[line_idx];
                let chars: Vec<char> = line.text.chars().collect();
                let is_cursor_row = line_idx == buf.cursor_row;

                let (visual_sel, visual_line_wise) = compute_visual_selection_at(
                    mode,
                    buf,
                    line_idx,
                    vis_idx,
                    visual_start_vis,
                    cursor_vis_row,
                    chars.len(),
                    is_active,
                    line.is_current_dir,
                );

                let multi_cursor_col = if is_active {
                    match mode {
                        Mode::MultiInsert { cursors, .. } => {
                            cursors.iter().find_map(|&(r, c)| (r == line_idx).then_some(c))
                        }
                        Mode::Multicursor { cursors, .. } => cursors
                            .iter()
                            .find_map(|&(r, c, _)| (r == line_idx).then_some(c)),
                        _ => None,
                    }
                } else {
                    None
                };

                let apply_cursorline = is_active
                    && self.cursorline
                    && visual_sel.is_none()
                    && (is_cursor_row || multi_cursor_col.is_some());

                let line_num_str = format!("{:>3} ", vis_idx + 1);
                let icon = if line.is_dir() {
                    "📁 "
                } else if line.is_symlink() {
                    "🔗 "
                } else if line.is_archive() {
                    "📦 "
                } else {
                    "📄 "
                };
                let (shown_num, shown_icon, prefix_cols) =
                    fit_column_prefix(&line_num_str, icon, col_width as usize);

                let item_color = if line.is_dir() {
                    self.theme.dir_color
                } else if line.is_symlink() {
                    self.theme.symlink_color
                } else if line.text.starts_with('.') {
                    self.theme.hidden_color
                } else if line.is_archive() {
                    self.theme.archive_color
                } else {
                    self.theme.file_color
                };

                let max_text_cols = (col_width as usize).saturating_sub(prefix_cols);
                let is_insert_mode = matches!(mode, Mode::Insert | Mode::MultiInsert { .. });
                let h_scroll = if is_active && is_cursor_row {
                    let offset =
                        compute_h_scroll(&chars, buf.cursor_col, max_text_cols, is_insert_mode);
                    active_prefix_cols = prefix_cols;
                    active_h_scroll = offset;
                    active_max_text_cols = max_text_cols;
                    offset
                } else {
                    0
                };
                let flash_on_line: Vec<&FlashMatch> = if is_active_group {
                    match mode {
                        Mode::Flash { matches, .. } => matches
                            .iter()
                            .filter(|m| m.col_idx == col_idx && m.row_idx == line_idx)
                            .collect(),
                        _ => Vec::new(),
                    }
                } else {
                    Vec::new()
                };

                let num_style = if apply_cursorline {
                    LineStyle {
                        fg: Some(Color::Yellow),
                        bg: Some(self.theme.cursor_line_bg),
                        bold: true,
                        underline: false,
                    }
                } else {
                    LineStyle {
                        fg: Some(self.theme.line_number_color),
                        bg: None,
                        bold: false,
                        underline: false,
                    }
                };
                let icon_style = LineStyle {
                    fg: Some(item_color),
                    bg: apply_cursorline.then_some(self.theme.cursor_line_bg),
                    bold: apply_cursorline,
                    underline: false,
                };

                let mut row_writer =
                    ClippedRowWriter::new(&mut self.stdout, col_x as usize, screen_y, row_clip);
                row_writer.write_str(shown_num, num_style)?;
                if !shown_icon.is_empty() {
                    row_writer.write_str(shown_icon, icon_style)?;
                }

                Self::draw_line_text_to(
                    &mut row_writer,
                    &chars,
                    buf.cursor_col,
                    h_scroll,
                    is_active,
                    is_cursor_row,
                    apply_cursorline,
                    self.cursorline,
                    self.theme.cursor_line_bg,
                    visual_sel,
                    visual_line_wise,
                    multi_cursor_col,
                    &flash_on_line,
                    filter_hits,
                    mode,
                    item_color,
                    max_text_cols,
                )?;
                row_writer.finish()?;
            }

            // Draw vertical separator on the right (skipping cells occluded by an active modal)
            if v_idx + 1 < num_visible {
                let next_group = flat_panes[v_idx + 1].0;
                let (sep_ch, sep_fg) = if next_group != g_idx {
                    ("║", self.theme.border_color)
                } else {
                    ("│", Color::DarkGrey)
                };
                let sep_x = col_x + col_width;
                for row_y in start_row..start_row + content_height as u16 {
                    if modal_rect.is_some_and(|r| r.contains(sep_x as usize, row_y as usize)) {
                        continue;
                    }
                    queue!(
                        self.stdout,
                        MoveTo(sep_x, row_y),
                        SetForegroundColor(sep_fg),
                        Print(sep_ch),
                        ResetColor
                    )?;
                }
            }
        }

        Ok((
            active_screen_x,
            active_prefix_cols,
            active_h_scroll,
            active_max_text_cols,
            active_cursor_vis_row,
        ))
    }

    /// Unified styled character renderer emitting batched ANSI runs via `writer`.
    #[allow(clippy::too_many_arguments)]
    fn draw_line_text_to(
        writer: &mut ClippedRowWriter<'_>,
        chars: &[char],
        cursor_col: usize,
        h_scroll: usize,
        is_active: bool,
        is_cursor_row: bool,
        apply_cursorline: bool,
        cursorline_enabled: bool,
        cursor_line_bg: Color,
        visual_sel: Option<std::ops::Range<usize>>,
        visual_line_wise: bool,
        multi_cursor_col: Option<usize>,
        flash_matches: &[&FlashMatch],
        filter_hits: &[usize],
        mode: &Mode,
        item_color: Color,
        max_text_cols: usize,
    ) -> Result<()> {
        let base_bg = if apply_cursorline {
            Some(cursor_line_bg)
        } else if !is_active && is_cursor_row && cursorline_enabled {
            Some(Color::AnsiValue(236))
        } else {
            None
        };
        let show_block_cursor = is_active
            && is_cursor_row
            && matches!(
                mode,
                Mode::Normal | Mode::Visual { .. } | Mode::Multicursor { .. }
            );

        let mut printed_cols = 0usize;

        if chars.is_empty() {
            if (show_block_cursor || multi_cursor_col == Some(0)) && max_text_cols > 0 {
                let bg = if show_block_cursor {
                    Color::Yellow
                } else {
                    Color::Green
                };
                writer.write_char_with_width(
                    ' ',
                    1,
                    LineStyle {
                        fg: Some(Color::Black),
                        bg: Some(bg),
                        bold: true,
                        underline: false,
                    },
                )?;
                printed_cols = 1;
            }
        } else {
            for (c_idx, &raw_ch) in chars.iter().enumerate().skip(h_scroll) {
                let ch = sanitize_display_char(raw_ch);
                let label_here = flash_matches.iter().find_map(|m| {
                    let lbl = m.label?;
                    let badge_pos = if m.char_col + m.match_len < chars.len() {
                        m.char_col + m.match_len
                    } else {
                        chars.len().saturating_sub(1)
                    };
                    (c_idx == badge_pos).then_some(lbl)
                });
                let orig_w = char_display_width(ch);
                let ch_w = if label_here.is_some() { 1 } else { orig_w };
                if printed_cols + ch_w > max_text_cols {
                    break;
                }
                let in_filter_match = filter_hits.binary_search(&c_idx).is_ok();
                let in_flash_match = flash_matches
                    .iter()
                    .any(|m| c_idx >= m.char_col && c_idx < m.char_col + m.match_len);
                let in_visual = visual_sel.as_ref().is_some_and(|r| r.contains(&c_idx));
                let is_cursor_char = show_block_cursor && c_idx == cursor_col;
                let is_secondary_cursor = !is_cursor_row && multi_cursor_col == Some(c_idx);

                let (rendered_ch, style) = if let Some(lbl) = label_here {
                    (
                        lbl,
                        LineStyle {
                            fg: Some(Color::White),
                            bg: Some(Color::Magenta),
                            bold: true,
                            underline: false,
                        },
                    )
                } else if is_cursor_char || is_secondary_cursor {
                    (
                        ch,
                        LineStyle {
                            fg: Some(Color::Black),
                            bg: Some(if is_cursor_char {
                                Color::Yellow
                            } else {
                                Color::Green
                            }),
                            bold: true,
                            underline: false,
                        },
                    )
                } else if in_flash_match {
                    (
                        ch,
                        LineStyle {
                            fg: Some(Color::Cyan),
                            bg: base_bg,
                            bold: true,
                            underline: true,
                        },
                    )
                } else if in_visual {
                    (
                        ch,
                        LineStyle {
                            fg: Some(Color::White),
                            bg: Some(Color::DarkMagenta),
                            bold: false,
                            underline: false,
                        },
                    )
                } else if in_filter_match {
                    (
                        ch,
                        LineStyle {
                            fg: Some(if apply_cursorline {
                                Color::Yellow
                            } else {
                                Color::Cyan
                            }),
                            bg: base_bg,
                            bold: true,
                            underline: false,
                        },
                    )
                } else {
                    (
                        ch,
                        LineStyle {
                            fg: Some(item_color),
                            bg: base_bg,
                            bold: apply_cursorline,
                            underline: false,
                        },
                    )
                };

                writer.write_char_with_width(rendered_ch, ch_w, style)?;
                printed_cols += ch_w;
                if label_here.is_some() && orig_w > 1 && printed_cols < max_text_cols {
                    let pad_w = (orig_w - 1).min(max_text_cols - printed_cols);
                    writer.write_spaces(
                        pad_w,
                        LineStyle {
                            fg: None,
                            bg: base_bg,
                            bold: false,
                            underline: false,
                        },
                    )?;
                    printed_cols += pad_w;
                }
            }

            if !is_cursor_row
                && let Some(mc) = multi_cursor_col
                && mc >= chars.len()
                && printed_cols < max_text_cols
            {
                writer.write_char_with_width(
                    ' ',
                    1,
                    LineStyle {
                        fg: Some(Color::Black),
                        bg: Some(Color::Green),
                        bold: true,
                        underline: false,
                    },
                )?;
                printed_cols += 1;
            }
        }

        let pad = max_text_cols.saturating_sub(printed_cols);
        if pad > 0 {
            let pad_bg = if visual_line_wise {
                Some(Color::DarkMagenta)
            } else if apply_cursorline {
                Some(cursor_line_bg)
            } else {
                None
            };
            writer.write_spaces(
                pad,
                LineStyle {
                    fg: None,
                    bg: pad_bg,
                    bold: false,
                    underline: false,
                },
            )?;
        }
        Ok(())
    }

    /// Draw status bar.
    #[allow(clippy::too_many_arguments)]
    fn draw_status_bar(
        &mut self,
        active_buffer: &DirectoryBuffer,
        active_group: usize,
        total_groups: usize,
        active_col: usize,
        total_cols: usize,
        mode: &Mode,
        active_filter: Option<(&str, &[FilteredRow])>,
        active_cursor_vis_row: usize,
        width: u16,
        row: u16,
    ) -> Result<()> {
        let (mode_bg, mode_fg) = match mode {
            Mode::Normal => (Color::Cyan, Color::Black),
            Mode::Insert | Mode::MultiInsert { .. } => (Color::Green, Color::Black),
            Mode::Visual { .. } | Mode::Multicursor { .. } => (Color::Yellow, Color::Black),
            Mode::Command { .. } => (Color::Magenta, Color::Black),
            Mode::Search { .. } => (Color::Blue, Color::White),
            Mode::Flash { .. } => (Color::Magenta, Color::White),
            Mode::OpenWith { .. } => (Color::Yellow, Color::Black),
            Mode::ConfirmModal { .. }
            | Mode::ConfirmCloseGroupModal { .. }
            | Mode::ConfirmOpenModal { .. } => {
                (Color::Red, Color::White)
            }
            Mode::DiffModal { .. } => (Color::Blue, Color::White),
            Mode::ArchiveChoiceModal { .. } => (Color::Yellow, Color::Black),
            Mode::FindModal { .. } => (Color::Blue, Color::White),
            Mode::HelpModal { .. } => (Color::DarkGrey, Color::White),
            Mode::InfoModal { .. } | Mode::BookmarkModal { .. } => (Color::Blue, Color::White),
        };

        queue!(
            self.stdout,
            MoveTo(0, row),
            SetBackgroundColor(Color::DarkGrey),
            SetForegroundColor(Color::White)
        )?;

        let w = width as usize;
        let mode_tag = safe_truncate(&format!(" {} ", mode.name()), w).to_string();
        queue!(
            self.stdout,
            SetBackgroundColor(mode_bg),
            SetForegroundColor(mode_fg),
            Print(&mode_tag),
            SetBackgroundColor(Color::DarkGrey),
            SetForegroundColor(Color::White)
        )?;

        let total_items = active_buffer
            .lines
            .iter()
            .filter(|l| !l.is_current_dir)
            .count();
        let item_info = if let Some((_, rows)) = active_filter {
            let matched = rows
                .iter()
                .filter(|r| !active_buffer.lines[r.line_idx].is_current_dir)
                .count();
            format!(" {}/{} items ", matched, total_items)
        } else {
            format!(" {} items ", total_items)
        };
        let col_info = if total_groups > 1 {
            format!(
                " Group {}/{} · Column {}/{} ",
                active_group + 1,
                total_groups,
                active_col + 1,
                total_cols
            )
        } else {
            format!(" Column {}/{} ", active_col + 1, total_cols)
        };
        let pos_info = format!(
            " Ln {}, Col {} ",
            active_cursor_vis_row + 1,
            active_buffer.cursor_col + 1
        );

        let used_prefix = str_display_width(&mode_tag);
        let remaining = w.saturating_sub(used_prefix);
        let right_full = format!("{}{}{}", item_info, col_info, pos_info);
        if str_display_width(&right_full) <= remaining {
            let spacer_len = remaining - str_display_width(&right_full);
            queue!(
                self.stdout,
                Print(item_info),
                Print(col_info),
                Print(" ".repeat(spacer_len)),
                Print(pos_info),
                ResetColor
            )?;
        } else {
            queue!(
                self.stdout,
                Print(safe_pad_truncate(&right_full, remaining)),
                ResetColor
            )?;
        }

        Ok(())
    }

    /// Draw bottom command line bar.
    fn draw_command_line(
        &mut self,
        active_buffer: &DirectoryBuffer,
        mode: &Mode,
        active_filter: Option<(&str, &[FilteredRow])>,
        status_msg: Option<&str>,
        width: u16,
        row: u16,
    ) -> Result<()> {
        queue!(self.stdout, MoveTo(0, row))?;

        let w = width as usize;
        let mut printed_len = 0;
        match mode {
            Mode::Command { input } => {
                let clean_input = sanitize_display_str(input);
                let shown = safe_truncate(&clean_input, w.saturating_sub(1));
                queue!(
                    self.stdout,
                    SetForegroundColor(Color::Yellow),
                    Print(":"),
                    SetForegroundColor(Color::White),
                    Print(shown),
                    ResetColor
                )?;
                printed_len = 1 + str_display_width(shown);
            }
            Mode::Search { input } => {
                let clean_input = sanitize_display_str(input);
                let shown = safe_truncate(&clean_input, w.saturating_sub(1));
                let input_w = str_display_width(shown);
                let raw_info = if let Some((_, rows)) = active_filter {
                    let matched = rows
                        .iter()
                        .filter(|r| !active_buffer.lines[r.line_idx].is_current_dir)
                        .count();
                    let noun = if matched == 1 { "match" } else { "matches" };
                    format!("  ({} {})", matched, noun)
                } else {
                    String::new()
                };
                let shown_info = safe_truncate(&raw_info, w.saturating_sub(1 + input_w));
                queue!(
                    self.stdout,
                    SetForegroundColor(Color::Yellow),
                    Print("/"),
                    SetForegroundColor(Color::White),
                    Print(shown),
                    SetForegroundColor(Color::DarkGrey),
                    Print(shown_info),
                    ResetColor
                )?;
                printed_len = 1 + input_w + str_display_width(shown_info);
            }
            Mode::Flash { input, matches } => {
                let prompt = "Flash: ";
                let prompt_w = prompt.len();
                let clean_input = sanitize_display_str(input);
                let shown_input = safe_truncate(&clean_input, w.saturating_sub(prompt_w));
                let input_w = str_display_width(shown_input);
                let raw_info = if input.is_empty() {
                    String::new()
                } else {
                    let noun = if matches.len() == 1 {
                        "match"
                    } else {
                        "matches"
                    };
                    format!("  ({} {})", matches.len(), noun)
                };
                let shown_info = safe_truncate(&raw_info, w.saturating_sub(prompt_w + input_w));
                queue!(
                    self.stdout,
                    SetForegroundColor(Color::Magenta),
                    SetAttribute(Attribute::Bold),
                    Print(prompt),
                    SetAttribute(Attribute::Reset),
                    SetForegroundColor(Color::White),
                    Print(shown_input),
                    SetForegroundColor(Color::DarkGrey),
                    Print(shown_info),
                    ResetColor
                )?;
                printed_len = prompt_w + input_w + str_display_width(shown_info);
            }
            Mode::OpenWith { input } => {
                let prompt = "Open with: ";
                let clean_input = sanitize_display_str(input);
                let shown = safe_truncate(&clean_input, w.saturating_sub(prompt.len()));
                queue!(
                    self.stdout,
                    SetForegroundColor(Color::Yellow),
                    Print(prompt),
                    SetForegroundColor(Color::White),
                    Print(shown),
                    ResetColor
                )?;
                printed_len = prompt.len() + str_display_width(shown);
            }
            _ => {
                if let Some(msg) = status_msg {
                    let clean_msg = sanitize_display_str(msg);
                    let is_error = clean_msg.starts_with("Error:")
                        || clean_msg.starts_with("Failed")
                        || clean_msg.starts_with("Opener error");
                    let color = if is_error { Color::Red } else { Color::Yellow };
                    if is_error {
                        queue!(self.stdout, SetAttribute(Attribute::Bold))?;
                    }
                    let shown = safe_truncate(&clean_msg, w);
                    queue!(
                        self.stdout,
                        SetForegroundColor(color),
                        Print(shown),
                        SetAttribute(Attribute::Reset),
                        ResetColor
                    )?;
                    printed_len = str_display_width(shown);
                } else if let Some((pat, rows)) = active_filter {
                    let matched = rows
                        .iter()
                        .filter(|r| !active_buffer.lines[r.line_idx].is_current_dir)
                        .count();
                    let noun = if matched == 1 { "match" } else { "matches" };
                    let hint = sanitize_display_str(&format!(
                        "Filter: /{}  ({} {}, Esc to clear)",
                        pat, matched, noun
                    ))
                    .into_owned();
                    let shown = safe_truncate(&hint, w);
                    queue!(
                        self.stdout,
                        SetForegroundColor(Color::Cyan),
                        Print(shown),
                        ResetColor
                    )?;
                    printed_len = str_display_width(shown);
                }
            }
        }

        let pad = w.saturating_sub(printed_len);
        if pad > 0 {
            queue!(self.stdout, Print(" ".repeat(pad)))?;
        }

        Ok(())
    }

    /// Draw scrollable FsPlan modal for `:w` confirmation or `:d` pending-diff inspection.
    #[allow(clippy::too_many_arguments)]
    fn draw_plan_modal(
        &mut self,
        plan: &FsPlan,
        scroll: usize,
        title_raw: &str,
        footer_raw: &str,
        trash_files_dir: &std::path::Path,
        width: u16,
        height: u16,
    ) -> Result<()> {
        let Some(rect) = plan_modal_rect(width, height) else {
            return Ok(());
        };
        let box_w = rect.x1 - rect.x0;
        let box_h = rect.y1 - rect.y0;
        let start_x = rect.x0;
        let start_y = rect.y0;
        let has_trash_warning = plan.has_trash_deletions(trash_files_dir);
        let warning_rows = plan_modal_warning_rows(box_h, has_trash_warning);

        let title = safe_truncate(title_raw, box_w - 2);

        // Top Border
        let border_color = if has_trash_warning {
            Color::Red
        } else {
            self.theme.border_color
        };

        queue!(
            self.stdout,
            MoveTo(start_x as u16, start_y as u16),
            SetBackgroundColor(Color::Black),
            SetForegroundColor(border_color),
            Print("┌"),
            Print(format!("{:─^width$}", title, width = box_w - 2)),
            Print("┐")
        )?;

        if warning_rows >= 1 {
            let warn = safe_pad_truncate(
                " ! WARNING: Deleting from Trash is PERMANENT and cannot be undone!",
                box_w - 2,
            );
            queue!(
                self.stdout,
                MoveTo(start_x as u16, (start_y + 1) as u16),
                SetBackgroundColor(Color::Black),
                SetForegroundColor(border_color),
                Print("│"),
                SetBackgroundColor(Color::DarkRed),
                SetForegroundColor(Color::White),
                SetAttribute(Attribute::Bold),
                Print(warn),
                SetAttribute(Attribute::Reset),
                SetBackgroundColor(Color::Black),
                SetForegroundColor(border_color),
                Print("│")
            )?;
            if warning_rows == 2 {
                queue!(
                    self.stdout,
                    MoveTo(start_x as u16, (start_y + 2) as u16),
                    SetForegroundColor(border_color),
                    Print("├"),
                    Print("─".repeat(box_w - 2)),
                    Print("┤")
                )?;
            }
        }

        let list_h = box_h.saturating_sub(4 + warning_rows);
        let clamped_scroll = scroll.min(plan.len().saturating_sub(list_h.max(1)));
        let items: Vec<&FsAction> = plan
            .actions
            .iter()
            .skip(clamped_scroll)
            .take(list_h)
            .collect();

        for (i, action) in items.iter().enumerate() {
            let row = start_y + 1 + warning_rows + i;
            let is_perm_trash = action.is_permanent_trash_deletion(trash_files_dir);
            let badge_color = match action {
                FsAction::CreateFile { .. }
                | FsAction::CreateDir { .. }
                | FsAction::Copy { .. } => self.theme.create_color,
                FsAction::Rename { .. } => self.theme.rename_color,
                FsAction::Move { .. }
                | FsAction::Extract { .. }
                | FsAction::Compress { .. }
                | FsAction::ConvertArchive { .. } => self.theme.move_color,
                FsAction::ArchiveMismatch { .. } => Color::Yellow,
                FsAction::Delete { .. } => self.theme.delete_color,
            };
            let desc = if is_perm_trash {
                match action {
                    FsAction::Delete { path, is_dir } => {
                        let suffix = if *is_dir { "/" } else { "" };
                        format!("- DELETE [PERM] {}{}", path.display(), suffix)
                    }
                    other => format!("[PERM] {}", other.description()),
                }
            } else {
                action.description()
            };

            let clean_desc = sanitize_display_str(&desc);
            let max_w = box_w.saturating_sub(4);
            let truncated = if str_display_width(&clean_desc) > max_w {
                safe_pad_truncate(
                    &format!("{}...", safe_truncate(&clean_desc, max_w.saturating_sub(3))),
                    max_w,
                )
            } else {
                safe_pad_truncate(&clean_desc, max_w)
            };

            queue!(
                self.stdout,
                MoveTo(start_x as u16, row as u16),
                SetForegroundColor(border_color),
                Print("│ "),
                SetForegroundColor(if is_perm_trash {
                    self.theme.delete_color
                } else {
                    badge_color
                }),
            )?;
            if is_perm_trash {
                queue!(self.stdout, SetAttribute(Attribute::Bold))?;
            }
            queue!(
                self.stdout,
                Print(truncated),
                SetAttribute(Attribute::Reset),
                SetBackgroundColor(Color::Black),
                SetForegroundColor(border_color),
                Print(" │")
            )?;
        }

        for i in items.len()..list_h {
            let row = start_y + 1 + warning_rows + i;
            queue!(
                self.stdout,
                MoveTo(start_x as u16, row as u16),
                SetForegroundColor(border_color),
                Print("│"),
                Print(" ".repeat(box_w - 2)),
                Print("│")
            )?;
        }

        queue!(
            self.stdout,
            MoveTo(start_x as u16, (start_y + box_h - 3) as u16),
            SetForegroundColor(border_color),
            Print("├"),
            Print("─".repeat(box_w - 2)),
            Print("┤")
        )?;

        let footer_text = safe_truncate(footer_raw, box_w - 2);
        queue!(
            self.stdout,
            MoveTo(start_x as u16, (start_y + box_h - 2) as u16),
            SetForegroundColor(border_color),
            Print("│"),
            SetForegroundColor(Color::White),
            Print(format!("{:^width$}", footer_text, width = box_w - 2)),
            SetForegroundColor(border_color),
            Print("│")
        )?;

        queue!(
            self.stdout,
            MoveTo(start_x as u16, (start_y + box_h - 1) as u16),
            SetForegroundColor(border_color),
            Print("└"),
            Print("─".repeat(box_w - 2)),
            Print("┘"),
            ResetColor
        )?;

        Ok(())
    }

    /// Draw warning modal when renaming/copying an archive into a different archive format.
    fn draw_archive_choice_modal(
        &mut self,
        mismatch: &crate::engine::FsAction,
        selected: usize,
        width: u16,
        height: u16,
    ) -> Result<()> {
        let crate::engine::FsAction::ArchiveMismatch {
            from,
            to,
            from_format,
            to_format,
            ..
        } = mismatch
        else {
            return Ok(());
        };

        let Some(rect) = archive_choice_modal_rect(width, height) else {
            return Ok(());
        };
        let box_w = rect.x1 - rect.x0;
        let box_h = rect.y1 - rect.y0;
        let start_x = rect.x0;
        let start_y = rect.y0;
        let inner_w = box_w - 2;

        let from_name = from.file_name().unwrap_or_default().to_string_lossy();
        let to_name = to.file_name().unwrap_or_default().to_string_lossy();

        let title = safe_truncate(" Archive Format Mismatch Warning ", inner_w);
        queue!(
            self.stdout,
            MoveTo(start_x as u16, start_y as u16),
            SetBackgroundColor(Color::Black),
            SetForegroundColor(self.theme.border_color),
            Print("┌"),
            Print(format!("{:─^width$}", title, width = inner_w)),
            Print("┐")
        )?;

        let warning_line = format!(
            " Warning: '{}' is already {} -> '{}' ({})",
            from_name,
            from_format.label(),
            to_name,
            to_format.label()
        );
        let marker = |idx: usize| if selected == idx { ">" } else { " " };
        let options = [
            format!(
                " {} [1] Convert format (extract contents -> repack as {})",
                marker(0),
                to_format.label()
            ),
            format!(
                " {} [2] Wrap archive (compress '{}' inside '{}')",
                marker(1),
                from_name,
                to_name
            ),
            format!(
                " {} [r] Plain rename/move/copy only (keep original bytes)",
                marker(2)
            ),
        ];

        let rows: Vec<(Color, String)> = vec![
            (Color::Yellow, warning_line),
            (Color::DarkGrey, " Choose how to proceed:".to_string()),
            (
                if selected == 0 { Color::Cyan } else { Color::White },
                options[0].clone(),
            ),
            (
                if selected == 1 { Color::Cyan } else { Color::White },
                options[1].clone(),
            ),
            (
                if selected == 2 { Color::Cyan } else { Color::White },
                options[2].clone(),
            ),
            (Color::White, String::new()),
        ];

        let body_slots = box_h.saturating_sub(4);
        for i in 0..body_slots {
            queue!(
                self.stdout,
                MoveTo(start_x as u16, (start_y + 1 + i) as u16),
                SetBackgroundColor(Color::Black),
                SetForegroundColor(self.theme.border_color),
                Print("│"),
            )?;
            if let Some((fg, text)) = rows.get(i) {
                let is_selected_row = (2..5).contains(&i) && (i - 2) == selected;
                if is_selected_row {
                    queue!(
                        self.stdout,
                        SetBackgroundColor(self.theme.cursor_line_bg),
                        SetForegroundColor(*fg),
                        SetAttribute(Attribute::Bold),
                        Print(safe_pad_truncate(text, inner_w)),
                        SetAttribute(Attribute::Reset),
                        SetBackgroundColor(Color::Black)
                    )?;
                } else {
                    queue!(
                        self.stdout,
                        SetForegroundColor(*fg),
                        Print(safe_pad_truncate(text, inner_w))
                    )?;
                }
            } else {
                queue!(self.stdout, Print(" ".repeat(inner_w)))?;
            }
            queue!(
                self.stdout,
                SetForegroundColor(self.theme.border_color),
                Print("│")
            )?;
        }

        queue!(
            self.stdout,
            MoveTo(start_x as u16, (start_y + box_h - 3) as u16),
            SetForegroundColor(self.theme.border_color),
            Print("├"),
            Print("─".repeat(inner_w)),
            Print("┤")
        )?;

        let footer = safe_truncate(
            " [1] Convert  [2] Wrap  [r] Rename  [j/k] Move  [Enter] Pick  [n/q/Esc] Cancel ",
            inner_w,
        );
        queue!(
            self.stdout,
            MoveTo(start_x as u16, (start_y + box_h - 2) as u16),
            SetForegroundColor(self.theme.border_color),
            Print("│"),
            SetForegroundColor(Color::White),
            Print(format!("{:^width$}", footer, width = inner_w)),
            SetForegroundColor(self.theme.border_color),
            Print("│")
        )?;

        queue!(
            self.stdout,
            MoveTo(start_x as u16, (start_y + box_h - 1) as u16),
            SetForegroundColor(self.theme.border_color),
            Print("└"),
            Print("─".repeat(inner_w)),
            Print("┘"),
            ResetColor
        )?;

        Ok(())
    }

    /// Draw a centered modal dialog with labeled body lines and selectable option rows.
    #[allow(clippy::too_many_arguments)]
    fn draw_selectable_modal(
        &mut self,
        title_raw: &str,
        body: &[(Color, String, bool)],
        footer_raw: &str,
        max_w: usize,
        min_h: usize,
        width: u16,
        height: u16,
    ) -> Result<()> {
        let Some(rect) = selectable_modal_rect(body.len(), max_w, min_h, width, height) else {
            return Ok(());
        };
        let box_w = rect.x1 - rect.x0;
        let box_h = rect.y1 - rect.y0;
        let start_x = rect.x0;
        let start_y = rect.y0;
        let inner_w = box_w - 2;

        let title = safe_truncate(title_raw, inner_w);
        queue!(
            self.stdout,
            MoveTo(start_x as u16, start_y as u16),
            SetBackgroundColor(Color::Black),
            SetForegroundColor(self.theme.border_color),
            Print("┌"),
            Print(format!("{:─^width$}", title, width = inner_w)),
            Print("┐")
        )?;

        let body_slots = box_h.saturating_sub(4);
        for i in 0..body_slots {
            queue!(
                self.stdout,
                MoveTo(start_x as u16, (start_y + 1 + i) as u16),
                SetBackgroundColor(Color::Black),
                SetForegroundColor(self.theme.border_color),
                Print("│"),
            )?;
            if let Some((fg, text, is_sel)) = body.get(i) {
                if *is_sel {
                    queue!(
                        self.stdout,
                        SetBackgroundColor(self.theme.cursor_line_bg),
                        SetForegroundColor(*fg),
                        SetAttribute(Attribute::Bold),
                        Print(safe_pad_truncate(text, inner_w)),
                        SetAttribute(Attribute::Reset),
                        SetBackgroundColor(Color::Black)
                    )?;
                } else {
                    queue!(
                        self.stdout,
                        SetForegroundColor(*fg),
                        Print(safe_pad_truncate(text, inner_w))
                    )?;
                }
            } else {
                queue!(self.stdout, Print(" ".repeat(inner_w)))?;
            }
            queue!(
                self.stdout,
                SetForegroundColor(self.theme.border_color),
                Print("│")
            )?;
        }

        queue!(
            self.stdout,
            MoveTo(start_x as u16, (start_y + box_h - 3) as u16),
            SetForegroundColor(self.theme.border_color),
            Print("├"),
            Print("─".repeat(inner_w)),
            Print("┤")
        )?;

        let footer = safe_truncate(footer_raw, inner_w);
        queue!(
            self.stdout,
            MoveTo(start_x as u16, (start_y + box_h - 2) as u16),
            SetForegroundColor(self.theme.border_color),
            Print("│"),
            SetForegroundColor(Color::White),
            Print(format!("{:^width$}", footer, width = inner_w)),
            SetForegroundColor(self.theme.border_color),
            Print("│")
        )?;

        queue!(
            self.stdout,
            MoveTo(start_x as u16, (start_y + box_h - 1) as u16),
            SetForegroundColor(self.theme.border_color),
            Print("└"),
            Print("─".repeat(inner_w)),
            Print("┘"),
            ResetColor
        )?;

        Ok(())
    }

    /// Draw confirmation modal when opening a binary, PDF, or non-text file with `l`.
    #[allow(clippy::too_many_arguments)]
    fn draw_confirm_open_modal(
        &mut self,
        path: &std::path::Path,
        reason: &str,
        editor: &str,
        opener: &str,
        selected: usize,
        width: u16,
        height: u16,
    ) -> Result<()> {
        let file_name = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let h = height as usize;
        let mut body = Vec::new();
        if h >= 12 {
            body.push((Color::White, format!(" File   : {}", file_name), false));
            body.push((Color::Yellow, format!(" Reason : {}", reason), false));
            body.push((Color::Cyan, format!(" Editor : {}", editor), false));
            body.push((Color::White, String::new(), false));
            body.push((
                Color::DarkGrey,
                format!(" Not a plain text file; open in {} anyway?", editor),
                false,
            ));
        } else {
            if h >= 10 {
                body.push((Color::White, format!(" File   : {}", file_name), false));
            }
            if h >= 9 {
                body.push((Color::Yellow, format!(" Reason : {}", reason), false));
            }
        }
        body.push((
            if selected == 0 { Color::Cyan } else { Color::White },
            format!(
                "{} [y] Open in {} anyway",
                if selected == 0 { ">" } else { " " },
                editor
            ),
            selected == 0,
        ));
        body.push((
            if selected == 1 { Color::Cyan } else { Color::White },
            format!(
                "{} [o] Open with {} (system opener)",
                if selected == 1 { ">" } else { " " },
                opener
            ),
            selected == 1,
        ));
        body.push((
            if selected == 2 { Color::Cyan } else { Color::White },
            format!("{} [n] Cancel", if selected == 2 { ">" } else { " " }),
            selected == 2,
        ));

        self.draw_selectable_modal(
            " Confirm Opening Non-Text File ",
            &body,
            " [y] Open in editor   [o] System opener   [j/k] Select  [Enter] Pick   [n/Esc] Cancel ",
            84,
            7,
            width,
            height,
        )
    }

    /// Draw group-picker modal when opening a 5th `:e` split lets user choose any open folder group to close.
    #[allow(clippy::too_many_arguments)]
    fn draw_confirm_close_group_modal(
        &mut self,
        groups: &[(String, usize)],
        target_dir: &std::path::Path,
        selected: usize,
        active_idx: usize,
        width: u16,
        height: u16,
    ) -> Result<()> {
        let h = height as usize;
        let full_len = groups.len() + 3;
        let mut body: Vec<(Color, String, bool)> = Vec::with_capacity(full_len);
        if h >= full_len + 3 {
            body.push((
                Color::Cyan,
                format!(" Opening: {}", target_dir.display()),
                false,
            ));
        }
        if h >= full_len + 4 {
            body.push((
                Color::DarkGrey,
                " Choose which open folder group to close & replace:".to_string(),
                false,
            ));
        }
        for (idx, (dir, dirty)) in groups.iter().enumerate() {
            let is_sel = idx == selected;
            let marker = if is_sel { ">" } else { " " };
            let active_tag = if idx == active_idx { " (active)" } else { "" };
            let dirty_tag = if *dirty > 0 {
                format!(" [{} unsaved!]", dirty)
            } else {
                String::new()
            };
            let fg = if *dirty > 0 {
                if is_sel { Color::Red } else { Color::Yellow }
            } else if is_sel {
                Color::Cyan
            } else {
                Color::White
            };
            body.push((
                fg,
                format!("{} [{}] {}{}{}", marker, idx + 1, dir, active_tag, dirty_tag),
                is_sel,
            ));
        }
        if h >= full_len + 4 {
            body.push((Color::White, String::new(), false));
        }

        self.draw_selectable_modal(
            " 4 Splits Open (:e) — Choose Group to Close ",
            &body,
            " [1-4] Pick & close   [j/k] Select   [Enter/y] Confirm   [n/Esc] Cancel ",
            84,
            8,
            width,
            height,
        )
    }

    /// Draw file/folder properties modal (`gi`).
    fn draw_info_modal(
        &mut self,
        props: &FileProperties,
        scroll: usize,
        width: u16,
        height: u16,
    ) -> Result<()> {
        let Some(layout) = info_modal_layout(props, width, height) else {
            return Ok(());
        };
        let box_w = layout.box_w;
        let inner_h = layout.inner_h;
        let wrapped = layout.lines;
        let box_h = inner_h + 4;
        let inner_w = box_w - 2;
        let start_x = (width as usize).saturating_sub(box_w) / 2;
        let start_y = (height as usize).saturating_sub(box_h) / 2;

        let title = safe_truncate(&props.title, inner_w);
        queue!(
            self.stdout,
            MoveTo(start_x as u16, start_y as u16),
            SetBackgroundColor(Color::Black),
            SetForegroundColor(self.theme.border_color),
            Print("┌"),
            Print(format!("{:─^width$}", title, width = inner_w)),
            Print("┐")
        )?;

        let max_scroll = wrapped.len().saturating_sub(inner_h);
        let clamped_scroll = scroll.min(max_scroll);

        for i in 0..inner_h {
            let screen_y = (start_y + 1 + i) as u16;
            queue!(
                self.stdout,
                MoveTo(start_x as u16, screen_y),
                SetBackgroundColor(Color::Black),
                SetForegroundColor(self.theme.border_color),
                Print("│")
            )?;

            if let Some((prefix, val_text, tone)) = wrapped.get(clamped_scroll + i) {
                let prefix_w = str_display_width(prefix);
                let val_w = inner_w.saturating_sub(prefix_w);
                let val_color = match tone {
                    PropertyTone::Normal => Color::White,
                    PropertyTone::Accent => Color::Cyan,
                    PropertyTone::Dir => self.theme.dir_color,
                    PropertyTone::Symlink => self.theme.symlink_color,
                    PropertyTone::Warning => Color::Yellow,
                    PropertyTone::Error => Color::Red,
                    PropertyTone::Success => Color::Green,
                    PropertyTone::Muted => Color::DarkGrey,
                };
                queue!(
                    self.stdout,
                    SetForegroundColor(Color::Cyan),
                    SetAttribute(Attribute::Bold),
                    Print(prefix),
                    SetAttribute(Attribute::Reset),
                    SetBackgroundColor(Color::Black),
                    SetForegroundColor(val_color),
                    Print(safe_pad_truncate(val_text, val_w)),
                    SetForegroundColor(self.theme.border_color),
                    Print("│")
                )?;
            } else {
                queue!(
                    self.stdout,
                    Print(" ".repeat(inner_w)),
                    Print("│")
                )?;
            }
        }

        queue!(
            self.stdout,
            MoveTo(start_x as u16, (start_y + box_h - 3) as u16),
            SetForegroundColor(self.theme.border_color),
            Print("├"),
            Print("─".repeat(inner_w)),
            Print("┤")
        )?;

        let footer_raw = if wrapped.len() > inner_h {
            let end_line = (clamped_scroll + inner_h).min(wrapped.len());
            format!(
                " [j/k/C-d/u/g/G] Scroll ({}-{}/{})   [Esc / q / Enter] Close ",
                clamped_scroll + 1,
                end_line,
                wrapped.len()
            )
        } else {
            " [Esc / q / Enter] Close ".to_string()
        };
        let footer = safe_truncate(&footer_raw, inner_w);
        queue!(
            self.stdout,
            MoveTo(start_x as u16, (start_y + box_h - 2) as u16),
            SetForegroundColor(self.theme.border_color),
            Print("│"),
            SetForegroundColor(Color::White),
            Print(format!("{:^width$}", footer, width = inner_w)),
            SetForegroundColor(self.theme.border_color),
            Print("│")
        )?;

        queue!(
            self.stdout,
            MoveTo(start_x as u16, (start_y + box_h - 1) as u16),
            SetForegroundColor(self.theme.border_color),
            Print("└"),
            Print("─".repeat(inner_w)),
            Print("┘"),
            ResetColor
        )?;

        Ok(())
    }

    /// Draw help cheatsheet modal.
    fn draw_help_modal(&mut self, scroll: usize, width: u16, height: u16) -> Result<()> {
        let Some(rect) = help_modal_rect(width, height) else {
            return Ok(());
        };
        let box_w = rect.x1 - rect.x0;
        let box_h = rect.y1 - rect.y0;
        let start_x = rect.x0;
        let start_y = rect.y0;

        let title = safe_truncate(" Euler Keybinding Cheatsheet ", box_w - 2);
        let lines = HELP_LINES;

        queue!(
            self.stdout,
            MoveTo(start_x as u16, start_y as u16),
            SetBackgroundColor(Color::Black),
            SetForegroundColor(self.theme.border_color),
            Print("┌"),
            Print(format!("{:─^width$}", title, width = box_w - 2)),
            Print("┐")
        )?;

        let inner_h = box_h - 2;
        let max_scroll = lines.len().saturating_sub(inner_h);
        let clamped_scroll = scroll.min(max_scroll);

        for i in 0..inner_h {
            let text = lines.get(clamped_scroll + i).copied().unwrap_or("");
            let is_header = !text.is_empty() && !text.starts_with("   ");
            queue!(
                self.stdout,
                MoveTo(start_x as u16, (start_y + 1 + i) as u16),
                SetForegroundColor(self.theme.border_color),
                Print("│"),
                SetForegroundColor(if is_header { Color::Cyan } else { Color::White }),
            )?;
            if is_header {
                queue!(self.stdout, SetAttribute(Attribute::Bold))?;
            }
            queue!(
                self.stdout,
                Print(safe_pad_truncate(text, box_w - 2)),
                SetAttribute(Attribute::Reset),
                SetBackgroundColor(Color::Black),
                SetForegroundColor(self.theme.border_color),
                Print("│")
            )?;
        }

        let end_line = (clamped_scroll + inner_h).min(lines.len());
        let footer_text = format!(
            " [j/k/Ctrl-d/u/g/G] Scroll ({}-{}/{})   [Esc/q/Enter] Close ",
            clamped_scroll + 1,
            end_line,
            lines.len()
        );
        let footer = safe_truncate(&footer_text, box_w - 2);
        queue!(
            self.stdout,
            MoveTo(start_x as u16, (start_y + box_h - 1) as u16),
            SetForegroundColor(self.theme.border_color),
            Print("└"),
            Print(format!("{:─^width$}", footer, width = box_w - 2)),
            Print("┘"),
            ResetColor
        )?;

        Ok(())
    }

    /// Draw the recursive fuzzy Finder modal (`gf`/`gd`/`gs`/`:find`) and return query cursor coordinates.
    #[allow(clippy::too_many_arguments)]
    fn draw_find_modal(
        &mut self,
        query: &str,
        filter: FindFilter,
        include_ignored: bool,
        selected: usize,
        scroll: usize,
        find_session: Option<&FindSession>,
        width: u16,
        height: u16,
    ) -> Result<Option<(u16, u16)>> {
        let Some(rect) = list_modal_rect(16, width, height) else {
            return Ok(None);
        };
        let box_w = rect.x1 - rect.x0;
        let box_h = rect.y1 - rect.y0;
        let start_x = rect.x0;
        let start_y = rect.y0;
        let inner_w = box_w - 2;
        let list_h = box_h - 6;

        let scan_tag = match find_session {
            Some(s) if s.scanning => " [scanning...]",
            Some(s) if s.truncated => " [capped]",
            _ => "",
        };
        let raw_root_str = find_session
            .map(|s| s.root.display().to_string())
            .unwrap_or_default();
        let root_str = sanitize_display_str(&raw_root_str);
        let raw_title = format!(" Find [{}]{} — {} ", filter.label(), scan_tag, root_str);
        let title = safe_truncate(&raw_title, inner_w);
        let title_w = str_display_width(title);
        let pad_left = inner_w.saturating_sub(title_w) / 2;
        let pad_right = inner_w.saturating_sub(title_w + pad_left);

        queue!(
            self.stdout,
            MoveTo(start_x as u16, start_y as u16),
            SetBackgroundColor(Color::Black),
            SetForegroundColor(self.theme.border_color),
            Print("┌"),
            Print("─".repeat(pad_left)),
            Print(title),
            Print("─".repeat(pad_right)),
            Print("┐")
        )?;

        // Prompt input row
        let scope_tag = if include_ignored { "+all" } else { "std" };
        let (shown_count, total_count) = find_session
            .map(|s| (s.matches.len(), s.entries.len()))
            .unwrap_or((0, 0));
        let raw_badge = format!(" {}/{} [{}] ", shown_count, total_count, scope_tag);
        let badge = if inner_w >= str_display_width(&raw_badge) + 8 {
            raw_badge
        } else {
            String::new()
        };
        let badge_w = str_display_width(&badge);
        let prompt_prefix = "> ";
        let query_max_w = inner_w.saturating_sub(prompt_prefix.len() + badge_w);

        let q_chars: Vec<char> = query.chars().collect();
        let mut q_start = 0usize;
        let mut q_w: usize = q_chars
            .iter()
            .map(|&c| char_display_width(sanitize_display_char(c)))
            .sum();
        while q_start < q_chars.len() && q_w >= query_max_w && query_max_w > 0 {
            q_w = q_w.saturating_sub(char_display_width(sanitize_display_char(q_chars[q_start])));
            q_start += 1;
        }
        let shown_query_str: String = q_chars[q_start..]
            .iter()
            .map(|&c| sanitize_display_char(c))
            .collect();
        let shown_query = safe_truncate(&shown_query_str, query_max_w);
        let shown_query_w = str_display_width(shown_query);
        let mid_pad = query_max_w.saturating_sub(shown_query_w);

        queue!(
            self.stdout,
            MoveTo(start_x as u16, (start_y + 1) as u16),
            SetBackgroundColor(Color::Black),
            SetForegroundColor(self.theme.border_color),
            Print("│"),
            SetForegroundColor(Color::Cyan),
            SetAttribute(Attribute::Bold),
            Print(prompt_prefix),
            SetAttribute(Attribute::Reset),
            SetBackgroundColor(Color::Black),
            SetForegroundColor(Color::White),
            Print(shown_query),
            Print(" ".repeat(mid_pad)),
            SetForegroundColor(Color::DarkGrey),
            Print(&badge),
            SetForegroundColor(self.theme.border_color),
            Print("│")
        )?;

        let cursor_pos = (
            (start_x + 1 + prompt_prefix.len() + shown_query_w).min(start_x + inner_w) as u16,
            (start_y + 1) as u16,
        );

        queue!(
            self.stdout,
            MoveTo(start_x as u16, (start_y + 2) as u16),
            SetForegroundColor(self.theme.border_color),
            Print("├"),
            Print("─".repeat(inner_w)),
            Print("┤")
        )?;

        // Ranked matches viewport
        let matches = find_session.map(|s| s.matches.as_slice()).unwrap_or(&[]);
        let entries = find_session.map(|s| s.entries.as_slice()).unwrap_or(&[]);
        let clamped_sel = selected.min(matches.len().saturating_sub(1));
        let max_scroll = matches.len().saturating_sub(list_h);
        let mut clamped_scroll = scroll.min(max_scroll);
        if clamped_sel < clamped_scroll {
            clamped_scroll = clamped_sel;
        } else if clamped_sel >= clamped_scroll + list_h {
            clamped_scroll = clamped_sel + 1 - list_h;
        }

        for i in 0..list_h {
            let row_y = (start_y + 3 + i) as u16;
            queue!(
                self.stdout,
                MoveTo(start_x as u16, row_y),
                SetBackgroundColor(Color::Black),
                SetForegroundColor(self.theme.border_color),
                Print("│")
            )?;

            if matches.is_empty() {
                let empty_msg = if i == 0 {
                    if find_session.is_some_and(|s| s.scanning) {
                        "  (scanning directory...)"
                    } else {
                        match filter {
                            FindFilter::All => "  (no matching files or folders)",
                            FindFilter::Files => "  (no matching files)",
                            FindFilter::Folders => "  (no matching folders)",
                        }
                    }
                } else {
                    ""
                };
                queue!(
                    self.stdout,
                    SetForegroundColor(Color::DarkGrey),
                    Print(safe_pad_truncate(empty_msg, inner_w))
                )?;
            } else if let Some(m) = matches.get(clamped_scroll + i) {
                let entry = &entries[m.entry_idx];
                let is_sel = (clamped_scroll + i) == clamped_sel;
                let row_bg = if is_sel {
                    self.theme.cursor_line_bg
                } else {
                    Color::Black
                };
                let (icon, item_fg) = match entry.kind {
                    FindEntryKind::Directory => ("📁 ", self.theme.dir_color),
                    FindEntryKind::Symlink { .. } => ("🔗 ", self.theme.symlink_color),
                    FindEntryKind::File => {
                        let name = entry.rel_path.rsplit('/').next().unwrap_or(&entry.rel_path);
                        if name.starts_with('.') {
                            ("📄 ", self.theme.hidden_color)
                        } else if strip_archive_extension(name).is_some() {
                            ("📦 ", self.theme.archive_color)
                        } else {
                            ("📄 ", self.theme.file_color)
                        }
                    }
                };
                let marker = if is_sel { "▶ " } else { "  " };
                let prefix = format!("{}{}", marker, icon);
                let prefix_shown = safe_truncate(&prefix, inner_w);
                let mut used_w = str_display_width(prefix_shown);

                queue!(
                    self.stdout,
                    SetBackgroundColor(row_bg),
                    SetForegroundColor(if is_sel { Color::Yellow } else { item_fg }),
                    Print(prefix_shown)
                )?;

                for (c_idx, raw_ch) in entry.rel_path.chars().enumerate() {
                    let ch = sanitize_display_char(raw_ch);
                    let ch_w = char_display_width(ch);
                    if used_w + ch_w > inner_w {
                        break;
                    }
                    let is_hit = m.matched_indices.binary_search(&c_idx).is_ok();
                    if is_hit {
                        queue!(
                            self.stdout,
                            SetBackgroundColor(row_bg),
                            SetForegroundColor(if is_sel { Color::Yellow } else { Color::Cyan }),
                            SetAttribute(Attribute::Bold),
                            Print(ch),
                            SetAttribute(Attribute::NoBold)
                        )?;
                    } else {
                        queue!(
                            self.stdout,
                            SetBackgroundColor(row_bg),
                            SetForegroundColor(item_fg),
                            Print(ch)
                        )?;
                    }
                    used_w += ch_w;
                }

                let pad = inner_w.saturating_sub(used_w);
                if pad > 0 {
                    queue!(
                        self.stdout,
                        SetBackgroundColor(row_bg),
                        Print(" ".repeat(pad))
                    )?;
                }
                queue!(self.stdout, SetBackgroundColor(Color::Black))?;
            } else {
                queue!(self.stdout, Print(" ".repeat(inner_w)))?;
            }

            queue!(
                self.stdout,
                SetBackgroundColor(Color::Black),
                SetForegroundColor(self.theme.border_color),
                Print("│")
            )?;
        }

        queue!(
            self.stdout,
            MoveTo(start_x as u16, (start_y + box_h - 3) as u16),
            SetForegroundColor(self.theme.border_color),
            Print("├"),
            Print("─".repeat(inner_w)),
            Print("┤")
        )?;

        let footer = " [Ctrl-n/p] Move  [Tab] Filter  [Ctrl-h] Ignore  [Enter] Jump  [Ctrl-o] Open  [Esc] Close ";
        queue!(
            self.stdout,
            MoveTo(start_x as u16, (start_y + box_h - 2) as u16),
            SetForegroundColor(self.theme.border_color),
            Print("│"),
            SetForegroundColor(Color::White),
            Print(safe_pad_truncate(footer, inner_w)),
            SetForegroundColor(self.theme.border_color),
            Print("│")
        )?;

        queue!(
            self.stdout,
            MoveTo(start_x as u16, (start_y + box_h - 1) as u16),
            SetForegroundColor(self.theme.border_color),
            Print("└"),
            Print("─".repeat(inner_w)),
            Print("┘"),
            ResetColor
        )?;

        Ok(Some(cursor_pos))
    }

    /// Draw the separated Folders / Files Bookmark Menu modal (`gb` / `:bm`).
    #[allow(clippy::too_many_arguments)]
    fn draw_bookmark_modal(
        &mut self,
        bookmarks: &Bookmarks,
        tab: BookmarkTab,
        selected: usize,
        scroll: usize,
        pending_prefix: Option<char>,
        width: u16,
        height: u16,
    ) -> Result<()> {
        let Some(rect) = list_modal_rect(18, width, height) else {
            return Ok(());
        };
        let box_w = rect.x1 - rect.x0;
        let box_h = rect.y1 - rect.y0;
        let start_x = rect.x0;
        let start_y = rect.y0;
        let inner_w = box_w - 2;
        let list_h = box_h - 6;

        let bm_path_label = match std::env::var("XDG_CONFIG_HOME") {
            Ok(xdg) if !xdg.trim().is_empty() => format!("{}/euler/bookmarks.yaml", xdg.trim()),
            _ => "~/.config/euler/bookmarks.yaml".to_string(),
        };
        let raw_title = match pending_prefix {
            Some(ch) => format!(" Bookmarks ({}-) — {} ", ch, bm_path_label),
            None => format!(" Bookmarks — {} ", bm_path_label),
        };
        let title = safe_truncate(&raw_title, inner_w);
        let title_w = str_display_width(title);
        let pad_left = inner_w.saturating_sub(title_w) / 2;
        let pad_right = inner_w.saturating_sub(title_w + pad_left);

        queue!(
            self.stdout,
            MoveTo(start_x as u16, start_y as u16),
            SetBackgroundColor(Color::Black),
            SetForegroundColor(self.theme.border_color),
            Print("┌"),
            Print("─".repeat(pad_left)),
            Print(title),
            Print("─".repeat(pad_right)),
            Print("┐")
        )?;

        // Separated Folders / Files tab bar
        let folders_label = format!(" [1] 📁 Folders ({}) ", bookmarks.folders.len());
        let files_label = format!(" [2] 📄 Files ({}) ", bookmarks.files.len());
        queue!(
            self.stdout,
            MoveTo(start_x as u16, (start_y + 1) as u16),
            SetBackgroundColor(Color::Black),
            SetForegroundColor(self.theme.border_color),
            Print("│")
        )?;
        let mut tab_used = 0usize;
        if inner_w > 0 {
            queue!(self.stdout, SetBackgroundColor(Color::Black), Print(" "))?;
            tab_used += 1;
        }
        let f_shown = safe_truncate(&folders_label, inner_w.saturating_sub(tab_used));
        if !f_shown.is_empty() {
            if tab == BookmarkTab::Folders {
                queue!(
                    self.stdout,
                    SetBackgroundColor(Color::Cyan),
                    SetForegroundColor(Color::Black),
                    SetAttribute(Attribute::Bold),
                    Print(f_shown),
                    SetAttribute(Attribute::Reset),
                    SetBackgroundColor(Color::Black)
                )?;
            } else {
                queue!(
                    self.stdout,
                    SetBackgroundColor(Color::Black),
                    SetForegroundColor(Color::DarkGrey),
                    Print(f_shown)
                )?;
            }
            tab_used += str_display_width(f_shown);
        }
        if inner_w.saturating_sub(tab_used) >= 2 {
            queue!(self.stdout, SetBackgroundColor(Color::Black), Print("  "))?;
            tab_used += 2;
        }
        let fi_shown = safe_truncate(&files_label, inner_w.saturating_sub(tab_used));
        if !fi_shown.is_empty() {
            if tab == BookmarkTab::Files {
                queue!(
                    self.stdout,
                    SetBackgroundColor(Color::Cyan),
                    SetForegroundColor(Color::Black),
                    SetAttribute(Attribute::Bold),
                    Print(fi_shown),
                    SetAttribute(Attribute::Reset),
                    SetBackgroundColor(Color::Black)
                )?;
            } else {
                queue!(
                    self.stdout,
                    SetBackgroundColor(Color::Black),
                    SetForegroundColor(Color::DarkGrey),
                    Print(fi_shown)
                )?;
            }
            tab_used += str_display_width(fi_shown);
        }
        let tab_pad = inner_w.saturating_sub(tab_used);
        if tab_pad > 0 {
            queue!(
                self.stdout,
                SetBackgroundColor(Color::Black),
                Print(" ".repeat(tab_pad))
            )?;
        }
        queue!(
            self.stdout,
            SetBackgroundColor(Color::Black),
            SetForegroundColor(self.theme.border_color),
            Print("│")
        )?;

        queue!(
            self.stdout,
            MoveTo(start_x as u16, (start_y + 2) as u16),
            SetForegroundColor(self.theme.border_color),
            Print("├"),
            Print("─".repeat(inner_w)),
            Print("┤")
        )?;

        let entries = bookmarks.list(tab);
        let clamped_sel = selected.min(entries.len().saturating_sub(1));
        let max_scroll = entries.len().saturating_sub(list_h);
        let mut clamped_scroll = scroll.min(max_scroll);
        if clamped_sel < clamped_scroll {
            clamped_scroll = clamped_sel;
        } else if clamped_sel >= clamped_scroll + list_h {
            clamped_scroll = clamped_sel + 1 - list_h;
        }

        for i in 0..list_h {
            let row_y = (start_y + 3 + i) as u16;
            queue!(
                self.stdout,
                MoveTo(start_x as u16, row_y),
                SetBackgroundColor(Color::Black),
                SetForegroundColor(self.theme.border_color),
                Print("│")
            )?;

            if entries.is_empty() {
                let empty_msg = if i == 0 {
                    match tab {
                        BookmarkTab::Folders => {
                            "  (no folder bookmarks — press 'm' on a folder in Normal mode)"
                        }
                        BookmarkTab::Files => {
                            "  (no file bookmarks — press 'm' on a file in Normal mode)"
                        }
                    }
                } else {
                    ""
                };
                queue!(
                    self.stdout,
                    SetForegroundColor(Color::DarkGrey),
                    Print(safe_pad_truncate(empty_msg, inner_w))
                )?;
            } else if let Some(path) = entries.get(clamped_scroll + i) {
                let is_sel = (clamped_scroll + i) == clamped_sel;
                let row_bg = if is_sel {
                    self.theme.cursor_line_bg
                } else {
                    Color::Black
                };

                let (icon, item_fg, is_missing) = match std::fs::symlink_metadata(path) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        if path.exists() {
                            ("🔗 ", self.theme.symlink_color, false)
                        } else {
                            ("⚠ ", Color::Red, true)
                        }
                    }
                    Ok(meta) => {
                        if meta.is_dir() {
                            ("📁 ", self.theme.dir_color, false)
                        } else {
                            let name = path
                                .file_name()
                                .map(|s| s.to_string_lossy())
                                .unwrap_or_default();
                            if name.starts_with('.') {
                                ("📄 ", self.theme.hidden_color, false)
                            } else if strip_archive_extension(&name).is_some() {
                                ("📦 ", self.theme.archive_color, false)
                            } else {
                                ("📄 ", self.theme.file_color, false)
                            }
                        }
                    }
                    Err(_) => ("⚠ ", Color::Red, true),
                };

                let marker = if is_sel { "▶ " } else { "  " };
                let prefix = format!("{}{}", marker, icon);
                let prefix_shown = safe_truncate(&prefix, inner_w);
                let mut used_w = str_display_width(prefix_shown);

                queue!(
                    self.stdout,
                    SetBackgroundColor(row_bg),
                    SetForegroundColor(if is_sel { Color::Yellow } else { item_fg }),
                    Print(prefix_shown)
                )?;

                let raw_display = if is_missing {
                    format!("{} [missing]", path.display())
                } else {
                    path.display().to_string()
                };
                let sanitized_full = sanitize_display_str(&raw_display);
                let sanitized_path = safe_truncate(&sanitized_full, inner_w.saturating_sub(used_w));
                used_w += str_display_width(sanitized_path);

                queue!(
                    self.stdout,
                    SetBackgroundColor(row_bg),
                    SetForegroundColor(if is_missing {
                        Color::Red
                    } else if is_sel {
                        Color::White
                    } else {
                        item_fg
                    }),
                    Print(sanitized_path)
                )?;

                let pad = inner_w.saturating_sub(used_w);
                if pad > 0 {
                    queue!(
                        self.stdout,
                        SetBackgroundColor(row_bg),
                        Print(" ".repeat(pad))
                    )?;
                }
                queue!(self.stdout, SetBackgroundColor(Color::Black))?;
            } else {
                queue!(self.stdout, Print(" ".repeat(inner_w)))?;
            }

            queue!(
                self.stdout,
                SetBackgroundColor(Color::Black),
                SetForegroundColor(self.theme.border_color),
                Print("│")
            )?;
        }

        queue!(
            self.stdout,
            MoveTo(start_x as u16, (start_y + box_h - 3) as u16),
            SetForegroundColor(self.theme.border_color),
            Print("├"),
            Print("─".repeat(inner_w)),
            Print("┤")
        )?;

        let footer = match tab {
            BookmarkTab::Folders => {
                " [Tab/1/2] Tabs  [Enter/l] Open  [gx] Sys open  [dd] Del  [q/Esc] Close "
            }
            BookmarkTab::Files => {
                " [Tab/1/2] Tabs  [Enter] Parent  [gx] Open  [l] Edit  [dd] Del  [q/Esc] Close "
            }
        };
        queue!(
            self.stdout,
            MoveTo(start_x as u16, (start_y + box_h - 2) as u16),
            SetForegroundColor(self.theme.border_color),
            Print("│"),
            SetForegroundColor(Color::White),
            Print(safe_pad_truncate(footer, inner_w)),
            SetForegroundColor(self.theme.border_color),
            Print("│")
        )?;

        queue!(
            self.stdout,
            MoveTo(start_x as u16, (start_y + box_h - 1) as u16),
            SetForegroundColor(self.theme.border_color),
            Print("└"),
            Print("─".repeat(inner_w)),
            Print("┘"),
            ResetColor
        )?;

        Ok(())
    }
}

impl Drop for Terminal {
    /// Ensure raw mode and alternate screen are restored when `Terminal` is dropped.
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

/// Screen bounding box `[x0, x1) x [y0, y1)` of a centered modal overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ModalRect {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
}

impl ModalRect {
    fn contains(self, x: usize, y: usize) -> bool {
        x >= self.x0 && x < self.x1 && y >= self.y0 && y < self.y1
    }
}

fn centered_modal_rect(
    box_w: usize,
    box_h: usize,
    min_w: usize,
    min_h: usize,
    width: u16,
    height: u16,
) -> Option<ModalRect> {
    if box_w < min_w || box_h < min_h {
        return None;
    }
    let start_x = (width as usize).saturating_sub(box_w) / 2;
    let start_y = (height as usize).saturating_sub(box_h) / 2;
    Some(ModalRect {
        x0: start_x,
        y0: start_y,
        x1: start_x + box_w,
        y1: start_y + box_h,
    })
}

fn plan_modal_warning_rows(box_h: usize, has_trash_warning: bool) -> usize {
    if !has_trash_warning || box_h < 6 {
        0
    } else if box_h >= 7 {
        2
    } else {
        1
    }
}

fn plan_modal_rect(width: u16, height: u16) -> Option<ModalRect> {
    let box_w = (width.saturating_sub(10)).min(90) as usize;
    let box_h = (height.saturating_sub(6)).min(24) as usize;
    centered_modal_rect(box_w, box_h, 12, 5, width, height)
}

fn archive_choice_modal_rect(width: u16, height: u16) -> Option<ModalRect> {
    let box_w = (width.saturating_sub(8)).min(84) as usize;
    let box_h = 10usize.min(height as usize);
    centered_modal_rect(box_w, box_h, 24, 9, width, height)
}

fn selectable_modal_rect(
    body_len: usize,
    max_w: usize,
    min_h: usize,
    width: u16,
    height: u16,
) -> Option<ModalRect> {
    let box_w = (width.saturating_sub(8)).min(max_w as u16) as usize;
    let box_h = (body_len + 4).min(height as usize);
    centered_modal_rect(box_w, box_h, 28, min_h, width, height)
}

fn list_modal_rect(min_w: usize, width: u16, height: u16) -> Option<ModalRect> {
    let box_w = ((width as usize * 4) / 5)
        .max(64usize.min(width as usize))
        .min(96)
        .min(width as usize);
    let box_h = 22usize.min(height.saturating_sub(2) as usize);
    centered_modal_rect(box_w, box_h, min_w, 7, width, height)
}

fn help_modal_rect(width: u16, height: u16) -> Option<ModalRect> {
    let box_w = 80.min(width as usize);
    let box_h = 24.min(height as usize);
    centered_modal_rect(box_w, box_h, 6, 4, width, height)
}

fn confirm_open_modal_body_len(height: u16) -> usize {
    let h = height as usize;
    if h >= 12 {
        8
    } else if h >= 10 {
        5
    } else if h >= 9 {
        4
    } else {
        3
    }
}

fn confirm_close_group_modal_body_len(group_count: usize, height: u16) -> usize {
    let h = height as usize;
    let full_len = group_count + 3;
    if h >= full_len + 4 {
        full_len
    } else if h >= full_len + 3 {
        group_count + 1
    } else {
        group_count
    }
}

fn active_modal_rect(
    mode: &Mode,
    pending_plan: Option<&FsPlan>,
    width: u16,
    height: u16,
) -> Option<ModalRect> {
    match mode {
        Mode::ConfirmModal { .. } | Mode::DiffModal { .. } => {
            pending_plan.and_then(|_| plan_modal_rect(width, height))
        }
        Mode::ArchiveChoiceModal { .. } => pending_plan
            .and_then(|p| p.next_archive_mismatch())
            .and_then(|_| archive_choice_modal_rect(width, height)),
        Mode::ConfirmOpenModal { .. } => {
            selectable_modal_rect(confirm_open_modal_body_len(height), 84, 7, width, height)
        }
        Mode::ConfirmCloseGroupModal { groups, .. } if !groups.is_empty() => selectable_modal_rect(
            confirm_close_group_modal_body_len(groups.len(), height),
            84,
            8,
            width,
            height,
        ),
        Mode::FindModal { .. } => list_modal_rect(16, width, height),
        Mode::BookmarkModal { .. } => list_modal_rect(18, width, height),
        Mode::HelpModal { .. } => help_modal_rect(width, height),
        Mode::InfoModal { props, .. } => info_modal_layout(props, width, height)
            .and_then(|l| centered_modal_rect(l.box_w, l.inner_h + 4, 28, 6, width, height)),
        _ => None,
    }
}

fn row_clip_for_span(
    modal_rect: Option<ModalRect>,
    col_x: usize,
    col_width: usize,
    row_y: u16,
) -> Option<(usize, usize)> {
    let r = modal_rect?;
    let y = row_y as usize;
    if y < r.y0 || y >= r.y1 {
        return None;
    }
    let col_end = col_x + col_width;
    if col_end <= r.x0 || col_x >= r.x1 {
        return None;
    }
    Some((r.x0, r.x1))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LineStyle {
    fg: Option<Color>,
    bg: Option<Color>,
    bold: bool,
    underline: bool,
}

/// Horizontal row writer that batches SGR attribute changes and skips cells covered by an active modal.
struct ClippedRowWriter<'a> {
    out: &'a mut Vec<u8>,
    y: u16,
    cur_x: usize,
    clip: Option<(usize, usize)>,
    needs_moveto: bool,
    active_style: Option<LineStyle>,
    last_char_visible: bool,
}

impl<'a> ClippedRowWriter<'a> {
    fn new(out: &'a mut Vec<u8>, start_x: usize, y: u16, clip: Option<(usize, usize)>) -> Self {
        Self {
            out,
            y,
            cur_x: start_x,
            clip,
            needs_moveto: true,
            active_style: None,
            last_char_visible: false,
        }
    }

    fn apply_style(&mut self, style: LineStyle) -> Result<()> {
        if self.active_style == Some(style) {
            return Ok(());
        }
        let need_reset = match self.active_style {
            Some(prev) => {
                (prev.bold && !style.bold)
                    || (prev.underline && !style.underline)
                    || (prev.fg.is_some() && style.fg.is_none())
                    || (prev.bg.is_some() && style.bg.is_none())
            }
            None => false,
        };
        if need_reset {
            queue!(self.out, SetAttribute(Attribute::Reset))?;
            if let Some(bg) = style.bg {
                queue!(self.out, SetBackgroundColor(bg))?;
            }
            if let Some(fg) = style.fg {
                queue!(self.out, SetForegroundColor(fg))?;
            }
            if style.bold {
                queue!(self.out, SetAttribute(Attribute::Bold))?;
            }
            if style.underline {
                queue!(self.out, SetAttribute(Attribute::Underlined))?;
            }
        } else {
            let prev = self.active_style.unwrap_or(LineStyle {
                fg: None,
                bg: None,
                bold: false,
                underline: false,
            });
            if prev.bg != style.bg
                && let Some(bg) = style.bg
            {
                queue!(self.out, SetBackgroundColor(bg))?;
            }
            if prev.fg != style.fg
                && let Some(fg) = style.fg
            {
                queue!(self.out, SetForegroundColor(fg))?;
            }
            if !prev.bold && style.bold {
                queue!(self.out, SetAttribute(Attribute::Bold))?;
            }
            if !prev.underline && style.underline {
                queue!(self.out, SetAttribute(Attribute::Underlined))?;
            }
        }
        self.active_style = Some(style);
        Ok(())
    }

    fn ensure_positioned(&mut self) -> Result<()> {
        if self.needs_moveto {
            queue!(self.out, MoveTo(self.cur_x as u16, self.y))?;
            self.needs_moveto = false;
        }
        Ok(())
    }

    fn write_char_with_width(&mut self, ch: char, w: usize, style: LineStyle) -> Result<()> {
        if w == 0 {
            if self.last_char_visible {
                self.ensure_positioned()?;
                self.apply_style(style)?;
                queue!(self.out, Print(ch))?;
            }
            return Ok(());
        }

        if let Some((mx0, mx1)) = self.clip {
            let end_x = self.cur_x + w;
            if self.cur_x >= mx0 && end_x <= mx1 {
                self.needs_moveto = true;
                self.last_char_visible = false;
                self.cur_x = end_x;
                return Ok(());
            }
            if self.cur_x < mx0 && end_x > mx0 {
                // Wide char straddling left edge of modal: fill only visible prefix with spaces
                self.ensure_positioned()?;
                self.apply_style(style)?;
                queue!(self.out, Print(" ".repeat(mx0 - self.cur_x)))?;
                self.needs_moveto = true;
                self.last_char_visible = false;
                self.cur_x = end_x;
                return Ok(());
            }
            if self.cur_x < mx1 && end_x > mx1 {
                // Wide char straddling right edge of modal: clear only visible suffix outside modal
                self.cur_x = mx1;
                self.needs_moveto = true;
                self.ensure_positioned()?;
                self.apply_style(style)?;
                queue!(self.out, Print(" ".repeat(end_x - mx1)))?;
                self.last_char_visible = true;
                self.cur_x = end_x;
                return Ok(());
            }
        }

        self.ensure_positioned()?;
        self.apply_style(style)?;
        queue!(self.out, Print(ch))?;
        self.last_char_visible = true;
        self.cur_x += w;
        Ok(())
    }

    fn write_str(&mut self, text: &str, style: LineStyle) -> Result<()> {
        if self.clip.is_none() {
            if text.is_empty() {
                return Ok(());
            }
            let clean = sanitize_display_str(text);
            self.ensure_positioned()?;
            self.apply_style(style)?;
            queue!(self.out, Print(clean.as_ref()))?;
            self.last_char_visible = true;
            self.cur_x += str_display_width(clean.as_ref());
            return Ok(());
        }
        for ch in text.chars() {
            let clean = sanitize_display_char(ch);
            let w = char_display_width(clean);
            self.write_char_with_width(clean, w, style)?;
        }
        Ok(())
    }

    fn write_spaces(&mut self, count: usize, style: LineStyle) -> Result<()> {
        if count == 0 {
            return Ok(());
        }
        let end_x = self.cur_x + count;
        if let Some((mx0, mx1)) = self.clip {
            if self.cur_x < mx0 {
                let left_len = mx0.min(end_x) - self.cur_x;
                if left_len > 0 {
                    self.ensure_positioned()?;
                    self.apply_style(style)?;
                    queue!(self.out, Print(" ".repeat(left_len)))?;
                }
            }
            if end_x > mx0 && self.cur_x < mx1 {
                self.needs_moveto = true;
                self.last_char_visible = false;
            }
            if end_x > mx1 {
                let right_start = self.cur_x.max(mx1);
                let right_len = end_x - right_start;
                if right_len > 0 {
                    self.cur_x = right_start;
                    self.needs_moveto = true;
                    self.ensure_positioned()?;
                    self.apply_style(style)?;
                    queue!(self.out, Print(" ".repeat(right_len)))?;
                    self.last_char_visible = true;
                }
            }
            self.cur_x = end_x;
            return Ok(());
        }

        self.ensure_positioned()?;
        self.apply_style(style)?;
        queue!(self.out, Print(" ".repeat(count)))?;
        self.last_char_visible = true;
        self.cur_x = end_x;
        Ok(())
    }

    fn finish(self) -> Result<()> {
        if self.active_style.is_some() {
            queue!(self.out, SetAttribute(Attribute::Reset), ResetColor)?;
        }
        Ok(())
    }
}

/// Compute the display-width-aware horizontal scroll character offset so the cursor stays within `max_text_cols`.
fn compute_h_scroll(
    chars: &[char],
    cursor_col: usize,
    max_text_cols: usize,
    insert_mode: bool,
) -> usize {
    if max_text_cols == 0 || chars.is_empty() {
        return 0;
    }

    let c_end = cursor_col.min(chars.len());
    let cursor_cell_w = if cursor_col < chars.len() {
        char_display_width(sanitize_display_char(chars[cursor_col])).max(1)
    } else if insert_mode {
        1
    } else {
        0
    };

    let prefix_w: usize = chars[..c_end]
        .iter()
        .map(|&c| char_display_width(sanitize_display_char(c)))
        .sum();
    let mut start = 0usize;
    let mut skipped_w = 0usize;

    while start < c_end && prefix_w.saturating_sub(skipped_w) + cursor_cell_w > max_text_cols {
        skipped_w += char_display_width(sanitize_display_char(chars[start]));
        start += 1;
    }

    start
}

/// Compute the highlighted visual selection range and whether line-wide padding should highlight.
/// Uses visual row positions (`row_vis`, `start_vis`, `cursor_vis`) so filtered/reordered panes
/// highlight only visible spans accurately.
#[allow(clippy::too_many_arguments)]
fn compute_visual_selection_at(
    mode: &Mode,
    buf: &DirectoryBuffer,
    line_idx: usize,
    row_vis: usize,
    start_vis: Option<usize>,
    cursor_vis: usize,
    line_len: usize,
    is_active: bool,
    is_current_dir: bool,
) -> (Option<std::ops::Range<usize>>, bool) {
    if !is_active || is_current_dir {
        return (None, false);
    }
    match mode {
        Mode::Visual {
            start_row,
            start_col,
            line_wise,
        } => {
            let Some(s_vis) = start_vis else {
                return (None, false);
            };
            let sel = visual_char_range_for_row(
                s_vis,
                *start_col,
                cursor_vis,
                buf.cursor_col,
                *line_wise,
                row_vis,
                line_len,
            );
            let full_line =
                (*line_wise || *start_row != buf.cursor_row) && sel.is_some();
            (sel, full_line)
        }
        Mode::Multicursor { cursors, .. } => {
            let sel = cursors.iter().find_map(|&(r, col, sel_anchor)| {
                (r == line_idx)
                    .then_some(sel_anchor)
                    .flatten()
                    .map(|anchor| per_cursor_selection_range(anchor, col, line_len))
            });
            (sel, false)
        }
        _ => (None, false),
    }
}

/// Convenience wrapper for unfiltered row coordinates (`start_row`, `buf.cursor_row`, `line_idx`).
#[cfg_attr(not(test), allow(dead_code))]
fn compute_visual_selection(
    mode: &Mode,
    buf: &DirectoryBuffer,
    line_idx: usize,
    line_len: usize,
    is_active: bool,
    is_current_dir: bool,
) -> (Option<std::ops::Range<usize>>, bool) {
    let start_vis = match mode {
        Mode::Visual { start_row, .. } => Some(*start_row),
        _ => None,
    };
    compute_visual_selection_at(
        mode,
        buf,
        line_idx,
        line_idx,
        start_vis,
        buf.cursor_row,
        line_len,
        is_active,
        is_current_dir,
    )
}

/// Replace control characters (tabs, newlines, raw escapes) with a safe space for rendering.
fn sanitize_display_char(c: char) -> char {
    if c.is_control() { ' ' } else { c }
}

/// Sanitize a string for single-row terminal output, borrowing without allocating when clean.
fn sanitize_display_str(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.chars().any(char::is_control) {
        std::borrow::Cow::Borrowed(s)
    } else {
        std::borrow::Cow::Owned(s.chars().map(sanitize_display_char).collect())
    }
}

/// Approximate terminal cell width of a single Unicode character (0 for combining, 2 for wide/emoji, 1 otherwise).
fn char_display_width(c: char) -> usize {
    if c.is_control()
        || matches!(
            c as u32,
            0x0300..=0x036F
                | 0x1AB0..=0x1AFF
                | 0x1DC0..=0x1DFF
                | 0x200B..=0x200D
                | 0x20D0..=0x20FF
                | 0xFE00..=0xFE0F
                | 0xFE20..=0xFE2F
                | 0xFEFF
        )
    {
        0
    } else if matches!(
        c as u32,
        0x1100..=0x115F
            | 0x2329..=0x232A
            | 0x2E80..=0x303E
            | 0x3040..=0xA4CF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE1F
            | 0xFE30..=0xFE6F
            | 0xFF01..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x3FFFD
    ) {
        2
    } else {
        1
    }
}

/// Compute the terminal column display width of `s`.
fn str_display_width(s: &str) -> usize {
    s.chars().map(char_display_width).sum()
}

/// Safely truncate string to at most `max_cols` terminal display columns (avoiding byte-splitting panics).
fn safe_truncate(s: &str, max_cols: usize) -> &str {
    let mut used = 0usize;
    for (byte_idx, c) in s.char_indices() {
        let w = char_display_width(c);
        if used + w > max_cols {
            return &s[..byte_idx];
        }
        used += w;
    }
    s
}

/// Safely format string to exact terminal display column width with space padding or safe truncation.
fn safe_pad_truncate(s: &str, width: usize) -> String {
    let clean = sanitize_display_str(s);
    let truncated = safe_truncate(&clean, width);
    let used = str_display_width(truncated);
    format!("{}{}", truncated, " ".repeat(width.saturating_sub(used)))
}

/// Clamp line-number + icon column prefix so narrow panes never overflow `col_width`.
fn fit_column_prefix<'a>(
    line_num: &'a str,
    icon: &'a str,
    col_width: usize,
) -> (&'a str, &'a str, usize) {
    let shown_num = safe_truncate(line_num, col_width);
    let num_w = str_display_width(shown_num);
    let shown_icon = safe_truncate(icon, col_width.saturating_sub(num_w));
    let total_w = num_w + str_display_width(shown_icon);
    (shown_num, shown_icon, total_w)
}

/// Wrap `s` into lines whose display width is at most `max_cols`, neutralizing control characters.
fn wrap_display_str(s: &str, max_cols: usize) -> Vec<String> {
    let cap = max_cols.max(1);
    let mut lines = Vec::new();
    let mut cur = String::new();
    let mut used = 0usize;

    for raw_ch in s.chars() {
        let ch = sanitize_display_char(raw_ch);
        let w = char_display_width(ch);
        if used + w > cap && !cur.is_empty() {
            lines.push(std::mem::take(&mut cur));
            used = 0;
        }
        cur.push(ch);
        used += w;
    }

    if cur.is_empty() && lines.is_empty() {
        lines.push(String::new());
    } else if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

/// Wrapped layout computed for `Mode::InfoModal` at the current terminal size.
struct InfoModalLayout {
    box_w: usize,
    inner_h: usize,
    lines: Vec<(String, String, PropertyTone)>,
}

/// Compute wrapped layout for `Mode::InfoModal` at terminal size `(width, height)`.
fn info_modal_layout(
    props: &FileProperties,
    width: u16,
    height: u16,
) -> Option<InfoModalLayout> {
    let box_w = (width.saturating_sub(6)).min(84) as usize;
    if box_w < 28 || height < 8 {
        return None;
    }
    let inner_w = box_w - 2;
    let label_w = props
        .rows
        .iter()
        .map(|r| str_display_width(&r.label))
        .max()
        .unwrap_or(6)
        .clamp(6, 14);
    let prefix_w = 1 + label_w + 2; // " <label>: "
    let val_w = inner_w.saturating_sub(prefix_w + 1).max(8);
    let cont_prefix = " ".repeat(prefix_w);

    let mut wrapped = Vec::new();
    for row in &props.rows {
        let lbl = safe_pad_truncate(&row.label, label_w);
        let first_prefix = format!(" {}: ", lbl);
        for (idx, seg) in wrap_display_str(&row.value, val_w).into_iter().enumerate() {
            let prefix = if idx == 0 {
                first_prefix.clone()
            } else {
                cont_prefix.clone()
            };
            wrapped.push((prefix, seg, row.tone));
        }
    }

    let max_box_h = (height.saturating_sub(2) as usize).max(6);
    let box_h = (wrapped.len() + 4).min(max_box_h).max(6);
    let inner_h = box_h - 4;
    Some(InfoModalLayout {
        box_w,
        inner_h,
        lines: wrapped,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::PropertyRow;

    #[test]
    fn test_display_width_padding_handles_emojis_without_overflow() {
        let title = " 📂 my_folder";
        let padded = safe_pad_truncate(title, 10);
        assert_eq!(str_display_width(&padded), 10);

        let header = " 📁 /home/user/projects";
        let trunc = safe_truncate(header, 12);
        assert!(str_display_width(trunc) <= 12);
    }

    #[test]
    fn test_wide_char_h_scroll_keeps_cursor_inside_column() {
        // 6 wide emojis occupy 12 display columns while len == 6 < max_text_cols == 8
        let chars: Vec<char> = "🦀🦀🦀🦀🦀🦀".chars().collect();
        let h_scroll = compute_h_scroll(&chars, 5, 8, false);
        assert!(h_scroll > 0);
        let before_w: usize = chars[h_scroll..5]
            .iter()
            .map(|&c| char_display_width(c))
            .sum();
        assert!(before_w + 2 <= 8);

        // Insert mode at end-of-line (cursor_col == 6, trailing cursor cell width 1)
        let ins_scroll = compute_h_scroll(&chars, 6, 8, true);
        let ins_before_w: usize = chars[ins_scroll..6]
            .iter()
            .map(|&c| char_display_width(c))
            .sum();
        assert!(ins_before_w < 8);
    }

    #[test]
    fn test_visual_selection_excludes_dot_entry() {
        let mut buf = DirectoryBuffer::load(
            &std::env::current_dir().unwrap(),
            true,
            true,
        )
        .unwrap();
        buf.cursor_row = 0;
        let mode = Mode::Visual {
            start_row: 0,
            start_col: 0,
            line_wise: true,
        };
        assert_eq!(
            compute_visual_selection(&mode, &buf, 0, 1, true, true),
            (None, false)
        );

        let mc_mode = Mode::Multicursor {
            anchor_row: 0,
            cursors: vec![(0, 2, Some(0)), (1, 3, Some(1)), (2, 2, None)],
            primary_idx: 1,
            dollar_end: false,
            target_col: 3,
        };
        assert_eq!(
            compute_visual_selection(&mc_mode, &buf, 0, 1, true, true),
            (None, false)
        );
        assert_eq!(
            compute_visual_selection(&mc_mode, &buf, 1, 8, true, false),
            (Some(1..4), false)
        );
        assert_eq!(
            compute_visual_selection(&mc_mode, &buf, 2, 8, true, false),
            (None, false)
        );
    }

    #[test]
    fn test_info_modal_layout_wraps_wide_paths_and_scrolls_short_terminals() {
        let props = FileProperties {
            title: " File Properties ".to_string(),
            rows: vec![
                PropertyRow {
                    label: "Name".to_string(),
                    value: "🦀🦀🦀🦀🦀_very_long_filename.txt".to_string(),
                    tone: PropertyTone::Normal,
                },
                PropertyRow {
                    label: "Path".to_string(),
                    value: "/a/very/deep/directory/hierarchy/with/many/segments/to/force/wrapping/on/narrow/screens/file.txt".to_string(),
                    tone: PropertyTone::Normal,
                },
                PropertyRow {
                    label: "Size".to_string(),
                    value: "2.00 KiB (2,048 bytes)".to_string(),
                    tone: PropertyTone::Normal,
                },
            ],
        };

        let layout = info_modal_layout(&props, 50, 10).unwrap();
        assert_eq!(layout.box_w, 44);
        assert!(layout.lines.len() > layout.inner_h);
        let inner_w = layout.box_w - 2;
        for (prefix, val, _) in &layout.lines {
            assert!(
                str_display_width(prefix) + str_display_width(val) <= inner_w,
                "Row overflowed inner_w={}: '{}' + '{}'",
                inner_w,
                prefix,
                val
            );
        }

        // Too-small terminals safely skip rendering without underflow
        assert!(info_modal_layout(&props, 25, 10).is_none());
        assert!(info_modal_layout(&props, 50, 7).is_none());

        // Narrow 4-pane column prefixes stay strictly within col_width
        for w in 0..=10 {
            let (n, ic, used) = fit_column_prefix("1000 ", "📁 ", w);
            assert!(used <= w);
            assert_eq!(str_display_width(n) + str_display_width(ic), used);
        }
    }

    #[test]
    fn test_modal_rendering_synchronized_and_clips_occluded_columns() {
        let temp_dir = std::env::temp_dir().join(format!(
            "euler_modal_render_clip_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        for i in 0..16 {
            let pad = "a".repeat(58);
            let name = format!("{:02}_OCCLUDED_CENTRE_MARKER_{}_R{:02}", i, pad, i);
            std::fs::write(temp_dir.join(name), "x").unwrap();
        }

        let mut buf = DirectoryBuffer::load(&temp_dir, true, true).unwrap();
        buf.cursor_row = 1;
        let bookmarks = Bookmarks::default();
        let mut term = Terminal::headless_with_size(100, 28);

        // 1. Initial Normal frame is wrapped in BeginSynchronizedUpdate / Hide / EndSynchronizedUpdate
        {
            let mut groups = [RenderGroup {
                columns: std::slice::from_mut(&mut buf),
                active_col: 0,
                view_offset: 0,
                budget: 4,
                is_active_group: true,
            }];
            term.render(
                &mut groups,
                0,
                &Mode::Normal,
                None,
                None,
                &bookmarks,
                temp_dir.as_path(),
                None,
                None,
                0,
            )
            .unwrap();
        }
        let normal_bytes = String::from_utf8_lossy(term.last_frame_bytes()).into_owned();
        assert!(normal_bytes.starts_with("\x1b[?2026h\x1b[?25l"));
        assert!(normal_bytes.ends_with("\x1b[?2026l"));
        assert!(normal_bytes.contains("OCCLUDED_CENTRE_MARKER"));

        // 2. Re-rendering with ConfirmOpenModal skips cells covered by the modal box and does not clear screen
        let modal_mode = Mode::ConfirmOpenModal {
            path: temp_dir.join("app.bin"),
            reason: "ELF binary".to_string(),
            editor: "nvim".to_string(),
            opener: "xdg-open".to_string(),
            selected: 0,
        };
        let rect = active_modal_rect(&modal_mode, None, 100, 28).unwrap();
        assert_eq!(rect, ModalRect { x0: 8, y0: 8, x1: 92, y1: 20 });

        for _ in 0..3 {
            let mut groups = [RenderGroup {
                columns: std::slice::from_mut(&mut buf),
                active_col: 0,
                view_offset: 0,
                budget: 4,
                is_active_group: true,
            }];
            term.render(
                &mut groups,
                0,
                &modal_mode,
                None,
                None,
                &bookmarks,
                temp_dir.as_path(),
                None,
                Some("Cancelled opening file"),
                0,
            )
            .unwrap();

            let modal_frame = String::from_utf8_lossy(term.last_frame_bytes()).into_owned();
            assert!(modal_frame.starts_with("\x1b[?2026h\x1b[?25l"));
            assert!(modal_frame.ends_with("\x1b[?2026l"));
            assert!(!modal_frame.contains("\x1b[2J"));
            assert!(modal_frame.contains("Confirm Opening Non-Text File"));

            // Row y=10 (file index 8, buffer line index 8) lies inside ConfirmOpenModal y0=8..y1=20,
            // so its occluded middle marker must never be painted behind the modal, while row 0 (y=2) IS painted.
            assert!(modal_frame.contains("00_OCCLUDED_CENTRE_MARKER_"));
            assert!(!modal_frame.contains("07_OCCLUDED_CENTRE_MARKER_"));
            assert!(modal_frame.contains("R07"));
        }

        // 3. ClippedRowWriter handles wide characters straddling both modal edges cleanly
        let mut clip_out = Vec::new();
        let style = LineStyle {
            fg: Some(Color::White),
            bg: None,
            bold: false,
            underline: false,
        };
        let mut writer = ClippedRowWriter::new(&mut clip_out, 5, 10, Some((6, 10)));
        // "🦀" at x=5..7 straddles mx0=6, "🦀" at x=9..11 straddles mx1=10
        writer.write_str("🦀ab🦀Z", style).unwrap();
        writer.finish().unwrap();
        let clip_str = String::from_utf8_lossy(&clip_out).into_owned();
        assert!(!clip_str.contains('🦀'));
        assert!(!clip_str.contains('a'));
        assert!(!clip_str.contains('b'));
        assert!(clip_str.contains('Z'));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_plan_modal_renders_permanent_trash_deletion_warning() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_trash_modal_ui_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        let trash_files = temp_dir.join("Trash/files");
        let regular_dir = temp_dir.join("regular");
        std::fs::create_dir_all(&trash_files).unwrap();
        std::fs::create_dir_all(&regular_dir).unwrap();

        let mut buf = DirectoryBuffer::load(&trash_files, true, true).unwrap();
        let bookmarks = Bookmarks::default();
        let mut term = Terminal::headless_with_size(100, 28);

        // 1. Trash deletion plan shows permanent deletion warning banner + [PERM] badge
        let trash_plan = FsPlan {
            actions: vec![FsAction::Delete {
                path: trash_files.join("old_report.pdf"),
                is_dir: false,
            }],
        };
        {
            let mut groups = [RenderGroup {
                columns: std::slice::from_mut(&mut buf),
                active_col: 0,
                view_offset: 0,
                budget: 4,
                is_active_group: true,
            }];
            term.render(
                &mut groups,
                0,
                &Mode::ConfirmModal { scroll: 0 },
                Some(&trash_plan),
                None,
                &bookmarks,
                &trash_files,
                None,
                None,
                1,
            )
            .unwrap();
        }
        let trash_frame = String::from_utf8_lossy(term.last_frame_bytes()).into_owned();
        assert!(trash_frame.contains("WARNING: Permanent Deletion from Trash (:w)"));
        assert!(trash_frame.contains("Deleting from Trash is PERMANENT and cannot be undone"));
        assert!(trash_frame.contains("- DELETE [PERM]"));
        assert!(trash_frame.contains("old_report.pdf"));

        // DiffModal (:d) also displays permanent trash deletion warning
        {
            let mut groups = [RenderGroup {
                columns: std::slice::from_mut(&mut buf),
                active_col: 0,
                view_offset: 0,
                budget: 4,
                is_active_group: true,
            }];
            term.render(
                &mut groups,
                0,
                &Mode::DiffModal { scroll: 0 },
                Some(&trash_plan),
                None,
                &bookmarks,
                &trash_files,
                None,
                None,
                1,
            )
            .unwrap();
        }
        let diff_frame = String::from_utf8_lossy(term.last_frame_bytes()).into_owned();
        assert!(diff_frame.contains("[PERMANENT TRASH DELETE]"));
        assert!(diff_frame.contains("Deleting from Trash is PERMANENT and cannot be undone"));

        // 2. Regular (non-Trash) deletion shows standard confirmation without permanent Trash warning
        let normal_plan = FsPlan {
            actions: vec![FsAction::Delete {
                path: regular_dir.join("temp.txt"),
                is_dir: false,
            }],
        };
        {
            let mut groups = [RenderGroup {
                columns: std::slice::from_mut(&mut buf),
                active_col: 0,
                view_offset: 0,
                budget: 4,
                is_active_group: true,
            }];
            term.render(
                &mut groups,
                0,
                &Mode::ConfirmModal { scroll: 0 },
                Some(&normal_plan),
                None,
                &bookmarks,
                &trash_files,
                None,
                None,
                1,
            )
            .unwrap();
        }
        let normal_frame = String::from_utf8_lossy(term.last_frame_bytes()).into_owned();
        assert!(normal_frame.contains("Confirm Filesystem Changes Across Directories (:w)"));
        assert!(!normal_frame.contains("PERMANENT"));
        assert!(!normal_frame.contains("[PERM]"));

        // Scrolling bounds account for the 2-row permanent deletion warning banner cleanly
        assert_eq!(
            term.plan_modal_max_scroll_with_warning(30, true),
            term.plan_modal_max_scroll(30) + 2
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_archive_choice_gapless_compact_modals_and_control_char_sanitization() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_ui_audit_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let weird_file = temp_dir.join("ok.txt");
        std::fs::write(&weird_file, "ok").unwrap();

        let mut buf = DirectoryBuffer::load(&temp_dir, true, true).unwrap();
        // Inject control/escape characters into a display buffer line to verify unclipped ClipRowWriter + modals sanitize them
        let mut esc_line = crate::buffer::BufferLine::new_empty();
        esc_line.text = "bad\x1b[31m\nname.txt".to_string();
        buf.lines.push(esc_line);

        let bookmarks = Bookmarks::default();
        let mut term = Terminal::headless_with_size(90, 26);

        // 1. ArchiveChoiceModal fills every single row inside rect (height matches drawn rows)
        let arch_rect = archive_choice_modal_rect(90, 26).unwrap();
        assert_eq!(arch_rect.y1 - arch_rect.y0, 10);
        let mismatch_plan = FsPlan {
            actions: vec![FsAction::ArchiveMismatch {
                from: temp_dir.join("a\n\x1b[31m.zip"),
                to: temp_dir.join("a.tar.gz"),
                from_format: crate::engine::ArchiveFormat::Zip,
                to_format: crate::engine::ArchiveFormat::TarGz,
                remove_source: true,
            }],
        };
        {
            let mut groups = [RenderGroup {
                columns: std::slice::from_mut(&mut buf),
                active_col: 0,
                view_offset: 0,
                budget: 4,
                is_active_group: true,
            }];
            term.render(
                &mut groups,
                0,
                &Mode::ArchiveChoiceModal {
                    selected: 0,
                    force: false,
                },
                Some(&mismatch_plan),
                None,
                &bookmarks,
                temp_dir.as_path(),
                None,
                Some("err\x1b[31m\nmsg"),
                0,
            )
            .unwrap();
        }
        let frame = String::from_utf8_lossy(term.last_frame_bytes()).into_owned();
        // No raw CSI red color injection from filenames or status messages
        assert!(!frame.contains("\x1b[31m"));
        assert!(frame.contains("Archive Format Mismatch Warning"));
        assert!(frame.contains("err"));

        // 2. ConfirmOpenModal keeps all [y]/[o]/[n] choices visible even at tight terminal height = 8
        let mut tight_term = Terminal::headless_with_size(80, 8);
        {
            let mut groups = [RenderGroup {
                columns: std::slice::from_mut(&mut buf),
                active_col: 0,
                view_offset: 0,
                budget: 4,
                is_active_group: true,
            }];
            tight_term
                .render(
                    &mut groups,
                    0,
                    &Mode::ConfirmOpenModal {
                        path: weird_file.clone(),
                        reason: "binary".to_string(),
                        editor: "nvim".to_string(),
                        opener: "xdg-open".to_string(),
                        selected: 2,
                    },
                    None,
                    None,
                    &bookmarks,
                    temp_dir.as_path(),
                    None,
                    None,
                    0,
                )
                .unwrap();
        }
        let tight_frame = String::from_utf8_lossy(tight_term.last_frame_bytes()).into_owned();
        assert!(tight_frame.contains("[y] Open in nvim anyway"));
        assert!(tight_frame.contains("[o] Open with xdg-open"));
        assert!(tight_frame.contains("[n] Cancel"));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_bookmark_sanitization_and_footer_widths() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_bm_ui_reg_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let mut bm = crate::bookmarks::Bookmarks::default();
        bm.files.push(temp_dir.join("a\x1b[31mbad\nname.txt"));
        let buf = DirectoryBuffer::load(&temp_dir, true, true).unwrap();
        let mut cols = vec![buf];
        let mut groups = vec![RenderGroup {
            columns: &mut cols,
            active_col: 0,
            view_offset: 0,
            budget: 4,
            is_active_group: true,
        }];
        let mut term = Terminal::headless_with_size(120, 28);
        let mode = Mode::BookmarkModal {
            tab: crate::bookmarks::BookmarkTab::Files,
            selected: 0,
            scroll: 0,
            pending_prefix: None,
        };
        term.render(
            &mut groups,
            0,
            &mode,
            None,
            None,
            &bm,
            temp_dir.as_path(),
            None,
            None,
            0,
        )
        .unwrap();
        let frame = String::from_utf8_lossy(term.last_frame_bytes()).into_owned();
        assert!(!frame.contains("\x1b[31m"));
        assert!(frame.contains("[Enter] Parent"));
        assert!(frame.contains("[q/Esc] Close"));
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
