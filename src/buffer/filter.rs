//! Active-pane live filtering and match-quality / name-part ranking for `/` search.

use super::line::BufferLine;

/// A visible row inside a filtered [`super::DirectoryBuffer`] pane, paired with highlighted match indices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilteredRow {
    /// Original index inside `DirectoryBuffer::lines`.
    pub line_idx: usize,
    /// Character indices inside `line.clean_name()` matched by the query (sorted, deduplicated).
    pub matched_indices: Vec<usize>,
}

/// Ranking key ordering matched entries by match quality, matched name part, and natural filename.
#[derive(Debug, Clone)]
struct MatchRank {
    tier: u8,
    case_exact: bool,
    tail: String,
    is_folder: bool,
    full_name: String,
}

impl MatchRank {
    fn cmp_rank(&self, other: &Self) -> std::cmp::Ordering {
        self.tier
            .cmp(&other.tier)
            .then_with(|| other.case_exact.cmp(&self.case_exact))
            .then_with(|| natord::compare(&self.tail, &other.tail))
            .then_with(|| self.is_folder.cmp(&other.is_folder))
            .then_with(|| natord::compare(&self.full_name, &other.full_name))
    }
}

/// Fold `text` into lowercase Unicode characters while preserving original character indices.
fn fold_with_orig_indices(text: &str) -> Vec<(usize, char)> {
    let mut out = Vec::new();
    for (orig_idx, ch) in text.chars().enumerate() {
        for uc in ch.to_uppercase() {
            for lc in uc.to_lowercase() {
                out.push((orig_idx, lc));
            }
        }
    }
    out
}

/// Lowercase `s` using full Unicode case folding.
fn fold_str_lower(s: &str) -> Vec<char> {
    s.chars()
        .flat_map(|c| c.to_uppercase())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// Return `true` when `start` marks a filename word/extension/separator boundary.
fn is_match_boundary(raw_chars: &[char], start: usize) -> bool {
    if start == 0 {
        return true;
    }
    let ch = raw_chars[start];
    if matches!(ch, '.' | '_' | '-' | '/' | ' ') {
        return true;
    }
    let prev = raw_chars[start - 1];
    matches!(prev, '/' | '_' | '-' | '.' | ' ')
        || (ch.is_uppercase() && !prev.is_uppercase())
}

/// Match a non-wildcard substring query and return the highest-ranked `(tier, case_exact, start_orig, hits)`.
fn match_substring(
    pat_raw: &[char],
    pat_folded: &[char],
    raw_chars: &[char],
    folded: &[(usize, char)],
) -> Option<(u8, bool, usize, Vec<usize>)> {
    let qlen = pat_folded.len();
    if qlen == 0 || folded.len() < qlen {
        return None;
    }

    let mut best: Option<(u8, bool, usize, Vec<usize>)> = None;
    let mut i = 0;
    while i + qlen <= folded.len() {
        let at_boundary = i == 0 || folded[i].0 != folded[i - 1].0;
        let aligned_end = i + qlen == folded.len() || folded[i + qlen].0 != folded[i + qlen - 1].0;
        let matched = at_boundary
            && aligned_end
            && folded[i..i + qlen]
                .iter()
                .zip(pat_folded)
                .all(|((_, a), b)| a == b);

        if matched {
            let start = folded[i].0;
            let end = folded[i + qlen - 1].0 + 1;
            let tier = if start == 0 && end == raw_chars.len() {
                0
            } else if start == 0 {
                1
            } else if is_match_boundary(raw_chars, start) {
                2
            } else {
                3
            };
            let case_exact = raw_chars.get(start..end) == Some(pat_raw);
            let candidate_better = best.as_ref().is_none_or(|(b_tier, b_exact, b_start, _)| {
                (tier, !case_exact, start) < (*b_tier, !*b_exact, *b_start)
            });
            if candidate_better {
                best = Some((tier, case_exact, start, (start..end).collect()));
            }
        }
        i += 1;
    }

    best
}

/// Atom in a parsed glob pattern.
#[derive(Debug, Clone)]
enum GlobAtom {
    Any,
    One,
    Lit(char, Vec<char>),
}

fn parse_glob_atoms(pat: &str) -> Vec<GlobAtom> {
    let mut atoms = Vec::new();
    for ch in pat.chars() {
        match ch {
            '*' => {
                if !matches!(atoms.last(), Some(GlobAtom::Any)) {
                    atoms.push(GlobAtom::Any);
                }
            }
            '?' => atoms.push(GlobAtom::One),
            c => atoms.push(GlobAtom::Lit(c, fold_str_lower(&c.to_string()))),
        }
    }
    atoms
}

/// Consume all folded elements belonging to the same original character starting at `ti`.
fn next_orig_char_end(folded: &[(usize, char)], ti: usize) -> usize {
    let orig = folded[ti].0;
    let mut end = ti + 1;
    while end < folded.len() && folded[end].0 == orig {
        end += 1;
    }
    end
}

struct GlobMatcher<'a> {
    atoms: &'a [GlobAtom],
    raw_chars: &'a [char],
    folded: &'a [(usize, char)],
    stride: usize,
    dead: Vec<bool>,
}

impl<'a> GlobMatcher<'a> {
    fn new(atoms: &'a [GlobAtom], raw_chars: &'a [char], folded: &'a [(usize, char)]) -> Self {
        let stride = folded.len() + 1;
        Self {
            atoms,
            raw_chars,
            folded,
            stride,
            dead: vec![false; (atoms.len() + 1) * stride],
        }
    }

    fn run(&mut self, pi: usize, ti: usize, hits: &mut Vec<(usize, bool)>) -> bool {
        if pi == self.atoms.len() {
            return ti == self.folded.len();
        }
        if self.dead[pi * self.stride + ti] {
            return false;
        }

        let matched = match &self.atoms[pi] {
            GlobAtom::Any => {
                if self.run(pi + 1, ti, hits) {
                    true
                } else if ti < self.folded.len() {
                    let next_ti = next_orig_char_end(self.folded, ti);
                    self.run(pi, next_ti, hits)
                } else {
                    false
                }
            }
            GlobAtom::One => {
                if ti >= self.folded.len() {
                    false
                } else {
                    let next_ti = next_orig_char_end(self.folded, ti);
                    self.run(pi + 1, next_ti, hits)
                }
            }
            GlobAtom::Lit(raw_c, lit_folded) => {
                let need = lit_folded.len();
                if ti + need > self.folded.len() {
                    false
                } else {
                    let at_start = ti == 0 || self.folded[ti].0 != self.folded[ti - 1].0;
                    let at_end = ti + need == self.folded.len()
                        || self.folded[ti + need].0 != self.folded[ti + need - 1].0;
                    let ok = at_start
                        && at_end
                        && self.folded[ti..ti + need]
                            .iter()
                            .zip(lit_folded)
                            .all(|((_, a), b)| a == b);
                    if ok {
                        let saved = hits.len();
                        let orig_start = self.folded[ti].0;
                        let orig_end = self.folded[ti + need - 1].0 + 1;
                        let ch_exact =
                            orig_end == orig_start + 1 && self.raw_chars[orig_start] == *raw_c;
                        for orig in orig_start..orig_end {
                            hits.push((orig, ch_exact));
                        }
                        if self.run(pi + 1, ti + need, hits) {
                            true
                        } else {
                            hits.truncate(saved);
                            false
                        }
                    } else {
                        false
                    }
                }
            }
        };

        if !matched {
            self.dead[pi * self.stride + ti] = true;
        }
        matched
    }
}

/// Match a glob pattern (`*` / `?`) and return `(tier, case_exact, anchor_start, hits)`.
fn match_glob(
    atoms: &[GlobAtom],
    raw_chars: &[char],
    folded: &[(usize, char)],
) -> Option<(u8, bool, usize, Vec<usize>)> {
    let mut matcher = GlobMatcher::new(atoms, raw_chars, folded);
    let mut raw_hits = Vec::new();
    if !matcher.run(0, 0, &mut raw_hits) {
        return None;
    }

    let case_exact = raw_hits.iter().all(|&(_, exact)| exact);
    let mut hits: Vec<usize> = raw_hits.into_iter().map(|(idx, _)| idx).collect();
    hits.sort_unstable();
    hits.dedup();

    let anchor_start = hits.first().copied().unwrap_or(0);
    let has_star = atoms.iter().any(|a| matches!(a, GlobAtom::Any));
    let tier = if hits.len() == raw_chars.len() && (!has_star || anchor_start == 0) {
        0
    } else if anchor_start == 0 && !raw_chars.is_empty() {
        1
    } else if anchor_start < raw_chars.len() && is_match_boundary(raw_chars, anchor_start) {
        2
    } else {
        3
    };

    Some((tier, case_exact, anchor_start, hits))
}

/// Build the visible row list for `lines` filtered and ranked by `query`.
///
/// - Trims leading/trailing whitespace so `/ *.md` behaves identically to `/*.md`.
/// - Empty queries return all rows in original buffer order.
/// - Synthetic `.` at row `0` stays pinned first when present.
/// - `pinned_rows` (such as rows currently being edited in `Insert`/`MultiInsert`) stay visible.
pub fn compute_filtered_rows(
    lines: &[BufferLine],
    query: &str,
    pinned_rows: &[usize],
) -> Vec<FilteredRow> {
    let pat = query.trim();
    if pat.is_empty() {
        return (0..lines.len())
            .map(|line_idx| FilteredRow {
                line_idx,
                matched_indices: Vec::new(),
            })
            .collect();
    }

    let mut out = Vec::new();
    let has_dot = lines.first().is_some_and(|l| l.is_current_dir);
    if has_dot {
        out.push(FilteredRow {
            line_idx: 0,
            matched_indices: Vec::new(),
        });
    }

    let is_glob = pat.contains('*') || pat.contains('?');
    let pat_raw: Vec<char> = pat.chars().collect();
    let pat_folded = fold_str_lower(pat);
    let glob_atoms = if is_glob {
        parse_glob_atoms(pat)
    } else {
        Vec::new()
    };

    let mut ranked: Vec<(MatchRank, FilteredRow)> = Vec::new();
    let mut included = vec![false; lines.len()];
    if has_dot {
        included[0] = true;
    }

    for (idx, line) in lines.iter().enumerate() {
        if line.is_current_dir {
            continue;
        }
        let clean = line.clean_name();
        if clean.is_empty() {
            continue;
        }

        let raw_chars: Vec<char> = clean.chars().collect();
        let folded = fold_with_orig_indices(clean);
        let matched = if is_glob {
            match_glob(&glob_atoms, &raw_chars, &folded)
        } else {
            match_substring(&pat_raw, &pat_folded, &raw_chars, &folded)
        };

        if let Some((tier, case_exact, anchor_start, hits)) = matched {
            included[idx] = true;
            let tail: String = raw_chars[anchor_start.min(raw_chars.len())..].iter().collect();
            ranked.push((
                MatchRank {
                    tier,
                    case_exact,
                    tail,
                    is_folder: line.is_dir()
                        || (line.is_symlink()
                            && line
                                .source_path
                                .as_ref()
                                .is_some_and(|p| std::fs::metadata(p).is_ok_and(|m| m.is_dir()))),
                    full_name: clean.to_string(),
                },
                FilteredRow {
                    line_idx: idx,
                    matched_indices: hits,
                },
            ));
        }
    }

    ranked.sort_by(|(ra, _), (rb, _)| ra.cmp_rank(rb));
    out.extend(ranked.into_iter().map(|(_, row)| row));

    for &r in pinned_rows {
        if r < lines.len() && !included[r] {
            included[r] = true;
            out.push(FilteredRow {
                line_idx: r,
                matched_indices: Vec::new(),
            });
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::{EntryId, FileType, ItemMeta};
    use std::path::PathBuf;

    fn dummy_line(id: usize, name: &str, is_dir: bool) -> BufferLine {
        BufferLine::from_disk(
            EntryId(id),
            name.to_string(),
            PathBuf::from(format!("/tmp/{}", name)),
            ItemMeta {
                file_type: if is_dir {
                    FileType::Directory
                } else {
                    FileType::File
                },
                size: 0,
                permissions: if is_dir { 0o755 } else { 0o644 },
                modified: None,
                symlink_target: None,
            },
        )
    }

    fn dot_line() -> BufferLine {
        BufferLine::current_dir_entry(ItemMeta {
            file_type: FileType::Directory,
            size: 0,
            permissions: 0o755,
            modified: None,
            symlink_target: None,
        })
    }

    #[test]
    fn test_glob_extension_filter_and_trimmed_leading_space() {
        let lines = vec![
            dot_line(),
            dummy_line(1, "alpha.txt", false),
            dummy_line(2, "notes_10.md", false),
            dummy_line(3, "docs_dir", true),
            dummy_line(4, "notes_2.md", false),
            dummy_line(5, "README.MD", false),
        ];

        let filtered = compute_filtered_rows(&lines, " *.md ", &[]);
        let names: Vec<&str> = filtered
            .iter()
            .map(|r| lines[r.line_idx].clean_name())
            .collect();
        assert_eq!(names, vec![".", "notes_2.md", "notes_10.md", "README.MD"]);
        // '.md' matched indices on notes_2.md (len 10 -> 7..10)
        assert_eq!(filtered[1].matched_indices, vec![7, 8, 9]);
    }

    #[test]
    fn test_substring_and_name_part_ranking() {
        let lines = vec![
            dot_line(),
            dummy_line(1, "z_2025_01.txt", false),
            dummy_line(2, "x2025.txt", false),
            dummy_line(3, "2025_summary.txt", false),
            dummy_line(4, "a_2025_10.txt", false),
            dummy_line(5, "m_2025_2.txt", false),
            dummy_line(6, "unrelated.rs", false),
        ];

        let filtered = compute_filtered_rows(&lines, "2025", &[]);
        let names: Vec<&str> = filtered
            .iter()
            .map(|r| lines[r.line_idx].clean_name())
            .collect();
        assert_eq!(
            names,
            vec![
                ".",
                "2025_summary.txt", // Prefix
                "z_2025_01.txt",    // Word boundary + tail '2025_01.txt'
                "m_2025_2.txt",     // Word boundary + tail '2025_2.txt'
                "a_2025_10.txt",    // Word boundary + tail '2025_10.txt'
                "x2025.txt",        // Mid-word substring
            ]
        );
    }
}
