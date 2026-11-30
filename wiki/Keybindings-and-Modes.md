# Keybindings and Modes

Euler implements 9 interactive modes defined in `Mode` ([src/input/mode.rs](../src/input/mode.rs)):
`Normal`, `Insert`, `VisualLine`, `Command`, `Search`, `OpenWith`, `ConfirmModal`, `ArchiveChoiceModal`, and `HelpModal`.

> **Disabled Keys:**
> - **Arrow keys (`Up`, `Down`, `Left`, `Right`)** are ignored across all modes when `disable_arrow_keys: true` (default).
> - **Hyphen (`-`)** is explicitly a no-op in Normal mode.

---

## Normal Mode

### Navigation & Panes
| Key | Action |
| :--- | :--- |
| `h` | Move to parent / left directory column (loads parent dir if on leftmost column) |
| `l` | Enter directory (or dir symlink) / open file (or file symlink target) in `default_editor` (falls back to `xdg-open`) |
| `<Enter>` | Enter directory (or dir symlink) / open file (or file symlink target) with `opener` (`xdg-open`) |
| `Ctrl-h` / `Ctrl-l` | Switch focus between visible columns without shifting `view_offset` |
| `j` / `k` | Move cursor down / up (updates child directory preview) |
| `w` / `b` | Jump forward / backward by whitespace-delimited word within filename |
| `0` / `$` | Jump to start / end of filename |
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
| `p` / `P` | Paste clipboard item(s) below / above cursor |
| `V` | Enter Visual Line mode |
| `u` / `Ctrl-r` | Global Undo / Redo across all columns and committed disk batches |

### Search, Openers & Utilities
| Key | Action |
| :--- | :--- |
| `/` | Enter Search mode (`/pattern`) |
| `n` / `N` | Jump to next / previous case-insensitive filename match |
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

## Visual Line Mode (`V`)

| Key | Action |
| :--- | :--- |
| `j` / `k` | Extend line selection down / up |
| `d` / `x` | Cut selected lines to clipboard (marks entries for move or delete) |
| `y` | Yank selected lines to clipboard |
| `Esc` | Return to Normal mode |

---

## Command Mode (`:`)

| Command | Action |
| :--- | :--- |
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

## Confirm, Archive Choice & Help Modals

- **Diff Confirmation Modal (`ConfirmModal`):** `y` or `<Enter>` applies the `FsPlan`; `n`, `q`, or `Esc` aborts; `j` / `k` scrolls the action list.
- **Archive Format Mismatch Modal (`ArchiveChoiceModal`):** Shown when renaming/copying an archive to a different archive extension (e.g. `f1.tar.gz` → `f1.zip`). Press `1` to convert format, `2` to wrap the archive inside the new archive, `r` for plain rename/copy, `j` / `k` + `<Enter>` to select, or `n` / `q` / `Esc` to cancel.
- **Help Modal (`HelpModal`):** `Esc`, `q`, or `<Enter>` closes the modal.
