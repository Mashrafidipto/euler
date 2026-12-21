1. - [x] make a small named binary el.
1. - [x] l open files in xdg-open.
1. - [x] Undo is not working properly . Program crashes after delete file op then renameing a file or folder. Then pressing undo undoes both op . And pasting it crashes the program again.
1. - [x] Try to keep the cursor in no 2 or 3 len . (Implemented: 4-column sliding viewport via `view_offset` keeps active cursor in column 2 or 3 when hiding 1st column and showing new child on the right; `Ctrl-h` / `Ctrl-l` move cursor across visible panes without changing the layout)
1. - [x] Make the cursor more noticabel . Don't highlight the opened folder deeply . A simple highlight will do . 
1. - [x] I changed my mind . l will open in Editor as previously done and enter will open file in xdg-open. 
1. - [x] The below code falls back to vim . Don't do that .Try to onen in xdg-open if no other option is found . 
1. - [x] Show an Error if xdg-open fails.
1. - [x] When I undo works per column . That is not the expected behavious. Undo and redo should work on everything. 
1. - [x] Open a file in a user-specified program with `go`.
1. - [x] Link to files doesn't open properly (?) Not sure. Only tried with symbolic link. opening a link should open the original file. If can't open show an error message. 
1. - [x] `~/.config/euler/config.yaml` does not seem to work. I have created one and it does not seem to work.
1. - [x] there should be a way to use terminal from the app. :! like vim or other way should be discussed.
1. - [x] unzip all zip , tar and orther zipped folder should be extracted by just removing the extension and it will create a folder with that name that has the extracted files in it. 
        If unziping tools are not present there should be showen an error. 
1. - [x] also zipping or making a compressed files can be done by making the folder the name folder.zip or other files formats. both this and previous commands shuld work even if they 
         are copied from another place and plced into another folder.
1. - [ ] IGNORE: There should be a way to create link. Options should be discussed.
1. - [x] e should go to the end of the word.
1. - [x] / should search the entire screen. 
1. - [x] zk should act like the flash plugin in neovim.
1. - [x] f search function should work in neovim. 
1. - [x] change visual line mode to visual mode and make it work like in vim/nvim.
1. - [x] There seems to be some poblem with the new implemented flash settings. When I run this I see a bunch of charactes appearing in the side. (Fixed: replaced ambiguous-width Flash prompt with `"Flash: "`, clamped column/header/status/modal rendering by terminal display width, and expanded rightmost column width to consume trailing cells cleanly)
1. - [x] When I make a change like deleting a file I cann't close the plane without saving the changes. I don't want this behaviour. (Implemented: switching away from or closing a dirty child pane stashes its `DirectoryBuffer` in `stashed_buffers` so pending edits stay in memory until `:w`, `:e`, or `:q!`)
1. - [x] When I create a folder ,the creted folder gets sorted and my cursor moves to a different file. I want the cursor to stay in the created file or folder. (Implemented: `DirectoryBuffer::reload` tracks the active line's cleaned name / top-level path component and keeps cursor focus on it after disk reload and sorting)
1. - [x] When I am in a folder I can't sellect the folder to open. I should be able to sellect the folder without leaving the pane. (Implemented: read-only `.` current-directory entry pinned at row 0 of each pane; opening `.` via `<Enter>`, `l`, `gx`, or `go` opens the current folder directly)
1. - [x] I want to implement multiline cursor and it should start with c-v work like a multiline cursor . How hard is it to implement ? (Implemented: `Ctrl-v` Visual Block selection with `I`/`A`/`c`/`s`/`d`/`x`/`r<ch>` launching live `MultiInsert` across all selected non-`.` lines, clamping shorter filenames cleanly)
1. - [x] I want to see the properties of a file with a key binding . Make it simple like "gi" . (Implemented: `gi` opens `Mode::InfoModal` displaying name, path, type, symlink target/status, human+byte size, directory item summary, permissions, owner/group, links/inode, UTC timestamps, and pending buffer changes)
1. - [x] I want to open multiple folder with cmdline input like " el a/ b/" and most 4 ignore if more. if any name is wrong quit with a proper error message. (Implemented: CLI accepts up to 4 directories opened as split workspace groups, ignores extra arguments beyond 4, and validates all target folders before terminal setup so invalid/non-directory paths quit cleanly with an error message)
1. - [x] Add option to open trash with :trash or :tr . If nothing similar exists . It will one on a pane and behave like any other dir. (Implemented: `:trash` / `:tr` creates if needed and opens `$XDG_DATA_HOME/Trash/files` in a split pane group just like `:e`, supporting navigation, restoring via `dd`+`p`, and permanently removing deleted items inside Trash/files)
1. - [x] when I am extracting a dir make it that it does not create a new folder if the inner folder and the outer folder has same name. (Implemented: `extract_archive` flattens one level when the extracted staging dir contains exactly one real directory with the same name as `dest_dir`, while `convert_archive` preserves exact archive layout)
1. - [x] I encountered this error when I extract an archive and move to that extracted folder and move the inner folder out to the parent dir and delete the original folder , this fails. (Fixed: `finalize_plan_actions` stages descendant-to-vacated-ancestor `Move`/`Rename`/`Copy` transfers such as `Move D/sub -> D` + `Delete D` / `Rename D -> D_old` through a unique temp path so extraction -> move out -> delete outer commits, undoes, and redoes cleanly)
1. - [x] in this program keybindings like dw, d$, c$ these functionality don't work. (Fixed in `v1.1.0`: Normal-mode `d<motion>` and `c<motion>` now reuse `read_line_motion()` and `operator_motion_range()`, supporting `dw`/`cw`, `d$`/`c$`, `d0`/`c0`, `de`/`ce`, `db`/`cb`, `dh`/`ch`, `dl`/`cl`, `df`/`dF`/`dt`/`dT`, `cf`/`cF`/`ct`/`cT`, `dn`/`dN`, and `cn`/`cN`)

* commit any future changes with a proper message.
