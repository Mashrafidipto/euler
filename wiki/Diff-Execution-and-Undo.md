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

When `:d`, `:w`, or `:wq` runs, `App::collect_all_diffs` ([src/app.rs](../src/app.rs)):
1. Runs `engine::compute_diff_actions` ([src/engine/diff.rs](../src/engine/diff.rs)) on every dirty column—both visible panes and background dirty panes saved in `App::stashed_buffers`.
2. Reconciles cross-column moves: if a path appears as a `Move { from, .. }`, `Rename { from, .. }`, or source-removing archive action (`remove_source: true`), any matching `Delete { path, .. }` from the source column is removed so files move cleanly without deletion.
3. Calls `finalize_plan_actions` on the combined actions (`compute_diff` wraps `compute_diff_actions` + `finalize_plan_actions` for single-buffer callers).

### Diff, Collision & Ordering Rules (`compute_diff_actions` & `finalize_plan_actions`)
1. **Deletions:** `is_current_dir` (`.`) lines are excluded; baseline `EntryId`s missing from non-empty live lines whose original path is not in non-empty active `source_path`s become `FsAction::Delete` (clearing an existing line's text with `cc` + `Esc` or `D` also deletes that entry, matching `DirectoryBuffer::is_dirty()`).
2. **Renames & Moves:** Paths are normalized lexically (`..`/`.`).
   - Entries with `source_path` differing from `current_dir.join(clean_name)` become `Rename` (same parent) or `Move` (different parent).
   - Entries with `entry_id` and modified `clean_name()` become `Move` if `clean_name()` contains `/`, otherwise `Rename`. (Adding only a trailing `/` to an existing non-archive entry leaves `clean_name()` unchanged and produces no diff.)
3. **Creations:** Lines with `entry_id: None`, `source_path: None`, and `copy_source: None` become `CreateDir` (if `text.ends_with('/')`) or `CreateFile`.
4. **Collision Checks:** `compute_diff_actions` rejects duplicate destinations within a column, and `finalize_plan_actions` validates global destination uniqueness and existing-on-disk collisions across *all* columns' vacated paths (checked via `symlink_metadata`, so broken symlinks are caught and valid relative cross-column moves into vacated targets succeed).
5. **Cycle Resolution & Topological Ordering (`finalize_plan_actions`):**
   - Groups both `Rename` and `Move` actions (including cross-column moves and `ArchiveMismatch` choices resolved to plain renames) into execution units, staging pure cycles (such as `A <-> B` or `dir_a/x <-> dir_b/x`) through a verified-unused temporary path (`<from>.__euler_swap_tmp__`).
   - Topologically sorts all units so: (a) non-vacating readers (like `Copy`) run before another action vacates their source; (b) `vacate -> write` dependencies run in reverse chain order; (c) operations strictly inside a renamed/moved source directory execute before that directory moves; (d) `Read`/`Move` operations inside a deleted directory execute before its `Delete` (`post_deletes`), while fresh creations inside a deleted path run afterward; and (e) `CreateDir` runs before nested writes inside it.

---

## Filesystem Executor & XDG Trash

`engine::execute_plan_with_terminal` (with headless wrapper `execute_plan` in [src/engine/executor.rs](../src/engine/executor.rs)):
- **Automatic Rollback:** If an action fails mid-batch, completed `UndoAction`s are automatically reverted in reverse order (keeping buffer edits intact on clean rollback, or returning `PartialExecutionError` with remaining undo steps if a revert fails).
- **Creates:** Uses `fs::create_dir_all` for directories and parent directories before `fs::File::create`.
- **Renames / Moves:** Uses `fs::rename`, with an `EXDEV` (OS error `18`) cross-device fallback that copies files or directory trees recursively and removes the source.
- **Copies:** Recreates symlinks with `read_link` + `symlink`, copies directories recursively, or copies regular files.
- **Deletes:**
  - Uses `fs::symlink_metadata(path)` so broken symlinks are not skipped.
  - When `config.trash_deletes` is `true` (default), resolves `$XDG_DATA_HOME/Trash` (or `~/.local/share/Trash`, ignoring empty/whitespace env values), captures the canonicalized pre-move source path, moves items with collision-avoidance suffixes (`.1`, `.2`, ...), and writes an XDG-compliant `.trashinfo` file under `info/` with a percent-encoded `Path=` and `YYYY-MM-DDThh:mm:ss` timestamp.
  - When committing deletions inside XDG Trash `files/` (or source-removing archive actions under `Trash/files/`), `commit_or_prompt_plan` **always** opens `ConfirmModal` (even with `confirm_diff: false` or `:w!`), and both `:d` and `ConfirmModal` display a permanent-deletion warning banner (`[PERM]`) before removing items and their matching `.trashinfo` files permanently. Source-removing archive actions with `trash_deletes: false` also trigger `ConfirmModal` when `confirm_diff: true` and `!force`.
  - When `config.trash_deletes` is `false`, permanently deletes via `fs::remove_dir_all` / `fs::remove_file`.

---

## Global Undo / Redo (`u` / `Ctrl-r`)

Euler maintains a **single global chronological timeline** across all columns and disk commits (`App::undo_history` and `App::redo_history` of `GlobalUndoEntry`):

- **`GlobalUndoEntry::BufferEdit`:** Captures a snapshot of `(columns, group_slots, active_group, stashed_buffers, active_col, view_offset, clipboard, text_clipboard)` before in-buffer mutations (`i`, `a`, `I`, `A`, `o`, `O`, `x`, `r`, `cw`, `cc`, `C`, `dd`, `D`, `p`, `P`, visual `d`/`x`/`c`/`s`, and `Ctrl-v` Multicursor / `MultiInsert` edits).
  - Pressing `u` restores the previous buffer state across all visible and stashed columns (even switching `active_group` / `active_col` back if the edit occurred in another group or column).
- **`GlobalUndoEntry::FsCommit`:** Recorded when `apply_plan_with_terminal` commits to disk (clearing prior uncommitted `BufferEdit` entries because they are now materialized on disk).
  - Pressing `u` reverts each `UndoAction` (`CreatedFile`, `CreatedDir`, `Copied`, `Renamed`, `Extracted`, `Compressed`, `ConvertedArchive`, `Trashed`) in reverse order and reloads all open columns (`reload_columns_after_fs_change`), preserving each cursor on its previously selected/created item name across files-first & natural sorting and cleaning up `.trashinfo` files.
  - Pressing `Ctrl-r` calls `UndoAction::reapply()` in forward order (re-copying `Copied` entries, re-executing archive extraction/compression/conversion, and rewriting `.trashinfo` for re-trashed items) and reloads columns.
  - *Note:* Permanent deletions (`trash_deletes: false`) do not emit a `Trashed` undo entry and cannot be restored from trash.
