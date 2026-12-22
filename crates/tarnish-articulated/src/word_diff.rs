//! Word-level diff for plain-text inline replacements so unchanged middle words keep their
//! marks and articulated IDs.

use crate::find::OBJECT_CHARACTER;

const MAX_LCS_CELLS: usize = 65_536;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct WordHunk {
    pub old_from: usize,
    pub old_to: usize,
    pub replacement: String,
}

#[derive(Debug)]
struct Token<'a> {
    text: &'a str,
    from: usize,
    to: usize,
    is_object: bool,
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '\'' | '\u{2019}')
}

fn tokenize<'a>(text: &'a str, offsets: &[usize]) -> Vec<Token<'a>> {
    let mut tokens = Vec::new();
    let mut iter = text.char_indices().enumerate().peekable();
    while let Some((char_idx, (byte_idx, ch))) = iter.next() {
        if ch == OBJECT_CHARACTER {
            tokens.push(Token {
                text: &text[byte_idx..byte_idx + ch.len_utf8()],
                from: offsets[char_idx],
                to: offsets[char_idx + 1],
                is_object: true,
            });
        } else if is_word_char(ch) {
            let start_byte = byte_idx;
            let start_char = char_idx;
            let mut end_byte = byte_idx + ch.len_utf8();
            let mut end_char = char_idx + 1;
            while let Some(&(next_ci, (next_bi, next_ch))) = iter.peek() {
                if next_ch != OBJECT_CHARACTER && is_word_char(next_ch) {
                    end_byte = next_bi + next_ch.len_utf8();
                    end_char = next_ci + 1;
                    iter.next();
                } else {
                    break;
                }
            }
            tokens.push(Token {
                text: &text[start_byte..end_byte],
                from: offsets[start_char],
                to: offsets[end_char],
                is_object: false,
            });
        } else {
            tokens.push(Token {
                text: &text[byte_idx..byte_idx + ch.len_utf8()],
                from: offsets[char_idx],
                to: offsets[char_idx + 1],
                is_object: false,
            });
        }
    }
    tokens
}

fn tokenize_plain(text: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut iter = text.char_indices().peekable();
    while let Some((byte_idx, ch)) = iter.next() {
        if is_word_char(ch) {
            let start = byte_idx;
            let mut end = byte_idx + ch.len_utf8();
            while let Some(&(next_bi, next_ch)) = iter.peek() {
                if is_word_char(next_ch) {
                    end = next_bi + next_ch.len_utf8();
                    iter.next();
                } else {
                    break;
                }
            }
            tokens.push(&text[start..end]);
        } else {
            tokens.push(&text[byte_idx..byte_idx + ch.len_utf8()]);
        }
    }
    tokens
}

/// Computes minimal word-level replacement hunks between `old_plain` (with ProseMirror UTF-16
/// `old_offsets` of length `old_plain.chars().count() + 1`) and `new_text`.
pub(crate) fn diff_words(old_plain: &str, old_offsets: &[usize], new_text: &str) -> Vec<WordHunk> {
    let old_toks = tokenize(old_plain, old_offsets);
    let new_toks = tokenize_plain(new_text);
    let old_end_pos = *old_offsets.last().unwrap_or(&0);

    // Trim unchanged prefix & suffix tokens
    let mut prefix = 0usize;
    while prefix < old_toks.len()
        && prefix < new_toks.len()
        && !old_toks[prefix].is_object
        && old_toks[prefix].text == new_toks[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < old_toks.len() - prefix
        && suffix < new_toks.len() - prefix
        && !old_toks[old_toks.len() - 1 - suffix].is_object
        && old_toks[old_toks.len() - 1 - suffix].text == new_toks[new_toks.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let o_mid = &old_toks[prefix..old_toks.len() - suffix];
    let n_mid = &new_toks[prefix..new_toks.len() - suffix];

    if o_mid.is_empty() && n_mid.is_empty() {
        return Vec::new();
    }

    let m = o_mid.len();
    let n = n_mid.len();
    if m == 0 || n == 0 || m * n > MAX_LCS_CELLS {
        let from = o_mid
            .first()
            .map(|t| t.from)
            .unwrap_or_else(|| old_toks.get(prefix).map_or(old_end_pos, |t| t.from));
        let to = o_mid.last().map_or(from, |t| t.to);
        return vec![WordHunk {
            old_from: from,
            old_to: to,
            replacement: n_mid.concat(),
        }];
    }

    // Standard LCS table on the trimmed middle slice
    let cols = n + 1;
    let mut dp = vec![0u32; (m + 1) * cols];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            dp[i * cols + j] = if !o_mid[i].is_object && o_mid[i].text == n_mid[j] {
                dp[(i + 1) * cols + (j + 1)] + 1
            } else {
                dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
            };
        }
    }

    // Collect matched (old_idx, new_idx) pairs
    let mut matches: Vec<(usize, usize)> = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < m && j < n {
        if !o_mid[i].is_object && o_mid[i].text == n_mid[j] {
            matches.push((i, j));
            i += 1;
            j += 1;
        } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
            i += 1;
        } else {
            j += 1;
        }
    }

    // Build hunks for each gap between matched tokens
    let mut hunks = Vec::new();
    let (mut oi, mut nj) = (0usize, 0usize);
    let mid_end_pos = o_mid
        .last()
        .map(|t| t.to)
        .unwrap_or_else(|| old_toks.get(prefix).map_or(old_end_pos, |t| t.from));

    for (mo, mn) in matches {
        if oi < mo || nj < mn {
            let from = if oi < m { o_mid[oi].from } else { mid_end_pos };
            let to = if oi < mo { o_mid[mo - 1].to } else { from };
            hunks.push(WordHunk {
                old_from: from,
                old_to: to,
                replacement: n_mid[nj..mn].concat(),
            });
        }
        oi = mo + 1;
        nj = mn + 1;
    }

    if oi < m || nj < n {
        let from = if oi < m { o_mid[oi].from } else { mid_end_pos };
        let to = if oi < m { o_mid[m - 1].to } else { from };
        hunks.push(WordHunk {
            old_from: from,
            old_to: to,
            replacement: n_mid[nj..n].concat(),
        });
    }

    hunks
}
