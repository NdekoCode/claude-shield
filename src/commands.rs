use std::sync::LazyLock;

use regex::Regex;
use sha2::{Digest, Sha256};

use crate::strings;
use crate::shell_words;

const WRAPPERS: [&str; 6] = ["sudo", "time", "nice", "env", "command", "exec"];
const MAX_SIGNATURE_ARGS: usize = 2;
const FINGERPRINT_LINES: usize = 20;
const QUIET_TOKENS: [&str; 7] = ["-q", "--quiet", "--silent", "-s", "--reporter=dot", "--reporter=dots", "-v q"];

static SEGMENT_SPLIT: LazyLock<Regex> = LazyLock::new(|| strings::regex(r"&&|\|\||;|\n"));
static ENV_ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| strings::regex(r"^[A-Za-z_][A-Za-z0-9_]*="));
static REDIRECTION: LazyLock<Regex> = LazyLock::new(|| strings::regex(r"^\d?[<>]"));
/// `2>&1` and `>&2`: the output still reaches the conversation.
static STREAM_COPY: LazyLock<Regex> = LazyLock::new(|| strings::regex(r"\s*\d*>&\d+"));
static DURATION: LazyLock<Regex> = LazyLock::new(|| strings::regex(r"\b\d+(\.\d+)?\s?(ms|s|sec|secs|seconds|min|m)\b"));
static CLOCK: LazyLock<Regex> = LazyLock::new(|| strings::regex(r"\b\d{1,2}:\d{2}:\d{2}(\.\d+)?\b"));
static HEX: LazyLock<Regex> = LazyLock::new(|| strings::regex(r"0x[0-9a-fA-F]+"));
static TEMP_PATH: LazyLock<Regex> = LazyLock::new(|| strings::regex(r"/(private/)?(var/folders|tmp)/\S+"));
/// The output limit the noise guard suggests, with the variants a model writes from it.
static LIMITED_OUTPUT: LazyLock<Regex> =
    LazyLock::new(|| strings::regex(r"^set -o pipefail;\s*(?P<inner>.+?)\s*(2>&1\s*)?\|\s*(tail|head)\s+(-n\s*)?-?\d+$"));
static GIT_LOG: LazyLock<Regex> = LazyLock::new(|| strings::regex(r"^git\s+log\b"));
static GIT_LOG_LIMIT: LazyLock<Regex> = LazyLock::new(|| strings::regex(r"(\s-n\s*\d+|\s-\d+\b|--max-count)"));
static CARGO_DIAGNOSTICS: LazyLock<Regex> = LazyLock::new(|| strings::regex(r"\bcargo\s+(clippy|build|check)\b"));
static TSC: LazyLock<Regex> = LazyLock::new(|| strings::regex(r"\bnpx\s+tsc\b"));
const SHORT_CARGO: &str = " --message-format=short";
const PLAIN_TSC: &str = " --pretty false";
const LIMIT: &str = " 2>&1 | tail -n 40";
const PIPEFAIL: &str = "set -o pipefail; ";
static NOISY_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    let patterns = [
        r"^(npm|pnpm|yarn|bun)\s+(run\s+)?(test|build|lint)\b",
        r"^npx\s+(jest|vitest|tsc|eslint|next\s+build)\b",
        r"^(jest|vitest)\b",
        r"^cargo\s+(test|build|clippy)\b",
        r"^(python3?\s+-m\s+)?pytest\b",
        r"^(uv|poetry)\s+run\s+pytest\b",
        r"^go\s+(test|build)\b",
        r"^dotnet\s+(test|build)\b",
        r"^(mvn|gradle|\./gradlew)\b",
        r"^docker\s+(build|compose\s+build)\b",
    ];
    patterns.iter().map(|pattern| strings::regex(pattern)).collect()
});

fn main_segment(command: &str) -> String {
    let segments = SEGMENT_SPLIT.split(command).map(strings::strip);
    let last = segments.filter(|part| !part.is_empty()).last();
    let Some(last) = last else {
        return String::new();
    };
    let before_pipe = last.split('|').next().unwrap_or("");
    strings::strip(before_pipe).to_string()
}

/// Falls back to whitespace-separated words when the quotes do not close.
fn tokens(text: &str) -> Vec<String> {
    match shell_words::split(text) {
        Ok(words) => words,
        Err(_) => strings::split_whitespace(text).into_iter().map(str::to_string).collect(),
    }
}

/// Whether `word` sets a variable for the command after it, as `TOKEN=x` in `TOKEN=x pytest`.
pub fn is_env_assignment(word: &str) -> bool {
    ENV_ASSIGNMENT.is_match(word)
}

fn is_prefix_token(token: &str) -> bool {
    let is_assignment = ENV_ASSIGNMENT.is_match(token);
    let is_wrapper = WRAPPERS.contains(&token);
    is_assignment || is_wrapper
}

fn basename(path: &str) -> &str {
    match path.rfind('/') {
        Some(index) => &path[index + 1..],
        None => path,
    }
}

pub fn command_signature(command: &str) -> String {
    let segment = main_segment(command);
    let all_tokens = tokens(&segment);
    let first_kept = all_tokens.iter().position(|token| !is_prefix_token(token));
    let Some(first_kept) = first_kept else {
        return strings::take_chars(&segment, 80).to_string();
    };
    let kept = &all_tokens[first_kept..];
    let program = basename(&kept[0]);
    let mut parts = vec![program.to_string()];
    let is_python = program.starts_with("python");
    let mut take_next = false;
    for token in &kept[1..] {
        if parts.len() > MAX_SIGNATURE_ARGS {
            break;
        }
        if take_next {
            parts.push(token.clone());
            take_next = false;
            continue;
        }
        if is_python && token == "-m" {
            take_next = true;
            continue;
        }
        let is_flag = token.starts_with('-');
        let is_redirection = REDIRECTION.is_match(token);
        if is_flag || is_redirection {
            continue;
        }
        parts.push(token.clone());
    }
    parts.join(" ")
}

/// Hash of the error tail with timings, clocks, hex values and temp paths removed. The same
/// fingerprint means no progress; a changed error means the work moved on.
pub fn error_fingerprint(error: &str) -> String {
    let lines: Vec<&str> = strings::splitlines(error).into_iter().map(strings::strip).filter(|line| !line.is_empty()).collect();
    let first_kept = lines.len().saturating_sub(FINGERPRINT_LINES);
    let tail = lines[first_kept..].join("\n");
    let tail = DURATION.replace_all(&tail, "<t>");
    let tail = CLOCK.replace_all(&tail, "<clock>");
    let tail = HEX.replace_all(&tail, "<hex>");
    let tail = TEMP_PATH.replace_all(&tail, "<tmp>");
    let digest = Sha256::digest(tail.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    hex[..16].to_string()
}

fn without_stream_copies(command: &str) -> String {
    STREAM_COPY.replace_all(command, "").into_owned()
}

/// Whether `word` asks for less output. pytest reads -s as "do not capture", which shows more.
fn is_quiet_token(word: &str, runs_pytest: bool) -> bool {
    let quiet = QUIET_TOKENS.contains(&word);
    let shows_pytest_output = runs_pytest && word == "-s";
    quiet && !shows_pytest_output
}

fn has_output_limit(command: &str) -> bool {
    let redirected = without_stream_copies(command);
    let has_pipe = redirected.contains('|');
    let has_redirection = redirected.contains('>');
    if has_pipe || has_redirection {
        return true;
    }
    let words = tokens(command);
    let runs_pytest = words.iter().any(|word| word == "pytest");
    let has_quiet_token = words.iter().any(|word| is_quiet_token(word, runs_pytest));
    if has_quiet_token {
        return true;
    }
    command.contains("--reporter")
}

pub fn noisy_suggestion(command: &str) -> Option<String> {
    let stripped = strings::strip(command);
    if stripped.starts_with("rtk ") {
        return None;
    }
    let segment = main_segment(stripped);
    if GIT_LOG.is_match(&segment) {
        let is_limited = GIT_LOG_LIMIT.is_match(&segment) || stripped.contains('|');
        if is_limited {
            return None;
        }
        return Some("git log --oneline -n 20".to_string());
    }
    let is_noisy = NOISY_PATTERNS.iter().any(|pattern| pattern.is_match(&segment));
    if !is_noisy {
        return None;
    }
    if has_output_limit(stripped) {
        return None;
    }
    let merged_later = without_stream_copies(stripped);
    let compact = compact_diagnostics(&merged_later);
    Some(format!("{PIPEFAIL}{compact}{LIMIT}"))
}

/// The command with one line per diagnostic where its tool has that format: cargo's short
/// messages, tsc without pretty output. The 40 lines `tail` keeps then hold 40 diagnostics, where
/// cargo's full format kept the last 4 of 12 clippy warnings (e2e run of 2026-11-27).
fn compact_diagnostics(command: &str) -> String {
    let has_cargo_format = command.contains("--message-format");
    let cargo = CARGO_DIAGNOSTICS.find(command);
    if let (false, Some(found)) = (has_cargo_format, cargo) {
        return insert_at(command, found.end(), SHORT_CARGO);
    }
    let has_tsc_format = command.contains("--pretty");
    let tsc = TSC.find(command);
    if let (false, Some(found)) = (has_tsc_format, tsc) {
        return insert_at(command, found.end(), PLAIN_TSC);
    }
    command.to_string()
}

fn insert_at(text: &str, index: usize, insert: &str) -> String {
    let (before, after) = text.split_at(index);
    format!("{before}{insert}{after}")
}

/// Where a command hands over to another one. Only `&&` may follow a `cd DIR`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Handover {
    And,
    Other,
}

/// Blanks out quoted text and escaped characters, byte for byte, so the operators they hold do not
/// count. A command substitution runs even inside double quotes, so `$`, `(` and backticks stay there.
#[derive(Default)]
struct Unquoter {
    quote: Option<char>,
    escaped: bool,
}

impl Unquoter {
    fn keeps(&mut self, c: char) -> bool {
        if self.escaped {
            self.escaped = false;
            return false;
        }
        let in_single = self.quote == Some('\'');
        if c == '\\' && !in_single {
            self.escaped = true;
            return false;
        }
        if self.quote == Some(c) {
            self.quote = None;
            return false;
        }
        let Some(quote) = self.quote else {
            let opens = c == '\'' || c == '"';
            if opens {
                self.quote = Some(c);
            }
            return !opens;
        };
        let in_double = quote == '"';
        let substitutes = matches!(c, '$' | '(' | '`');
        in_double && substitutes
    }
}

fn unquoted(command: &str) -> String {
    let mut unquoter = Unquoter::default();
    let mut kept = String::new();
    for c in command.chars() {
        if unquoter.keeps(c) {
            kept.push(c);
            continue;
        }
        let blank = " ".repeat(c.len_utf8());
        kept.push_str(&blank);
    }
    kept
}

/// The handovers outside quotes, with their byte positions: lists (`;`, a new line, `&&`, `||`),
/// pipes, a background `&`, subshells and command substitutions. `>&`, `<&` and `&>` redirect.
fn handovers(command: &str) -> Vec<(usize, Handover)> {
    let text = unquoted(command);
    let bytes = text.as_bytes();
    let mut found = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        let next = bytes.get(index + 1).copied();
        let position = index;
        index += 1;
        let hands_over = matches!(byte, b';' | b'\n' | b'|' | b'(' | b')' | b'`');
        if hands_over {
            found.push((position, Handover::Other));
            continue;
        }
        if byte != b'&' {
            continue;
        }
        if next == Some(b'&') {
            found.push((position, Handover::And));
            index += 1;
            continue;
        }
        let after_redirection = position > 0 && matches!(bytes[position - 1], b'>' | b'<');
        let before_redirection = next == Some(b'>');
        if after_redirection || before_redirection {
            continue;
        }
        found.push((position, Handover::Other));
    }
    found
}

fn is_cd_then_command(command: &str, and_position: usize) -> bool {
    let (before, after) = command.split_at(and_position);
    let rest = strings::strip(&after[2..]);
    let words = tokens(before);
    let is_cd = words.len() == 2 && words[0] == "cd";
    is_cd && !rest.is_empty()
}

/// The command inside the output limit the noise guard suggests (`set -o pipefail; X 2>&1 | tail -n
/// 40`), else the command itself. Under pipefail the pipe fails with X's exit code, so X stands alone.
pub fn without_output_limit(command: &str) -> &str {
    let trimmed = strings::strip(command);
    let Some(found) = LIMITED_OUTPUT.captures(trimmed) else {
        return command;
    };
    let Some(inner) = found.name("inner") else {
        return command;
    };
    inner.as_str()
}

/// Whether `command` runs one program, optionally after `cd DIR &&`. A transcript marks a command
/// failed by its last exit code only, so in a chain or a pipe the failing part is unknown.
pub fn is_single_segment(command: &str) -> bool {
    let command = strings::strip(command);
    if command.is_empty() {
        return false;
    }
    let found = handovers(command);
    match found.as_slice() {
        [] => true,
        [(position, Handover::And)] => is_cd_then_command(command, *position),
        _ => false,
    }
}

/// The command after a leading `cd DIR &&`, else the command itself, both trimmed.
pub fn without_leading_cd(command: &str) -> &str {
    let command = strings::strip(command);
    let found = handovers(command);
    let [(position, Handover::And)] = found.as_slice() else {
        return command;
    };
    if !is_cd_then_command(command, *position) {
        return command;
    }
    let after = &command[position + 2..];
    strings::strip(after)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::path::PathBuf;

    fn table() -> Value {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/commands.json");
        let text = std::fs::read_to_string(path).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    fn cases(table: &Value, name: &str) -> Vec<Value> {
        table[name].as_array().unwrap().clone()
    }

    #[test]
    fn signatures_match_the_table() {
        let table = table();
        for case in cases(&table, "command_signature") {
            let command = case["command"].as_str().unwrap();
            assert_eq!(command_signature(command), case["signature"].as_str().unwrap(), "{command:?}");
        }
    }

    #[test]
    fn retries_with_other_flags_share_a_signature() {
        let first = command_signature("npm test");
        let second = command_signature("npm test -- --watch=false");
        assert_eq!(first, second);
    }

    #[test]
    fn different_targets_differ() {
        let first = command_signature("pytest tests/test_a.py");
        let second = command_signature("pytest tests/test_b.py");
        assert_ne!(first, second);
    }

    #[test]
    fn fingerprints_match_the_table() {
        let table = table();
        for case in cases(&table, "error_fingerprint") {
            let error = case["error"].as_str().unwrap();
            assert_eq!(error_fingerprint(error), case["fingerprint"].as_str().unwrap(), "{error:?}");
        }
        for case in cases(&table, "fingerprint_pairs") {
            let first = error_fingerprint(case["first"].as_str().unwrap());
            let second = error_fingerprint(case["second"].as_str().unwrap());
            assert_eq!(first == second, case["same"].as_bool().unwrap(), "{case}");
        }
    }

    #[test]
    fn one_segment_allows_a_leading_cd_only() {
        let single = [
            "pytest -q",
            "uv run pytest -q",
            "cd api && npm test",
            "cd 'my dir' && cargo test 2>&1",
            "cargo build &> build.log",
            "grep 'a|b;c' notes.txt",
            "echo \"x && y\"",
            "ls \\; ls",
            "TOKEN=x pytest",
        ];
        for command in single {
            assert!(is_single_segment(command), "{command:?}");
        }
        let chained = [
            "",
            "  ",
            "pytest; ls",
            "pytest && ls",
            "cd a && cd b && ls",
            "cd a b && ls",
            "cd a &&",
            "npm test || true",
            "cargo test | tail -n 40",
            "sleep 5 &",
            "pytest $(ls tests)",
            "echo \"$(date)\"",
            "pytest `ls tests`",
            "(pytest)",
            "pytest\nls",
        ];
        for command in chained {
            assert!(!is_single_segment(command), "{command:?}");
        }
    }

    #[test]
    fn a_leading_cd_is_dropped_and_nothing_else() {
        let cases = [
            ("cd api && uv run pytest -q", "uv run pytest -q"),
            ("  cd 'my dir'&&pytest ", "pytest"),
            ("pytest -q", "pytest -q"),
            ("cd a && cd b && ls", "cd a && cd b && ls"),
            ("make && pytest", "make && pytest"),
            ("echo 'cd a && b'", "echo 'cd a && b'"),
        ];
        for (command, rest) in cases {
            assert_eq!(without_leading_cd(command), rest, "{command:?}");
        }
    }

    #[test]
    fn the_noise_guard_limit_is_read_as_its_inner_command() {
        let suggested = noisy_suggestion("pytest").unwrap();
        assert_eq!(without_output_limit(&suggested), "pytest");
        let cases = [
            ("set -o pipefail; cargo test --message-format=short 2>&1 | tail -n 40", "cargo test --message-format=short"),
            ("set -o pipefail; uv run pytest | tail -40", "uv run pytest"),
            ("set -o pipefail;npm test 2>&1 | head -n 80 ", "npm test"),
            ("pytest 2>&1 | tail -n 40", "pytest 2>&1 | tail -n 40"),
            ("set -o pipefail; pytest | grep FAIL", "set -o pipefail; pytest | grep FAIL"),
            ("pytest", "pytest"),
        ];
        for (command, inner) in cases {
            assert_eq!(without_output_limit(command), inner, "{command:?}");
        }
    }

    #[test]
    fn suggestions_match_the_table() {
        let table = table();
        for case in cases(&table, "noisy_suggestion") {
            let command = case["command"].as_str().unwrap();
            let expected = case["suggestion"].as_str().map(str::to_string);
            assert_eq!(noisy_suggestion(command), expected, "{command:?}");
        }
    }
}
