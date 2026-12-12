//! Modal state definitions and Vim-compatible line/selection motion helpers.

pub mod mode;
pub mod motions;

pub use mode::{BookmarkTab, FileProperties, FlashMatch, Mode, PropertyRow, PropertyTone};
pub use motions::{
    find_char_on_line, move_cursor_on_line, move_word_backward, move_word_end, move_word_forward,
    operator_motion_range, per_cursor_selection_range, visual_char_range_for_row, word_change_end,
    CharFind, CharFindKind, LineMotion,
};
