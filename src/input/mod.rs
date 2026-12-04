//! Modal state definitions and Vim-compatible line/selection motion helpers.

pub mod mode;
pub mod motions;

pub use mode::{FlashMatch, Mode};
pub use motions::{
    find_char_on_line, move_word_backward, move_word_end, move_word_forward,
    visual_block_range_for_row, visual_char_range_for_row, word_change_end, CharFind,
    CharFindKind,
};
