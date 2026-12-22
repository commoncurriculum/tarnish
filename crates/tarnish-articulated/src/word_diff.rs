//! Word-level diff for plain-text inline replacements so unchanged middle words keep their
//! marks and articulated IDs.

use crate::find::OBJECT_CHARACTER;

/// Cap the dynamic-programming LCS table at 65,536 cells (~256 KiB of `u32`) so pathological
/// edits fall back to a single replacement hunk instead of stalling the scheduler.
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

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '\'' | '\u{2019}')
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
            while let Some(&(next_char_idx, (next_byte_idx, next_ch))) = iter.peek() {
                if next_ch != OBJECT_CHARACTER && is_word_char(next_ch) {
                    end_byte = next_byte_idx + next_ch.len_utf8();
                    end_char = next_char_idx + 1;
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
            while let Some(&(next_byte_idx, next_ch)) = iter.peek() {
                if is_word_char(next_ch) {
                    end = next_byte_idx + next_ch.len_utf8();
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
    let old_tokens = tokenize(old_plain, old_offsets);
    let new_tokens = tokenize_plain(new_text);
    let old_end_pos = *old_offsets.last().unwrap_or(&0);

    let mut prefix = 0usize;
    while prefix < old_tokens.len()
        && prefix < new_tokens.len()
        && !old_tokens[prefix].is_object
        && old_tokens[prefix].text == new_tokens[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < old_tokens.len() - prefix
        && suffix < new_tokens.len() - prefix
        && !old_tokens[old_tokens.len() - 1 - suffix].is_object
        && old_tokens[old_tokens.len() - 1 - suffix].text
            == new_tokens[new_tokens.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let old_mid = &old_tokens[prefix..old_tokens.len() - suffix];
    let new_mid = &new_tokens[prefix..new_tokens.len() - suffix];

    if old_mid.is_empty() && new_mid.is_empty() {
        return Vec::new();
    }

    let old_len = old_mid.len();
    let new_len = new_mid.len();
    if old_len == 0 || new_len == 0 || old_len.saturating_mul(new_len) > MAX_LCS_CELLS {
        let from = old_mid
            .first()
            .map(|tok| tok.from)
            .unwrap_or_else(|| old_tokens.get(prefix).map_or(old_end_pos, |tok| tok.from));
        let to = old_mid.last().map_or(from, |tok| tok.to);
        return vec![WordHunk {
            old_from: from,
            old_to: to,
            replacement: new_mid.concat(),
        }];
    }

    let cols = new_len + 1;
    let mut dp = vec![0u32; (old_len + 1) * cols];
    for row in (0..old_len).rev() {
        for col in (0..new_len).rev() {
            dp[row * cols + col] = if !old_mid[row].is_object && old_mid[row].text == new_mid[col] {
                dp[(row + 1) * cols + (col + 1)] + 1
            } else {
                dp[(row + 1) * cols + col].max(dp[row * cols + (col + 1)])
            };
        }
    }

    let mut matches: Vec<(usize, usize)> = Vec::new();
    let (mut row, mut col) = (0usize, 0usize);
    while row < old_len && col < new_len {
        if !old_mid[row].is_object && old_mid[row].text == new_mid[col] {
            matches.push((row, col));
            row += 1;
            col += 1;
        } else if dp[(row + 1) * cols + col] >= dp[row * cols + (col + 1)] {
            row += 1;
        } else {
            col += 1;
        }
    }

    let mut hunks = Vec::new();
    let (mut old_cursor, mut new_cursor) = (0usize, 0usize);
    let mid_end_pos = old_mid
        .last()
        .map(|tok| tok.to)
        .unwrap_or_else(|| old_tokens.get(prefix).map_or(old_end_pos, |tok| tok.from));

    for (matched_old, matched_new) in matches {
        if old_cursor < matched_old || new_cursor < matched_new {
            let from = if old_cursor < old_len {
                old_mid[old_cursor].from
            } else {
                mid_end_pos
            };
            let to = if old_cursor < matched_old {
                old_mid[matched_old - 1].to
            } else {
                from
            };
            hunks.push(WordHunk {
                old_from: from,
                old_to: to,
                replacement: new_mid[new_cursor..matched_new].concat(),
            });
        }
        old_cursor = matched_old + 1;
        new_cursor = matched_new + 1;
    }

    if old_cursor < old_len || new_cursor < new_len {
        let from = if old_cursor < old_len {
            old_mid[old_cursor].from
        } else {
            mid_end_pos
        };
        let to = if old_cursor < old_len {
            old_mid[old_len - 1].to
        } else {
            from
        };
        hunks.push(WordHunk {
            old_from: from,
            old_to: to,
            replacement: new_mid[new_cursor..new_len].concat(),
        });
    }

    hunks
}

#[cfg(test)]
mod tests {
    use super::{WordHunk, diff_words};

    #[test]
    fn preserves_unchanged_middle_words() {
        let old = "The quick brown fox";
        let offsets: Vec<usize> = (0..=old.len()).collect();
        let hunks = diff_words(old, &offsets, "The fast brown dog");
        assert_eq!(
            hunks,
            vec![
                WordHunk {
                    old_from: 4,
                    old_to: 9,
                    replacement: "fast".into(),
                },
                WordHunk {
                    old_from: 16,
                    old_to: 19,
                    replacement: "dog".into(),
                },
            ]
        );
    }
}
