//! Context size from a Claude Code transcript (JSONL).
//! Hook input carries no context-usage field, so the size comes from the `message.usage` of the
//! latest main-thread assistant entry: input + cache creation + cache read + output.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use chrono::{Local, NaiveDate, TimeZone};
use serde_json::{Map, Value};

use crate::error::Result;
use crate::{json_value, strings};

const TAIL_BYTES: u64 = 512 * 1024;
const HEAD_BYTES: u64 = 2 * 1024 * 1024;
const USAGE_KEYS: [&str; 4] = ["input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens", "output_tokens"];

#[derive(Clone, Debug, PartialEq)]
pub struct Usage {
    pub tokens: i64,
    /// Any JSON value: the context window only uses it when it is a string.
    pub model: Value,
    pub timestamp: Option<f64>,
}

/// A bool counts as 0 or 1; a float gives None.
fn int_value(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Bool(flag) => Some(i64::from(*flag)),
        Value::Number(number) => number.as_i64(),
        _ => None,
    }
}

/// The requests a session sent to the model: the distinct message ids of its assistant entries,
/// subagent (sidechain) and synthetic entries left out. One reply is logged as one entry per
/// content block, under one id. Each request re-reads the whole context; `num_turns` counts each
/// tool result instead, so a reply with parallel tool calls counts more than once there.
pub fn reply_count(path: &Path) -> Result<i64> {
    let text = fs::read_to_string(path)?;
    let mut ids = HashSet::new();
    for line in text.lines() {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if !is_main_reply(&entry) {
            continue;
        }
        let message = entry.get("message");
        let id = message.and_then(|message| message.get("id")).and_then(Value::as_str);
        if let Some(id) = id {
            ids.insert(id.to_string());
        }
    }
    let count = i64::try_from(ids.len()).unwrap_or(i64::MAX);
    Ok(count)
}

fn is_main_reply(entry: &Value) -> bool {
    let is_assistant = entry.get("type") == Some(&Value::from("assistant"));
    let is_sidechain = json_value::truthy(entry.get("isSidechain"));
    let model = entry.get("message").and_then(|message| message.get("model"));
    let is_synthetic = model == Some(&Value::from("<synthetic>"));
    is_assistant && !is_sidechain && !is_synthetic
}

fn context_tokens(usage: &Map<String, Value>) -> i64 {
    let counts = USAGE_KEYS.iter().filter_map(|key| int_value(usage.get(*key)));
    counts.fold(0, i64::saturating_add)
}

fn is_main_inference(iteration: &Value) -> bool {
    iteration.get("type") == Some(&Value::from("message"))
}

/// The counts of the inference that read the whole context. A turn that calls a server-side
/// tool such as the advisor lists each inference in `iterations`, and its top-level counts add
/// them all up: only the last main inference gives the context size.
fn context_usage(usage: &Map<String, Value>) -> &Map<String, Value> {
    let Some(Value::Array(iterations)) = usage.get("iterations") else {
        return usage;
    };
    let last_main = iterations.iter().rev().find(|iteration| is_main_inference(iteration));
    match last_main {
        Some(Value::Object(main)) => main,
        _ => usage,
    }
}

pub fn parse_timestamp(text: Option<&Value>) -> Option<f64> {
    let Some(Value::String(text)) = text else {
        return None;
    };
    if text.is_empty() {
        return None;
    }
    let normalized = text.replace('Z', "+00:00");
    iso_timestamp(&normalized)
}

fn usage_entry(line: &str) -> Option<Usage> {
    let entry: Value = serde_json::from_str(line).ok()?;
    let entry = entry.as_object()?;
    let is_assistant = entry.get("type") == Some(&Value::from("assistant"));
    if !is_assistant {
        return None;
    }
    if json_value::truthy(entry.get("isSidechain")) {
        return None;
    }
    let message = entry.get("message")?.as_object()?;
    let usage = message.get("usage")?.as_object()?;
    let tokens = context_tokens(context_usage(usage));
    if tokens <= 0 {
        return None;
    }
    let model = message.get("model").cloned().unwrap_or(Value::Null);
    let timestamp = parse_timestamp(entry.get("timestamp"));
    Some(Usage { tokens, model, timestamp })
}

/// The lines of the last `max_bytes` of the file; the first one is dropped when it may be cut.
fn tail_lines(path: &Path, max_bytes: u64) -> Result<Vec<String>> {
    let size = fs::metadata(path)?.len();
    let offset = size.saturating_sub(max_bytes);
    let mut handle = File::open(path)?;
    handle.seek(SeekFrom::Start(offset))?;
    let mut data = Vec::new();
    handle.read_to_end(&mut data)?;
    let text = String::from_utf8_lossy(&data);
    let mut lines: Vec<String> = strings::splitlines(&text).into_iter().map(str::to_string).collect();
    if offset > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    Ok(lines)
}

/// The lines of the first `max_bytes` of the file, the last one kept even when it is cut.
fn head_lines(path: &Path, max_bytes: u64) -> Result<Vec<String>> {
    let handle = File::open(path)?;
    let mut data = Vec::new();
    handle.take(max_bytes).read_to_end(&mut data)?;
    let text = String::from_utf8_lossy(&data);
    let lines = strings::splitlines(&text).into_iter().map(str::to_string).collect();
    Ok(lines)
}

/// The first main-thread assistant usage of a transcript, None when the file does not exist.
pub fn first_usage(path: &Path) -> Result<Option<Usage>> {
    let exists = fs::metadata(path).is_ok();
    if !exists {
        return Ok(None);
    }
    let lines = head_lines(path, HEAD_BYTES)?;
    let found = lines.iter().find_map(|line| usage_entry(line));
    Ok(found)
}

pub fn latest_usage(transcript_path: Option<&Value>) -> Result<Option<Usage>> {
    let Some(Value::String(path_text)) = transcript_path else {
        return Ok(None);
    };
    if path_text.is_empty() {
        return Ok(None);
    }
    let path = Path::new(path_text);
    let exists = fs::metadata(path).is_ok();
    if !exists {
        return Ok(None);
    }
    let lines = tail_lines(path, TAIL_BYTES)?;
    let found = lines.iter().rev().find_map(|line| usage_entry(line));
    Ok(found)
}

/// The parsed fields of an ISO date and time; `offset` is None for a naive time.
struct IsoParts {
    date: NaiveDate,
    seconds_of_day: i64,
    microsecond: i64,
    offset_microseconds: Option<i64>,
}

/// None wherever the text is not a valid date and time, week dates (2026-W48-4) and a naive time in
/// a daylight saving gap included.
fn iso_timestamp(text: &str) -> Option<f64> {
    let parts = parse_iso(text)?;
    let days = parts.date.signed_duration_since(epoch_date()).num_days();
    let wall_seconds = days * 86_400 + parts.seconds_of_day;
    match parts.offset_microseconds {
        Some(offset) => {
            let total = wall_seconds * 1_000_000 + parts.microsecond - offset;
            Some(total as f64 / 1e6)
        }
        None => {
            let naive = parts.date.and_hms_opt(0, 0, 0)? + chrono::Duration::seconds(parts.seconds_of_day);
            let local = Local.from_local_datetime(&naive).earliest()?;
            let seconds = local.timestamp() as f64;
            Some(seconds + parts.microsecond as f64 / 1e6)
        }
    }
}

fn epoch_date() -> NaiveDate {
    NaiveDate::from_ymd_opt(1970, 1, 1).expect("1970-01-01 is a valid date")
}

/// Reads `count` ASCII digits at `start`, where a position past the end reads as NUL (C string).
fn digits(chars: &[char], start: usize, count: usize) -> Option<i64> {
    let mut value = 0;
    for index in start..start + count {
        let digit = chars.get(index)?.to_digit(10)?;
        value = value * 10 + i64::from(digit);
    }
    Some(value)
}

fn char_at(chars: &[char], index: usize) -> char {
    chars.get(index).copied().unwrap_or('\0')
}

fn parse_iso(text: &str) -> Option<IsoParts> {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() < 8 {
        return None;
    }
    let extended = chars[4] == '-';
    let week_date = chars[4] == 'W' || (extended && chars[5] == 'W');
    if week_date {
        return None;
    }
    let separator = if extended { 10 } else { 8 };
    let (year, month, day) = parse_date(&chars, extended)?;
    let mut date = NaiveDate::from_ymd_opt(year as i32, month as u32, day as u32)?;
    let mut parts = IsoParts { date, seconds_of_day: 0, microsecond: 0, offset_microseconds: None };
    if chars.len() <= separator {
        return Some(parts);
    }
    let time = parse_time(&chars[separator + 1..])?;
    let mut hour = time.hour;
    if hour == 24 {
        let is_midnight = time.minute == 0 && time.second == 0 && time.microsecond == 0;
        if !is_midnight {
            return None;
        }
        hour = 0;
        date = date.succ_opt()?;
    }
    let in_range = hour < 24 && time.minute < 60 && time.second < 60;
    if !in_range {
        return None;
    }
    parts.date = date;
    parts.seconds_of_day = hour * 3600 + time.minute * 60 + time.second;
    parts.microsecond = time.microsecond;
    parts.offset_microseconds = time.offset_microseconds;
    Some(parts)
}

fn parse_date(chars: &[char], extended: bool) -> Option<(i64, i64, i64)> {
    let year = digits(chars, 0, 4)?;
    let month_start = if extended { 5 } else { 4 };
    let month = digits(chars, month_start, 2)?;
    let mut day_start = month_start + 2;
    if extended {
        if char_at(chars, day_start) != '-' {
            return None;
        }
        day_start += 1;
    }
    let day = digits(chars, day_start, 2)?;
    if year < 1 {
        return None;
    }
    Some((year, month, day))
}

struct TimeParts {
    hour: i64,
    minute: i64,
    second: i64,
    microsecond: i64,
    offset_microseconds: Option<i64>,
}

/// The clock up to the first Z, + or -, then the offset. Z must come last and means offset 0. A +
/// or - offset is a clock of its own, under 24 hours, with minutes and seconds under 60.
fn parse_time(chars: &[char]) -> Option<TimeParts> {
    let tz_start = chars.iter().position(|c| matches!(c, 'Z' | '+' | '-')).unwrap_or(chars.len());
    let clock = parse_clock(chars, tz_start)?;
    let mut time = TimeParts {
        hour: clock.values[0],
        minute: clock.values[1],
        second: clock.values[2],
        microsecond: clock.microsecond,
        offset_microseconds: None,
    };
    if tz_start == chars.len() {
        if clock.trailing {
            return None;
        }
        return Some(time);
    }
    if chars[tz_start] == 'Z' {
        let is_last = tz_start + 1 == chars.len();
        if !is_last {
            return None;
        }
        time.offset_microseconds = Some(0);
        return Some(time);
    }
    let sign = if chars[tz_start] == '-' { -1 } else { 1 };
    let offset_chars = &chars[tz_start + 1..];
    let offset = parse_clock(offset_chars, offset_chars.len())?;
    if offset.trailing {
        return None;
    }
    let offset_seconds = offset.values[0] * 3600 + offset.values[1] * 60 + offset.values[2];
    let offset_microseconds = offset_seconds * 1_000_000 + offset.microsecond;
    let is_valid_offset = offset_microseconds < 86_400 * 1_000_000 && offset.values[1] < 60 && offset.values[2] < 60;
    if !is_valid_offset {
        return None;
    }
    time.offset_microseconds = Some(sign * offset_microseconds);
    Some(time)
}

struct Clock {
    values: [i64; 3],
    microsecond: i64,
    trailing: bool,
}

/// The clock before `end`: HH[:MM[:SS[.fff]]] or HHMMSS. Up to 6 fraction digits are kept and more
/// are skipped. A position past the end reads as NUL, as in `digits`.
fn parse_clock(chars: &[char], end: usize) -> Option<Clock> {
    let mut values = [0i64; 3];
    let mut position = 0;
    let mut has_separator = true;
    for (index, slot) in values.iter_mut().enumerate() {
        *slot = digits(chars, position, 2)?;
        position += 2;
        let c = char_at(chars, position);
        position += 1;
        if index == 0 {
            has_separator = c == ':';
        }
        // A decimal mark is checked first: "10:00:00." fails even right before an offset.
        if c == '.' || c == ',' {
            if index < 2 {
                return None;
            }
            break;
        }
        if position >= end {
            let trailing = c != '\0';
            return Some(Clock { values, microsecond: 0, trailing });
        }
        if has_separator && c == ':' {
            if index == 2 {
                return None;
            }
            continue;
        }
        if has_separator {
            return None;
        }
        position -= 1;
    }
    let remaining = end.saturating_sub(position);
    if remaining == 0 {
        return None;
    }
    let to_parse = remaining.min(6);
    let fraction = digits(chars, position, to_parse)?;
    let scale = 10i64.pow((6 - to_parse) as u32);
    let microsecond = fraction * scale;
    position += to_parse;
    while char_at(chars, position).is_ascii_digit() {
        position += 1;
    }
    let trailing = char_at(chars, position) != '\0';
    Some(Clock { values, microsecond, trailing })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;
    use std::path::PathBuf;

    #[test]
    fn replies_are_distinct_main_message_ids() {
        let dir = TempDir::new();
        let path = dir.path().join("session.jsonl");
        let lines = [
            r#"{"type": "user", "message": {"role": "user"}}"#,
            r#"{"type": "assistant", "message": {"id": "msg_1", "model": "claude-haiku-5-5"}}"#,
            r#"{"type": "assistant", "message": {"id": "msg_1", "model": "claude-haiku-5-5"}}"#,
            r#"{"type": "assistant", "message": {"id": "msg_2", "model": "claude-haiku-5-5"}}"#,
            r#"{"type": "assistant", "isSidechain": true, "message": {"id": "msg_3", "model": "claude-haiku-5-5"}}"#,
            r#"{"type": "assistant", "message": {"id": "msg_4", "model": "<synthetic>"}}"#,
            "not json",
        ];
        std::fs::write(&path, lines.join("\n")).unwrap();
        assert_eq!(reply_count(&path).unwrap(), 2);
        assert!(reply_count(&dir.path().join("missing.jsonl")).is_err());
    }

    fn table() -> Value {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/transcript.json");
        let text = std::fs::read_to_string(path).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    fn usage_value(usage: Option<Usage>) -> Value {
        match usage {
            None => Value::Null,
            Some(found) => serde_json::json!({"tokens": found.tokens, "model": found.model, "timestamp": found.timestamp}),
        }
    }

    #[test]
    fn timestamps_match_the_fixtures() {
        let table = table();
        for case in table["parse_timestamp"].as_array().unwrap() {
            let expected = case["timestamp"].as_f64();
            assert_eq!(parse_timestamp(Some(&case["text"])), expected, "{}", case["text"]);
        }
    }

    #[test]
    fn a_naive_time_is_local_time() {
        let naive = chrono::NaiveDate::from_ymd_opt(2026, 7, 1).unwrap().and_hms_opt(12, 30, 0).unwrap();
        let expected = Local.from_local_datetime(&naive).earliest().unwrap().timestamp() as f64 + 0.25;
        assert_eq!(parse_timestamp(Some(&Value::from("2026-07-01T12:30:00.25"))), Some(expected));
    }

    #[test]
    fn usage_lines_match_the_fixtures() {
        let table = table();
        for case in table["usage_entry"].as_array().unwrap() {
            let line = case["line"].as_str().unwrap();
            assert_eq!(usage_value(usage_entry(line)), case["usage"], "{line}");
        }
    }

    #[test]
    fn the_latest_main_entry_wins_and_a_cut_first_line_is_dropped() {
        let dir = TempDir::new();
        let path = dir.path().join("t.jsonl");
        let first = r#"{"type": "assistant", "message": {"usage": {"input_tokens": 5}}}"#;
        let second = r#"{"type": "assistant", "message": {"usage": {"input_tokens": 9}}}"#;
        let side = r#"{"type": "assistant", "isSidechain": true, "message": {"usage": {"input_tokens": 99}}}"#;
        fs::write(&path, format!("{first}\n{second}\n{side}\n")).unwrap();
        let path_value = Value::from(path.to_str().unwrap());
        let latest = latest_usage(Some(&path_value)).unwrap().unwrap();
        assert_eq!(latest.tokens, 9);
        let lines = tail_lines(&path, (second.len() + side.len() + 2) as u64).unwrap();
        assert_eq!(lines, [side.to_string()]);
    }

    #[test]
    fn a_missing_or_unusable_path_gives_nothing() {
        assert_eq!(latest_usage(None).unwrap(), None);
        assert_eq!(latest_usage(Some(&Value::from(""))).unwrap(), None);
        assert_eq!(latest_usage(Some(&Value::from(5))).unwrap(), None);
        assert_eq!(latest_usage(Some(&Value::from("/no/such/file.jsonl"))).unwrap(), None);
        let dir = TempDir::new();
        let folder = Value::from(dir.path().to_str().unwrap());
        assert!(latest_usage(Some(&folder)).is_err());
    }
}
