# Euler Developer & Architecture Guide

Welcome to **Euler**! This guide walks through how the entire program works from startup to rendering to filesystem execution, so you can follow what happens at every step when reading or modifying the codebase.

> **Tip:** You can also browse generated API docs for every module, struct, and function by running:
> ```bash
> cargo doc --no-deps --document-private-items --open
> ```

---

## 1. The Big Picture

Euler combines two ideas:
1. **`oil.nvim` buffer editing:** A directory is loaded into memory as editable lines (`BufferLine`). Nothing touches disk while you edit filenames, delete lines, cut, copy, or insert new lines. Only when you run `:w` (or `:wq`, `:w!`) does Euler compare your edited buffers against the original disk snapshots and apply changes safely.
2. **`mini.files` multi-column browsing:** Up to `MAX_COLUMNS = 4` directory buffers are shown side-by-side. Moving the cursor onto a folder opens a preview in the column to the right; moving deeper slides the 4-column window cleanly.

At runtime, the program is a loop around three pieces:
- **State (`App` in [src/app.rs](src/app.rs)):** Owns open `DirectoryBuffer` columns, cursor/focus indices, the current `Mode`, clipboards, pending diff plan, and global undo/redo stacks.
- **View (`Terminal` in [src/ui/terminal.rs](src/ui/terminal.rs)):** Draws the header, visible columns (skipping modal-occluded cells), status bar, command/status line, and any active modal directly into a reusable ANSI frame buffer written atomically with `BeginSynchronizedUpdate` / `EndSynchronizedUpdate`.
- **Filesystem Engine (`src/engine/`):** Computes diffs (`diff.rs`), handles archives (`archive.rs`), executes ordered disk actions (`executor.rs`), and records reversible `UndoAction` steps (`undo.rs`).

```
  main.rs / bin/el.rs
          │
          ▼
     lib.rs::run() ──► Config::load_with_warning() ──► App::new_with_dirs() ──► Terminal::init()
                                                                                  │
          ┌───────────────────────────────────────────────────────────────────────┘
          ▼
     App::run(&mut terminal)
       ├── drain opener_rx (async errors from xdg-open / GUI apps)
       ├── if needs_render ──► Terminal::render(...)
       └── event::poll / event::read
             ├── Resize ──► needs_render = true
             └── KeyEvent (Press) ──► App::handle_key()
                   ├── drop arrow keys if config.disable_arrow_keys
                   ├── dispatch by self.mode (Normal / Insert / Visual / Command / ...)
                   ├── buffer edits mutate DirectoryBuffer (push GlobalUndoEntry::BufferEdit)
                   └── :w / :d ──► App::collect_all_diffs()
                                     ├── compute_diff_actions() per dirty column
                                     ├── cancel Delete matched by Move/Rename/Archive
                                     ├── finalize_plan_actions() (collisions + cycles + DAG sort)
                                     ├── optional DiffModal / ArchiveChoiceModal / ConfirmModal
                                     └── execute_plan_with_terminal() ──► GlobalUndoEntry::FsCommit
```

---

## 2. Startup & Terminal Lifecycle

Entrypoints:
- [src/main.rs](src/main.rs) (`euler` binary) and [src/bin/el.rs](src/bin/el.rs) (`el` short alias) both call `euler::run()` in [src/lib.rs](src/lib.rs).

Inside `euler::run()`:
1. **CLI parsing (`parse_cli_args`):** Handles `-h`/`--help`, `-v`/`--version`, `--new`, `--`, and 1 to 4 directory paths (defaults to current working directory; extra folders beyond 4 are ignored, and invalid/non-directory paths are rejected cleanly before terminal setup).
2. **Nesting guard (`nesting_guard_message`):** Reads `EULER_LEVEL`. When you spawn a shell from inside Euler (`gt`, `:sh`, `:!`), Euler increments `EULER_LEVEL`. If you accidentally run `el` inside that subshell without `--new`, Euler prints a reminder and exits immediately instead of nesting TUI instances.
3. **Configuration (`Config::load_with_warning` in [src/config.rs](src/config.rs)):**
   - Looks in `$XDG_CONFIG_HOME/euler/config.yaml` (or `~/.config/euler/config.yaml`, falling back to `config.yml`).
   - Empty or comment-only files return `Config::default()`.
   - Missing keys fall back to defaults via `#[serde(default)]`.
   - `default_editor` (also accepts YAML alias `editor`; empty/`null` values fall back to `$EDITOR`, then `$VISUAL`, then `""` where `l` uses `config.opener`, i.e., `xdg-open`).
   - Invalid YAML never crashes startup; instead `config_warning` is shown in the bottom status bar.
4. **Initial load (`App::new` / `App::new_with_dirs`):** Loads saved folder/file bookmarks (`Bookmarks::load_from_path` from `$XDG_CONFIG_HOME/euler/bookmarks.yaml` or `~/.config/euler/bookmarks.yaml`) and 1 to 4 target directories into workspace groups before entering raw mode, focuses group `0`, and immediately calls `ensure_child_preview()` so if row `1` (the first real item below `.`) is a subdirectory, `columns[1]` opens automatically.
5. **Raw terminal setup (`Terminal::init` in [src/ui/terminal.rs](src/ui/terminal.rs)):** Enables crossterm raw mode, enters the alternate screen, hides the cursor, and records `last_size`. `Terminal` implements `Drop` to call `Terminal::restore()`, ensuring your shell terminal is restored even on errors.

---

## 3. How Directories Become Editable Buffers

Look at [src/buffer/line.rs](src/buffer/line.rs) and [src/buffer/dir_buffer.rs](src/buffer/dir_buffer.rs).

### `EntryId` & `BufferLine`
How does Euler know whether editing a line means **rename**, **delete**, or **create**?
- Every item loaded from disk by `DirectoryBuffer::load` receives a unique `EntryId(usize)` and is stored in `baseline: BTreeMap<EntryId, (String, ItemMeta)>`.
- Each `BufferLine` stores:
  - `entry_id: Option<EntryId>` — `Some(id)` for items loaded from disk in *this* buffer; `None` for newly typed lines (`o`, `O`) or items pasted from another directory.
  - `text: String` — The live text shown and edited in the pane. Adding a trailing `/` on a new line (`entry_id: None`, `meta: None`) marks it as a directory (`BufferLine::is_dir()`).
  - `meta: Option<ItemMeta>` — Cached `FileType` (`File`, `Directory`, `Symlink`), size, Unix permissions, modified time, and `symlink_target`.
  - `source_path: Option<PathBuf>` — Original absolute path on disk. Preserved across `dd` (cut) + `p` (paste) into another column so Euler generates `FsAction::Move` instead of `Delete + Create`.
  - `copy_source: Option<PathBuf>` — Original absolute path on disk set when pasting a `yy` (yanked) item, producing `FsAction::Copy` (or archive `Extract`/`Compress` with `remove_source: false`).

  - `is_current_dir: bool` — Marks the pinned, read-only `.` current-directory entry at row `0` (`<Enter>`, `gx`, `go` open `current_dir`, while `l` is a no-op so pressing `l` on a folder never launches `$EDITOR`).

### Dirty Detection (`DirectoryBuffer::is_dirty`)
A column displays `[+]` and counts as dirty whenever its live non-empty real lines differ from `baseline`:
- The `.` current-directory entry (`is_current_dir: true`) and blank lines (`clean_name().is_empty()`, e.g., pressing `o` then `Esc`) are ignored so they never trap `:q` when `:w` has nothing to commit.
- Existing entries compare `line.clean_name() != original_name` (so adding only a trailing `/` to an existing folder name doesn't falsely mark it dirty).
- Clearing an existing line's text (e.g., `cc` + `Esc`) leaves fewer non-empty lines than `baseline.len()`, so `is_dirty()` returns `true` and `compute_diff()` emits `FsAction::Delete`.

---

## 4. Multi-Column Navigation & Sliding Viewport

`App` keeps all open directories in `columns: Vec<DirectoryBuffer>`, with `active_col` (focused column) and `view_offset` (leftmost visible column out of `MAX_COLUMNS = 4`).

1. **Previewing child folders (`ensure_child_preview`):**
   - Each pane starts on row `1` (the first real item below `.` at row `0`) when entries exist. Moving onto `.` leaves already-open right-hand columns visible.
   - Whenever the cursor lands on a child directory (or symlink pointing to a directory), `columns[active_col + 1]` is loaded (or restored from `stashed_buffers` if dirty), stashing any dirty replaced columns on the right into `App::stashed_buffers`.
   - If the cursor lands on a file, already-open columns on the right stay visible side-by-side so you don't lose context.
2. **Sliding window (`adjust_viewport_for_active_col`):**
   - With `<= 4` columns, `view_offset` is `0`.
   - When opening deeper than 4 columns, `view_offset` shifts right to keep the active column in visible slot 2 or 3 (1-indexed: column 2 or 3) whenever adjacent columns exist.
   - Moving back left with `h` shifts `view_offset` left once you hit the left edge of the window. At `active_col == 0`, `h` loads `current_dir.parent()` at index `0` and places the cursor on the folder you came from.
   - `Ctrl-h` / `Ctrl-l` move focus across currently visible panes across both columns and open `:e` workspace groups without shifting viewports. Each `:e [folder]` split divides the 4-pane budget (`[4]` -> `[2, 2]` -> `[2, 1, 1]` -> `[1, 1, 1, 1]`), a 5th `:e` opens `ConfirmCloseGroupModal` to choose any of the 4 open groups (`1..=4`) to close, and `Ctrl-q` / `:close` / `:bd` close the active split group without quitting Euler (blocking on unsaved panes unless `:close!` / `:bd!` is used).
3. **Background stashing of closed dirty panes (`stash_if_dirty` / `load_or_unstash_buffer`):**
   - Switching away from or closing a dirty sub-column (e.g., pressing `h` then entering another folder with `l` or navigating elsewhere) never blocks or discards edits: dirty `DirectoryBuffer`s are moved into `App::stashed_buffers`, counted by `App::dirty_dir_count()`, and included in `:d`, `:w`, `:q`, and `GlobalUndoEntry::BufferEdit`. Re-entering that directory un-stashes the exact buffer.

---

## 5. Event Loop, Modes & Vim Motions

Inside `App::run` ([src/app.rs](src/app.rs)):
- Rendering is **event-driven** (`needs_render` boolean) rather than burning CPU in a fixed FPS loop.
- `event::poll` waits up to `60s` when idle, or wakes at the 4-second `status_msg` expiry (`next_poll_duration` + `expire_status_if_needed` trigger one redraw only when the banner actually clears).
- Each loop iteration drains `opener_rx` and `find_session` (`FindSession::drain_messages`) so background opener failures appear immediately and recursive Finder batches stream live (`50ms` poll timeout while scanning).

### The 18 Modes ([src/input/mode.rs](src/input/mode.rs))
1. **`Normal`**: Navigation (`h`/`j`/`k`/`l`, `Ctrl-h`/`Ctrl-l`, `w`/`e`/`b`/`0`/`$`, `f`/`F`/`t`/`T`, `gg`/`G`, `Ctrl-d`/`Ctrl-u`), chords (`dd`, `yy`, `cw`, `cc`, `r`, `gf`, `gd`, `gs`, `g.`, `gb`, `gi`, `gx`, `go`, `gt`, `zk`), bookmark toggle (`m`), paste (`p`/`P`), undo/redo (`u`/`Ctrl-r`), filter/find (`/`/`n`/`N`, where `n`/`N` repeat the most recent `/` filter or `f`/`F`/`t`/`T` char-find), and mode switches. Two-key chords use `App::read_next_key_press()` so terminal resize or key-release events don't cancel a sequence mid-chord, while `Control`/`Alt` modifiers are filtered so `d` + `Ctrl-d` doesn't fire `dd`.
2. **`Insert`**: Edits `BufferLine::text` directly (`insert_char`, `delete_char_before`, `delete_char_under`, `delete_word_before`, `clear_to_start`, `insert_line_below`). Returning to `Normal` via `Esc` clamps the cursor and refreshes child preview.
3. **`Visual`**: Unified `Mode::Visual { start_row, start_col, line_wise }`:
   - `v` starts char-wise selection on a single row (`d`/`x`/`c`/`s`/`y` operate on the exact character slice and store into `text_clipboard` for inline `p`/`P`).
   - `V`—or extending `v` across multiple rows—highlights whole directory lines and operates on whole `BufferLine` entries into `clipboard`.
   - `o` swaps anchor and cursor ends; `v`/`V`/`Ctrl-v` switches modes cleanly (`l` never opens files/dirs in selection modes).
4. **`Multicursor`**: Started by `Ctrl-v` (`Mode::Multicursor { anchor_row, cursors, primary_idx, dollar_end, target_col }`):
   - Tracks an independent `(row, col, sel_anchor)` cursor on each non-`.` row in the span so horizontal motions (`w`, `e`, `b`, `0`, `$`, `h`, `l`, `f`/`F`/`t`/`T`, `n`/`N`) advance every cursor independently according to its own filename without leaving a selection rectangle.
   - Supports Vim insert/edit operators across all cursors simultaneously: `i`/`a` (at/after each cursor), `I`/`A` (start/end of each line), `x`/`s`/`r<ch>`/`D`/`C`/`dd`/`cc`, motion-based `d<motion>`/`c<motion>` (`dw`, `de`, `cw`, `ct.`, etc.), plus `v` to toggle per-cursor visual selection (`o` swaps ends).
5. **`MultiInsert`**: Live simultaneous multiline cursor editing (`Mode::MultiInsert { cursors, primary_idx }`):
   - Every typed char, `Backspace`, `Delete`, `Ctrl-w`, and `Ctrl-u` applies immediately across all tracked `(row, col)` cursors via `DirectoryBuffer`'s `*_at` helpers; `Esc` or `Enter` exits cleanly to `Normal`, and a single `u` reverts the whole session.
6. **`Command`**: Parses `:e`/`:edit` (open folder in split workspace group), `:trash`/`:tr` (open XDG Trash `files/` in split workspace group), `:bm`/`:bookmark[s]` (open separated Bookmark Menu), `:close`/`:clo`/`:bd` (plus `!` force and optional group number, closing a split group without quitting), `:d`/`:diff`, `:w`/`:write`, `:w!`, `:q`/`:quit`, `:q!`, `:wq`/`:x`, `:find [query]`, `:!<cmd>`, `:!`, `:sh`/`:shell`, `:h`/`:help`, `:set [no]cursorline`.
7. **`Search`**: `/pattern` live-filters the active pane using glob (`*`, `?`, e.g. `/ *.md`) or substring matching via `compute_filtered_rows` ([src/buffer/filter.rs](src/buffer/filter.rs)), keeping `.` pinned at row `0` and ranking matches by quality and matched name part without modifying `DirectoryBuffer::lines` or triggering phantom deletions; `<Enter>` keeps the filter active (`j`/`k`/`n`/`N` step matches), and `Esc` clears it.
8. **`Flash`**: Activated by `zk`. `build_flash_matches()` finds matches across all visible columns, inspects every match's *next* character, excludes both cases of those continuation characters from `FLASH_LABELS`, and assigns single-key jump labels so you can either keep typing to narrow matches or press a label key to jump immediately.
9. **`OpenWith`**: `go` prompts for a program name; `App::is_terminal_program()` decides whether to suspend the TUI (e.g. `vim`, `less`, `man`) or spawn detached with stderr monitoring.
10. **`ConfirmModal`**: Shown by `:w`/`:wq` when deletions are present and `config.confirm_diff` is `true`, and **always** shown with a permanent-deletion warning banner when deleting entries inside XDG Trash (even if `confirm_diff: false` or `:w!`); scroll with `j`/`k`/`Ctrl-d`/`Ctrl-u`, confirm with `y`/`Enter`, abort with `n`/`q`/`Esc`.
11. **`ConfirmOpenModal`**: Shown when pressing `l` on a binary file, PDF, archive, media file, or special file with `$EDITOR` configured, letting you confirm opening in `$EDITOR` (`y`/`Enter`), switch to `xdg-open` (`o`), or cancel (`n`/`q`/`Esc`).
12. **`ConfirmCloseGroupModal`**: Shown when opening a 5th folder via `:e` while 4 workspace groups are open, listing all 4 open groups with dirty pane warnings so you can pick which group to close (`1..=4`, or `j`/`k`/`Ctrl-n`/`Ctrl-p` + `Enter`/`y`; `n`/`q`/`Esc` cancel).
13. **`DiffModal`**: Shown by `:d`/`:diff` to inspect all pending `FsPlan` actions without modifying disk (press `w` inside the modal to proceed to `:w`).
14. **`ArchiveChoiceModal`**: Shown when renaming/copying an archive into a *different* archive format (e.g. `.tar.gz` → `.zip`), letting you pick `[1]` Convert, `[2]` Wrap, or `[r]` Plain rename/copy.
15. **`FindModal`**: Activated by `gf` (files), `gd` (folders), `gs` (all), or `:find [query]`. `FindSession` ([src/engine/finder.rs](src/engine/finder.rs)) streams batched `ignore::WalkBuilder` results from a background thread over `mpsc` and fuzzy-ranks entries live; `Ctrl-n`/`Ctrl-p` navigate results, `Tab`/`Ctrl-t` cycle `[All]`/`[Files]`/`[Folders]`, `Ctrl-h` toggles hidden/`.gitignore`, `Enter` jumps columns via `navigate_to_found_path` (preserving dirty stashed panes), and `Ctrl-o` jumps and opens immediately.
16. **`HelpModal`**: Scrollable keybinding cheatsheet (`:h`/`:help`).
17. **`InfoModal`**: Scrollable file/folder/symlink properties modal (`gi`) showing path, type, link target, size, directory contents, permissions, owner/group, links/inode, timestamps, and pending buffer status.
18. **`BookmarkModal`**: Separated `[Folders]` / `[Files]` Bookmark Menu (`gb`, `:bm`) backed by `~/.config/euler/bookmarks.yaml` (`src/bookmarks.rs`): `Tab`/`1`/`2` switches sections, `Enter` opens folder bookmarks in a split pane (or prompts `ConfirmCloseGroupModal` when 4 groups are open) and opens file bookmarks' parent directories in a split pane focusing the file, `gx` launches `config.opener` (`xdg-open`), `l` opens file bookmarks in `$EDITOR` (with non-text confirmation), and `dd` removes entries.

All horizontal motion, operator range, and visual range helpers live cleanly in [src/input/motions.rs](src/input/motions.rs) (`move_cursor_on_line`, `move_word_forward`, `move_word_end`, `move_word_backward`, `word_change_end`, `find_char_on_line`, `operator_motion_range`, `visual_char_range_for_row`, `per_cursor_selection_range`).

---

## 6. Rendering Pipeline ([src/ui/terminal.rs](src/ui/terminal.rs))

`Terminal::render` writes batched ANSI positioning and styling commands into an atomic per-frame `Vec<u8>` buffer wrapped in `BeginSynchronizedUpdate` / `EndSynchronizedUpdate` (`Hide` at frame start, skipping column cells occluded by any active modal) and flushes once at the end of each frame:
- **Screen layout:**
  - Row `0`: Global header (`draw_global_header`) showing active path, total modified column count (visible + stashed), and active pane index, padded cleanly to terminal width.
  - Rows `1 .. height - 3`: Up to 4 visible columns (`draw_columns`), each with a 1-row folder title (`📂 name [+]`) and scrollable file list (`line_num + icon + text`), separated by `│`, with the rightmost column expanding to consume any remainder terminal cells cleanly.
  - Row `height - 2`: Status bar (`draw_status_bar`) with color-coded `Mode::name()`, real item count (excluding `.`), column index, and cursor row/col.
  - Row `height - 1`: Command/search/flash (`Flash: ...`)/open-with prompt or status/error message (`draw_command_line`).
  - Overlays: Centered modals (`draw_plan_modal`, `draw_archive_choice_modal`, `draw_help_modal`).
- **Active-line horizontal scroll:** When editing a filename wider than its column (`max_text_cols`), `draw_columns` computes `h_scroll` for the active cursor row and `draw_line_text` slices from `h_scroll`, keeping both the text and the hardware cursor (`Mode::Insert` / `Mode::MultiInsert`) inside the column.
- **Display-width & Unicode safety:** `sanitize_display_char`, `char_display_width`, `str_display_width`, `safe_truncate`, and `safe_pad_truncate` clamp every rendered row strictly by terminal cell display width (neutralizing control characters and wide/ambiguous Unicode widths so nothing wraps onto the right screen edge).

---

## 7. Diff, Cycle Staging, Execution & Undo (`src/engine/`)

When you run `:d` or `:w`:

### Step 1: Per-Column Diff (`compute_diff_actions` in [src/engine/diff.rs](src/engine/diff.rs))
`App::collect_all_diffs()` calls `compute_diff_actions` on every dirty column (`col.is_dirty()`):
1. **Deletions:** Baseline `EntryId`s absent from non-empty live lines (and not referenced by any non-empty `source_path`) emit `FsAction::Delete`.
2. **Transfers & Creations:** Each non-empty line is normalized lexically (`..`/`.`) and classified:
   - `copy_source.is_some()` → `classify_transfer_action(..., is_copy: true)` (`Copy`, `Extract`, `Compress`, or `ArchiveMismatch`).
   - `source_path.is_some()` (cut/pasted line) → if target differs from `source_path`, `classify_transfer_action(..., is_copy: false)` (`Move`, `Rename`, `Extract`, `Compress`, or `ArchiveMismatch`).
   - `entry_id.is_some()` → if `clean_name()` differs from baseline name, `classify_transfer_action(..., is_copy: false)`.
   - Otherwise → `CreateDir` (ends with `/`) or `CreateFile`.
3. **In-column uniqueness:** Rejects duplicate destinations within the buffer (cross-column disk collision validation happens globally after merging in `finalize_plan_actions`).

### Step 2: Cross-Column Reconciliation (`collect_all_diffs` + `finalize_plan_actions`)
1. `collect_all_diffs` removes any `FsAction::Delete` whose path matches a `Move`, `Rename`, or source-removing archive action (`Extract`/`Compress`/`ConvertArchive` with `remove_source: true`) from another column—that's why `dd` in column A + `p` in column B becomes a clean `Move` instead of `Delete + Create`.
2. `finalize_plan_actions` validates global destination uniqueness and existing-on-disk collisions across *all* columns' vacated paths (normalized lexically), then calls:
   - **`build_transfer_units`:** Detects pure cycles across *both* `Rename` and `Move` edges (e.g. `A <-> B` or `dir_a/x <-> dir_b/x`) and converts each cycle into an atomic sequence staged via a verified-unused `.__euler_swap_tmp__` path.
   - **`topological_order_units`:** Runs Kahn's topological sort so:
     - Non-vacating readers (`Copy`) execute *before* another action moves/deletes their source.
     - Vacating actions execute *before* actions writing to the vacated path (so chains `A -> B -> C` run `B -> C` first, then `A -> B`).
     - Operations inside a directory being renamed/moved execute *before* that parent directory moves (`dir_a/file -> ...` before `dir_a -> dir_b`).
     - Reads/moves out of a deleted directory execute *before* its `Delete` (`post_deletes`), while fresh creations inside a deleted directory execute *after*.
     - `CreateDir` executes *before* nested writes inside it.

### Step 3: Execution (`execute_plan_with_terminal` in [src/engine/executor.rs](src/engine/executor.rs))
- **Rollback on partial failure:** If any action fails partway through a batch, `execute_plan_with_terminal` automatically reverts previously completed `UndoAction`s in reverse order (or returns `PartialExecutionError` preserving any un-reverted steps if a revert fails).
- **Creates:** `fs::create_dir_all` / `fs::File::create`.
- **Moves / Renames (`move_path_safe`):** Calls `fs::rename`, falling back on `EXDEV` (cross-filesystem error `18`) to symlink-preserving recursive copy (`copy_dir_recursive` using `read_link` + `symlink`) followed by source removal.
- **Copies (`copy_path_safe`):** Recreates symlinks with `read_link` + `symlink`, copies directories recursively, or copies regular files.
- **Deletes (`remove_path_with_undo`):** Uses `fs::symlink_metadata` so broken symlinks are handled properly. If `trash_deletes: true`, `move_to_trash` moves items to `$XDG_DATA_HOME/Trash/files` (ignoring empty env values, avoiding collisions with `.1`, `.2`, ...) and writes an XDG `.trashinfo` file with a percent-encoded pre-move canonical path and `YYYY-MM-DDThh:mm:ss` timestamp.

### Step 4: Archives ([src/engine/archive.rs](src/engine/archive.rs))
- Recognizes `.tar.gz`/`.tgz`, `.tar.xz`/`.txz`, `.tar.bz2`/`.tbz2`/`.tbz`, `.tar.zst`/`.tzst`, `.tar`, `.zip`, `.7z`, `.rar`, `.gz`, `.xz`, `.zst` (longest extension first in `strip_archive_extension`).
- **Extract (`is_extract_transition`):** Triggers when renaming/copying an archive to its stripped stem, to any extensionless name, or to a name ending with `/`. Extracts into a hidden staging folder first and atomically renames to `dest_dir`. If the tool fails with an encryption/password signature (`output_looks_encrypted`), Euler suspends the TUI (`Terminal::suspend`) and re-runs the command interactively so you can type the password.
- **Compress (`is_compress_transition`):** Triggers when renaming/copying a directory or non-archive file to end with an archive extension. For directories, `compress_to_archive` passes the directory's direct children with `cwd = source` so extraction doesn't produce an extra nested `folder/folder/` wrapper.
- **Mismatch (`is_archive_format_mismatch`):** Renaming/copying an archive to a *different* archive format produces `FsAction::ArchiveMismatch`, resolved interactively via `ArchiveChoiceModal` (`ConvertArchive`, `Compress` wrap, or plain `Rename`/`Move`/`Copy`).

### Step 5: Global Undo & Redo (`GlobalUndoEntry` & [src/engine/undo.rs](src/engine/undo.rs))
Euler keeps a single chronological stack (`undo_history` / `redo_history`) across all columns:
- **`GlobalUndoEntry::BufferEdit`:** Full snapshot `(columns, group_slots, active_group, stashed_buffers, active_col, view_offset, clipboard, text_clipboard)` saved before every in-buffer edit. Pressing `u` restores the exact visible + stashed multi-column/split-group state and focus even if the edit happened in a different group or pane.
- **`GlobalUndoEntry::FsCommit`:** Produced when `:w` commits to disk (clearing older uncommitted `BufferEdit` entries since those edits are now on disk). Stores `Vec<UndoAction>` (`CreatedFile`, `CreatedDir`, `Copied`, `Renamed`, `Extracted`, `Compressed`, `ConvertedArchive`, `Trashed`). Pressing `u` calls `revert()` in reverse order; `Ctrl-r` calls `reapply()` in forward order, and `reload_columns_after_fs_change()` calls `DirectoryBuffer::reload()`, which keeps each cursor positioned on the previously selected/created item name even when natural sorting reorders it.

---

## 8. Symlinks, External Openers & Subshells

- **Symlink resolution (`App::resolve_selected_target`):** Checks `fs::symlink_metadata`. If the entry is a symlink, calls `fs::canonicalize` so `l`, `<Enter>`, `gx`, and `go` open the original target (and `ensure_child_preview` previews symlinked directories). Broken/cyclic symlinks read the raw link via `fs::read_link` and show `Error: cannot open link '<name>' -> '<target>': ...`.
- **Detached openers (`spawn_detached_program`):** `<Enter>`, `gx`, `go` (GUI apps), and `l` (when `default_editor` / `$EDITOR` / `$VISUAL` are all empty) spawn with null stdin/stdout and piped stderr on a background waiter thread that reports non-zero exit errors back via `opener_tx` → `opener_rx`. Explicitly configured editors expand `~/`, resolve `"neovim"` → `"nvim"` if needed, and report an error status if still missing instead of falling back silently to `xdg-open`.
- **Interactive programs & subshells (`launch_terminal_program`, `run_in_terminal_shell`):** Call `terminal.suspend()`, inherit stdio, run the program/shell, and call `terminal.resume()`. Subshells (`gt`, `:sh`, `:!`, `:!<cmd>`) set `current_dir` to the active column and increment `EULER_LEVEL`.

---

## 9. Quick Codebase Map & Dev Commands

| File | Responsibility |
| :--- | :--- |
| [src/main.rs](src/main.rs), [src/bin/el.rs](src/bin/el.rs) | `euler` and `el` binary entrypoints |
| [src/lib.rs](src/lib.rs) | CLI flag parsing, `EULER_LEVEL` guard, startup wiring |
| [src/config.rs](src/config.rs) | YAML config loading (`~/.config/euler/config.yaml`) and defaults |
| [src/bookmarks.rs](src/bookmarks.rs) | Separated folder/file bookmarks (`~/.config/euler/bookmarks.yaml`) and `BookmarkTab` |
| [src/app.rs](src/app.rs) | `App` controller, event loop, mode handlers, multi-column nav, global undo/redo, openers/subshells |
| [src/buffer/line.rs](src/buffer/line.rs) | `EntryId`, `FileType`, `ItemMeta`, `BufferLine` |
| [src/buffer/filter.rs](src/buffer/filter.rs) | Live `/` glob/substring active-pane filter and match-part ranking |
| [src/buffer/dir_buffer.rs](src/buffer/dir_buffer.rs) | Disk loading (files before folders), natural sort, `is_dirty`, inline buffer mutations |
| [src/input/mode.rs](src/input/mode.rs) | `Mode` enum (18 modes), `BookmarkTab`, `FileProperties`, and `FlashMatch` |
| [src/input/motions.rs](src/input/motions.rs) | `w`/`e`/`b`/`cw`, `f`/`F`/`t`/`T`, Multicursor (`move_cursor_on_line`, `operator_motion_range`, `per_cursor_selection_range`), and Visual range helpers |
| [src/engine/diff.rs](src/engine/diff.rs) | `FsAction`, `FsPlan`, `compute_diff_actions` / `compute_diff`, `finalize_plan_actions`, cycle staging, topological ordering |
| [src/engine/executor.rs](src/engine/executor.rs) | Plan execution, `EXDEV` moves, recursive copy, XDG Trash |
| [src/engine/archive.rs](src/engine/archive.rs) | Format detection, extract/compress/convert, interactive encrypted prompt |
| [src/engine/finder.rs](src/engine/finder.rs) | Background `ignore::WalkBuilder` file/folder scanner (`FindSession`) and fuzzy matcher |
| [src/engine/undo.rs](src/engine/undo.rs) | `UndoAction` (`revert` / `reapply`) |
| [src/ui/terminal.rs](src/ui/terminal.rs) | Raw terminal lifecycle, buffered renderer, modals, safe truncation |
| [src/ui/theme.rs](src/ui/theme.rs) | `Theme` color palette |
| [tests/diff_test.rs](tests/diff_test.rs) | Integration tests for diffing, cycles, collisions, and execution |

Useful commands:
```bash
cargo test                                         # Run all unit and integration tests
cargo clippy --all-targets -- -D warnings          # Lint with warnings treated as errors
cargo doc --no-deps --open                         # Build and view public Rust API docs
cargo doc --no-deps --document-private-items --open # Include private helper docs
```
