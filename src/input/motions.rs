//! Vim/Neovim horizontal line motions (`w`, `b`, `e`, `cw`, `f`/`F`/`t`/`T`, `;`/`,`).

/// Character class used by Vim word motions (`w`, `e`, `b`, `cw`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WordClass {
    Whitespace,
    Keyword,
    Punctuation,
}

/// Classify a character into whitespace, keyword (`alphanumeric` or `_`), or punctuation.
fn classify_char(c: char) -> WordClass {
    if c.is_whitespace() {
        WordClass::Whitespace
    } else if c.is_alphanumeric() || c == '_' {
        WordClass::Keyword
    } else {
        WordClass::Punctuation
    }
}

/// Move forward to the start of the next word (Vim `w`).
pub fn move_word_forward(text: &str, col: usize) -> usize {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return 0;
    }

    let mut i = col.min(chars.len() - 1);
    let start_cls = classify_char(chars[i]);

    if start_cls != WordClass::Whitespace {
        while i < chars.len() && classify_char(chars[i]) == start_cls {
            i += 1;
        }
    }
    while i < chars.len() && classify_char(chars[i]) == WordClass::Whitespace {
        i += 1;
    }

    i.min(chars.len() - 1)
}

/// Move forward to the end of the current or next word (Vim `e`).
pub fn move_word_end(text: &str, col: usize) -> usize {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return 0;
    }

    let mut i = col.min(chars.len() - 1);
    if i + 1 < chars.len() {
        i += 1;
    }

    while i < chars.len() && classify_char(chars[i]) == WordClass::Whitespace {
        i += 1;
    }
    if i >= chars.len() {
        return chars.len() - 1;
    }

    let cls = classify_char(chars[i]);
    while i + 1 < chars.len() && classify_char(chars[i + 1]) == cls {
        i += 1;
    }
    i
}

/// Move backward to the start of the previous or current word (Vim `b`).
pub fn move_word_backward(text: &str, col: usize) -> usize {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() || col == 0 {
        return 0;
    }

    let mut i = col.min(chars.len()) - 1;
    while i > 0 && classify_char(chars[i]) == WordClass::Whitespace {
        i -= 1;
    }

    let cls = classify_char(chars[i]);
    while i > 0 && classify_char(chars[i - 1]) == cls {
        i -= 1;
    }
    i
}

/// Exclusive end index for `cw` from `col` (matches Vim `ce` on non-whitespace).
pub fn word_change_end(text: &str, col: usize) -> usize {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() || col >= chars.len() {
        return col.min(chars.len());
    }

    let cls = classify_char(chars[col]);
    let mut end = col;
    while end < chars.len() && classify_char(chars[end]) == cls {
        end += 1;
    }
    end
}

/// Direction and stopping rule for inline character find motions (`f`, `F`, `t`, `T`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CharFindKind {
    Forward,      // f<ch>
    Backward,     // F<ch>
    TillForward,  // t<ch>
    TillBackward, // T<ch>
}

impl CharFindKind {
    /// Return the opposite search direction (used by `,` to reverse `;`).
    pub fn reversed(self) -> Self {
        match self {
            CharFindKind::Forward => CharFindKind::Backward,
            CharFindKind::Backward => CharFindKind::Forward,
            CharFindKind::TillForward => CharFindKind::TillBackward,
            CharFindKind::TillBackward => CharFindKind::TillForward,
        }
    }
}

/// Stored inline character-find motion for repeating with `;` and `,`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CharFind {
    pub kind: CharFindKind,
    pub ch: char,
}

/// Find the target column on `text` from `col` for `f`/`F`/`t`/`T`.
pub fn find_char_on_line(text: &str, col: usize, find: CharFind) -> Option<usize> {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return None;
    }
    let col = col.min(chars.len() - 1);

    match find.kind {
        CharFindKind::Forward => ((col + 1)..chars.len()).find(|&i| chars[i] == find.ch),
        CharFindKind::TillForward => ((col + 1)..chars.len())
            .find(|&i| chars[i] == find.ch)
            .and_then(|i| (i > col + 1).then_some(i - 1)),
        CharFindKind::Backward => (0..col).rev().find(|&i| chars[i] == find.ch),
        CharFindKind::TillBackward => (0..col)
            .rev()
            .find(|&i| chars[i] == find.ch)
            .and_then(|i| (i + 1 < col).then_some(i + 1)),
    }
}

/// Compute the character selection range (inclusive start, exclusive end) for `row` in Visual mode.
/// Returns `None` if `row` is outside the selection.
pub fn visual_char_range_for_row(
    start_row: usize,
    start_col: usize,
    cursor_row: usize,
    cursor_col: usize,
    line_wise: bool,
    row: usize,
    line_len: usize,
) -> Option<std::ops::Range<usize>> {
    let ((r1, c1), (r2, c2)) = if (start_row, start_col) <= (cursor_row, cursor_col) {
        ((start_row, start_col), (cursor_row, cursor_col))
    } else {
        ((cursor_row, cursor_col), (start_row, start_col))
    };

    if row < r1 || row > r2 {
        return None;
    }

    if line_wise || r1 != r2 {
        return Some(0..line_len);
    }

    if line_len == 0 {
        Some(0..0)
    } else {
        let low = c1.min(line_len - 1);
        let high = (c2.min(line_len - 1)) + 1;
        Some(low..high)
    }
}

/// Compute the rectangular character range (`start..end`) for `row` in Visual Block (`Ctrl-v`) mode.
/// Returns `None` if `row` lies outside the selection bounds.
pub fn visual_block_range_for_row(
    start_row: usize,
    start_col: usize,
    cursor_row: usize,
    target_col: usize,
    dollar_end: bool,
    row: usize,
    line_len: usize,
) -> Option<std::ops::Range<usize>> {
    let (low_row, high_row) = if start_row <= cursor_row {
        (start_row, cursor_row)
    } else {
        (cursor_row, start_row)
    };

    if row < low_row || row > high_row {
        return None;
    }
    if line_len == 0 {
        return Some(0..0);
    }

    let (min_col, max_col) = if start_col <= target_col {
        (start_col, target_col)
    } else {
        (target_col, start_col)
    };

    if min_col >= line_len {
        return Some(line_len..line_len);
    }

    let end = if dollar_end {
        line_len
    } else {
        (max_col + 1).min(line_len)
    };
    Some(min_col..end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_word_motions_e_w_b() {
        let s = "foo_bar.tar.gz";
        // 'e' jumps to end of keyword / punctuation segments
        assert_eq!(move_word_end(s, 0), 6); // 'r'
        assert_eq!(move_word_end(s, 6), 7); // '.'
        assert_eq!(move_word_end(s, 7), 10); // 'r'
        assert_eq!(move_word_end(s, 10), 11); // '.'
        assert_eq!(move_word_end(s, 11), 13); // 'z'

        // 'w' and 'b'
        assert_eq!(move_word_forward(s, 0), 7);
        assert_eq!(move_word_forward(s, 7), 8);
        assert_eq!(move_word_backward(s, 13), 12);
        assert_eq!(move_word_backward(s, 12), 11);

        // Spaces
        assert_eq!(move_word_end("hello   world", 0), 4);
        assert_eq!(move_word_end("hello   world", 4), 12);
    }

    #[test]
    fn test_char_find_f_t_motions() {
        let s = "alpha.tar.gz";
        let f_dot = CharFind {
            kind: CharFindKind::Forward,
            ch: '.',
        };
        assert_eq!(find_char_on_line(s, 0, f_dot), Some(5));
        assert_eq!(find_char_on_line(s, 5, f_dot), Some(9));
        assert_eq!(find_char_on_line(s, 9, f_dot), None);

        let b_a = CharFind {
            kind: CharFindKind::Backward,
            ch: 'a',
        };
        assert_eq!(find_char_on_line(s, 9, b_a), Some(7));
        assert_eq!(find_char_on_line(s, 7, b_a), Some(4));

        let t_dot = CharFind {
            kind: CharFindKind::TillForward,
            ch: '.',
        };
        assert_eq!(find_char_on_line(s, 0, t_dot), Some(4));
        assert_eq!(find_char_on_line(s, 4, t_dot), None);

        let tb_dot = CharFind {
            kind: CharFindKind::TillBackward,
            ch: '.',
        };
        assert_eq!(find_char_on_line(s, 8, tb_dot), Some(6));
    }

    #[test]
    fn test_visual_char_range_for_row_single_and_multiline() {
        // Single-line char-wise selection highlights exact inclusive slice
        assert_eq!(
            visual_char_range_for_row(1, 5, 1, 2, false, 1, 10),
            Some(2..6)
        );
        assert_eq!(visual_char_range_for_row(1, 5, 1, 2, false, 0, 10), None);

        // Multi-line char-wise selection highlights entire lines to match entry operators
        assert_eq!(
            visual_char_range_for_row(0, 4, 2, 1, false, 0, 8),
            Some(0..8)
        );
        assert_eq!(
            visual_char_range_for_row(0, 4, 2, 1, false, 1, 5),
            Some(0..5)
        );
        assert_eq!(
            visual_char_range_for_row(0, 4, 2, 1, false, 2, 6),
            Some(0..6)
        );
    }

    #[test]
    fn test_visual_block_range_for_row_anchors_short_lines_and_dollar() {
        // Normal rectangular block (reverse anchor -> cursor)
        assert_eq!(
            visual_block_range_for_row(3, 5, 1, 2, false, 0, 10),
            None
        );
        assert_eq!(
            visual_block_range_for_row(3, 5, 1, 2, false, 2, 10),
            Some(2..6)
        );
        // Line shorter than max_col clamps right edge to line_len
        assert_eq!(
            visual_block_range_for_row(3, 5, 1, 2, false, 2, 4),
            Some(2..4)
        );
        // Line shorter than min_col yields empty range at end
        assert_eq!(
            visual_block_range_for_row(3, 5, 1, 2, false, 2, 1),
            Some(1..1)
        );
        // Dollar mode extends to end of every long-enough line
        assert_eq!(
            visual_block_range_for_row(1, 3, 3, 5, true, 2, 12),
            Some(3..12)
        );
        assert_eq!(
            visual_block_range_for_row(1, 3, 3, 5, true, 2, 0),
            Some(0..0)
        );
    }
}
