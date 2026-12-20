# Navigation, Columns, and Openers

## Multi-Column Layout (`mini.files` style)

`App` maintains `columns: Vec<DirectoryBuffer>`, `active_col: usize`, `view_offset: usize`, plus `group_slots: Vec<Option<PaneGroup>>` and `active_group: usize` for CLI multi-folder launches (`el dir1/ dir2/`), `:e` / `:trash` split folders, and Bookmark Menu (`gb` / `:bm`) folder/parent-dir opens, sharing a `MAX_COLUMNS = 4` screen budget across open groups (`[4]`, `[2, 2]`, `[2, 1, 1]`, `[1, 1, 1, 1]`). Any positional paths beyond 4 on the command line are ignored, and any invalid/non-directory path exits cleanly with an error before entering raw terminal mode. When 4 groups are already open, opening a 5th directory opens `ConfirmCloseGroupModal` to pick which open group (`1..=4`) to replace.

### Sliding Viewport (`adjust_viewport_for_active_col`)
- Within a single group with 4 or fewer columns, `view_offset` is `0`. With multiple `:e` groups, each group allocates its own pane budget (`group_pane_budget`) separated by `║`.
- When navigating deeper beyond a group's visible pane budget, `view_offset` slides right so the leftmost directory hides and the new child appears on the right, keeping the active cursor near the right/middle slots of its group window.
- Moving back left (`h`) slides `view_offset` left once you hit the left boundary of the group's visible window.
- **`Ctrl-h` / `Ctrl-l`** move focus across all currently visible screen panes (and across `:e` group boundaries) **without** altering viewports or closing columns.
- **`Ctrl-q` / `:close[!] [n]` / `:clo[!] [n]` / `:bd[!] [n]`** close one `:e` split group without quitting Euler (warning if that group has unsaved panes unless `!` is passed, and keeping `:q` dedicated to quitting Euler).

### Child Preview & Dirty Pane Stashing (`ensure_child_preview` / `stashed_buffers`)
- Every pane includes a read-only `.` entry (`is_current_dir`) pinned at row `0`, followed by files (and file/broken symlinks) sorted before folders (and directory symlinks); when a directory has entries, the cursor starts on row `1` (the first real item). Moving onto `.` leaves already-open right-hand columns visible (it never opens `.` recursively into a child preview).
- Moving the cursor onto a **directory** (or a **symbolic link pointing to a directory**) loads its contents into `columns[active_col + 1]` (or restores any stashed dirty `DirectoryBuffer` for that directory), replacing any stale non-dirty preview and truncating clean grandchild columns.
- Moving the cursor onto a **regular file** (or a **file symlink**) leaves already-open right-hand columns visible side-by-side so you can keep viewing adjacent folders.
- Navigating between columns or closing/switching child panes **never forces a save** or blocks navigation: whenever a dirty `DirectoryBuffer` is replaced or closed by moving away (e.g., navigating back with `h` and entering another folder with `l`, or moving focus), Euler stashes it in `App::stashed_buffers` and restores it intact when you re-open that directory. Unsaved edits across both visible and stashed panes remain included in the header's modified count, `:d`, `:w`, `:q`, and global undo/redo until `:w` or `:q!`.

### Moving Up to Parent (`h`)
- If `active_col > 0`, `h` focuses `active_col - 1`.
- If `active_col == 0`, `h` loads the parent directory (`current_dir.parent()`), prepends it at index `0`, and positions the cursor on the folder you just came from (or shows `"Already at root directory."` at `/`).

---

## Symbolic Links & Opening Targets

Euler displays symbolic links with `🔗 ` in magenta (`Theme::symlink_color`).

### Target Resolution (`App::resolve_selected_target`)
When opening an item via `l`, `<Enter>`, `gx`, or `go`:
1. Euler inspects `fs::symlink_metadata` on the selected path.
2. If the entry is a **symbolic link**, Euler resolves it with `fs::canonicalize` to obtain the **original target path** (handling relative targets like `./hello.md` as well as chained symlinks).
3. If the symlink is **broken / dangling** or cannot be resolved (for example a missing target or symlink loop), Euler displays an error in the bottom bar:
   `Error: cannot open link '<name>' -> '<raw_target>': <os error>`
4. If a non-symlink entry does not exist on disk yet (e.g., an uncommitted new buffer line), Euler displays:
   `Error: cannot open '<name>' (does not exist on disk)`

### Opening Actions

| Key | On `.` (Current Directory) | On Child Directory (or Symlink to Dir) | On File (or Symlink to File) |
| :--- | :--- | :--- | :--- |
| **`l`** | Does nothing (already in `current_dir`; never opens folder in `$EDITOR`) | Enters child column | Opens resolved file in `config.default_editor` (resolving `~/`, `"neovim"` → `"nvim"`); prompts `ConfirmOpenModal` for binary/PDF/non-text files, falls back to `config.opener` if unset, or shows an error if missing |
| **`<Enter>`** | Opens `current_dir` with `config.opener` (`xdg-open`) detached | Enters child column | Opens resolved file with `config.opener` (`xdg-open`) detached |
| **`gx`** | Opens `current_dir` with `config.opener` | Opens resolved dir with `config.opener` | Opens resolved file with `config.opener` (`xdg-open`) detached |
| **`go`** | Prompts `Open with: ` and opens `current_dir` | Prompts `Open with: ` and opens resolved dir in specified program | Prompts `Open with: ` and opens resolved file in specified program |

### Terminal vs. GUI Detection in `go`
`App::is_terminal_program` suspends the TUI for interactive terminal programs (matching the configured `default_editor` binary or `vi`, `vim`, `nvim`, `neovim`, `nano`, `micro`, `hx`, `helix`, `kak`, `pico`, `joe`, `ed`, `less`, `more`, `view`, `man`) and spawns all other programs detached with asynchronous error reporting over `opener_tx`/`opener_rx`.

---

## Terminal Subshell & Nesting Guard (`EULER_LEVEL`)

- **`gt`, `:sh`, `:!`** suspend the TUI and launch an interactive `$SHELL` (falling back to `sh`) in the active column's directory.
- **`:!<cmd>`** runs `<cmd>` via `$SHELL -c` in the active directory, waits for `<Enter>` so you can inspect output, and reloads clean columns and child previews (`reload_clean_columns`) on return.
- **Nesting guard:** Every subshell spawned from Euler receives `EULER_LEVEL` (incremented from `0` to `1`, `2`, etc.). Running `euler` or `el` inside that subshell refuses to nest and prints:
  `Already inside Euler (level 1). Press Ctrl-D or type 'exit' to resume (or pass --new to nest).`
- Exiting the subshell (`Ctrl-D` or `exit`) immediately resumes the sleeping Euler instance and refreshes clean columns. Passing **`--new`** (`el --new [PATH...]`) overrides the guard if you intentionally want a nested session.
