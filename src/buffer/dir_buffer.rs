//! The DirectoryBuffer: in-memory editable representation of a directory.

use super::line::{BufferLine, EntryId, FileType, ItemMeta};
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Normalize lexical `.` and `..` segments in `path` without touching the filesystem.
pub(crate) fn normalize_lexical_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !matches!(
                    out.components().next_back(),
                    Some(Component::RootDir | Component::Prefix(_))
                ) {
                    out.push(comp.as_os_str());
                }
            }
            Component::Normal(s) => out.push(s),
            Component::RootDir | Component::Prefix(_) => out.push(comp.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// In-memory representation of a directory as an editable text buffer.
#[derive(Debug, Clone)]
pub struct DirectoryBuffer {
    /// The directory path currently being viewed.
    pub current_dir: PathBuf,

    /// Snapshot of filesystem entries when the directory was loaded.
    /// Key: EntryId -> Value: (Original Filename, ItemMeta)
    pub baseline: BTreeMap<EntryId, (String, ItemMeta)>,

    /// Active editable lines in the buffer.
    pub lines: Vec<BufferLine>,

    /// Cursor position in the buffer (0-indexed).
    pub cursor_row: usize,
    pub cursor_col: usize,

    /// Vertical scroll offset for terminal viewport rendering.
    pub scroll_offset: usize,

    /// Counter used to issue unique EntryIds.
    pub next_id: usize,
}

impl DirectoryBuffer {
    /// Load directory contents from disk into a fresh `DirectoryBuffer`,
    /// keeping `.` pinned at row `0` and sorting files before folders.
    pub fn load(path: &Path, show_hidden: bool, natural_sort: bool) -> Result<Self> {
        let abs_path = path
            .canonicalize()
            .with_context(|| format!("Failed to canonicalize path: {:?}", path))?;

        let mut lines = Vec::new();
        let mut baseline = BTreeMap::new();
        let mut next_id = 1;

        let dir_meta = fs::metadata(&abs_path).ok();
        #[cfg(unix)]
        let dir_permissions = {
            use std::os::unix::fs::PermissionsExt;
            dir_meta
                .as_ref()
                .map(|m| m.permissions().mode())
                .unwrap_or(0o755)
        };
        #[cfg(not(unix))]
        let dir_permissions = 0o755;

        lines.push(BufferLine::current_dir_entry(ItemMeta {
            file_type: FileType::Directory,
            size: dir_meta.as_ref().map(|m| m.len()).unwrap_or(0),
            permissions: dir_permissions,
            modified: dir_meta.and_then(|m| m.modified().ok()),
            symlink_target: None,
        }));

        struct LoadedEntry {
            is_folder: bool,
            file_name: String,
            raw_name: std::ffi::OsString,
            path: PathBuf,
            meta: ItemMeta,
        }

        let entries: Vec<_> = fs::read_dir(&abs_path)
            .with_context(|| format!("Failed to read directory: {:?}", abs_path))?
            .flatten()
            .collect();

        let mut loaded = Vec::with_capacity(entries.len());
        for entry in entries {
            let raw_name = entry.file_name();
            let file_name = raw_name.to_string_lossy().to_string();

            // Filter hidden files if not enabled
            if !show_hidden && file_name.starts_with('.') {
                continue;
            }

            let path = entry.path();
            let symlink_metadata = fs::symlink_metadata(&path).ok();
            let metadata = fs::metadata(&path).ok();

            let file_type = if let Some(sym) = &symlink_metadata {
                if sym.file_type().is_symlink() {
                    FileType::Symlink
                } else if sym.file_type().is_dir() {
                    FileType::Directory
                } else {
                    FileType::File
                }
            } else if let Some(meta) = &metadata {
                if meta.is_dir() {
                    FileType::Directory
                } else {
                    FileType::File
                }
            } else {
                FileType::File
            };

            let is_folder = file_type == FileType::Directory
                || metadata.as_ref().is_some_and(|m| m.is_dir());
            let size = metadata.as_ref().map(|m| m.len()).unwrap_or(0);
            let modified = metadata.and_then(|m| m.modified().ok());
            let symlink_target = if file_type == FileType::Symlink {
                fs::read_link(&path).ok()
            } else {
                None
            };

            #[cfg(unix)]
            let permissions = {
                use std::os::unix::fs::PermissionsExt;
                symlink_metadata
                    .map(|m| m.permissions().mode())
                    .unwrap_or(0o644)
            };
            #[cfg(not(unix))]
            let permissions = 0o644;

            let meta = ItemMeta {
                file_type,
                size,
                permissions,
                modified,
                symlink_target,
            };

            loaded.push(LoadedEntry {
                is_folder,
                file_name,
                raw_name,
                path,
                meta,
            });
        }

        // Put files before folders, keeping natural or byte ordering within each group
        loaded.sort_by(|a, b| {
            a.is_folder.cmp(&b.is_folder).then_with(|| {
                if natural_sort {
                    natord::compare(&a.file_name, &b.file_name)
                } else {
                    a.raw_name.cmp(&b.raw_name)
                }
            })
        });

        for item in loaded {
            let entry_id = EntryId(next_id);
            next_id += 1;

            baseline.insert(entry_id, (item.file_name.clone(), item.meta.clone()));
            lines.push(BufferLine::from_disk(
                entry_id,
                item.file_name,
                item.path,
                item.meta,
            ));
        }

        let initial_row = if lines.len() > 1 { 1 } else { 0 };

        Ok(Self {
            current_dir: abs_path,
            baseline,
            lines,
            cursor_row: initial_row,
            cursor_col: 0,
            scroll_offset: 0,
            next_id,
        })
    }

    /// Reload the current directory from disk, discarding uncommitted buffer edits
    /// and keeping the cursor on the previously selected entry name if it still exists.
    pub fn reload(&mut self, show_hidden: bool, natural_sort: bool) -> Result<()> {
        let selected_name = self
            .current_line()
            .map(|l| l.clean_name().to_string())
            .filter(|n| !n.is_empty());

        let fresh = Self::load(&self.current_dir, show_hidden, natural_sort)?;
        self.baseline = fresh.baseline;
        self.lines = fresh.lines;
        self.next_id = fresh.next_id;

        if let Some(name) = selected_name {
            let top_component = name.split('/').next().unwrap_or(&name);
            if let Some(pos) = self
                .lines
                .iter()
                .position(|l| l.clean_name() == name)
                .or_else(|| self.lines.iter().position(|l| l.clean_name() == top_component))
            {
                self.cursor_row = pos;
            }
        }

        self.clamp_cursor_normal();
        Ok(())
    }

    /// Check if the buffer has any uncommitted changes compared to the baseline.
    /// Blank lines and the synthetic `.` entry are ignored to stay consistent with `compute_diff`.
    pub fn is_dirty(&self) -> bool {
        let non_empty: Vec<&BufferLine> = self
            .lines
            .iter()
            .filter(|l| !l.is_current_dir && !l.clean_name().is_empty())
            .collect();

        if non_empty.len() != self.baseline.len() {
            return true;
        }

        // Check if any line was added, moved from elsewhere, duplicated, or modified
        let mut seen_ids = std::collections::HashSet::new();
        for line in non_empty {
            let target_path = normalize_lexical_path(&self.current_dir.join(line.clean_name()));
            if let Some(ref src) = line.source_path
                && normalize_lexical_path(src) != target_path
            {
                return true; // Moved from a different path
            }

            match line.entry_id {
                None => return true, // Brand new line or pasted without local entry_id
                Some(id) => {
                    if !seen_ids.insert(id) {
                        return true; // Duplicate entry_id
                    }
                    if let Some((original_name, _)) = self.baseline.get(&id) {
                        let orig_path =
                            normalize_lexical_path(&self.current_dir.join(original_name));
                        if target_path != orig_path {
                            return true; // Renamed or moved
                        }
                    } else {
                        return true;
                    }
                }
            }
        }

        false
    }

    /// Clamp cursor to valid row and column boundaries.
    pub fn clamp_cursor(&mut self) {
        if self.lines.is_empty() {
            self.cursor_row = 0;
            self.cursor_col = 0;
            return;
        }

        if self.cursor_row >= self.lines.len() {
            self.cursor_row = self.lines.len() - 1;
        }

        let line_len = self.lines[self.cursor_row].text.chars().count();
        if self.cursor_col > line_len {
            self.cursor_col = line_len;
        }
    }

    /// Adjust horizontal cursor for Normal mode (where cursor can't sit past last char unless empty).
    pub fn clamp_cursor_normal(&mut self) {
        if self.lines.is_empty() {
            self.cursor_row = 0;
            self.cursor_col = 0;
            return;
        }

        if self.cursor_row >= self.lines.len() {
            self.cursor_row = self.lines.len() - 1;
        }

        let line_len = self.lines[self.cursor_row].text.chars().count();
        if line_len == 0 {
            self.cursor_col = 0;
        } else if self.cursor_col >= line_len {
            self.cursor_col = line_len - 1;
        }
    }

    /// Get reference to current line.
    pub fn current_line(&self) -> Option<&BufferLine> {
        self.lines.get(self.cursor_row)
    }

    /// Get mutable reference to current line.
    pub fn current_line_mut(&mut self) -> Option<&mut BufferLine> {
        self.lines.get_mut(self.cursor_row)
    }

    // --- In-Buffer Editing Methods ---

    /// Insert `c` at character column `col` on `row` (ignoring synthetic `.`), returning updated col.
    pub fn insert_char_at(&mut self, row: usize, col: usize, c: char) -> usize {
        if row >= self.lines.len() || self.lines[row].is_current_dir {
            return col;
        }
        let line = &mut self.lines[row];
        let mut chars: Vec<char> = line.text.chars().collect();
        let idx = col.min(chars.len());
        chars.insert(idx, c);
        line.text = chars.into_iter().collect();
        idx + 1
    }

    /// Delete the character immediately before `col` on `row` (ignoring `.`), returning updated col.
    pub fn delete_char_before_at(&mut self, row: usize, col: usize) -> usize {
        if col == 0 || row >= self.lines.len() || self.lines[row].is_current_dir {
            return col;
        }
        let line = &mut self.lines[row];
        let mut chars: Vec<char> = line.text.chars().collect();
        let idx = col.min(chars.len());
        if idx > 0 {
            chars.remove(idx - 1);
            line.text = chars.into_iter().collect();
            idx - 1
        } else {
            0
        }
    }

    /// Delete the character under `col` on `row` (ignoring `.`).
    pub fn delete_char_under_at(&mut self, row: usize, col: usize) -> usize {
        if row >= self.lines.len() || self.lines[row].is_current_dir {
            return col;
        }
        let line = &mut self.lines[row];
        let mut chars: Vec<char> = line.text.chars().collect();
        if col < chars.len() {
            chars.remove(col);
            line.text = chars.into_iter().collect();
        }
        col.min(line.text.chars().count())
    }

    /// Delete the previous whitespace-delimited word before `col` on `row` (ignoring `.`).
    pub fn delete_word_before_at(&mut self, row: usize, col: usize) -> usize {
        if col == 0 || row >= self.lines.len() || self.lines[row].is_current_dir {
            return col;
        }
        let line = &mut self.lines[row];
        let chars: Vec<char> = line.text.chars().collect();
        let c = col.min(chars.len());
        let mut idx = c;
        while idx > 0 && chars[idx - 1].is_whitespace() {
            idx -= 1;
        }
        while idx > 0 && !chars[idx - 1].is_whitespace() {
            idx -= 1;
        }
        let mut new_chars = chars[..idx].to_vec();
        new_chars.extend_from_slice(&chars[c..]);
        line.text = new_chars.into_iter().collect();
        idx
    }

    /// Clear from column `0` to `col` on `row` (ignoring `.`), returning `0` when cleared.
    pub fn clear_to_start_at(&mut self, row: usize, col: usize) -> usize {
        if col == 0 || row >= self.lines.len() || self.lines[row].is_current_dir {
            return col;
        }
        let line = &mut self.lines[row];
        let chars: Vec<char> = line.text.chars().collect();
        let c = col.min(chars.len());
        line.text = chars[c..].iter().collect();
        0
    }

    /// Insert a character at the cursor position in the current line.
    pub fn insert_char(&mut self, c: char) {
        if self.lines.is_empty() {
            self.lines.push(BufferLine::new_empty());
            self.cursor_row = 0;
            self.cursor_col = 0;
        }
        self.clamp_cursor();
        self.cursor_col = self.insert_char_at(self.cursor_row, self.cursor_col, c);
    }

    /// Delete character before cursor (Backspace).
    pub fn delete_char_before(&mut self) {
        self.cursor_col = self.delete_char_before_at(self.cursor_row, self.cursor_col);
    }

    /// Delete character under cursor (Delete key or 'x' in Normal mode).
    pub fn delete_char_under(&mut self) {
        let _ = self.delete_char_under_at(self.cursor_row, self.cursor_col);
    }

    /// Delete previous word in current line (Ctrl-w in Insert mode).
    pub fn delete_word_before(&mut self) {
        self.cursor_col = self.delete_word_before_at(self.cursor_row, self.cursor_col);
    }

    /// Clear from line start to cursor (Ctrl-u in Insert mode).
    pub fn clear_to_start(&mut self) {
        self.cursor_col = self.clear_to_start_at(self.cursor_row, self.cursor_col);
    }

    /// Insert empty line below current line (Vim 'o' or Enter in insert mode).
    pub fn insert_line_below(&mut self) {
        let insert_idx = if self.lines.is_empty() {
            0
        } else {
            (self.cursor_row + 1).min(self.lines.len())
        };

        self.lines.insert(insert_idx, BufferLine::new_empty());
        self.cursor_row = insert_idx;
        self.cursor_col = 0;
    }

    /// Insert empty line above current line (Vim 'O'), keeping any `.` entry at row 0.
    pub fn insert_line_above(&mut self) {
        let min_idx = usize::from(self.lines.first().is_some_and(|l| l.is_current_dir));
        let insert_idx = self.cursor_row.max(min_idx).min(self.lines.len());
        self.lines.insert(insert_idx, BufferLine::new_empty());
        self.cursor_row = insert_idx;
        self.cursor_col = 0;
    }

    /// Delete current line (Vim 'dd'). Returns the deleted line (never deletes `.`).
    pub fn delete_line(&mut self) -> Option<BufferLine> {
        if self.lines.is_empty()
            || self.cursor_row >= self.lines.len()
            || self.lines[self.cursor_row].is_current_dir
        {
            return None;
        }

        let removed = self.lines.remove(self.cursor_row);
        if self.cursor_row >= self.lines.len() && !self.lines.is_empty() {
            self.cursor_row = self.lines.len() - 1;
        }
        self.clamp_cursor_normal();
        Some(removed)
    }

    /// Clear text from cursor to end of line (Vim 'D').
    pub fn delete_to_end_of_line(&mut self) {
        if self.lines.is_empty()
            || self.cursor_row >= self.lines.len()
            || self.lines[self.cursor_row].is_current_dir
        {
            return;
        }

        let col = self.cursor_col;
        let line = &mut self.lines[self.cursor_row];
        let chars: Vec<char> = line.text.chars().collect();
        if col < chars.len() {
            line.text = chars[..col].iter().collect();
        }
        self.clamp_cursor_normal();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_load_sorts_files_before_folders() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_sort_order_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(temp_dir.join("a_dir")).unwrap();
        fs::create_dir_all(temp_dir.join("dir2")).unwrap();
        fs::create_dir_all(temp_dir.join("dir10")).unwrap();
        fs::write(temp_dir.join("2.txt"), "").unwrap();
        fs::write(temp_dir.join("10.txt"), "").unwrap();
        fs::write(temp_dir.join("z_file.txt"), "").unwrap();
        fs::write(temp_dir.join(".hidden_file"), "").unwrap();
        fs::create_dir_all(temp_dir.join(".hidden_dir")).unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(temp_dir.join("2.txt"), temp_dir.join("link_to_file"))
                .unwrap();
            std::os::unix::fs::symlink(temp_dir.join("a_dir"), temp_dir.join("00_link_to_dir"))
                .unwrap();
        }

        // Natural sort enabled, hidden files visible
        let buf = DirectoryBuffer::load(&temp_dir, true, true).unwrap();
        let names: Vec<&str> = buf.lines.iter().map(|l| l.clean_name()).collect();
        #[cfg(unix)]
        assert_eq!(
            names,
            vec![
                ".",
                ".hidden_file",
                "2.txt",
                "10.txt",
                "link_to_file",
                "z_file.txt",
                ".hidden_dir",
                "00_link_to_dir",
                "a_dir",
                "dir2",
                "dir10",
            ]
        );
        #[cfg(not(unix))]
        assert_eq!(
            names,
            vec![
                ".",
                ".hidden_file",
                "2.txt",
                "10.txt",
                "z_file.txt",
                ".hidden_dir",
                "a_dir",
                "dir2",
                "dir10",
            ]
        );

        // Byte sort with hidden entries filtered out still puts all files before all folders
        let no_nat = DirectoryBuffer::load(&temp_dir, false, false).unwrap();
        let no_nat_names: Vec<&str> = no_nat.lines.iter().map(|l| l.clean_name()).collect();
        let first_dir_idx = no_nat_names.iter().position(|&n| n == "00_link_to_dir" || n == "a_dir").unwrap();
        assert_eq!(no_nat_names[0], ".");
        assert!(no_nat_names[1..first_dir_idx].contains(&"10.txt"));
        assert!(no_nat_names[1..first_dir_idx].contains(&"2.txt"));
        assert!(no_nat_names[1..first_dir_idx].contains(&"z_file.txt"));
        assert!(no_nat_names[first_dir_idx..].contains(&"dir10"));
        assert!(no_nat_names[first_dir_idx..].contains(&"dir2"));

        // Lexical relative rewrites targeting the same file must not report dirty state
        let mut norm_buf = DirectoryBuffer::load(&temp_dir, true, true).unwrap();
        let file_pos = norm_buf
            .lines
            .iter()
            .position(|l| l.clean_name() == "2.txt")
            .unwrap();
        norm_buf.lines[file_pos].text = "./2.txt".to_string();
        assert!(!norm_buf.is_dirty());
        norm_buf.lines[file_pos].text = "a_dir/../2.txt".to_string();
        assert!(!norm_buf.is_dirty());

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_normalize_lexical_path_root_and_curdir_edge_cases() {
        assert_eq!(normalize_lexical_path(Path::new("/..")), PathBuf::from("/"));
        assert_eq!(
            normalize_lexical_path(Path::new("/a/../../b")),
            PathBuf::from("/b")
        );
        assert_eq!(normalize_lexical_path(Path::new(".")), PathBuf::from("."));
        assert_eq!(
            normalize_lexical_path(Path::new("a/..")),
            PathBuf::from(".")
        );
        assert_eq!(
            normalize_lexical_path(Path::new("../a")),
            PathBuf::from("../a")
        );
    }
}
