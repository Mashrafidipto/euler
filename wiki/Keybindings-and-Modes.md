# Keybindings and Modes

Euler implements 18 interactive modes defined in `Mode` ([src/input/mode.rs](../src/input/mode.rs)):
`Normal`, `Insert`, `MultiInsert`, `Visual` (char-wise `v` & line-wise `V`), `Multicursor` (`Ctrl-v`), `Command`, `Search`, `Flash`, `OpenWith`, `ConfirmModal`, `ConfirmOpenModal`, `ConfirmCloseGroupModal`, `DiffModal`, `ArchiveChoiceModal`, `FindModal`, `HelpModal`, `InfoModal`, and `BookmarkModal`.

> **Disabled Keys:**
> - **Arrow keys (`Up`, `Down`, `Left`, `Right`)** are ignored across all modes when `disable_arrow_keys: true` (default). When set to `false`, arrow keys navigate `ArchiveChoiceModal`, `ConfirmCloseGroupModal`, `ConfirmOpenModal`, `FindModal`, `BookmarkModal`, and `InfoModal` (Normal/Insert/Visual/Multicursor/`ConfirmModal`/`DiffModal`/`HelpModal` remain Vim-key only).
> - **Hyphen (`-`)** is explicitly a no-op in Normal mode.
> - **`<C-s>` and `<C-c><C-c>`** are not mapped for saving; saving and diff preview are triggered via `:w`, `:w!`, `:wq`, and `:d`.

---

## Normal Mode

### Navigation & Panes
| Key | Action |
| :--- | :--- |
| `h` | Move to parent / left directory column (loads parent dir if on leftmost column) |
| `l` | Enter child directory (or dir symlink), or open file in `default_editor` (prompts `ConfirmOpenModal` for binary/PDF/non-text files; falls back to `xdg-open` if unset); does nothing on `.` |
| `<Enter>` | Enter child directory (or dir symlink), or open file / `.` (current directory) with `opener` (`xdg-open`) |
| `Ctrl-h` / `Ctrl-l` | Switch focus between visible panes (including across `:e` split groups) without shifting `view_offset` |
| `Ctrl-q` | Close the active `:e` split group without quitting Euler (warns on unsaved edits) |
| `j` / `k` | Move cursor down / up (updates child directory preview) |
| `w` / `e` / `b` | Jump word forward / to end of word / backward within filename |
| `0` / `$` | Jump to start / end of filename |
| `f<c>` / `F<c>` / `t<c>` / `T<c>` | Jump forward / backward onto or till `<c>` on the active line |
| `n` / `N` | Repeat the most recent `f`/`F`/`t`/`T` char-find (or `/` filter match) in same / opposite direction |
| `gg` / `G` | Jump to first / last entry in buffer |
| `Ctrl-d` / `Ctrl-u` | Move cursor down / up 10 lines |

### Editing, Clipboard & Visual
| Key | Action |
| :--- | :--- |
| `i` / `a` | Enter Insert mode before / after cursor |
| `I` / `A` | Jump to start / end of filename and enter Insert mode |
| `o` / `O` | Insert blank line below / above and enter Insert mode (trailing `/` creates a directory) |
| `c<motion>` / `cc` | Change motion (`cw`, `c$`, `c0`, `ce`, `cb`, `ch`, `cl`, `cf`/`cF`/`ct`/`cT`, `cn`/`cN`) or clear entire line and enter Insert mode |
| `C` | Clear from cursor to end of line and enter Insert mode |
| `r<char>` | Replace character under cursor with `<char>` |
| `x` | Delete character under cursor |
| `dd` | Cut current line into internal clipboard (marks entry for move or deletion on `:w`) |
| `d<motion>` | Delete motion (`dw`, `d$`, `d0`, `de`, `db`, `dh`, `dl`, `df`/`dF`/`dt`/`dT`, `dn`/`dN`) into inline text clipboard |
| `D` | Delete from cursor to end of line |
| `yy` | Yank (copy) current line into internal clipboard |
| `p` / `P` | Paste line(s) below / above cursor, or paste inline text from char-wise Visual yank/delete after / before cursor |
| `v` / `V` / `Ctrl-v` | Enter char-wise Visual (`v`), line-wise Visual (`V`), or Multicursor (`Ctrl-v`) |
| `u` / `Ctrl-r` | Global Undo / Redo across all columns and committed disk batches |

### Search, Flash, Openers & Utilities
| Key | Action |
| :--- | :--- |
| `/` | Live-filter the active column (`glob` e.g. `/ *.md` or substring/name part); `<Enter>` keeps filter active, `Esc` cancels/clears |
| `n` / `N` | Step to next / previous matched item in filtered view (or re-apply last `/` filter after clearing with `Esc`) |
| `zk` | Enter Flash mode (`flash.nvim`-style incremental screen-wide search with jump labels) |
| `gf` / `gd` / `gs` | Open recursive fuzzy Finder rooted in active directory filtered to `[Files]` / `[Folders]` / `[All]` |
| `g.` | Toggle hidden dotfiles (`config.show_hidden`) and reload clean columns |
| `m` | Toggle bookmark for selected folder (or `.`), or file in `~/.config/euler/bookmarks.yaml` |
| `gb` | Open the separated Folders / Files Bookmark Menu (`BookmarkModal`) |
| `gi` | Open file/folder/symlink properties modal (path, type, size, permissions, owner, timestamps, pending status) |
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
| `w` / `e` / `b` / `0` / `$` / `f`/`F`/`t`/`T`/`n`/`N` | Extend selection using inline motions |
| `j` / `k` / `gg` / `G` / `Ctrl-d` / `Ctrl-u` | Extend selection vertically across lines (auto-highlights whole lines across multiple rows) |
| `v` / `V` / `Ctrl-v` | Exit or switch between char-wise, line-wise, and Multicursor modes |
| `o` | Swap anchor and cursor ends of the selection |
| `d` / `x` | Cut selected text (single line) or selected lines (multi-line / `V`) |
| `c` / `s` | Cut selection and enter Insert mode (replaces selected characters on a single line) |
| `y` | Yank selected text (single line) or selected lines (multi-line / `V`) |
| `Esc` | Return to Normal mode |

### Multicursor Mode (`Ctrl-v`) & Live Multiline Cursor (`MultiInsert`)
- **Cursors (`Ctrl-v`):** Places an independent cursor on each non-`.` line in the vertical span (`j`/`k`/`gg`/`G`/`Ctrl-d`/`Ctrl-u`). Horizontal motions (`w`, `e`, `b`, `0`, `$`, `h`, `l`, `f`/`F`/`t`/`T`, `n`/`N`) move every cursor independently on its own filename without creating a selection rectangle. Press `v` inside Multicursor to toggle per-cursor visual selection (`o` swaps ends).
- **Core Operators:**
  - `i` / `a` — Start live `MultiInsert` before / after each cursor (or before / after each per-cursor `v` selection).
  - `I` / `A` — Start live `MultiInsert` at column `0` / end of each line.
  - `d<motion>` / `c<motion>` (e.g., `dw`, `de`, `dt.`, `cw`, `ce`, `ct.`) — Delete / change independently on each line (`dd` deletes cursor lines; `cc` clears cursor lines and enters `MultiInsert`). When `v` selection is active, `d`/`x`/`c`/`s` act immediately on each cursor's selected span.
  - `x` / `s` / `D` / `C` — Delete / change the character under each cursor or to end of each line.
  - `r<char>` — Replace the character under each cursor (or each per-cursor `v` selection) with `<char>`.
- **In `MultiInsert`:** Typed characters, `Backspace`, `Delete`, `Ctrl-w`, and `Ctrl-u` apply simultaneously to every active cursor row in real time; `<Enter>` or `Esc` commits back to `Normal`, and a single `u` reverts the entire session.

### Flash Mode (`zk`)
Type characters to incrementally filter all visible columns (`Flash: <query>`); continuation characters of existing matches are excluded from labels so typing can keep narrowing matches while any highlighted label key jumps directly to that match (or press `<Enter>` for the first match / `Esc` to cancel). Note: `.` current-directory rows are excluded from search/Flash targets and protected from text/line edits.

---

## Command Mode (`:`)

| Command | Action |
| :--- | :--- |
| `:e [dir]` / `:edit [dir]` | Open `[dir]` (or folder under cursor) in a split workspace group (`[2, 2]` -> `[2, 1, 1]` -> `[1, 1, 1, 1]`, picking any open group to replace via `ConfirmCloseGroupModal` on a 5th split) |
| `:trash` / `:tr` | Open the XDG Trash `files` directory (`$XDG_DATA_HOME/Trash/files` or `~/.local/share/Trash/files`) in a split workspace group (creating it if empty; behaves like any regular directory) |
| `:bm` / `:bookmark[s]` | Open the separated Folders / Files Bookmark Menu (`BookmarkModal`) |
| `:close[!] [n]` / `:clo[!] [n]` / `:bd[!] [n]` | Close the active (or `1..=4` numbered) `:e` split group without quitting Euler; warns if dirty unless `!` is appended, and refuses on the last remaining group |
| `:d` / `:diff` | Preview all pending filesystem changes across dirty columns without writing to disk |
| `:w` / `:write` | Compute diff across all dirty columns; commit immediately, or open `ConfirmModal` when `confirm_diff: true` on deletions or whenever deleting from XDG Trash |
| `:w!` | Force commit all changes without confirmation (still opens `ConfirmModal` with permanent-deletion warning when deleting inside XDG Trash) |
| `:q` / `:quit` | Quit Euler (blocked with status warning if any column is dirty) |
| `:q!` | Force quit immediately, discarding uncommitted edits |
| `:wq` / `:x` | Save all dirty columns (prompting on deletions when `confirm_diff: true`, and always prompting on permanent XDG Trash deletions) and quit |
| `:find [query]` | Open recursive fuzzy Finder (`[All]`), optionally pre-filled with `[query]` |
| `:!<cmd>` | Run `<cmd>` via `$SHELL -c` in the active directory and pause for `<Enter>` |
| `:!` / `:sh` / `:shell` | Open an interactive `$SHELL` in the active directory |
| `:h` / `:help` | Open the keybinding cheatsheet modal |
| `:set cursorline` / `:set cul` | Enable full cursor-line highlighting |
| `:set nocursorline` / `:set nocul` | Disable full cursor-line highlighting |

---

## Finder, Diff, Confirm, Archive Choice & Help Modals

- **Recursive Fuzzy Finder Modal (`FindModal`, `gf` / `gd` / `gs` / `:find [query]`):**
  - Type to fuzzy-filter files and folders under the active directory (supports whitespace-separated tokens and `.gitignore`-aware background streaming).
  - `Ctrl-n` / `Ctrl-p` move selection down / up (`Down` / `Up` arrows also work when `disable_arrow_keys: false`).
  - `Tab` / `Ctrl-t` cycles `[All]` → `[Files]` → `[Folders]`.
  - `Ctrl-h` toggles hidden dotfiles and `.gitignore` filtering.
  - `Backspace` / `Ctrl-w` / `Ctrl-u` delete character / delete previous word / clear query.
  - `<Enter>` jumps Euler's columns directly to the item (preserving stashed dirty panes); `Ctrl-o` jumps and immediately opens (`$EDITOR` / enter directory); `Esc` closes.
- **Pending Diff Modal (`DiffModal`, `:d` / `:diff`):** Scroll pending changes with `j` / `k` or `Ctrl-d` / `Ctrl-u` (shows a permanent-deletion warning banner and `[PERM]` badge when deleting items inside XDG Trash); press `w` to apply changes (`:w` flow), or `Esc`, `q`, or `<Enter>` to close without writing to disk.
- **Diff Confirmation Modal (`ConfirmModal`):** `y` or `<Enter>` applies the `FsPlan`; `n`, `q`, or `Esc` aborts; `j` / `k` or `Ctrl-d` / `Ctrl-u` scrolls the action list (always shown with a permanent-deletion warning when deleting entries inside XDG Trash, regardless of `confirm_diff` or `:w!`).
- **Non-Text Open Confirmation Modal (`ConfirmOpenModal`):** Triggered when pressing `l` on a binary file, PDF, archive, media file, or special file with an editor configured; press `y` (or `<Enter>` on the default option) to open in `$EDITOR`, `o` or `x` to open with `config.opener` (`xdg-open`), `j` / `k` (`Ctrl-n` / `Ctrl-p`) to switch choices, or `n` / `q` / `Esc` to cancel.
- **Close Group Confirmation Modal (`ConfirmCloseGroupModal`):** Triggered by `:e`, `:trash`/`:tr`, or Bookmark Menu folder/parent-dir opens when 4 workspace groups are already open, listing all 4 open groups (`1..=4`) and their unsaved pane counts; press `1`-`4` directly or `j` / `k` (`Ctrl-n` / `Ctrl-p`) + `<Enter>` / `y` to close the chosen group and open the new folder, or `n` / `q` / `Esc` to abort.
- **Archive Format Mismatch Modal (`ArchiveChoiceModal`):** Shown when renaming/copying an archive to a different archive extension (e.g. `f1.tar.gz` → `f1.zip`). Press `1` to convert format, `2` to wrap the archive inside the new archive, `r` for plain rename/copy, `j` / `k` + `<Enter>` to select, or `n` / `q` / `Esc` to cancel.
- **Help Modal (`HelpModal`):** Scroll with `j` / `k`, `Ctrl-d` / `Ctrl-u`, or `g` / `G` (top / bottom); press `Esc`, `q`, or `<Enter>` to close the modal.
- **Properties Modal (`InfoModal`, `gi`):** Inspect filesystem metadata (and pending buffer status) for the selected file, folder, `.`, or symlink; scroll with `j` / `k`, `Ctrl-d` / `Ctrl-u`, or `g` / `G`, and press `Esc`, `q`, or `<Enter>` to close.
- **Bookmark Menu (`BookmarkModal`, `gb` / `:bm`):** Browse separated `[Folders]` and `[Files]` bookmarks saved in `~/.config/euler/bookmarks.yaml`:
  - `Tab` / `Shift-Tab` / `1` / `2` / `H` / `L` switch between `[1] Folders` and `[2] Files`.
  - `j` / `k` (`Ctrl-n` / `Ctrl-p`), `Ctrl-d` / `Ctrl-u`, `gg` / `G` navigate entries.
  - `<Enter>` opens a bookmarked folder in a split pane (`:e` / `ConfirmCloseGroupModal` rules) or opens a bookmarked file's parent directory in a split pane focusing the file; `l` opens folders in a split pane or opens files in `$EDITOR` (with binary/PDF confirmation); `gx` opens the selected folder or file via `config.opener` (`xdg-open`).
  - `dd` (or `D` / `Delete` / `Backspace`) removes the highlighted bookmark; `Esc` / `q` closes the panel.
