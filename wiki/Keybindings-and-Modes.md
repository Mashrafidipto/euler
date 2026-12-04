# Keybindings and Modes

Euler implements 13 interactive modes defined in `Mode` ([src/input/mode.rs](../src/input/mode.rs)):
`Normal`, `Insert`, `MultiInsert`, `Visual` (char-wise `v` & line-wise `V`), `VisualBlock` (`Ctrl-v`), `Command`, `Search`, `Flash`, `OpenWith`, `ConfirmModal`, `DiffModal`, `ArchiveChoiceModal`, and `HelpModal`.

> **Disabled Keys:**
> - **Arrow keys (`Up`, `Down`, `Left`, `Right`)** are ignored across all modes when `disable_arrow_keys: true` (default).
> - **Hyphen (`-`)** is explicitly a no-op in Normal mode.
> - **`<C-s>` and `<C-c><C-c>`** are not mapped for saving; saving and diff preview are triggered via `:w`, `:w!`, `:wq`, and `:d`.

---

## Normal Mode

### Navigation & Panes
| Key | Action |
| :--- | :--- |
| `h` | Move to parent / left directory column (loads parent dir if on leftmost column) |
| `l` | Enter child directory (or dir symlink), or open file / `.` (current directory) in `default_editor` (falls back to `xdg-open`) |
| `<Enter>` | Enter child directory (or dir symlink), or open file / `.` (current directory) with `opener` (`xdg-open`) |
| `Ctrl-h` / `Ctrl-l` | Switch focus between visible columns without shifting `view_offset` |
| `j` / `k` | Move cursor down / up (updates child directory preview) |
| `w` / `e` / `b` | Jump word forward / to end of word / backward within filename |
| `0` / `$` | Jump to start / end of filename |
| `f<c>` / `F<c>` / `t<c>` / `T<c>` | Jump forward / backward onto or till `<c>` on the active line |
| `;` / `,` | Repeat last `f`/`F`/`t`/`T` search in same / opposite direction |
| `gg` / `G` | Jump to first / last entry in buffer |
| `Ctrl-d` / `Ctrl-u` | Move cursor down / up 10 lines |

### Editing, Clipboard & Visual
| Key | Action |
| :--- | :--- |
| `i` / `a` | Enter Insert mode before / after cursor |
| `I` / `A` | Jump to start / end of filename and enter Insert mode |
| `o` / `O` | Insert blank line below / above and enter Insert mode (trailing `/` creates a directory) |
| `cw` / `cc` | Change word / clear entire line and enter Insert mode |
| `C` | Clear from cursor to end of line and enter Insert mode |
| `r<char>` | Replace character under cursor with `<char>` |
| `x` | Delete character under cursor |
| `dd` | Cut current line into internal clipboard (marks entry for move or deletion on `:w`) |
| `D` | Delete from cursor to end of line |
| `yy` | Yank (copy) current line into internal clipboard |
| `p` / `P` | Paste line(s) below / above cursor, or paste inline text from char-wise Visual yank/delete after / before cursor |
| `v` / `V` / `Ctrl-v` | Enter char-wise Visual (`v`), line-wise Visual (`V`), or Visual Block multiline cursor (`Ctrl-v`) |
| `u` / `Ctrl-r` | Global Undo / Redo across all columns and committed disk batches |

### Search, Flash, Openers & Utilities
| Key | Action |
| :--- | :--- |
| `/` | Enter screen-wide Search mode (`/pattern`) across all visible columns |
| `n` / `N` | Jump to next / previous case-insensitive match across all visible columns |
| `zk` | Enter Flash mode (`flash.nvim`-style incremental screen-wide search with jump labels) |
| `g.` | Toggle hidden dotfiles (`config.show_hidden`) and reload clean columns |
| `gx` | Open selected item (resolving symlinks) with `config.opener` (`xdg-open`) |
| `go` | Prompt `Open with: ` and open selected item (resolving symlinks) in that program |
| `gt` | Suspend Euler and open an interactive `$SHELL` in the active directory (exports `EULER_LEVEL`; running `el` inside warns instead of nesting unless `--new` is passed) |
| `:` | Enter Command mode |

---

## Insert Mode

| Key | Action |
| :--- | :--- |
| Printable characters | Insert character at cursor |
| `Backspace` / `Delete` | Delete character before / under cursor |
| `<Enter>` | Insert a new blank line below |
| `Ctrl-w` | Delete previous whitespace-delimited word |
| `Ctrl-u` | Clear from start of line to cursor |
| `Esc` | Return to Normal mode and refresh child preview |

---

## Visual Modes (`v` / `V` / `Ctrl-v`) & Flash Mode (`zk`)

### Visual Mode (`v` char-wise, `V` line-wise)
| Key | Action |
| :--- | :--- |
| `h` / `l` | Move selection end left / right (in char-wise `v` mode; never opens files) |
| `w` / `e` / `b` / `0` / `$` / `f`/`F`/`t`/`T`/`;`/`,` | Extend selection using inline motions |
| `j` / `k` / `gg` / `G` / `Ctrl-d` / `Ctrl-u` | Extend selection vertically across lines (auto-highlights whole lines across multiple rows) |
| `v` / `V` / `Ctrl-v` | Exit or switch between char-wise, line-wise, and Visual Block modes |
| `o` | Swap anchor and cursor ends of the selection |
| `d` / `x` | Cut selected text (single line) or selected lines (multi-line / `V`) |
| `c` / `s` | Cut selection and enter Insert mode (replaces selected characters on a single line) |
| `y` | Yank selected text (single line) or selected lines (multi-line / `V`) |
| `Esc` | Return to Normal mode |

### Visual Block Mode (`Ctrl-v`) & Live Multiline Cursor (`MultiInsert`)
- **Selection (`Ctrl-v`):** Selects a rectangular column span across rows (excluding `.`). Vertical motions preserve `target_col` across short middle lines, `$` anchors the right edge at each line's own end, and `l` stops safely at end-of-line without opening files.
- **Core Block Operators:**
  - `I` — Start live `MultiInsert` before the left block column (clamped to end-of-line on shorter filenames).
  - `A` — Start live `MultiInsert` after the right block column (or at each line's own end when `$` was used).
  - `c` / `s` — Delete the selected rectangle across all selected rows and enter live `MultiInsert`.
  - `d` / `x` — Delete the selected rectangle across all selected rows cleanly.
  - `r<char>` — Replace every selected character in the block with `<char>`.
- **In `MultiInsert`:** Typed characters, `Backspace`, `Delete`, `Ctrl-w`, and `Ctrl-u` apply simultaneously to every active cursor row in real time; `<Enter>` or `Esc` commits back to `Normal`, and a single `u` reverts the entire session.

### Flash Mode (`zk`)
Type characters to incrementally filter all visible columns (`Flash: <query>`); continuation characters of existing matches are excluded from labels so typing can keep narrowing matches while any highlighted label key jumps directly to that match (or press `<Enter>` for the first match / `Esc` to cancel). Note: `.` current-directory rows are excluded from search/Flash targets and protected from text/line edits.

---

## Command Mode (`:`)

| Command | Action |
| :--- | :--- |
| `:d` / `:diff` | Preview all pending filesystem changes across dirty columns without writing to disk |
| `:w` / `:write` | Compute diff across all dirty columns; commit immediately, or open `ConfirmModal` if deletions exist and `confirm_diff: true` |
| `:w!` | Force commit all changes across all dirty columns without confirmation |
| `:q` / `:quit` | Quit Euler (blocked with status warning if any column is dirty) |
| `:q!` | Force quit immediately, discarding uncommitted edits |
| `:wq` / `:x` | Save all dirty columns (prompting only on deletions if `confirm_diff: true`) and quit |
| `:e` / `:edit` | Reload active directory column from disk, discarding its uncommitted edits |
| `:!<cmd>` | Run `<cmd>` via `$SHELL -c` in the active directory and pause for `<Enter>` |
| `:!` / `:sh` / `:shell` | Open an interactive `$SHELL` in the active directory |
| `:h` / `:help` | Open the keybinding cheatsheet modal |
| `:set cursorline` / `:set cul` | Enable full cursor-line highlighting |
| `:set nocursorline` / `:set nocul` | Disable full cursor-line highlighting |

---

## Diff, Confirm, Archive Choice & Help Modals

- **Pending Diff Modal (`DiffModal`, `:d` / `:diff`):** Scroll pending changes with `j` / `k` or `Ctrl-d` / `Ctrl-u`; press `w` to apply changes (`:w` flow), or `Esc`, `q`, or `<Enter>` to close without writing to disk.
- **Diff Confirmation Modal (`ConfirmModal`):** `y` or `<Enter>` applies the `FsPlan`; `n`, `q`, or `Esc` aborts; `j` / `k` or `Ctrl-d` / `Ctrl-u` scrolls the action list.
- **Archive Format Mismatch Modal (`ArchiveChoiceModal`):** Shown when renaming/copying an archive to a different archive extension (e.g. `f1.tar.gz` → `f1.zip`). Press `1` to convert format, `2` to wrap the archive inside the new archive, `r` for plain rename/copy, `j` / `k` + `<Enter>` to select, or `n` / `q` / `Esc` to cancel.
- **Help Modal (`HelpModal`):** Scroll with `j` / `k` or `Ctrl-d` / `Ctrl-u`; press `Esc`, `q`, or `<Enter>` to close the modal.
