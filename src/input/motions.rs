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

/// Direction and movement kind for single-line cursor and operator motions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineMotion {
    Left,
    Right,
    StartOfLine,
    EndOfLine,
    WordForward,
    WordEnd,
    WordBackward,
    CharFind(CharFind),
}

/// Apply `motion` to a single line `text` starting at character index `col`.
pub fn move_cursor_on_line(text: &str, col: usize, motion: LineMotion) -> usize {
    let len = text.chars().count();
    let max_c = len.saturating_sub(1);
    let cur = col.min(max_c);
    match motion {
        LineMotion::Left => cur.saturating_sub(1),
        LineMotion::Right => (cur + 1).min(max_c),
        LineMotion::StartOfLine => 0,
        LineMotion::EndOfLine => max_c,
        LineMotion::WordForward => move_word_forward(text, cur),
        LineMotion::WordEnd => move_word_end(text, cur),
        LineMotion::WordBackward => move_word_backward(text, cur),
        LineMotion::CharFind(find) => find_char_on_line(text, cur, find).unwrap_or(cur),
    }
}

/// Compute the half-open `[start, end)` character slice targeted by `d`/`c` + `motion` on `text`.
/// Returns `None` when a character-find motion (`f`/`F`/`t`/`T`) finds no target on `text`.
pub fn operator_motion_range(
    text: &str,
    col: usize,
    is_change: bool,
    motion: LineMotion,
) -> Option<(usize, usize)> {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return match motion {
            LineMotion::CharFind(_) => None,
            _ => Some((0, 0)),
        };
    }
    let start = col.min(chars.len());
    match motion {
        LineMotion::Left => Some((start.saturating_sub(1), start)),
        LineMotion::Right => Some((start, (start + 1).min(chars.len()))),
        LineMotion::StartOfLine => Some((0, start)),
        LineMotion::EndOfLine => Some((start, chars.len())),
        LineMotion::WordForward => {
            if is_change {
                Some((start, word_change_end(text, start)))
            } else if start >= chars.len() {
                Some((start, start))
            } else {
                let mut end = start;
                let cls = classify_char(chars[end]);
                if cls != WordClass::Whitespace {
                    while end < chars.len() && classify_char(chars[end]) == cls {
                        end += 1;
                    }
                }
                while end < chars.len() && classify_char(chars[end]) == WordClass::Whitespace {
                    end += 1;
                }
                Some((start, end))
            }
        }
        LineMotion::WordEnd => {
            if start >= chars.len() {
                Some((start, start))
            } else {
                Some((start, (move_word_end(text, start) + 1).min(chars.len())))
            }
        }
        LineMotion::WordBackward => Some((move_word_backward(text, start), start)),
        LineMotion::CharFind(find) => {
            if start >= chars.len() {
                return None;
            }
            match find.kind {
                CharFindKind::Forward => {
                    ((start + 1)..chars.len()).find(|&i| chars[i] == find.ch).map(|i| (start, i + 1))
                }
                CharFindKind::TillForward => {
                    ((start + 1)..chars.len()).find(|&i| chars[i] == find.ch).map(|i| (start, i))
                }
                CharFindKind::Backward => {
                    (0..start).rev().find(|&i| chars[i] == find.ch).map(|i| (i, start))
                }
                CharFindKind::TillBackward => {
                    (0..start).rev().find(|&i| chars[i] == find.ch).map(|i| (i + 1, start))
                }
            }
        }
    }
}

/// Compute the inclusive selection range (`start..end`) for a single cursor in Multicursor selection (`v`).
pub fn per_cursor_selection_range(
    anchor: usize,
    col: usize,
    line_len: usize,
) -> std::ops::Range<usize> {
    if line_len == 0 {
        return 0..0;
    }
    let (low, high) = if anchor <= col {
        (anchor, col)
    } else {
        (col, anchor)
    };
    let start = low.min(line_len - 1);
    let end = (high.min(line_len - 1)) + 1;
    start..end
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
    fn test_multicursor_line_motion_and_operator_ranges() {
        // Independent line motions differ naturally by filename structure
        assert_eq!(
            move_cursor_on_line("a.txt", 0, LineMotion::WordForward),
            1
        );
        assert_eq!(
            move_cursor_on_line("notes_v1.txt", 0, LineMotion::WordForward),
            8
        );
        assert_eq!(
            move_cursor_on_line("a_1.txt", 0, LineMotion::WordEnd),
            2
        );
        assert_eq!(
            move_cursor_on_line("report_v1.txt", 0, LineMotion::WordEnd),
            8
        );

        // Operator ranges: dw vs cw, ct., dT., missing find
        assert_eq!(
            operator_motion_range("foo bar.txt", 0, false, LineMotion::WordForward),
            Some((0, 4))
        );
        assert_eq!(
            operator_motion_range("foo bar.txt", 0, true, LineMotion::WordForward),
            Some((0, 3))
        );
        assert_eq!(
            operator_motion_range("a.txt", 0, true, LineMotion::CharFind(CharFind {
                kind: CharFindKind::TillForward,
                ch: '.',
            })),
            Some((0, 1))
        );
        assert_eq!(
            operator_motion_range("no_dot", 0, false, LineMotion::CharFind(CharFind {
                kind: CharFindKind::Forward,
                ch: '.',
            })),
            None
        );

        // Per-cursor selection clamping
        assert_eq!(per_cursor_selection_range(5, 2, 10), 2..6);
        assert_eq!(per_cursor_selection_range(1, 9, 4), 1..4);
        assert_eq!(per_cursor_selection_range(2, 5, 0), 0..0);
    }
}
