//! Text helpers with the whitespace and line-break rules the hook's output depends on.

/// The whitespace every helper here uses: Unicode White_Space plus the separators \x1c to \x1f.
pub fn is_space(c: char) -> bool {
    let is_separator = ('\x1c'..='\x1f').contains(&c);
    c.is_whitespace() || is_separator
}

pub fn strip(text: &str) -> &str {
    text.trim_matches(is_space)
}

pub fn rstrip(text: &str) -> &str {
    text.trim_end_matches(is_space)
}

pub fn split_whitespace(text: &str) -> Vec<&str> {
    let pieces = text.split(is_space);
    pieces.filter(|piece| !piece.is_empty()).collect()
}

/// A regex where `\s` and `\S` also take the separators \x1c to \x1f, like `is_space`. `\b` counts
/// combining marks as part of a word.
pub fn regex(pattern: &str) -> regex::Regex {
    let mut rewritten = String::new();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            rewritten.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => rewritten.push_str(r"[\s\x1c-\x1f]"),
            Some('S') => rewritten.push_str(r"[^\s\x1c-\x1f]"),
            Some(other) => {
                rewritten.push('\\');
                rewritten.push(other);
            }
            None => rewritten.push('\\'),
        }
    }
    regex::Regex::new(&rewritten).expect("the hook's patterns are valid")
}

fn is_line_break(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}')
}

/// A final line break adds no empty line.
pub fn splitlines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((index, c)) = chars.next() {
        if !is_line_break(c) {
            continue;
        }
        lines.push(&text[start..index]);
        let mut end = index + c.len_utf8();
        let next_is_newline = matches!(chars.peek(), Some((_, '\n')));
        if c == '\r' && next_is_newline {
            chars.next();
            end += 1;
        }
        start = end;
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

pub fn take_chars(text: &str, count: usize) -> &str {
    let cut = text.char_indices().nth(count);
    match cut {
        Some((index, _)) => &text[..index],
        None => text,
    }
}

/// Turns "\r\n" and "\r" into "\n", as a file read in text mode does.
pub fn universal_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::fixture_cases;

    #[test]
    fn strip_matches_the_fixtures() {
        for case in fixture_cases("conversions", "strip") {
            let text = case["text"].as_str().unwrap();
            assert_eq!(strip(text), case["stripped"].as_str().unwrap(), "{text:?}");
        }
    }

    #[test]
    fn splitlines_matches_the_fixtures() {
        for case in fixture_cases("conversions", "splitlines") {
            let text = case["text"].as_str().unwrap();
            let expected: Vec<&str> = case["lines"].as_array().unwrap().iter().map(|line| line.as_str().unwrap()).collect();
            assert_eq!(splitlines(text), expected, "{text:?}");
        }
    }

    #[test]
    fn split_and_regex_whitespace_include_the_separators() {
        assert_eq!(split_whitespace("a\x1cb c\u{a0}d  "), ["a", "b", "c", "d"]);
        assert!(split_whitespace(" \t ").is_empty());
        let pattern = regex(r"^a\sb\S$");
        assert!(pattern.is_match("a\x1fbc"));
        assert!(!pattern.is_match("a\x1fb\x1c"));
        assert!(regex(r"\\s").is_match("\\s"));
    }

    #[test]
    fn take_chars_counts_characters() {
        assert_eq!(take_chars("ΩΨ日", 2), "ΩΨ");
        assert_eq!(take_chars("ab", 5), "ab");
    }
}
