//! Reads Claude Code transcripts (JSONL).
//! Context size: hook input carries no context-usage field, so the size comes from the
//! `message.usage` of the latest main-thread assistant entry: input + cache creation + cache read + output.
//! Session reading: the tools a session loaded and used, the person's prompts and the Bash calls,
//! for tool pruning and command facts.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use chrono::{Local, NaiveDate, TimeZone};
use serde_json::{Map, Value};

use crate::error::Result;
use crate::{commands, json_value, strings};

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

// Claude Code writes an `api-request-shape` line, the exact tool list of a request, each time that
// list changes (2.1.295 and later), and a `deferred_tools_delta` attachment each time the names of
// its deferred tools change (2.1.278 at least). Neither line type is documented.
const SHAPE_MARK: &str = "api-request-shape";
const DELTA_MARK: &str = "deferred_tools_delta";
const TOOL_USE_MARK: &str = "\"tool_use\"";
const TOOL_RESULT_MARK: &str = "\"tool_use_id\"";
const USER_MARK: &str = "\"user\"";
/// The stand-in Claude Code lists for the deferred tools as a group, not a tool of its own.
const PLACEHOLDER_TOOL: &str = "DeferredToolPlaceholder";
const SHELL_TOOL: &str = "Bash";
const EXIT_CODE_PREFIX: &str = "Exit code ";
const ERROR_EDGE_CHARS: usize = 1000;
const REMINDER_OPEN: &str = "<system-reminder>";
const REMINDER_CLOSE: &str = "</system-reminder>";
/// Flags of user entries the person did not type: a subagent's task, a meta note (skill body,
/// caveat, image note), a compaction summary.
const NOT_TYPED_FLAGS: [&str; 4] = ["isSidechain", "isMeta", "isCompactSummary", "isVisibleInTranscriptOnly"];
/// Openings of user entries Claude Code or the desktop app writes by itself: a slash command and its
/// output, a `!` shell command and its output, a background task notice, a side session event, the
/// mark of an interruption.
const NOT_TYPED_OPENINGS: [&str; 10] = [
    "<command-name>",
    "<command-message>",
    "<command-args>",
    "<local-command-",
    "<bash-input>",
    "<bash-stdout>",
    "<bash-stderr>",
    "<task-notification>",
    "<side-sessions-event",
    "[Request interrupted by user",
];

/// A Bash call of one segment (see commands::is_single_segment) and how it ended.
#[derive(Clone, Debug, PartialEq)]
pub struct BashCall {
    /// The command as run, without the output limit the noise guard suggests.
    pub command: String,
    /// 0 after a success, N after a failure reported as `Exit code N`, None after a failure without
    /// that line: the command was refused (permission rule, hook, auto mode) or interrupted.
    pub exit_code: Option<i64>,
    /// The result text of a failed call, its middle cut when it is long; empty after a success.
    pub error: String,
}

/// What one reading of a session found: its main transcript from an offset, its subagent
/// transcripts whole.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionReading {
    /// Where the next reading of the main transcript starts: the end of its last complete line.
    pub offset: u64,
    /// Each tool the session loaded, with the bytes of its definition: the full definition from a
    /// tool list, the listing line of a deferred tool, 0 for a tool that only its use shows.
    pub loaded: BTreeMap<String, u64>,
    pub used: BTreeSet<String>,
    /// The person's own prompts in the main transcript.
    pub prompts: u64,
    /// Whether the main transcript holds a tool list.
    pub has_tool_list: bool,
    /// The main thread's Bash calls of one segment that got a result, in order.
    pub bash_calls: Vec<BashCall>,
}

struct PendingCall {
    command: String,
    outcome: Option<(Option<i64>, String)>,
}

#[derive(Default)]
struct SessionScan {
    listed: BTreeMap<String, u64>,
    deferred: BTreeMap<String, u64>,
    used: BTreeSet<String>,
    prompts: u64,
    has_tool_list: bool,
    calls: Vec<PendingCall>,
    /// The tool_use ids of the Bash calls still waiting for their result, with their place in `calls`.
    waiting: HashMap<String, usize>,
}

fn keep_largest(sizes: &mut BTreeMap<String, u64>, name: &str, bytes: u64) {
    let size = sizes.entry(name.to_string()).or_insert(0);
    *size = (*size).max(bytes);
}

fn string_items(value: Option<&Value>) -> Vec<&str> {
    let Some(Value::Array(items)) = value else {
        return Vec::new();
    };
    items.iter().filter_map(Value::as_str).collect()
}

/// The bytes of each deferred tool's listing line, by tool name. A line is the name, or the name
/// then ": " and a description; the lines do not always come in the order of the names.
fn listing_sizes(lines: Option<&Value>) -> HashMap<String, u64> {
    let mut sizes = HashMap::new();
    for line in string_items(lines) {
        let name = line.split(':').next().unwrap_or(line);
        let bytes = line.len() as u64;
        let name = strings::strip(name).to_string();
        sizes.insert(name, bytes);
    }
    sizes
}

/// The text of a tool result: a string, or the text blocks of a list.
fn result_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => {
            let mut texts = Vec::new();
            for block in blocks {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    texts.push(text);
                }
            }
            texts.join("\n")
        }
        _ => String::new(),
    }
}

fn exit_code(text: &str) -> Option<i64> {
    let first_line = text.lines().next()?;
    let code = first_line.strip_prefix(EXIT_CODE_PREFIX)?;
    strings::strip(code).parse().ok()
}

/// The text with its middle cut when it is long: an environment error can be on the first lines
/// (command not found) or the last ones (a Python traceback).
fn edges(text: &str) -> String {
    let count = text.chars().count();
    if count <= 2 * ERROR_EDGE_CHARS {
        return text.to_string();
    }
    let head: String = text.chars().take(ERROR_EDGE_CHARS).collect();
    let tail: String = text.chars().skip(count - ERROR_EDGE_CHARS).collect();
    format!("{head}\n…\n{tail}")
}

fn bash_outcome(result: &Value) -> (Option<i64>, String) {
    let failed = json_value::truthy(result.get("is_error"));
    if !failed {
        return (Some(0), String::new());
    }
    let text = result_text(result.get("content"));
    let code = exit_code(&text);
    (code, edges(&text))
}

/// Newer Claude Code versions name who wrote a user entry in `origin.kind`; an entry without it is
/// taken as the person's.
fn origin_is_person(origin: Option<&Value>) -> bool {
    let kind = match origin {
        Some(Value::Object(fields)) => fields.get("kind").and_then(Value::as_str),
        Some(Value::String(kind)) => Some(kind.as_str()),
        _ => None,
    };
    match kind {
        Some(kind) => kind == "human",
        None => true,
    }
}

/// The text of a user entry, None when it holds a tool result.
fn typed_text(content: Option<&Value>) -> Option<String> {
    match content? {
        Value::String(text) => Some(text.clone()),
        Value::Array(blocks) => {
            let mut texts = Vec::new();
            for block in blocks {
                let kind = block.get("type").and_then(Value::as_str);
                if kind == Some("tool_result") {
                    return None;
                }
                let text = block.get("text").and_then(Value::as_str);
                if let (Some("text"), Some(text)) = (kind, text) {
                    texts.push(text);
                }
            }
            Some(texts.join("\n"))
        }
        _ => None,
    }
}

fn holds_image(content: Option<&Value>) -> bool {
    let Some(Value::Array(blocks)) = content else {
        return false;
    };
    blocks.iter().any(|block| block.get("type") == Some(&Value::from("image")))
}

/// The text after the system reminders a client puts before the person's words.
fn after_reminders(text: &str) -> &str {
    let mut rest = strings::strip(text);
    while let Some(inside) = rest.strip_prefix(REMINDER_OPEN) {
        let Some(end) = inside.find(REMINDER_CLOSE) else {
            break;
        };
        let after = &inside[end + REMINDER_CLOSE.len()..];
        rest = strings::strip(after);
    }
    rest
}

/// Whether a transcript entry is a prompt the person typed.
fn is_prompt(entry: &Value) -> bool {
    let is_user = entry.get("type") == Some(&Value::from("user"));
    if !is_user {
        return false;
    }
    for flag in NOT_TYPED_FLAGS {
        if json_value::truthy(entry.get(flag)) {
            return false;
        }
    }
    if !origin_is_person(entry.get("origin")) {
        return false;
    }
    let content = entry.pointer("/message/content");
    let Some(text) = typed_text(content) else {
        return false;
    };
    let words = after_reminders(&text);
    if words.is_empty() {
        return holds_image(content);
    }
    let generated = NOT_TYPED_OPENINGS.iter().any(|opening| words.starts_with(opening));
    !generated
}

fn entry_kind(entry: &Value) -> &str {
    let kind = entry.get("type").and_then(Value::as_str);
    kind.unwrap_or("")
}

impl SessionScan {
    fn awaits_result_in(&self, line: &str) -> bool {
        self.waiting.keys().any(|id| line.contains(id.as_str()))
    }

    /// Most lines are replies and tool results this reader does not need: a substring test skips
    /// them before any JSON parsing. A tool result matters only for a Bash call waiting for it.
    fn wants_main_line(&self, line: &str) -> bool {
        let lists_tools = line.contains(SHAPE_MARK) || line.contains(DELTA_MARK);
        let calls_tool = line.contains(TOOL_USE_MARK);
        if lists_tools || calls_tool {
            return true;
        }
        if line.contains(TOOL_RESULT_MARK) {
            return self.awaits_result_in(line);
        }
        line.contains(USER_MARK)
    }

    fn scan_main_line(&mut self, line: &str) {
        if !self.wants_main_line(line) {
            return;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            return;
        };
        match entry_kind(&entry) {
            "api-request-shape" => {
                let found = self.take_tool_list(&entry);
                self.has_tool_list |= found;
            }
            "attachment" => self.take_deferred_delta(&entry),
            "assistant" => self.take_tool_calls(&entry, true),
            "user" => self.take_user_entry(&entry),
            _ => {}
        }
    }

    /// A subagent's tool lists and calls count for the session; its prompts and Bash calls do not.
    fn scan_subagent_line(&mut self, line: &str) {
        let wanted = line.contains(SHAPE_MARK) || line.contains(TOOL_USE_MARK);
        if !wanted {
            return;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            return;
        };
        match entry_kind(&entry) {
            "api-request-shape" => {
                self.take_tool_list(&entry);
            }
            "assistant" => self.take_tool_calls(&entry, false),
            _ => {}
        }
    }

    fn take_tool_list(&mut self, entry: &Value) -> bool {
        let Some(Value::Array(tools)) = entry.pointer("/shape/tools") else {
            return false;
        };
        for tool in tools {
            let Some(name) = tool.get("name").and_then(Value::as_str) else {
                continue;
            };
            let definition = serde_json::to_string(tool).unwrap_or_default();
            keep_largest(&mut self.listed, name, definition.len() as u64);
        }
        true
    }

    /// Names added then removed within one attachment end up removed.
    fn take_deferred_delta(&mut self, entry: &Value) {
        let Some(attachment) = entry.get("attachment") else {
            return;
        };
        let is_delta = attachment.get("type") == Some(&Value::from(DELTA_MARK));
        if !is_delta {
            return;
        }
        let sizes = listing_sizes(attachment.get("addedLines"));
        for name in string_items(attachment.get("addedNames")) {
            let listed = sizes.get(name).copied();
            let bytes = listed.unwrap_or(name.len() as u64);
            self.deferred.insert(name.to_string(), bytes);
        }
        for name in string_items(attachment.get("removedNames")) {
            self.deferred.remove(name);
        }
    }

    fn take_tool_calls(&mut self, entry: &Value, main_file: bool) {
        let Some(Value::Array(blocks)) = entry.pointer("/message/content") else {
            return;
        };
        let in_subagent = json_value::truthy(entry.get("isSidechain"));
        let main_thread = main_file && !in_subagent;
        for block in blocks {
            let is_call = block.get("type") == Some(&Value::from("tool_use"));
            if !is_call {
                continue;
            }
            let Some(name) = block.get("name").and_then(Value::as_str) else {
                continue;
            };
            self.used.insert(name.to_string());
            let is_shell = name == SHELL_TOOL;
            if main_thread && is_shell {
                self.take_bash_call(block);
            }
        }
    }

    /// A background command reports that it started, not how it ended, so it is left out.
    fn take_bash_call(&mut self, call: &Value) {
        let input = call.get("input");
        let command = input.and_then(|fields| fields.get("command")).and_then(Value::as_str);
        let id = call.get("id").and_then(Value::as_str);
        let (Some(command), Some(id)) = (command, id) else {
            return;
        };
        let background = input.and_then(|fields| fields.get("run_in_background"));
        let in_background = json_value::truthy(background);
        if in_background {
            return;
        }
        let ran = commands::without_output_limit(command);
        if !commands::is_single_segment(ran) {
            return;
        }
        let place = self.calls.len();
        self.calls.push(PendingCall { command: ran.to_string(), outcome: None });
        self.waiting.insert(id.to_string(), place);
    }

    fn take_user_entry(&mut self, entry: &Value) {
        if let Some(Value::Array(blocks)) = entry.pointer("/message/content") {
            for block in blocks {
                self.take_tool_result(block);
            }
        }
        if is_prompt(entry) {
            self.prompts += 1;
        }
    }

    fn take_tool_result(&mut self, block: &Value) {
        let is_result = block.get("type") == Some(&Value::from("tool_result"));
        if !is_result {
            return;
        }
        let Some(id) = block.get("tool_use_id").and_then(Value::as_str) else {
            return;
        };
        let Some(place) = self.waiting.remove(id) else {
            return;
        };
        self.calls[place].outcome = Some(bash_outcome(block));
    }

    fn into_reading(self, offset: u64) -> SessionReading {
        let mut loaded = self.listed;
        for (name, bytes) in &self.deferred {
            keep_largest(&mut loaded, name, *bytes);
        }
        for name in &self.used {
            keep_largest(&mut loaded, name, 0);
        }
        loaded.remove(PLACEHOLDER_TOOL);
        let mut bash_calls = Vec::new();
        for call in self.calls {
            let Some((exit_code, error)) = call.outcome else {
                continue;
            };
            bash_calls.push(BashCall { command: call.command, exit_code, error });
        }
        SessionReading {
            offset,
            loaded,
            used: self.used,
            prompts: self.prompts,
            has_tool_list: self.has_tool_list,
            bash_calls,
        }
    }
}

/// The bytes of a file from `offset` on, with the offset they start at: the file size when the
/// offset is past its end.
fn bytes_from(path: &Path, offset: u64) -> Result<(u64, Vec<u8>)> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    let start = offset.min(size);
    file.seek(SeekFrom::Start(start))?;
    let mut data = Vec::new();
    file.read_to_end(&mut data)?;
    Ok((start, data))
}

/// The length of the complete lines at the start of `data`. A last line without its newline counts
/// when it is whole JSON, so a transcript that ends without one is still read to its end.
fn complete_length(data: &[u8]) -> usize {
    let last_newline = data.iter().rposition(|byte| *byte == b'\n');
    let after_last_newline = last_newline.map_or(0, |position| position + 1);
    let tail = &data[after_last_newline..];
    let tail_is_whole = serde_json::from_slice::<Value>(tail).is_ok();
    if tail_is_whole {
        return data.len();
    }
    after_last_newline
}

/// Claude Code writes the transcripts of a session's subagents to `<transcript stem>/subagents/`.
fn subagent_transcripts(transcript: &Path) -> Vec<PathBuf> {
    let folder = transcript.with_extension("").join("subagents");
    let Ok(entries) = fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let is_transcript = path.extension().is_some_and(|extension| extension == "jsonl");
        if is_transcript {
            found.push(path);
        }
    }
    found.sort();
    found
}

/// Reads a session from `offset` in its main transcript, and its subagent transcripts whole. An
/// unreadable subagent transcript is skipped.
pub fn read_session(transcript: &Path, offset: u64) -> Result<SessionReading> {
    let (start, data) = bytes_from(transcript, offset)?;
    let length = complete_length(&data);
    let text = String::from_utf8_lossy(&data[..length]);
    let mut scan = SessionScan::default();
    for line in text.split('\n') {
        scan.scan_main_line(line);
    }
    for path in subagent_transcripts(transcript) {
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let subagent_text = String::from_utf8_lossy(&bytes);
        for line in subagent_text.split('\n') {
            scan.scan_subagent_line(line);
        }
    }
    let next = start + length as u64;
    Ok(scan.into_reading(next))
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

    const BASH_TOOL: &str = r#"{"name":"Bash","description":"Run a shell command.","input_schema":{"type":"object","properties":{"command":{"type":"string"}}}}"#;
    const FETCH_TOOL: &str = r#"{"name":"mcp__alpha__fetch","description":"Fetch a page.","input_schema":{"type":"object","properties":{"url":{"type":"string"}}}}"#;
    const PLACEHOLDER: &str = r#"{"name":"DeferredToolPlaceholder","description":"Deferred tools.","input_schema":{"type":"object","properties":{}}}"#;
    const LIST_LINE: &str = "mcp__delta__list: List the delta records.";

    fn shape_line(tools: &[&str]) -> String {
        let list = tools.join(",");
        format!(r#"{{"type":"api-request-shape","sessionId":"s1","shape":{{"system":[],"tools":[{list}]}}}}"#)
    }

    fn delta_line(added: &[&str], lines: &[&str], removed: &[&str]) -> String {
        let attachment = serde_json::json!({
            "type": "deferred_tools_delta",
            "addedNames": added,
            "addedLines": lines,
            "removedNames": removed,
        });
        serde_json::json!({"type": "attachment", "attachment": attachment}).to_string()
    }

    fn user_line(content: Value) -> String {
        serde_json::json!({"type": "user", "message": {"role": "user", "content": content}}).to_string()
    }

    fn prompt_line(text: &str) -> String {
        user_line(Value::from(text))
    }

    fn call_line(id: &str, name: &str, input: Value) -> String {
        let call = serde_json::json!({"type": "tool_use", "id": id, "name": name, "input": input});
        serde_json::json!({"type": "assistant", "message": {"role": "assistant", "content": [call]}}).to_string()
    }

    fn result_line(id: &str, content: Value, is_error: bool) -> String {
        let result = serde_json::json!({"tool_use_id": id, "type": "tool_result", "content": content, "is_error": is_error});
        user_line(Value::Array(vec![result]))
    }

    fn write_lines(path: &Path, lines: &[String]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut text = lines.join("\n");
        text.push('\n');
        fs::write(path, text).unwrap();
    }

    /// A fixture of tests/fixtures/prune with its placeholders filled in.
    fn fixture(name: &str) -> String {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/prune").join(name);
        let template = fs::read_to_string(path).unwrap();
        let with_session = template.replace("@SESSION@", "s1");
        let with_cwd = with_session.replace("@CWD@", "/work/repo");
        with_cwd.replace("@TIME@", "2026-12-06T10:00:00.000Z")
    }

    fn names(map: &BTreeMap<String, u64>) -> Vec<&str> {
        map.keys().map(String::as_str).collect()
    }

    #[test]
    fn session_tools_reads_shape_deferred_and_used() {
        let dir = TempDir::new();
        let transcript = dir.path().join("s1.jsonl");
        let main = [
            shape_line(&[BASH_TOOL, PLACEHOLDER]),
            delta_line(&["mcp__zeta__ping", "mcp__delta__list"], &[LIST_LINE, "mcp__zeta__ping"], &[]),
            prompt_line("Run the tests."),
            call_line("toolu_1", "Bash", serde_json::json!({"command": "cargo test -q"})),
            result_line("toolu_1", Value::from("ok"), false),
            shape_line(&[BASH_TOOL, FETCH_TOOL]),
            delta_line(&[], &[], &["mcp__zeta__ping"]),
        ];
        write_lines(&transcript, &main);
        let subagent = dir.path().join("s1/subagents/agent-a1.jsonl");
        write_lines(&subagent, &[call_line("toolu_2", "mcp__beta__query", serde_json::json!({"query": "x"}))]);
        let reading = read_session(&transcript, 0).unwrap();
        let expected = BTreeMap::from([
            ("Bash".to_string(), BASH_TOOL.len() as u64),
            ("mcp__alpha__fetch".to_string(), FETCH_TOOL.len() as u64),
            ("mcp__beta__query".to_string(), 0),
            ("mcp__delta__list".to_string(), LIST_LINE.len() as u64),
        ]);
        assert_eq!(reading.loaded, expected);
        let used: Vec<&str> = reading.used.iter().map(String::as_str).collect();
        assert_eq!(used, ["Bash", "mcp__beta__query"]);
        assert!(reading.has_tool_list);
        assert_eq!(reading.prompts, 1);
        let size = fs::metadata(&transcript).unwrap().len();
        assert_eq!(reading.offset, size);
    }

    #[test]
    fn prompt_count_skips_meta_results_and_notifications() {
        let dir = TempDir::new();
        let transcript = dir.path().join("s1.jsonl");
        fs::write(&transcript, fixture("session.jsonl")).unwrap();
        assert_eq!(read_session(&transcript, 0).unwrap().prompts, 4);
        let image = serde_json::json!([{"type": "image", "source": {"type": "base64", "data": ""}}]);
        let reminded = "<system-reminder>Today is Monday.</system-reminder>\n\nRename the helper.";
        let typed = [
            prompt_line("Fix the build."),
            user_line(serde_json::json!([{"type": "text", "text": "Fix the build."}])),
            prompt_line(reminded),
            user_line(image),
        ];
        for line in typed {
            let entry: Value = serde_json::from_str(&line).unwrap();
            assert!(is_prompt(&entry), "{line}");
        }
        let mut human = serde_json::json!({"type": "user", "origin": {"kind": "human"}, "message": {"content": "Go on."}});
        assert!(is_prompt(&human));
        human["origin"]["kind"] = Value::from("task-notification");
        assert!(!is_prompt(&human));
        let sidechain = serde_json::json!({"type": "user", "isSidechain": true, "message": {"content": "Find the bug."}});
        let meta = serde_json::json!({"type": "user", "isMeta": true, "message": {"content": "Base directory for this skill."}});
        let reply = serde_json::json!({"type": "assistant", "message": {"content": "Done."}});
        let not_typed = [
            prompt_line("<system-reminder>A background agent finished.</system-reminder>"),
            prompt_line("<bash-input>ls</bash-input>"),
            prompt_line("<bash-stdout>a.txt</bash-stdout><bash-stderr></bash-stderr>"),
            prompt_line("<side-sessions-event>none</side-sessions-event>"),
            prompt_line("<command-message>review</command-message>"),
            prompt_line("[Request interrupted by user for tool use]"),
            prompt_line("   "),
            result_line("toolu_1", Value::from("ok"), false),
        ];
        for line in not_typed {
            let entry: Value = serde_json::from_str(&line).unwrap();
            assert!(!is_prompt(&entry), "{line}");
        }
        for entry in [sidechain, meta, reply] {
            assert!(!is_prompt(&entry), "{entry}");
        }
    }

    #[test]
    fn a_transcript_without_tool_lists_gives_deferred_and_used_only() {
        let dir = TempDir::new();
        let transcript = dir.path().join("s1.jsonl");
        fs::write(&transcript, fixture("session-no-tool-list.jsonl")).unwrap();
        let reading = read_session(&transcript, 0).unwrap();
        assert_eq!(names(&reading.loaded), ["Bash", "mcp__delta__create", "mcp__delta__list"]);
        assert_eq!(reading.loaded["mcp__delta__list"], "mcp__delta__list".len() as u64);
        assert_eq!(reading.loaded["Bash"], 0);
        assert!(!reading.has_tool_list);
        assert_eq!(reading.prompts, 2);
        let calls = [BashCall { command: "ls src".to_string(), exit_code: Some(0), error: String::new() }];
        assert_eq!(reading.bash_calls, calls);
    }

    #[test]
    fn the_session_fixture_gives_its_tools_prompts_and_repair() {
        let dir = TempDir::new();
        let transcript = dir.path().join("s1.jsonl");
        fs::write(&transcript, fixture("session.jsonl")).unwrap();
        let subagent = dir.path().join("s1/subagents/agent-a5c81e0f2b9d4736e.jsonl");
        fs::create_dir_all(subagent.parent().unwrap()).unwrap();
        fs::write(&subagent, fixture("subagent.jsonl")).unwrap();
        let reading = read_session(&transcript, 0).unwrap();
        let loaded = [
            "Agent",
            "Bash",
            "Edit",
            "Read",
            "ReportFindings",
            "Skill",
            "advisor",
            "mcp__alpha__fetch",
            "mcp__alpha__search",
            "mcp__beta__archive",
            "mcp__beta__query",
            "mcp__ccd_turn__wrap_up",
            "mcp__delta__create",
            "mcp__delta__list",
            "mcp__gamma__deploy",
        ];
        assert_eq!(names(&reading.loaded), loaded);
        let used: Vec<&str> = reading.used.iter().map(String::as_str).collect();
        assert_eq!(used, ["Bash", "Read", "mcp__beta__query"]);
        let codes: Vec<Option<i64>> = reading.bash_calls.iter().map(|call| call.exit_code).collect();
        assert_eq!(codes, [Some(127), Some(0), Some(0)]);
        let commands: Vec<&str> = reading.bash_calls.iter().map(|call| call.command.as_str()).collect();
        assert_eq!(commands, ["pytest -q", "uv run pytest -q", "uv run pytest -q"]);
        assert!(reading.bash_calls[0].error.contains("command not found: pytest"));
    }

    #[test]
    fn a_reading_resumes_after_the_last_complete_line() {
        let dir = TempDir::new();
        let transcript = dir.path().join("s1.jsonl");
        let first = prompt_line("First.");
        let second = prompt_line("Second.");
        let (second_head, second_tail) = second.split_at(10);
        fs::write(&transcript, format!("{first}\n{second_head}")).unwrap();
        let reading = read_session(&transcript, 0).unwrap();
        assert_eq!(reading.prompts, 1);
        assert_eq!(reading.offset, first.len() as u64 + 1);
        let third = prompt_line("Third.");
        let mut file = fs::OpenOptions::new().append(true).open(&transcript).unwrap();
        std::io::Write::write_all(&mut file, format!("{second_tail}\n{third}").as_bytes()).unwrap();
        let next = read_session(&transcript, reading.offset).unwrap();
        assert_eq!(next.prompts, 2);
        let size = fs::metadata(&transcript).unwrap().len();
        assert_eq!(next.offset, size);
        let past_end = read_session(&transcript, size + 50).unwrap();
        assert_eq!(past_end.prompts, 0);
        assert_eq!(past_end.offset, size);
        assert!(read_session(&dir.path().join("missing.jsonl"), 0).is_err());
    }

    #[test]
    fn bash_calls_keep_one_segment_commands_that_ended() {
        let dir = TempDir::new();
        let transcript = dir.path().join("s1.jsonl");
        let refused = "Permission for this action has been denied.";
        let failed = serde_json::json!([{"type": "text", "text": "Exit code 2\nerror: no such file"}]);
        let sidechain_call = r#"{"type":"assistant","isSidechain":true,"message":{"content":[{"type":"tool_use","id":"toolu_6","name":"Bash","input":{"command":"ls"}}]}}"#;
        let lines = [
            call_line("toolu_1", "Bash", serde_json::json!({"command": "npm test && ls"})),
            result_line("toolu_1", Value::from("ok"), false),
            call_line("toolu_2", "Bash", serde_json::json!({"command": "npm run dev", "run_in_background": true})),
            result_line("toolu_2", Value::from("Command running in background"), false),
            call_line("toolu_3", "Bash", serde_json::json!({"command": "rm -rf build"})),
            result_line("toolu_3", Value::from(refused), true),
            call_line("toolu_4", "Bash", serde_json::json!({"command": "cd web && make"})),
            result_line("toolu_4", failed, true),
            call_line("toolu_5", "Bash", serde_json::json!({"command": "sleep 100"})),
            call_line("toolu_7", "Bash", serde_json::json!({"command": "set -o pipefail; pytest 2>&1 | tail -n 40"})),
            result_line("toolu_7", Value::from("Exit code 127\n(eval):1: command not found: pytest"), true),
            sidechain_call.to_string(),
            result_line("toolu_6", Value::from("a.txt"), false),
        ];
        write_lines(&transcript, &lines);
        let reading = read_session(&transcript, 0).unwrap();
        let expected = [
            BashCall { command: "rm -rf build".to_string(), exit_code: None, error: refused.to_string() },
            BashCall { command: "cd web && make".to_string(), exit_code: Some(2), error: "Exit code 2\nerror: no such file".to_string() },
            BashCall { command: "pytest".to_string(), exit_code: Some(127), error: "Exit code 127\n(eval):1: command not found: pytest".to_string() },
        ];
        assert_eq!(reading.bash_calls, expected);
        assert_eq!(reading.prompts, 0);
        let long = format!("Exit code 1\n{}", "x".repeat(5000));
        let cut = edges(&long);
        assert_eq!(cut.chars().count(), 2 * ERROR_EDGE_CHARS + 3);
        assert!(cut.starts_with("Exit code 1\n"));
    }
}
