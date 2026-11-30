# Navigation, Columns, and Openers

## Multi-Column Layout (`mini.files` style)

`App` maintains `columns: Vec<DirectoryBuffer>`, `active_col: usize`, and `view_offset: usize`, rendering up to `MAX_COLUMNS = 4` panes side-by-side.

### Sliding Viewport (`adjust_viewport_for_active_col`)
- When 4 or fewer columns exist, `view_offset` is `0`.
- When navigating deeper beyond 4 columns, `view_offset` slides right so the leftmost directory hides and the new child appears on the right, keeping the active cursor in visible slot 2 or 3 (1-indexed: column 3) while adjacent columns exist.
- Moving back left (`h`) slides `view_offset` left so the active cursor remains in column 2 whenever parent columns exist to the left.
- **`Ctrl-h` / `Ctrl-l`** move focus across currently visible columns **without** altering `view_offset` or closing columns.

### Child Preview Behavior (`ensure_child_preview`)
- Moving the cursor onto a **directory** (or a **symbolic link pointing to a directory**) loads its contents into `columns[active_col + 1]`, replacing any stale non-dirty preview and truncating clean grandchild columns.
- Moving the cursor onto a **regular file** (or a **file symlink**) leaves already-open right-hand columns visible side-by-side so you can keep viewing adjacent folders.
- Navigating between columns **never forces a save**; dirty `DirectoryBuffer`s remain in memory across all columns until `:w`, `:e`, or `:q!`. If you try to enter (`l` / `<Enter>`) a *different* child directory while an open sub-column on the right has unsaved edits, Euler warns instead of discarding those edits (you can still re-enter the already-open dirty child column).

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

| Key | On Directory (or Symlink to Dir) | On File (or Symlink to File) |
| :--- | :--- | :--- |
| **`l`** | Enters child column | Opens resolved file in `config.default_editor`; falls back to `config.opener` (`xdg-open`) if unset or binary not found |
| **`<Enter>`** | Enters child column | Opens resolved file with `config.opener` (`xdg-open`) detached |
| **`gx`** | Opens resolved dir with `config.opener` | Opens resolved file with `config.opener` (`xdg-open`) detached |
| **`go`** | Prompts `Open with: ` and opens resolved dir in specified program | Prompts `Open with: ` and opens resolved file in specified program |

### Terminal vs. GUI Detection in `go`
`App::is_terminal_program` suspends the TUI for interactive terminal programs (matching the configured `default_editor` binary or `vi`, `vim`, `nvim`, `nano`, `micro`, `hx`, `helix`, `kak`, `pico`, `joe`, `ed`, `less`, `more`, `view`, `man`) and spawns all other programs detached with asynchronous error reporting over `opener_tx`/`opener_rx`.

---

## Terminal Subshell & Nesting Guard (`EULER_LEVEL`)

- **`gt`, `:sh`, `:!`** suspend the TUI and launch an interactive `$SHELL` (falling back to `sh`) in the active column's directory.
- **`:!<cmd>`** runs `<cmd>` via `$SHELL -c` in the active directory, waits for `<Enter>` so you can inspect output, and reloads clean columns on return.
- **Nesting guard:** Every subshell spawned from Euler receives `EULER_LEVEL` (incremented from `0` to `1`, `2`, etc.). Running `euler` or `el` inside that subshell refuses to nest and prints:
  `Already inside Euler (level 1). Press Ctrl-D or type 'exit' to resume (or pass --new to nest).`
- Exiting the subshell (`Ctrl-D` or `exit`) immediately resumes the sleeping Euler instance and refreshes clean columns. Passing **`--new`** (`el --new [PATH]`) overrides the guard if you intentionally want a nested session.
