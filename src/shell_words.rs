//! Splits a command into words: whitespace splitting, quotes and backslashes, no comments. Inside
//! double quotes a backslash escapes only `"` and `\`, so `"a\$b"` keeps its backslash. Written by
//! hand, since the shlex crate turns that into `a$b`.

use crate::error::{Error, Result};

const WHITESPACE: [char; 4] = [' ', '\t', '\r', '\n'];
const ESCAPE: char = '\\';

#[derive(Clone, Copy, PartialEq)]
enum State {
    Blank,
    Word,
    Quote(char),
    Escape(Escaped),
}

#[derive(Clone, Copy, PartialEq)]
enum Escaped {
    Word,
    DoubleQuote,
}

/// A word is only entered with a character or a quote, so every word is emitted, even an empty
/// quoted one (`''` gives one empty word).
pub fn split(text: &str) -> Result<Vec<String>> {
    let mut words = Vec::new();
    let mut token = String::new();
    let mut state = State::Blank;
    for c in text.chars() {
        state = match state {
            State::Blank => blank(c, &mut token),
            State::Word => {
                let is_end = WHITESPACE.contains(&c);
                if is_end {
                    words.push(std::mem::take(&mut token));
                    State::Blank
                } else {
                    word(c, &mut token)
                }
            }
            State::Quote(quote) => in_quotes(c, quote, &mut token),
            State::Escape(back_to) => escaped(c, back_to, &mut token),
        };
    }
    match state {
        State::Quote(_) => return Err(Error::new("No closing quotation".to_string())),
        State::Escape(_) => return Err(Error::new("No escaped character".to_string())),
        State::Word => words.push(token),
        State::Blank => {}
    }
    Ok(words)
}

fn blank(c: char, token: &mut String) -> State {
    if WHITESPACE.contains(&c) {
        return State::Blank;
    }
    if c == ESCAPE {
        return State::Escape(Escaped::Word);
    }
    if c == '\'' || c == '"' {
        return State::Quote(c);
    }
    token.push(c);
    State::Word
}

fn word(c: char, token: &mut String) -> State {
    if c == '\'' || c == '"' {
        return State::Quote(c);
    }
    if c == ESCAPE {
        return State::Escape(Escaped::Word);
    }
    token.push(c);
    State::Word
}

fn in_quotes(c: char, quote: char, token: &mut String) -> State {
    if c == quote {
        return State::Word;
    }
    let escapes_here = quote == '"' && c == ESCAPE;
    if escapes_here {
        return State::Escape(Escaped::DoubleQuote);
    }
    token.push(c);
    State::Quote(quote)
}

/// Inside double quotes only a quote or a backslash is escaped: `"\x"` keeps its backslash.
fn escaped(c: char, back_to: Escaped, token: &mut String) -> State {
    let keeps_backslash = back_to == Escaped::DoubleQuote && c != ESCAPE && c != '"';
    if keeps_backslash {
        token.push(ESCAPE);
    }
    token.push(c);
    match back_to {
        Escaped::Word => State::Word,
        Escaped::DoubleQuote => State::Quote('"'),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        split(text).unwrap()
    }

    #[test]
    fn splits_like_a_posix_shell() {
        assert_eq!(words("a b  c"), ["a", "b", "c"]);
        assert_eq!(words("grep \"a b\" 'c d' e\\ f"), ["grep", "a b", "c d", "e f"]);
        assert_eq!(words("\"a\\$b\" 'c\\$d'"), ["a\\$b", "c\\$d"]);
        assert_eq!(words("\"say \\\"hi\\\"\" x"), ["say \"hi\"", "x"]);
        assert_eq!(words("''"), [""]);
        assert_eq!(words("\"\" a"), ["", "a"]);
        assert_eq!(words("make test # comment"), ["make", "test", "#", "comment"]);
        assert_eq!(words("a\"b\"c"), ["abc"]);
        assert_eq!(words("Ω 日"), ["Ω", "日"]);
        assert_eq!(words("tab\there\nnl"), ["tab", "here", "nl"]);
        assert_eq!(words("\"a\\\\b\""), ["a\\b"]);
        assert_eq!(words("a\\\"b"), ["a\"b"]);
        assert_eq!(words("\"\\x\""), ["\\x"]);
        assert_eq!(words("a\x0bb"), ["a\x0bb"]);
        assert!(words("").is_empty());
        assert!(words("   ").is_empty());
    }

    #[test]
    fn unfinished_quotes_and_escapes_are_errors() {
        assert_eq!(split("echo 'unclosed").unwrap_err().text, "No closing quotation");
        assert_eq!(split("x\\").unwrap_err().text, "No escaped character");
    }
}
