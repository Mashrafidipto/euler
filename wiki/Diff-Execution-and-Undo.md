# Diff, Execution, and Undo

## Buffer Tracking (`EntryId` & `source_path`)

Each `DirectoryBuffer` ([src/buffer/dir_buffer.rs](../src/buffer/dir_buffer.rs)) stores:
- `current_dir: PathBuf` — Canonicalized directory path.
- `baseline: BTreeMap<EntryId, (String, ItemMeta)>` — Immutable snapshot taken at load/reload.
- `lines: Vec<BufferLine>` — Editable lines in the UI (row `0` holds the read-only `.` entry with `is_current_dir: true`, which is ignored by dirty checks and diffs).

Each `BufferLine` ([src/buffer/line.rs](../src/buffer/line.rs)) carries:
- `entry_id: Option<EntryId>` — `Some(id)` if loaded from disk in this buffer; `None` if newly typed or pasted from another directory.
- `text: String` — Editable filename (a trailing `/` on a new line marks it as a directory).
- `source_path: Option<PathBuf>` — Original absolute path on disk; preserved across `dd` (cut) + `p` (paste) so moving across columns produces `FsAction::Move` instead of `Delete + Create`.
- `copy_source: Option<PathBuf>` — Original absolute path on disk for `yy` (yank) + `p` (paste) so pasting copies file/folder contents (or extracts/compresses) without removing the source.
- `is_current_dir: bool` — Marks the pinned `.` current-directory entry so edits/deletions/diffs leave it untouched.

---

## Archive Extraction & Compression (`src/engine/archive.rs`)

- **Formats:** `.zip`, `.tar`, `.tar.gz`/`.tgz`, `.tar.xz`/`.txz`, `.tar.bz2`/`.tbz2`/`.tbz`, `.tar.zst`/`.tzst`, `.7z`, `.rar` (extract via `unrar`/`7z`; compress via `rar`), and single-file `.gz`/`.xz`/`.zst`.
- **Extract (`FsAction::Extract`):** Renaming or copying/cutting an archive while removing its extension (e.g., `foo.zip` → `foo` or `foo/`), renaming to an extensionless name (`folder.zip` → `folder_2`), or giving a directory name ending in `/` (`unpacked/`) extracts into that directory. Encrypted archives automatically suspend the TUI so the tool prompts interactively for the password; missing CLI tools report an explicit error.
- **Compress (`FsAction::Compress`):** Renaming or copying/cutting a folder (or non-archive file) to end with an archive extension (e.g., `folder` → `folder.zip` or `folder.tar.gz`) creates that archive. When compressing a folder, its contents are placed directly at the archive root so extracting later does not create a nested `folder/folder/`.
- **Archive-to-Archive Mismatch (`FsAction::ArchiveMismatch` → `ArchiveChoiceModal`):** Renaming/copying an archive to a different archive format (e.g., `f1.tar.gz` → `f1.zip`) shows a warning modal offering `[1]` **Convert format** (`FsAction::ConvertArchive`, extracts and repacks contents), `[2]` **Wrap** (compresses the existing archive inside the new one), or `[r]` plain rename/copy. Same-format renames (`a.zip` → `b.zip`) stay plain renames.
- **Source retention:** `yy` + `p` keeps the source item (`remove_source: false`); in-place renames or `dd` + `p` remove/trash the source after the archive operation succeeds (`remove_source: true`).

---

## Multi-Column Diff & Reconciliation

When `:w` or `:wq` runs, `App::collect_all_diffs` ([src/app.rs](../src/app.rs)):
1. Runs `engine::compute_diff` ([src/engine/diff.rs](../src/engine/diff.rs)) on every dirty column—both visible panes and background dirty panes saved in `App::stashed_buffers`.
2. Reconciles cross-column moves: if a path appears as a `Move { from, .. }` or `Rename { from, .. }`, any matching `Delete { path, .. }` from the source column is removed so files move cleanly without deletion.

### `compute_diff` Rules & Ordering
1. **Deletions:** `is_current_dir` (`.`) lines are excluded; baseline `EntryId`s missing from non-empty live lines whose original path is not in non-empty active `source_path`s become `FsAction::Delete` (clearing an existing line's text with `cc` + `Esc` or `D` also deletes that entry, matching `DirectoryBuffer::is_dirty()`).
2. **Renames & Moves:**
   - Entries with `source_path` differing from `current_dir.join(clean_name)` become `Rename` (same parent) or `Move` (different parent).
   - Entries with `entry_id` and modified `clean_name()` become `Move` if `clean_name()` contains `/`, otherwise `Rename`. (Adding only a trailing `/` to an existing non-archive entry leaves `clean_name()` unchanged and produces no diff.)
3. **Creations:** Lines with `entry_id: None` and no `source_path` become `CreateDir` (if `text.ends_with('/')`) or `CreateFile`.
4. **Collision Checks:** Fails with an error if any destination path already exists on disk (checked via `symlink_metadata`, so broken symlinks are caught) and is not being vacated by a `Delete`, `Rename`, `Move`, or source-removing archive action in the same plan.
5. **Cycle Resolution & Topological Ordering (`finalize_plan_actions`):**
   - Groups both `Rename` and `Move` actions (including cross-column moves and `ArchiveMismatch` choices resolved to plain renames) into execution units, staging pure cycles (such as `A <-> B` or `dir_a/x <-> dir_b/x`) through a verified-unused temporary path (`<from>.__euler_swap_tmp__`).
   - Topologically sorts all units so: (a) non-vacating readers (like `Copy`) run before another action vacates their source; (b) `vacate -> write` dependencies run in reverse chain order; (c) operations strictly inside a renamed/moved source directory execute before that directory moves; (d) `Read`/`Move` operations inside a deleted directory execute before its `Delete` (`post_deletes`), while fresh creations inside a deleted path run afterward; and (e) `CreateDir` runs before nested writes inside it.

---

## Filesystem Executor & XDG Trash

`engine::execute_plan` ([src/engine/executor.rs](../src/engine/executor.rs)):
- **Creates:** Uses `fs::create_dir_all` for directories and parent directories before `fs::File::create`.
- **Renames / Moves:** Uses `fs::rename`, with an `EXDEV` (OS error `18`) cross-device fallback that copies files or directory trees recursively and removes the source.
- **Deletes:**
  - Uses `fs::symlink_metadata(path)` so broken symlinks are not skipped.
  - When `config.trash_deletes` is `true` (default), moves items to `$XDG_DATA_HOME/Trash` (or `~/.local/share/Trash`) with collision-avoidance suffixes (`.1`, `.2`, ...) and writes an XDG `.trashinfo` file under `info/`.
  - When `config.trash_deletes` is `false`, permanently deletes via `fs::remove_dir_all` / `fs::remove_file`.

---

## Global Undo / Redo (`u` / `Ctrl-r`)

Euler maintains a **single global chronological timeline** across all columns and disk commits (`App::undo_history` and `App::redo_history` of `GlobalUndoEntry`):

- **`GlobalUndoEntry::BufferEdit`:** Captures a snapshot of `(columns, stashed_buffers, active_col, view_offset, clipboard, text_clipboard)` before in-buffer mutations (`i`, `a`, `I`, `A`, `o`, `O`, `x`, `r`, `cw`, `cc`, `C`, `dd`, `D`, `p`, `P`, visual `d`/`x`/`c`/`s`).
  - Pressing `u` restores the previous buffer state across all visible and stashed columns (even switching `active_col` back if the edit occurred in another column).
- **`GlobalUndoEntry::FsCommit`:** Recorded when `apply_plan` commits to disk (clearing prior uncommitted `BufferEdit` entries because they are now materialized on disk).
  - Pressing `u` reverts each `UndoAction` (`CreatedFile`, `CreatedDir`, `Copied`, `Renamed`, `Trashed`) in reverse order and reloads all open columns (`reload_columns_after_fs_change`), preserving each cursor on its previously selected/created item name across natural sorting.
  - Pressing `Ctrl-r` calls `UndoAction::reapply()` in forward order (re-copying `Copied` files/dirs/symlinks cleanly) and reloads columns.
  - *Note:* Permanent deletions (`trash_deletes: false`) do not emit a `Trashed` undo entry and cannot be restored from trash.
