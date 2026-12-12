//! Terminal lifecycle and multi-column buffered rendering engine.

use super::theme::Theme;
use crate::bookmarks::Bookmarks;
use crate::buffer::{DirectoryBuffer, FilteredRow};
use crate::engine::{archive::strip_archive_extension, FindEntryKind, FindFilter, FindSession, FsPlan};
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
        disable_raw_mode, enable_raw_mode, Clear, ClearType, EnterAlternateScreen,
        LeaveAlternateScreen,
    },
};
use std::io::{stdout, BufWriter, Stdout, Write};

pub(crate) const HELP_LINES: &[&str] = &[
    " Navigation & Column Panes",
    "   h / l / Enter     Parent dir / Enter or $EDITOR (confirms binary/PDF) / xdg-open",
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
    "   zk                Flash jump across visible panes (<Enter>=1st, Esc=cancel)",
    "   gf / gd / gs      Fuzzy find Files / Folders / All (:find [query])",
    "   Finder Keys       Ctrl-n/p move, Tab/Ctrl-t type, Ctrl-h hidden, Ctrl-o open",
    "",
    " Editing, Clipboard & Global Undo",
    "   i / a / I / A     Insert before / after / start / end of filename",
    "   o / O             New blank line below / above (trailing / creates dir)",
    "   cw / cc / C / r   Change word / line / to end / replace char under cursor",
    "   dd / D / x        Cut line (move/trash) / delete to end / delete char",
    "   yy / p / P        Yank line / paste below (or after) / paste above (before)",
    "   u / Ctrl-r        Global Undo / Redo across panes, edits & disk commits",
    "   Insert Keys       Backspace, Del, Ctrl-w (word), Ctrl-u (clear), Esc",
    "",
    " Visual (v / V) & Multicursor (Ctrl-v / MultiInsert)",
    "   v / V             Char-wise slice (single line) / Line-wise selection",
    "   Visual Keys       h/l (in v), w/e/b/0/$/f/F/t/T/n/N, o swap, d/x/c/s/y",
    "   Ctrl-v            Independent per-row cursors (j/k/gg/G, v sel, o swap)",
    "   Multicursor Ops   w/e/b/0/$/h/l/f/F/t/T/n/N, i/a/I/A, dd/cc/d<m>/c<m>/r/x/D/C",
    "   MultiInsert       Typed chars, Backspace, Del, Ctrl-w, Ctrl-u edit all rows",
    "",
    " Openers, Archives & Subshells",
    "   m / gb / :bm      Toggle bookmark (dir/file) / Open separated Bookmark Menu",
    "   g. / gi / gx / go Dotfiles / properties / xdg-open / prompt custom program",
    "   gt / :sh / :shell Open interactive $SHELL in active dir (sets EULER_LEVEL)",
    "   :!<cmd> / :!      Run shell command in active dir / open interactive shell",
    "   Archives          Rename/copy archive ext to extract/compress/convert ([1/2/r])",
    "",
    " Commands (:) & Modals",
    "   :trash / :tr      Open XDG Trash (Trash/files) in a split workspace pane",
    "   :d / :diff        Preview pending filesystem plan (j/k scroll, w apply)",
    "   :w / :write / :w! Apply changes (prompts on delete if confirm_diff; ! skips)",
    "   :wq / :x          Save all dirty directories and quit",
    "   :q / :quit / :q!  Quit Euler (warns if dirty) / Force quit discarding edits",
    "   :set [no]cul      Toggle cursorline highlight (:set [no]cursorline)",
    "   :h / :help        Open this cheatsheet (j/k/Ctrl-d/u/g/G scroll, Esc/q close)",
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

/// Terminal wrapper managing raw mode, alternate screen, buffered ANSI output, and modal rendering.
pub struct Terminal {
    stdout: BufWriter<Stdout>,
    pub theme: Theme,
    is_active: bool,
    is_headless: bool,
    pub cursorline: bool,
    last_size: (u16, u16),
}

impl Terminal {
    /// Initialize the terminal into raw mode, alternate screen, and buffered I/O.
    pub fn init() -> Result<Self> {
        enable_raw_mode()?;
        let mut raw_stdout = stdout();
        execute!(raw_stdout, EnterAlternateScreen, Hide, Clear(ClearType::All))?;
        raw_stdout.flush()?;

        let stdout = BufWriter::with_capacity(64 * 1024, raw_stdout);
        let size = crossterm::terminal::size().unwrap_or((80, 24));

        Ok(Self {
            stdout,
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
        Self {
            stdout: BufWriter::new(stdout()),
            theme: Theme::default(),
            is_active: false,
            is_headless: true,
            cursorline: true,
            last_size: (80, 24),
        }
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
            let _ = execute!(self.stdout, Show, LeaveAlternateScreen);
            let _ = self.stdout.flush();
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
            execute!(self.stdout, EnterAlternateScreen, Hide, Clear(ClearType::All))?;
            self.stdout.flush()?;
            self.is_active = true;
        }
        Ok(())
    }

    /// Restore terminal to normal settings on exit.
    pub fn restore(&mut self) -> Result<()> {
        if self.is_active {
            self.is_active = false;
            let _ = disable_raw_mode();
            let _ = execute!(self.stdout, Show, LeaveAlternateScreen);
            let _ = self.stdout.flush();
        }
        Ok(())
    }

    /// Get current terminal dimensions (width, height).
    pub fn size(&self) -> (u16, u16) {
        crossterm::terminal::size().unwrap_or((80, 24))
    }

    /// Maximum valid scroll offset for the diff/confirm modal at the current terminal height.
    pub fn plan_modal_max_scroll(&self, item_count: usize) -> usize {
        let (_, height) = self.size();
        let box_h = (height.saturating_sub(6)).min(24) as usize;
        let list_h = box_h.saturating_sub(4).max(1);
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

    /// Render multi-column view (up to 4 directories in a row like mini.files).
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        groups: &mut [RenderGroup<'_>],
        active_group: usize,
        mode: &Mode,
        pending_plan: Option<&FsPlan>,
        find_session: Option<&FindSession>,
        bookmarks: &Bookmarks,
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

        // 2. Draw Multi-Group / Multi-Column Panes (up to 4 panes across open `:e` groups)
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
                    self.draw_plan_modal(
                        plan,
                        *scroll,
                        " Confirm Filesystem Changes Across Directories (:w) ",
                        " [y / Enter] Apply all changes     [n / Esc] Cancel ",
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
                    let title = format!(
                        " Pending Diff & Changes (:d) — {} action{} ",
                        plan.len(),
                        plural
                    );
                    self.draw_plan_modal(
                        plan,
                        *scroll,
                        &title,
                        " [j/k] Scroll   [w] Apply (:w)   [q / Esc / Enter] Close ",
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
                let max_col_x = active_col_x as usize
                    + active_prefix_cols
                    + active_max_text_cols.saturating_sub(1);
                let cursor_x = (active_col_x as usize + active_prefix_cols + visible_chars)
                    .min(max_col_x)
                    .min(width.saturating_sub(1) as usize) as u16;
                let cursor_y = content_start_row
                    + 1
                    + (active_cursor_vis_row.saturating_sub(active.scroll_offset)) as u16;
                queue!(self.stdout, Show, MoveTo(cursor_x, cursor_y))?;
            }
            Mode::Command { input } => {
                let cursor_x = (1 + str_display_width(input)).min(width.saturating_sub(1) as usize) as u16;
                queue!(self.stdout, Show, MoveTo(cursor_x, cmd_row))?;
            }
            Mode::Search { input } => {
                let cursor_x = (1 + str_display_width(input)).min(width.saturating_sub(1) as usize) as u16;
                queue!(self.stdout, Show, MoveTo(cursor_x, cmd_row))?;
            }
            Mode::Flash { input, .. } => {
                let prompt_len = "Flash: ".len();
                let cursor_x = (prompt_len + str_display_width(input))
                    .min(width.saturating_sub(1) as usize) as u16;
                queue!(self.stdout, Show, MoveTo(cursor_x, cmd_row))?;
            }
            Mode::OpenWith { input } => {
                let prompt_len = "Open with: ".len();
                let cursor_x = (prompt_len + str_display_width(input))
                    .min(width.saturating_sub(1) as usize) as u16;
                queue!(self.stdout, Show, MoveTo(cursor_x, cmd_row))?;
            }
            Mode::FindModal { .. } => {
                if let Some((cx, cy)) = find_cursor_pos {
                    queue!(self.stdout, Show, MoveTo(cx, cy))?;
                } else {
                    queue!(self.stdout, Hide)?;
                }
            }
            _ => {
                queue!(self.stdout, Hide)?;
            }
        }

        self.stdout.flush()?;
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

        let title = format!(" 📁 {}{}", active_dir.display(), dirty_str);
        let pane_info = if total_groups > 1 {
            format!(
                "Group {}/{} · Pane {}/{} ",
                active_group + 1,
                total_groups,
                active_col + 1,
                total_cols
            )
        } else {
            format!("Pane {}/{} ", active_col + 1, total_cols)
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
            queue!(self.stdout, MoveTo(col_x, start_row))?;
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
                let total = buf.lines.iter().filter(|l| !l.is_current_dir).count();
                format!(" [/{} {}/{}]", pat, matched, total)
            } else {
                String::new()
            };
            let dirty_mark = if buf.is_dirty() { " [+]" } else { "" };
            let title = format!("{} 📂 {}{}{}", group_tag, folder_name, filter_badge, dirty_mark);

            if is_active {
                queue!(
                    self.stdout,
                    SetBackgroundColor(Color::DarkCyan),
                    SetForegroundColor(Color::White)
                )?;
            } else {
                queue!(
                    self.stdout,
                    SetBackgroundColor(Color::DarkGrey),
                    SetForegroundColor(Color::White)
                )?;
            }
            let padded_title = safe_pad_truncate(&title, col_width as usize);
            queue!(self.stdout, Print(&padded_title), ResetColor)?;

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

                queue!(self.stdout, MoveTo(col_x, screen_y))?;

                if vis_idx >= visible_len {
                    queue!(
                        self.stdout,
                        SetForegroundColor(Color::DarkGrey),
                        Print("~"),
                        Print(" ".repeat((col_width as usize).saturating_sub(1))),
                        ResetColor
                    )?;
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

                if apply_cursorline {
                    queue!(
                        self.stdout,
                        SetBackgroundColor(self.theme.cursor_line_bg),
                        SetForegroundColor(Color::Yellow),
                        SetAttribute(Attribute::Bold),
                        Print(shown_num)
                    )?;
                } else {
                    queue!(
                        self.stdout,
                        SetForegroundColor(self.theme.line_number_color),
                        Print(shown_num),
                        ResetColor
                    )?;
                }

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

                if !shown_icon.is_empty() {
                    if apply_cursorline {
                        queue!(
                            self.stdout,
                            SetBackgroundColor(self.theme.cursor_line_bg),
                            SetForegroundColor(item_color),
                            Print(shown_icon)
                        )?;
                    } else {
                        queue!(self.stdout, SetForegroundColor(item_color), Print(shown_icon))?;
                    }
                }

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

                self.draw_line_text(
                    &chars,
                    buf.cursor_col,
                    h_scroll,
                    is_active,
                    is_cursor_row,
                    apply_cursorline,
                    visual_sel,
                    visual_line_wise,
                    multi_cursor_col,
                    &flash_on_line,
                    filter_hits,
                    mode,
                    item_color,
                    max_text_cols,
                )?;
            }

            // Draw vertical separator on the right (use distinct divider across different ':e' groups)
            if v_idx + 1 < num_visible {
                let next_group = flat_panes[v_idx + 1].0;
                let (sep_ch, sep_fg) = if next_group != g_idx {
                    ("║", self.theme.border_color)
                } else {
                    ("│", Color::DarkGrey)
                };
                let sep_x = col_x + col_width;
                for row_y in start_row..start_row + content_height as u16 {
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

    /// Unified character-by-character renderer for buffer lines across Normal, Visual, Multicursor, MultiInsert, Flash, and inactive panes.
    #[allow(clippy::too_many_arguments)]
    fn draw_line_text(
        &mut self,
        chars: &[char],
        cursor_col: usize,
        h_scroll: usize,
        is_active: bool,
        is_cursor_row: bool,
        apply_cursorline: bool,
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
            Some(self.theme.cursor_line_bg)
        } else if !is_active && is_cursor_row {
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
                queue!(
                    self.stdout,
                    SetBackgroundColor(bg),
                    SetForegroundColor(Color::Black),
                    SetAttribute(Attribute::Bold),
                    Print(" "),
                    SetAttribute(Attribute::Reset),
                    ResetColor
                )?;
                printed_cols = 1;
            }
        } else {
            for (c_idx, &raw_ch) in chars.iter().enumerate().skip(h_scroll) {
                let ch = sanitize_display_char(raw_ch);
                // Flash jump label badge takes highest visual priority at char_col + match_len
                let label_here = flash_matches.iter().find_map(|m| {
                    let lbl = m.label?;
                    let badge_pos = if m.char_col + m.match_len < chars.len() {
                        m.char_col + m.match_len
                    } else {
                        chars.len().saturating_sub(1)
                    };
                    (c_idx == badge_pos).then_some(lbl)
                });
                let ch_w = if label_here.is_some() {
                    1
                } else {
                    char_display_width(ch)
                };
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

                if let Some(lbl) = label_here {
                    queue!(
                        self.stdout,
                        SetBackgroundColor(Color::Magenta),
                        SetForegroundColor(Color::White),
                        SetAttribute(Attribute::Bold),
                        Print(lbl),
                        SetAttribute(Attribute::Reset),
                        ResetColor
                    )?;
                } else if is_cursor_char || is_secondary_cursor {
                    let bg = if is_cursor_char {
                        Color::Yellow
                    } else {
                        Color::Green
                    };
                    queue!(
                        self.stdout,
                        SetBackgroundColor(bg),
                        SetForegroundColor(Color::Black),
                        SetAttribute(Attribute::Bold),
                        Print(ch),
                        SetAttribute(Attribute::Reset),
                        ResetColor
                    )?;
                } else if in_flash_match {
                    queue!(
                        self.stdout,
                        SetForegroundColor(Color::Cyan),
                        SetAttribute(Attribute::Bold),
                        SetAttribute(Attribute::Underlined),
                        Print(ch),
                        SetAttribute(Attribute::Reset),
                        ResetColor
                    )?;
                } else if in_visual {
                    queue!(
                        self.stdout,
                        SetBackgroundColor(Color::DarkMagenta),
                        SetForegroundColor(Color::White),
                        Print(ch),
                        ResetColor
                    )?;
                } else if in_filter_match {
                    if let Some(bg) = base_bg {
                        queue!(self.stdout, SetBackgroundColor(bg))?;
                    } else {
                        queue!(self.stdout, SetBackgroundColor(Color::Reset))?;
                    }
                    let fg = if apply_cursorline {
                        Color::Yellow
                    } else {
                        Color::Cyan
                    };
                    queue!(
                        self.stdout,
                        SetForegroundColor(fg),
                        SetAttribute(Attribute::Bold),
                        Print(ch),
                        SetAttribute(Attribute::NoBold),
                        ResetColor
                    )?;
                } else {
                    if let Some(bg) = base_bg {
                        queue!(self.stdout, SetBackgroundColor(bg))?;
                    } else {
                        queue!(self.stdout, SetBackgroundColor(Color::Reset))?;
                    }
                    if apply_cursorline {
                        queue!(self.stdout, SetAttribute(Attribute::Bold))?;
                    }
                    queue!(
                        self.stdout,
                        SetForegroundColor(item_color),
                        Print(ch),
                        SetAttribute(Attribute::Reset),
                        ResetColor
                    )?;
                }
                printed_cols += ch_w;
            }

            if !is_cursor_row
                && let Some(mc) = multi_cursor_col
                && mc >= chars.len()
                && printed_cols < max_text_cols
            {
                queue!(
                    self.stdout,
                    SetBackgroundColor(Color::Green),
                    SetForegroundColor(Color::Black),
                    SetAttribute(Attribute::Bold),
                    Print(" "),
                    SetAttribute(Attribute::Reset),
                    ResetColor
                )?;
                printed_cols += 1;
            }
        }

        let pad = max_text_cols.saturating_sub(printed_cols);
        if pad > 0 {
            if visual_line_wise {
                queue!(
                    self.stdout,
                    SetBackgroundColor(Color::DarkMagenta),
                    Print(" ".repeat(pad)),
                    ResetColor
                )?;
            } else if apply_cursorline {
                queue!(
                    self.stdout,
                    SetBackgroundColor(self.theme.cursor_line_bg),
                    Print(" ".repeat(pad)),
                    ResetColor
                )?;
            } else {
                queue!(self.stdout, ResetColor, Print(" ".repeat(pad)))?;
            }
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
                let shown = safe_truncate(input, w.saturating_sub(1));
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
                let shown = safe_truncate(input, w.saturating_sub(1));
                let input_w = str_display_width(shown);
                let raw_info = if let Some((_, rows)) = active_filter {
                    let matched = rows
                        .iter()
                        .filter(|r| !active_buffer.lines[r.line_idx].is_current_dir)
                        .count();
                    format!("  ({} matches)", matched)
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
                let shown_input = safe_truncate(input, w.saturating_sub(prompt_w));
                let input_w = str_display_width(shown_input);
                let raw_info = if input.is_empty() {
                    String::new()
                } else {
                    format!("  ({} matches)", matches.len())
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
                let shown = safe_truncate(input, w.saturating_sub(prompt.len()));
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
                    let is_error = msg.starts_with("Error:")
                        || msg.starts_with("Failed")
                        || msg.starts_with("Opener error");
                    let color = if is_error { Color::Red } else { Color::Yellow };
                    if is_error {
                        queue!(self.stdout, SetAttribute(Attribute::Bold))?;
                    }
                    let shown = safe_truncate(msg, w);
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
                    let hint = format!("Filter: /{}  ({} matches, Esc to clear)", pat, matched);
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
    fn draw_plan_modal(
        &mut self,
        plan: &FsPlan,
        scroll: usize,
        title_raw: &str,
        footer_raw: &str,
        width: u16,
        height: u16,
    ) -> Result<()> {
        let box_w = (width.saturating_sub(10)).min(90) as usize;
        let box_h = (height.saturating_sub(6)).min(24) as usize;
        if box_w < 12 || box_h < 5 {
            return Ok(());
        }

        let start_x = (width as usize).saturating_sub(box_w) / 2;
        let start_y = (height as usize).saturating_sub(box_h) / 2;

        let title = safe_truncate(title_raw, box_w - 2);

        // Top Border
        queue!(
            self.stdout,
            MoveTo(start_x as u16, start_y as u16),
            SetBackgroundColor(Color::Black),
            SetForegroundColor(self.theme.border_color),
            Print("┌"),
            Print(format!("{:─^width$}", title, width = box_w - 2)),
            Print("┐")
        )?;

        let list_h = box_h.saturating_sub(4);
        let clamped_scroll = scroll.min(plan.len().saturating_sub(list_h.max(1)));
        let items: Vec<&crate::engine::FsAction> = plan
            .actions
            .iter()
            .skip(clamped_scroll)
            .take(list_h)
            .collect();

        for (i, action) in items.iter().enumerate() {
            let row = start_y + 1 + i;
            let badge_color = match action {
                crate::engine::FsAction::CreateFile { .. }
                | crate::engine::FsAction::CreateDir { .. }
                | crate::engine::FsAction::Copy { .. } => self.theme.create_color,
                crate::engine::FsAction::Rename { .. } => self.theme.rename_color,
                crate::engine::FsAction::Move { .. }
                | crate::engine::FsAction::Extract { .. }
                | crate::engine::FsAction::Compress { .. }
                | crate::engine::FsAction::ConvertArchive { .. } => self.theme.move_color,
                crate::engine::FsAction::ArchiveMismatch { .. } => Color::Yellow,
                crate::engine::FsAction::Delete { .. } => self.theme.delete_color,
            };
            let desc = action.description();

            let max_w = box_w.saturating_sub(4);
            let truncated = if str_display_width(&desc) > max_w {
                safe_pad_truncate(
                    &format!("{}...", safe_truncate(&desc, max_w.saturating_sub(3))),
                    max_w,
                )
            } else {
                safe_pad_truncate(&desc, max_w)
            };

            queue!(
                self.stdout,
                MoveTo(start_x as u16, row as u16),
                SetForegroundColor(self.theme.border_color),
                Print("│ "),
                SetForegroundColor(badge_color),
                Print(truncated),
                SetForegroundColor(self.theme.border_color),
                Print(" │")
            )?;
        }

        for i in items.len()..list_h {
            let row = start_y + 1 + i;
            queue!(
                self.stdout,
                MoveTo(start_x as u16, row as u16),
                SetForegroundColor(self.theme.border_color),
                Print("│"),
                Print(" ".repeat(box_w - 2)),
                Print("│")
            )?;
        }

        queue!(
            self.stdout,
            MoveTo(start_x as u16, (start_y + box_h - 3) as u16),
            SetForegroundColor(self.theme.border_color),
            Print("├"),
            Print("─".repeat(box_w - 2)),
            Print("┤")
        )?;

        let footer_text = safe_truncate(footer_raw, box_w - 2);
        queue!(
            self.stdout,
            MoveTo(start_x as u16, (start_y + box_h - 2) as u16),
            SetForegroundColor(self.theme.border_color),
            Print("│"),
            SetForegroundColor(Color::White),
            Print(format!("{:^width$}", footer_text, width = box_w - 2)),
            SetForegroundColor(self.theme.border_color),
            Print("│")
        )?;

        queue!(
            self.stdout,
            MoveTo(start_x as u16, (start_y + box_h - 1) as u16),
            SetForegroundColor(self.theme.border_color),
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

        let box_w = (width.saturating_sub(8)).min(84) as usize;
        let box_h = 11usize.min(height as usize);
        if box_w < 24 || box_h < 9 {
            return Ok(());
        }

        let start_x = (width as usize).saturating_sub(box_w) / 2;
        let start_y = (height as usize).saturating_sub(box_h) / 2;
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
        let options = [
            format!(
                " [1] Convert format (extract contents -> repack as {})",
                to_format.label()
            ),
            format!(
                " [2] Wrap archive (compress '{}' inside '{}')",
                from_name, to_name
            ),
            " [r] Plain rename/copy only (keep original archive bytes)".to_string(),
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

        for (i, (fg, text)) in rows.iter().enumerate() {
            if i >= box_h - 3 {
                break;
            }
            let is_selected_row = i >= 2 && (i - 2) == selected;
            queue!(
                self.stdout,
                MoveTo(start_x as u16, (start_y + 1 + i) as u16),
                SetBackgroundColor(Color::Black),
                SetForegroundColor(self.theme.border_color),
                Print("│"),
            )?;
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

        let footer = safe_truncate(" [1] Convert  [2] Wrap  [r] Rename  [n / Esc] Cancel ", inner_w);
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
        let box_w = (width.saturating_sub(8)).min(max_w as u16) as usize;
        let box_h = (body.len() + 4).min(height as usize);
        if box_w < 28 || box_h < min_h {
            return Ok(());
        }

        let start_x = (width as usize).saturating_sub(box_w) / 2;
        let start_y = (height as usize).saturating_sub(box_h) / 2;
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

        for (i, (fg, text, is_sel)) in body.iter().enumerate() {
            if i >= box_h - 4 {
                break;
            }
            queue!(
                self.stdout,
                MoveTo(start_x as u16, (start_y + 1 + i) as u16),
                SetBackgroundColor(Color::Black),
                SetForegroundColor(self.theme.border_color),
                Print("│"),
            )?;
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
        let body = vec![
            (Color::White, format!(" File   : {}", file_name), false),
            (Color::Yellow, format!(" Reason : {}", reason), false),
            (Color::Cyan, format!(" Editor : {}", editor), false),
            (Color::White, String::new(), false),
            (
                Color::DarkGrey,
                format!(" Not a plain text file; open in {} anyway?", editor),
                false,
            ),
            (
                if selected == 0 { Color::Cyan } else { Color::White },
                format!(
                    "{} [y] Open in {} anyway",
                    if selected == 0 { ">" } else { " " },
                    editor
                ),
                selected == 0,
            ),
            (
                if selected == 1 { Color::Cyan } else { Color::White },
                format!(
                    "{} [o] Open with {} (system opener)",
                    if selected == 1 { ">" } else { " " },
                    opener
                ),
                selected == 1,
            ),
            (
                if selected == 2 { Color::Cyan } else { Color::White },
                format!("{} [n] Cancel", if selected == 2 { ">" } else { " " }),
                selected == 2,
            ),
        ];

        self.draw_selectable_modal(
            " Confirm Opening Non-Text File ",
            &body,
            " [y/Enter] Open in editor   [o] System opener   [n/Esc] Cancel ",
            84,
            10,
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
        let mut body: Vec<(Color, String, bool)> = Vec::with_capacity(groups.len() + 3);
        body.push((
            Color::Cyan,
            format!(" Opening: {}", target_dir.display()),
            false,
        ));
        body.push((
            Color::DarkGrey,
            " Choose which open folder group to close & replace:".to_string(),
            false,
        ));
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
        body.push((Color::White, String::new(), false));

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
                " [j/k/g/G] Scroll ({}-{}/{})   [Esc / q / Enter] Close ",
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
        let box_w = 80.min(width as usize);
        let box_h = 24.min(height as usize);
        if box_w < 6 || box_h < 4 {
            return Ok(());
        }
        let start_x = (width as usize).saturating_sub(box_w) / 2;
        let start_y = (height as usize).saturating_sub(box_h) / 2;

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
        let box_w = ((width as usize * 4) / 5)
            .max(64usize.min(width as usize))
            .min(96)
            .min(width as usize);
        let box_h = 22usize.min(height.saturating_sub(2) as usize);
        if box_w < 16 || box_h < 7 {
            return Ok(None);
        }
        let start_x = (width as usize).saturating_sub(box_w) / 2;
        let start_y = (height as usize).saturating_sub(box_h) / 2;
        let inner_w = box_w - 2;
        let list_h = box_h - 6;

        let scan_tag = match find_session {
            Some(s) if s.scanning => " [scanning...]",
            Some(s) if s.truncated => " [capped]",
            _ => "",
        };
        let root_str = find_session
            .map(|s| s.root.display().to_string())
            .unwrap_or_default();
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
                        "  (no matching files or folders)"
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
                        if strip_archive_extension(name).is_some() {
                            ("📦 ", self.theme.archive_color)
                        } else if name.starts_with('.') {
                            ("📄 ", self.theme.hidden_color)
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

        let footer = " Ctrl-n/p Move  Tab Filter  Ctrl-h +All  Enter Jump  C-o Open  Esc Close ";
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
        let box_w = ((width as usize * 4) / 5)
            .max(64usize.min(width as usize))
            .min(96)
            .min(width as usize);
        let box_h = 22usize.min(height.saturating_sub(2) as usize);
        if box_w < 18 || box_h < 7 {
            return Ok(());
        }
        let start_x = (width as usize).saturating_sub(box_w) / 2;
        let start_y = (height as usize).saturating_sub(box_h) / 2;
        let inner_w = box_w - 2;
        let list_h = box_h - 6;

        let raw_title = match pending_prefix {
            Some(ch) => format!(" Bookmarks ({}-) — ~/.config/euler/bookmarks.yaml ", ch),
            None => " Bookmarks — ~/.config/euler/bookmarks.yaml ".to_string(),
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
                    Ok(_) => match tab {
                        BookmarkTab::Folders => ("📁 ", self.theme.dir_color, false),
                        BookmarkTab::Files => {
                            let name = path
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or_default();
                            if strip_archive_extension(name).is_some() {
                                ("📦 ", self.theme.archive_color, false)
                            } else if name.starts_with('.') {
                                ("📄 ", self.theme.hidden_color, false)
                            } else {
                                ("📄 ", self.theme.file_color, false)
                            }
                        }
                    },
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
                let path_shown = safe_truncate(&raw_display, inner_w.saturating_sub(used_w));
                let sanitized_path: String = path_shown.chars().map(sanitize_display_char).collect();
                used_w += str_display_width(&sanitized_path);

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
                    Print(&sanitized_path)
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
                " [Tab/1/2] Folders|Files  [Enter/l] Open pane  [gx] xdg-open  [dd] Del  [q/Esc] Close "
            }
            BookmarkTab::Files => {
                " [Tab/1/2] Folders|Files  [Enter] Parent dir  [gx] xdg-open  [l] $EDITOR  [dd] Del  [q/Esc] Close "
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
    let truncated = safe_truncate(s, width);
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
}
