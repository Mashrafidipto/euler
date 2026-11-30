//! Terminal lifecycle and multi-column buffered rendering engine.

use super::theme::Theme;
use crate::buffer::DirectoryBuffer;
use crate::engine::FsPlan;
use crate::input::{visual_char_range_for_row, FlashMatch, Mode};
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

/// Terminal wrapper managing raw mode, alternate screen, buffered ANSI output, and modal rendering.
pub struct Terminal {
    stdout: BufWriter<Stdout>,
    pub theme: Theme,
    is_active: bool,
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

    /// Render multi-column view (up to 4 directories in a row like mini.files).
    pub fn render(
        &mut self,
        columns: &mut [DirectoryBuffer],
        active_col: usize,
        view_offset: usize,
        mode: &Mode,
        pending_plan: Option<&FsPlan>,
        status_msg: Option<&str>,
    ) -> Result<()> {
        let (width, height) = self.size();
        if (width, height) != self.last_size {
            self.last_size = (width, height);
            queue!(self.stdout, Clear(ClearType::All))?;
        }
        if width < 30 || height < 6 || columns.is_empty() {
            return Ok(());
        }

        let header_row = 0;
        let content_start_row = 1;
        let content_height = height.saturating_sub(3) as usize;
        let status_row = height.saturating_sub(2);
        let cmd_row = height.saturating_sub(1);

        let active_buf = &columns[active_col];
        let active_dir = active_buf.current_dir.clone();
        let total_dirty: usize = columns.iter().filter(|c| c.is_dirty()).count();

        // 1. Draw Global Top Header
        self.draw_global_header(&active_dir, active_col, columns.len(), total_dirty, width, header_row)?;

        // 2. Draw Multi-Column Panes (Up to 4 directories side-by-side)
        let (active_col_x, active_h_scroll) = self.draw_columns(
            columns,
            active_col,
            view_offset,
            mode,
            width,
            content_start_row,
            content_height,
        )?;

        // 3. Draw Status Bar
        self.draw_status_bar(&columns[active_col], active_col, columns.len(), mode, width, status_row)?;

        // 4. Draw Command Line / Message Bar
        self.draw_command_line(mode, status_msg, width, cmd_row)?;

        // 5. Draw Overlays / Modals (if active)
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
            Mode::HelpModal { scroll } => {
                self.draw_help_modal(*scroll, width, height)?;
            }
            _ => {}
        }

        // Hardware cursor positioning for Insert / Command / Search modes
        match mode {
            Mode::Insert => {
                let active = &columns[active_col];
                let line_num_width = 4;
                let prefix_width = 3;
                let visible_col_offset = active.cursor_col.saturating_sub(active_h_scroll);
                let cursor_x = active_col_x + line_num_width + prefix_width + visible_col_offset as u16;
                let cursor_y = content_start_row + 1 + (active.cursor_row.saturating_sub(active.scroll_offset)) as u16;
                queue!(self.stdout, Show, MoveTo(cursor_x, cursor_y))?;
            }
            Mode::Command { input } => {
                queue!(self.stdout, Show, MoveTo(1 + input.chars().count() as u16, cmd_row))?;
            }
            Mode::Search { input } => {
                queue!(self.stdout, Show, MoveTo(1 + input.chars().count() as u16, cmd_row))?;
            }
            Mode::Flash { input, .. } => {
                let prompt_len = "⚡ Flash: ".chars().count();
                queue!(
                    self.stdout,
                    Show,
                    MoveTo((prompt_len + input.chars().count() + 1) as u16, cmd_row)
                )?;
            }
            Mode::OpenWith { input } => {
                let prompt_len = "Open with: ".chars().count();
                queue!(
                    self.stdout,
                    Show,
                    MoveTo((prompt_len + input.chars().count()) as u16, cmd_row)
                )?;
            }
            _ => {
                queue!(self.stdout, Hide)?;
            }
        }

        self.stdout.flush()?;
        Ok(())
    }

    /// Draw global header.
    fn draw_global_header(
        &mut self,
        active_dir: &std::path::Path,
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
        let pane_info = format!("Pane {}/{} ", active_col + 1, total_cols);

        let title_chars = title.chars().count();
        let pane_chars = pane_info.chars().count();
        let space = (width as usize).saturating_sub(title_chars + pane_chars);
        let full = format!("{}{}{}", title, " ".repeat(space), pane_info);

        queue!(self.stdout, Print(safe_truncate(&full, width as usize)), ResetColor)?;
        Ok(())
    }

    /// Render directory panes side-by-side in columns (up to 4 columns in a row).
    /// Returns `(active_screen_x, active_h_scroll)`.
    #[allow(clippy::too_many_arguments)]
    fn draw_columns(
        &mut self,
        columns: &mut [DirectoryBuffer],
        active_col: usize,
        view_offset: usize,
        mode: &Mode,
        width: u16,
        start_row: u16,
        content_height: usize,
    ) -> Result<(u16, usize)> {
        let max_visible_cols = 4.min(columns.len());
        let max_start = columns.len().saturating_sub(max_visible_cols);
        let visible_start = view_offset.min(max_start);
        let visible_end = (visible_start + max_visible_cols).min(columns.len());
        let num_visible = visible_end - visible_start;

        let total_sep_width = (num_visible as u16).saturating_sub(1);
        let col_width = (width.saturating_sub(total_sep_width)) / (num_visible as u16);

        let mut active_screen_x = 0;
        let mut active_h_scroll = 0;

        for (v_idx, col_idx) in (visible_start..visible_end).enumerate() {
            let col_x = v_idx as u16 * (col_width + 1);
            let is_active = col_idx == active_col;

            if is_active {
                active_screen_x = col_x;
            }

            let buf = &mut columns[col_idx];

            // Adjust vertical scroll offset for this buffer
            let list_height = content_height.saturating_sub(1); // 1 row for pane header
            if buf.cursor_row < buf.scroll_offset {
                buf.scroll_offset = buf.cursor_row;
            } else if buf.cursor_row >= buf.scroll_offset + list_height {
                buf.scroll_offset = buf.cursor_row + 1 - list_height;
            }

            // 1. Draw Column Title Row
            queue!(self.stdout, MoveTo(col_x, start_row))?;
            let folder_name = buf
                .current_dir
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "/".to_string());

            let dirty_mark = if buf.is_dirty() { " [+]" } else { "" };
            let title = format!(" 📂 {}{}", folder_name, dirty_mark);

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

            // 2. Draw Column Buffer Lines
            for row_idx in 0..list_height {
                let line_idx = buf.scroll_offset + row_idx;
                let screen_y = start_row + 1 + row_idx as u16;

                queue!(self.stdout, MoveTo(col_x, screen_y))?;

                if line_idx >= buf.lines.len() {
                    queue!(
                        self.stdout,
                        SetForegroundColor(Color::DarkGrey),
                        Print("~"),
                        Print(" ".repeat((col_width as usize).saturating_sub(1))),
                        ResetColor
                    )?;
                    continue;
                }

                let line = &buf.lines[line_idx];
                let chars: Vec<char> = line.text.chars().collect();
                let is_cursor_row = line_idx == buf.cursor_row;

                let visual_sel = match mode {
                    Mode::Visual {
                        start_row,
                        start_col,
                        line_wise,
                    } if is_active => visual_char_range_for_row(
                        *start_row,
                        *start_col,
                        buf.cursor_row,
                        buf.cursor_col,
                        *line_wise,
                        line_idx,
                        chars.len(),
                    ),
                    _ => None,
                };
                let visual_line_wise = match mode {
                    Mode::Visual {
                        start_row,
                        line_wise,
                        ..
                    } => is_active && (*line_wise || *start_row != buf.cursor_row) && visual_sel.is_some(),
                    _ => false,
                };

                let apply_cursorline =
                    is_active && is_cursor_row && self.cursorline && visual_sel.is_none();

                let line_num_str = format!("{:>3} ", line_idx + 1);
                if apply_cursorline {
                    queue!(
                        self.stdout,
                        SetBackgroundColor(self.theme.cursor_line_bg),
                        SetForegroundColor(Color::Yellow),
                        SetAttribute(Attribute::Bold),
                        Print(&line_num_str)
                    )?;
                } else {
                    queue!(
                        self.stdout,
                        SetForegroundColor(self.theme.line_number_color),
                        Print(&line_num_str),
                        ResetColor
                    )?;
                }

                let icon = if line.is_dir() {
                    "📁 "
                } else if line.is_symlink() {
                    "🔗 "
                } else if line.is_archive() {
                    "📦 "
                } else {
                    "📄 "
                };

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

                if apply_cursorline {
                    queue!(
                        self.stdout,
                        SetBackgroundColor(self.theme.cursor_line_bg),
                        SetForegroundColor(item_color),
                        Print(icon)
                    )?;
                } else {
                    queue!(self.stdout, SetForegroundColor(item_color), Print(icon))?;
                }

                let prefix_cols = 4 + 3;
                let max_text_cols = (col_width as usize).saturating_sub(prefix_cols);
                let h_scroll = if is_active
                    && is_cursor_row
                    && max_text_cols > 0
                    && buf.cursor_col >= max_text_cols
                {
                    let offset = buf.cursor_col + 1 - max_text_cols;
                    active_h_scroll = offset;
                    offset
                } else {
                    0
                };
                let flash_on_line: Vec<&FlashMatch> = match mode {
                    Mode::Flash { matches, .. } => matches
                        .iter()
                        .filter(|m| m.col_idx == col_idx && m.row_idx == line_idx)
                        .collect(),
                    _ => Vec::new(),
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
                    &flash_on_line,
                    mode,
                    item_color,
                    max_text_cols,
                )?;
            }

            // Draw vertical separator on the right (except for rightmost visible column)
            if v_idx + 1 < num_visible {
                let sep_x = col_x + col_width;
                for row_y in start_row..start_row + content_height as u16 {
                    queue!(
                        self.stdout,
                        MoveTo(sep_x, row_y),
                        SetForegroundColor(Color::DarkGrey),
                        Print("│"),
                        ResetColor
                    )?;
                }
            }
        }

        Ok((active_screen_x, active_h_scroll))
    }

    /// Unified character-by-character renderer for buffer lines across Normal, Visual, Flash, and inactive panes.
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
        flash_matches: &[&FlashMatch],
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
            && matches!(mode, Mode::Normal | Mode::Visual { .. });

        let mut printed = 0usize;

        if chars.is_empty() {
            if show_block_cursor && max_text_cols > 0 {
                queue!(
                    self.stdout,
                    SetBackgroundColor(Color::Yellow),
                    SetForegroundColor(Color::Black),
                    SetAttribute(Attribute::Bold),
                    Print(" "),
                    SetAttribute(Attribute::Reset),
                    ResetColor
                )?;
                printed = 1;
            }
        } else {
            for (c_idx, &ch) in chars.iter().enumerate().skip(h_scroll).take(max_text_cols) {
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
                let in_flash_match = flash_matches
                    .iter()
                    .any(|m| c_idx >= m.char_col && c_idx < m.char_col + m.match_len);
                let in_visual = visual_sel.as_ref().is_some_and(|r| r.contains(&c_idx));
                let is_cursor_char = show_block_cursor && c_idx == cursor_col;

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
                } else if is_cursor_char {
                    queue!(
                        self.stdout,
                        SetBackgroundColor(Color::Yellow),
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
                printed += 1;
            }
        }

        let pad = max_text_cols.saturating_sub(printed);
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
    fn draw_status_bar(
        &mut self,
        active_buffer: &DirectoryBuffer,
        active_col: usize,
        total_cols: usize,
        mode: &Mode,
        width: u16,
        row: u16,
    ) -> Result<()> {
        let (mode_bg, mode_fg) = match mode {
            Mode::Normal => (Color::Cyan, Color::Black),
            Mode::Insert => (Color::Green, Color::Black),
            Mode::Visual { .. } => (Color::Yellow, Color::Black),
            Mode::Command { .. } => (Color::Magenta, Color::Black),
            Mode::Search { .. } => (Color::Blue, Color::White),
            Mode::Flash { .. } => (Color::Magenta, Color::White),
            Mode::OpenWith { .. } => (Color::Yellow, Color::Black),
            Mode::ConfirmModal { .. } => (Color::Red, Color::White),
            Mode::DiffModal { .. } => (Color::Blue, Color::White),
            Mode::ArchiveChoiceModal { .. } => (Color::Yellow, Color::Black),
            Mode::HelpModal { .. } => (Color::DarkGrey, Color::White),
        };

        queue!(
            self.stdout,
            MoveTo(0, row),
            SetBackgroundColor(Color::DarkGrey),
            SetForegroundColor(Color::White)
        )?;

        let mode_tag = format!(" {} ", mode.name());
        queue!(
            self.stdout,
            SetBackgroundColor(mode_bg),
            SetForegroundColor(mode_fg),
            Print(&mode_tag),
            SetBackgroundColor(Color::DarkGrey),
            SetForegroundColor(Color::White)
        )?;

        let item_info = format!(" {} items ", active_buffer.lines.len());
        let col_info = format!(" Column {}/{} ", active_col + 1, total_cols);
        let pos_info = format!(" Ln {}, Col {} ", active_buffer.cursor_row + 1, active_buffer.cursor_col + 1);

        let used = mode_tag.len() + item_info.len() + col_info.len() + pos_info.len();
        let spacer_len = (width as usize).saturating_sub(used);
        let spacer = " ".repeat(spacer_len);

        queue!(
            self.stdout,
            Print(item_info),
            Print(col_info),
            Print(spacer),
            Print(pos_info),
            ResetColor
        )?;

        Ok(())
    }

    /// Draw bottom command line bar.
    fn draw_command_line(
        &mut self,
        mode: &Mode,
        status_msg: Option<&str>,
        width: u16,
        row: u16,
    ) -> Result<()> {
        queue!(self.stdout, MoveTo(0, row))?;

        let mut printed_len = 0;
        match mode {
            Mode::Command { input } => {
                queue!(
                    self.stdout,
                    SetForegroundColor(Color::Yellow),
                    Print(":"),
                    SetForegroundColor(Color::White),
                    Print(input),
                    ResetColor
                )?;
                printed_len = 1 + input.chars().count();
            }
            Mode::Search { input } => {
                queue!(
                    self.stdout,
                    SetForegroundColor(Color::Yellow),
                    Print("/"),
                    SetForegroundColor(Color::White),
                    Print(input),
                    ResetColor
                )?;
                printed_len = 1 + input.chars().count();
            }
            Mode::Flash { input, matches } => {
                let prompt = "⚡ Flash: ";
                let info = if input.is_empty() {
                    String::new()
                } else {
                    format!("  ({} matches)", matches.len())
                };
                queue!(
                    self.stdout,
                    SetForegroundColor(Color::Magenta),
                    SetAttribute(Attribute::Bold),
                    Print(prompt),
                    SetAttribute(Attribute::Reset),
                    SetForegroundColor(Color::White),
                    Print(input),
                    SetForegroundColor(Color::DarkGrey),
                    Print(&info),
                    ResetColor
                )?;
                printed_len =
                    prompt.chars().count() + 1 + input.chars().count() + info.chars().count();
            }
            Mode::OpenWith { input } => {
                let prompt = "Open with: ";
                queue!(
                    self.stdout,
                    SetForegroundColor(Color::Yellow),
                    Print(prompt),
                    SetForegroundColor(Color::White),
                    Print(input),
                    ResetColor
                )?;
                printed_len = prompt.chars().count() + input.chars().count();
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
                    queue!(
                        self.stdout,
                        SetForegroundColor(color),
                        Print(safe_truncate(msg, width as usize)),
                        SetAttribute(Attribute::Reset),
                        ResetColor
                    )?;
                    printed_len = msg.chars().count().min(width as usize);
                }
            }
        }

        let pad = (width as usize).saturating_sub(printed_len);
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
        let items: Vec<&crate::engine::FsAction> = plan.actions.iter().skip(scroll).take(list_h).collect();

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

            let desc_chars = desc.chars().count();
            let max_w = box_w.saturating_sub(4);
            let truncated = if desc_chars > max_w {
                format!("{}...", safe_truncate(&desc, max_w.saturating_sub(3)))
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

    /// Draw help cheatsheet modal.
    fn draw_help_modal(&mut self, scroll: usize, width: u16, height: u16) -> Result<()> {
        let box_w = 74.min(width as usize);
        let box_h = 22.min(height as usize);
        if box_w < 6 || box_h < 4 {
            return Ok(());
        }
        let start_x = (width as usize).saturating_sub(box_w) / 2;
        let start_y = (height as usize).saturating_sub(box_h) / 2;

        let title = safe_truncate(" Euler Keybinding Cheatsheet ", box_w - 2);
        let lines = [
            "  h / l / Enter   Left dir / Enter dir or $EDITOR / xdg-open",
            "  Ctrl-h / Ctrl-l Switch visible pane without shifting layout",
            "  j / k / gg / G  Move down / up / first / last",
            "  w / b / e       Word forward / backward / end of word",
            "  f<c>/F<c>/;/,   Find char on line forward / backward / repeat",
            "  0 / $           Start / end of filename",
            "  i / a / o / O   Insert mode / new line (trailing / for dir)",
            "  v / V           Visual mode (char-wise) / Visual Line mode",
            "  dd / yy / p / P Cut / yank / paste below / paste above",
            "  cw / C / cc / r Change word / to end / whole line / replace",
            "  u / Ctrl-r      Global Undo / Redo across panes & commits",
            "  / / n / N       Search visible screen / next / prev match",
            "  zk              Flash jump across visible screen",
            "  g. / gx / go    Dotfiles / xdg-open / open with program",
            "  gt / :sh / :!   Interactive $SHELL / :!<cmd> in active dir",
            "  :d / :w / :q    Pending diff / Commit / Quit (:q! force)",
        ];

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
            queue!(
                self.stdout,
                MoveTo(start_x as u16, (start_y + 1 + i) as u16),
                SetForegroundColor(self.theme.border_color),
                Print("│"),
                SetForegroundColor(Color::White),
                Print(safe_pad_truncate(text, box_w - 2)),
                SetForegroundColor(self.theme.border_color),
                Print("│")
            )?;
        }

        let footer = safe_truncate(" Press Esc or q to close ", box_w - 2);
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
}

impl Drop for Terminal {
    /// Ensure raw mode and alternate screen are restored when `Terminal` is dropped.
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

/// Safely truncate string to at most `max_chars` Unicode characters (avoiding byte-splitting panics).
fn safe_truncate(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => &s[..byte_idx],
        None => s,
    }
}

/// Safely format string to exact visual width with space padding or safe truncation.
fn safe_pad_truncate(s: &str, width: usize) -> String {
    let char_count = s.chars().count();
    if char_count > width {
        safe_truncate(s, width).to_string()
    } else {
        format!("{}{}", s, " ".repeat(width - char_count))
    }
}
