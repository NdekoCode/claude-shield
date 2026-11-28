//! A headless session's stdout in Claude Code's stream-json format: one JSON event per line while
//! the session works, and a result event near the end. It is read as it arrives, and only the
//! result is kept, since one event can weigh more than 100 KB.

use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;

use serde_json::{Map, Value};

use crate::strings;

const THINKING: &str = "Thinking";

/// The tools a session calls most, the words for what they do, and the input field that says on
/// what. Any other tool shows its name.
const TOOL_WORDS: [(&str, &str, &str); 12] = [
    ("Read", "Reading", "file_path"),
    ("Write", "Writing", "file_path"),
    ("Edit", "Editing", "file_path"),
    ("MultiEdit", "Editing", "file_path"),
    ("NotebookEdit", "Editing", "notebook_path"),
    ("Bash", "Running", "command"),
    ("Grep", "Searching for", "pattern"),
    ("Glob", "Looking for", "pattern"),
    ("WebFetch", "Reading", "url"),
    ("WebSearch", "Searching the web for", "query"),
    ("Task", "Running an agent:", "description"),
    ("Agent", "Running an agent:", "description"),
];

/// What a session printed on stdout.
#[derive(Debug, Default)]
pub struct Stream {
    /// The last result event. Other events can follow it, so it is not always the last line.
    pub result: Option<Map<String, Value>>,
    /// The lines that are not events, such as an error claude printed before it could stream.
    pub other: String,
}

/// Reads to the end and hands every other event to `on_event` as it comes. A line that is not
/// valid UTF-8 or not valid JSON is skipped, never a reason to stop reading: the session would
/// block on a full pipe.
pub fn read(pipe: impl Read, mut on_event: impl FnMut(&Map<String, Value>)) -> io::Result<Stream> {
    let mut reader = BufReader::new(pipe);
    let mut stream = Stream::default();
    let mut other = String::new();
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        let count = reader.read_until(b'\n', &mut bytes)?;
        if count == 0 {
            break;
        }
        let line = String::from_utf8_lossy(&bytes);
        let is_event_line = line.trim_start().starts_with('{');
        if !is_event_line {
            other.push_str(&line);
            continue;
        }
        // A cut-off event, from a session that was killed, is dropped with the rest.
        let Some(event) = event_of(&line) else {
            continue;
        };
        if is_result(&event) {
            stream.result = Some(event);
            continue;
        }
        on_event(&event);
    }
    stream.other = strings::universal_newlines(&other);
    Ok(stream)
}

fn event_of(line: &str) -> Option<Map<String, Value>> {
    let trimmed = line.trim();
    serde_json::from_str(trimmed).ok()
}

fn is_result(event: &Map<String, Value>) -> bool {
    let kind = event.get("type").and_then(Value::as_str);
    kind == Some("result")
}

/// What an event says the session does now, in a few words, such as "Reading src/main.rs".
/// None when the event changes nothing worth showing.
pub fn activity(event: &Map<String, Value>, root: &Path) -> Option<String> {
    let kind = event.get("type").and_then(Value::as_str)?;
    let message = event.get("message")?;
    let content = message.get("content")?;
    let blocks = content.as_array()?;
    if kind == "user" {
        return tool_result_activity(blocks);
    }
    if kind != "assistant" {
        return None;
    }
    let mut found = None;
    for block in blocks {
        let described = block_activity(block, root);
        if described.is_some() {
            found = described;
        }
    }
    found
}

/// A tool's result is back, so the tool is done and Claude works out its next step.
fn tool_result_activity(blocks: &[Value]) -> Option<String> {
    let has_result = blocks.iter().any(is_tool_result);
    if !has_result {
        return None;
    }
    Some(THINKING.to_string())
}

fn is_tool_result(block: &Value) -> bool {
    let kind = block.get("type").and_then(Value::as_str);
    kind == Some("tool_result")
}

fn block_activity(block: &Value, root: &Path) -> Option<String> {
    let kind = block.get("type").and_then(Value::as_str)?;
    match kind {
        "thinking" | "redacted_thinking" => Some(THINKING.to_string()),
        "tool_use" => Some(tool_activity(block, root)),
        _ => None,
    }
}

fn tool_activity(block: &Value, root: &Path) -> String {
    let name = block.get("name").and_then(Value::as_str).unwrap_or("a tool");
    let input = block.get("input");
    let described = described_call(name, input, root);
    described.unwrap_or_else(|| format!("Using {name}"))
}

fn described_call(name: &str, input: Option<&Value>, root: &Path) -> Option<String> {
    let (_, verb, key) = TOOL_WORDS.iter().find(|(tool, _, _)| *tool == name)?;
    let field = input?.get(*key)?;
    let value = field.as_str()?.trim();
    if value.is_empty() {
        return None;
    }
    let mut target = value.to_string();
    if key.ends_with("_path") {
        target = shown_path(value, root);
    }
    Some(format!("{verb} {target}"))
}

/// Claude reports absolute paths. Inside the project the path is shown from its root; elsewhere,
/// or when the two spell the same folder differently (/tmp and /private/tmp), the file name.
fn shown_path(path: &str, root: &Path) -> String {
    let full = Path::new(path);
    if full.is_relative() {
        return path.to_string();
    }
    if let Ok(relative) = full.strip_prefix(root) {
        let text = relative.to_string_lossy();
        if text.is_empty() {
            return ".".to_string();
        }
        return text.into_owned();
    }
    match full.file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        None => path.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RESULT: &str = r#"{"type":"result","subtype":"success","is_error":false,"result":"Done.","session_id":"s1"}"#;

    fn read_text(text: &str) -> Stream {
        read(text.as_bytes(), |_| {}).unwrap()
    }

    fn event(text: &str) -> Map<String, Value> {
        serde_json::from_str(text).unwrap()
    }

    fn tool_event(name: &str, input: &str) -> Map<String, Value> {
        let text = format!(
            r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","name":"{name}","input":{input}}}]}}}}"#
        );
        event(&text)
    }

    fn activity_in_project(event: &Map<String, Value>) -> Option<String> {
        activity(event, Path::new("/work/shop"))
    }

    fn session_of(stream: &Stream) -> Option<&str> {
        let result = stream.result.as_ref()?;
        result.get("session_id").and_then(Value::as_str)
    }

    #[test]
    fn the_result_is_found_when_another_event_follows_it() {
        let text = format!(
            "{}\n{}\n{RESULT}\n{}\n",
            r#"{"type":"system","subtype":"init","session_id":"s1"}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]}}"#,
            r#"{"type":"system","subtype":"task_summary","detail":null}"#,
        );
        let stream = read_text(&text);
        assert_eq!(session_of(&stream), Some("s1"));
        assert_eq!(stream.other, "");
    }

    #[test]
    fn a_single_result_line_without_a_newline_reads() {
        let stream = read_text(RESULT);
        assert_eq!(session_of(&stream), Some("s1"));
    }

    #[test]
    fn a_cut_off_stream_has_no_result() {
        let text = format!("{}\n{}", r#"{"type":"assistant","message":{"content":[]}}"#, r#"{"type":"res"#);
        let stream = read_text(&text);
        assert!(stream.result.is_none());
        assert_eq!(stream.other, "");
    }

    #[test]
    fn the_last_result_wins() {
        let first = RESULT.replace("s1", "s0");
        let text = format!("{first}\n{RESULT}\n");
        let stream = read_text(&text);
        assert_eq!(session_of(&stream), Some("s1"));
    }

    #[test]
    fn lines_that_are_not_events_are_kept_for_the_failure_message() {
        let text = format!("Error: unknown option\r\n{RESULT}\nsee --help\n");
        let stream = read_text(&text);
        assert_eq!(stream.other, "Error: unknown option\nsee --help\n");
        assert!(stream.result.is_some());
    }

    #[test]
    fn invalid_utf8_does_not_stop_the_reading() {
        let mut bytes = b"\xff\xfe\n{\"type\":\"system\",\"x\":\"\xff\"}\n".to_vec();
        bytes.extend_from_slice(RESULT.as_bytes());
        let stream = read(&bytes[..], |_| {}).unwrap();
        assert_eq!(session_of(&stream), Some("s1"));
    }

    #[test]
    fn an_empty_stream_has_no_result() {
        let stream = read_text("");
        assert!(stream.result.is_none());
        assert_eq!(stream.other, "");
    }

    #[test]
    fn every_event_but_the_result_is_handed_on_in_order() {
        let text = format!("{}\n{RESULT}\n{}\n", r#"{"type":"system","n":1}"#, r#"{"type":"system","n":2}"#);
        let mut seen = Vec::new();
        read(text.as_bytes(), |event| seen.push(event["n"].clone())).unwrap();
        assert_eq!(seen, [1, 2]);
    }

    #[test]
    fn a_file_inside_the_project_is_shown_from_its_root() {
        let read = tool_event("Read", r#"{"file_path":"/work/shop/src/main.rs"}"#);
        assert_eq!(activity_in_project(&read).as_deref(), Some("Reading src/main.rs"));
        let edit = tool_event("Edit", r#"{"file_path":"/work/shop/README.md","old_string":"a"}"#);
        assert_eq!(activity_in_project(&edit).as_deref(), Some("Editing README.md"));
    }

    #[test]
    fn a_file_outside_the_project_is_shown_by_its_name() {
        let write = tool_event("Write", r#"{"file_path":"/private/work/shop/notes.txt"}"#);
        assert_eq!(activity_in_project(&write).as_deref(), Some("Writing notes.txt"));
        let relative = tool_event("Read", r#"{"file_path":"src/lib.rs"}"#);
        assert_eq!(activity_in_project(&relative).as_deref(), Some("Reading src/lib.rs"));
    }

    #[test]
    fn commands_and_searches_show_what_they_run_or_look_for() {
        let bash = tool_event("Bash", r#"{"command":"cargo test -q","description":"Run the tests"}"#);
        assert_eq!(activity_in_project(&bash).as_deref(), Some("Running cargo test -q"));
        let grep = tool_event("Grep", r#"{"pattern":"println","path":"/work/shop/src"}"#);
        assert_eq!(activity_in_project(&grep).as_deref(), Some("Searching for println"));
        let glob = tool_event("Glob", r#"{"pattern":"**/*.rs"}"#);
        assert_eq!(activity_in_project(&glob).as_deref(), Some("Looking for **/*.rs"));
    }

    #[test]
    fn another_tool_or_a_missing_field_shows_the_tool_name() {
        let other = tool_event("mcp__github__create_issue", r#"{"title":"x"}"#);
        assert_eq!(activity_in_project(&other).as_deref(), Some("Using mcp__github__create_issue"));
        let empty = tool_event("Bash", r#"{"command":"  "}"#);
        assert_eq!(activity_in_project(&empty).as_deref(), Some("Using Bash"));
    }

    #[test]
    fn thinking_and_a_returned_tool_result_show_thinking() {
        let thinking = event(r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"hm"}]}}"#);
        assert_eq!(activity_in_project(&thinking).as_deref(), Some("Thinking"));
        let returned = event(r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"ok"}]}}"#);
        assert_eq!(activity_in_project(&returned).as_deref(), Some("Thinking"));
    }

    #[test]
    fn text_and_system_events_change_nothing() {
        let text = event(r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Done."}]}}"#);
        assert_eq!(activity_in_project(&text), None);
        let system = event(r#"{"type":"system","subtype":"init","cwd":"/work/shop"}"#);
        assert_eq!(activity_in_project(&system), None);
        let prompt = event(r#"{"type":"user","message":{"content":"hello"}}"#);
        assert_eq!(activity_in_project(&prompt), None);
    }

    #[test]
    fn the_last_block_of_a_message_wins() {
        let text = r#"{"type":"assistant","message":{"content":[{"type":"thinking"},{"type":"tool_use","name":"Read","input":{"file_path":"/work/shop/a.rs"}},{"type":"text","text":"x"}]}}"#;
        assert_eq!(activity_in_project(&event(text)).as_deref(), Some("Reading a.rs"));
    }
}
