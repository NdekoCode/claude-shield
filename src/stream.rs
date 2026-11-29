//! A headless session's stdout in Claude Code's stream-json format: one JSON event per line while
//! the session works, and a result event near the end. It is read as it arrives, and only the
//! result is kept, since one event can weigh more than 100 KB.

use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;
use std::time::{Duration, Instant};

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

/// Reads to the end and hands every event to `on_event` as it comes, the results too. A line
/// that is not valid UTF-8 or not valid JSON is skipped, never a reason to stop reading: the
/// session would block on a full pipe.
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
        on_event(&event);
        if is_result(&event) {
            let before = stream.result.take();
            stream.result = Some(kept_answer(before, event));
        }
    }
    stream.other = strings::universal_newlines(&other);
    Ok(stream)
}

fn event_of(line: &str) -> Option<Map<String, Value>> {
    let trimmed = line.trim();
    serde_json::from_str(trimmed).ok()
}

/// A session that waits for its background agents sends one result per turn, then one with an
/// empty text. The latest holds the whole cost, the one before it the answer.
fn kept_answer(before: Option<Map<String, Value>>, mut latest: Map<String, Value>) -> Map<String, Value> {
    let latest_text = latest.get("result").and_then(Value::as_str).unwrap_or("");
    let has_answer = !latest_text.trim().is_empty();
    if has_answer {
        return latest;
    }
    let answer = before.and_then(|result| result.get("result").cloned());
    if let Some(text) = answer {
        latest.insert("result".to_string(), text);
    }
    latest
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

/// The tools whose calls start an agent. An agent gets its own row and end line, not a place in a
/// tools line.
const AGENT_TOOLS: [&str; 2] = ["Agent", "Task"];

/// How each tool adds up in a tools line: a verb, then the thing counted, for one call and for
/// several. Grep and Glob both search, so their calls add up together.
const TOOL_COUNTS: [(&str, &str, &str, &str); 10] = [
    ("Read", "read", "file", "files"),
    ("Write", "wrote", "file", "files"),
    ("Edit", "edited", "file", "files"),
    ("MultiEdit", "edited", "file", "files"),
    ("NotebookEdit", "edited", "notebook", "notebooks"),
    ("Bash", "ran", "shell command", "shell commands"),
    ("Grep", "searched for", "pattern", "patterns"),
    ("Glob", "searched for", "pattern", "patterns"),
    ("WebFetch", "fetched", "page", "pages"),
    ("WebSearch", "searched the web for", "query", "queries"),
];

const OTHER_TOOLS: (&str, &str, &str) = ("used", "other tool", "other tools");

/// A question to the owner is drawn on its own with its answer, so the tools line leaves it out.
const QUESTION_TOOL: &str = "AskUserQuestion";

/// Claude's token counts in a message's `usage` stay at their start-of-message value until the
/// result, so the live count is estimated the way Claude Code does: about 4 characters a token.
const CHARACTERS_PER_TOKEN: usize = 4;

type Event = Map<String, Value>;

/// What a session's events settle for the lines above the live view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Said {
    /// Claude's words on the main thread.
    Message(String),
    /// The tools Claude called since its last words, summed up: "Read 2 files, ran 1 shell command".
    Tools(String),
    /// An agent that ended, how long it ran, its tokens, and why it failed when Claude says.
    AgentDone { description: String, ok: bool, elapsed: Duration, tokens: u64, reason: Option<String> },
    /// Another background task that ended, in Claude Code's own words: "Background command "…"
    /// completed (exit code 0)".
    TaskDone { text: String, ok: bool },
    /// A tool call the run refused, as `-p` refuses it.
    Refused { tool: String },
    /// A line the owner typed to the session while it worked.
    Typed(String),
    /// A line the owner typed after the session's input had closed, so Claude never read it.
    NotSent(String),
    /// A line the owner sent while no session listened, such as during the final review.
    Unheard(String),
    /// A question Claude asked in a `--yes` run, which nobody answers.
    Unasked(String),
}

/// An agent at work, for its row under the session's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Running {
    pub kind: String,
    pub activity: String,
    pub elapsed: Duration,
    pub tokens: u64,
}

/// A session's events so far, as the live view shows them.
#[derive(Debug, Default)]
pub struct Tally {
    /// Claude's latest words, held back until something follows them: the last ones are the
    /// session's result, which the run prints itself.
    held: Option<String>,
    /// The main thread's tool calls since its last words, in order of first use.
    tools: Vec<ToolCount>,
    agents: Vec<Agent>,
    /// What the main thread does now.
    doing: Option<String>,
    /// The main thread has said its words or started an agent, so it only waits.
    idle: bool,
    written: usize,
    thought: u64,
    /// The tools of the current group whose result was an error.
    failed: usize,
    /// The permission mode the session runs in, as `init` names it: "auto", "acceptEdits"...
    mode: Option<String>,
    /// The background tasks Claude lists, agents and shell commands together.
    background: usize,
    /// The calls of background tasks that are not agents, such as shell commands.
    commands: Vec<String>,
}

#[derive(Debug)]
struct ToolCount {
    verb: &'static str,
    one: &'static str,
    many: &'static str,
    calls: usize,
}

#[derive(Debug)]
struct Agent {
    /// The id of the main thread's call that started it, which its own events name as their parent.
    call: String,
    kind: String,
    description: String,
    activity: String,
    started: Instant,
    /// A background agent's call returns at once; it ends with its task notification.
    background: bool,
    written: usize,
    /// The agent's count in its task events, the one Claude Code shows: everything it read
    /// and wrote.
    task_tokens: Option<u64>,
}

impl Tally {
    /// Takes one event and returns what it settles, in the order it goes above the live view.
    pub fn take(&mut self, event: &Event, root: &Path, now: Instant) -> Vec<Said> {
        let mut said = Vec::new();
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "assistant" | "user" => {
                said.extend(self.release());
                let is_assistant = kind == "assistant";
                self.take_message(event, is_assistant, root, now, &mut said);
            }
            "system" => self.take_system(event, now, &mut said),
            _ => {}
        }
        said
    }

    /// The session ended: its last tools line comes out. Its last words stay held, since the
    /// result says them.
    pub fn finish(&mut self) -> Vec<Said> {
        self.flush_tools().into_iter().collect()
    }

    /// Claude's last words, held back so far: the run shows them when the result does not, as
    /// after a failure, whose result is the error.
    pub fn last_words(&mut self) -> Option<Said> {
        self.release()
    }

    /// The output tokens written so far, estimated.
    pub fn tokens(&self) -> u64 {
        let written = self.written / CHARACTERS_PER_TOKEN;
        self.thought + written as u64
    }

    /// What the session does now, such as "Editing src/theme.ts" or "Waiting for 2 agents to finish".
    pub fn activity(&self) -> Option<String> {
        let running = self.agents.len();
        let only_waits = self.idle && running > 0;
        if only_waits {
            let all_background = self.agents.iter().all(|agent| agent.background);
            return Some(waiting_text(running, all_background));
        }
        self.doing.clone()
    }

    /// The permission mode the session runs in, as Claude names it.
    pub fn mode(&self) -> Option<&str> {
        self.mode.as_deref()
    }

    pub fn background_tasks(&self) -> usize {
        self.background
    }

    /// A background agent still runs: Claude takes another turn when it ends. A background
    /// shell command does not count: it can run as long as a dev server does.
    pub fn waits_for_background(&self) -> bool {
        self.agents.iter().any(|agent| agent.background)
    }

    /// The agents at work, in the order they started.
    pub fn agents(&self, now: Instant) -> Vec<Running> {
        self.agents.iter().map(|agent| agent.running(now)).collect()
    }

    fn take_message(&mut self, event: &Event, is_assistant: bool, root: &Path, now: Instant, said: &mut Vec<Said>) {
        let content = event.get("message").and_then(|message| message.get("content"));
        let Some(blocks) = content.and_then(Value::as_array) else {
            return;
        };
        let parent = event.get("parent_tool_use_id").and_then(Value::as_str);
        if let Some(parent) = parent {
            self.take_agent_event(parent, event, blocks, is_assistant, root);
            return;
        }
        for block in blocks {
            if is_assistant {
                self.take_main_block(block, root, now, said);
            } else {
                self.take_main_result(block, now, said);
            }
        }
    }

    fn take_main_block(&mut self, block: &Value, root: &Path, now: Instant, said: &mut Vec<Said>) {
        self.written += written_characters(block);
        let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "text" {
            let text = block.get("text").and_then(Value::as_str).unwrap_or("");
            if text.trim().is_empty() {
                return;
            }
            said.extend(self.flush_tools());
            self.held = Some(text.trim().to_string());
            self.idle = true;
            return;
        }
        let Some(doing) = block_activity(block, root) else {
            return;
        };
        self.doing = Some(doing);
        self.idle = false;
        if kind != "tool_use" {
            return;
        }
        let name = block.get("name").and_then(Value::as_str).unwrap_or("");
        let starts_an_agent = AGENT_TOOLS.contains(&name);
        if starts_an_agent {
            self.start_agent(block, now);
            self.idle = true;
            return;
        }
        if name == QUESTION_TOOL {
            return;
        }
        self.count_tool(name);
    }

    /// A tool's result is back on the main thread. A foreground agent's result is its end.
    fn take_main_result(&mut self, block: &Value, now: Instant, said: &mut Vec<Said>) {
        if !is_tool_result(block) {
            return;
        }
        self.doing = Some(THINKING.to_string());
        self.idle = false;
        let call = block.get("tool_use_id").and_then(Value::as_str).unwrap_or("");
        let failed = block.get("is_error").and_then(Value::as_bool).unwrap_or(false);
        let ends_an_agent = self.agents.iter().any(|agent| agent.call == call && !agent.background);
        if ends_an_agent {
            let mut reason = None;
            if failed {
                reason = first_line_of_result(block);
            }
            self.end_agent(call, !failed, reason, now, said);
            return;
        }
        if failed {
            self.failed += 1;
        }
    }

    fn take_agent_event(&mut self, parent: &str, event: &Event, blocks: &[Value], is_assistant: bool, root: &Path) {
        let mut written = 0;
        if is_assistant {
            written = blocks.iter().map(written_characters).sum();
        }
        self.written += written;
        let Some(agent) = self.agents.iter_mut().find(|agent| agent.call == parent) else {
            return;
        };
        agent.written += written;
        if let Some(doing) = activity(event, root) {
            agent.activity = doing;
        }
    }

    fn take_system(&mut self, event: &Event, now: Instant, said: &mut Vec<Said>) {
        let subtype = event.get("subtype").and_then(Value::as_str).unwrap_or("");
        let call = event.get("tool_use_id").and_then(Value::as_str).unwrap_or("");
        match subtype {
            "init" => {
                let mode = event.get("permissionMode").and_then(Value::as_str);
                self.mode = mode.map(str::to_string);
            }
            "thinking_tokens" => {
                let delta = event.get("estimated_tokens_delta").and_then(Value::as_u64);
                self.thought += delta.unwrap_or(0);
            }
            "task_summary" => {
                let detail = event.get("detail").and_then(Value::as_str).unwrap_or("").trim();
                if !detail.is_empty() {
                    self.doing = Some(detail.to_string());
                }
            }
            "background_tasks_changed" => {
                let tasks = event.get("tasks").and_then(Value::as_array);
                self.background = tasks.map_or(0, Vec::len);
            }
            "task_started" => self.take_task_start(event, call, now),
            "task_progress" => self.take_task_progress(event, call),
            "task_notification" => self.take_task_end(event, call, now, said),
            _ => {}
        }
    }

    fn take_task_progress(&mut self, event: &Event, call: &str) {
        let Some(agent) = self.agents.iter_mut().find(|agent| agent.call == call) else {
            return;
        };
        let described = event.get("description").and_then(Value::as_str).unwrap_or("").trim();
        if !described.is_empty() {
            agent.activity = described.to_string();
        }
        if let Some(tokens) = task_tokens(event) {
            agent.task_tokens = Some(tokens);
        }
    }

    fn take_task_end(&mut self, event: &Event, call: &str, now: Instant, said: &mut Vec<Said>) {
        said.extend(self.release());
        let status = event.get("status").and_then(Value::as_str);
        let ok = status == Some("completed");
        let summary = event.get("summary").and_then(Value::as_str).unwrap_or("").trim();
        let command = self.commands.iter().position(|command| command == call);
        if let Some(index) = command {
            self.commands.remove(index);
            said.extend(self.flush_tools());
            said.push(Said::TaskDone { text: summary.to_string(), ok });
            return;
        }
        let agent = self.agents.iter_mut().find(|agent| agent.call == call);
        let tokens = task_tokens(event);
        if let (Some(agent), Some(tokens)) = (agent, tokens) {
            agent.task_tokens = Some(tokens);
        }
        let mut reason = None;
        let failed = status == Some("failed");
        if failed && !summary.is_empty() {
            reason = Some(summary.to_string());
        }
        self.end_agent(call, ok, reason, now, said);
    }

    /// Claude says whether the agent runs in the background, whatever its call asked for. An agent
    /// whose call was not on the main thread starts here.
    fn take_task_start(&mut self, event: &Event, call: &str, now: Instant) {
        let task_type = event.get("task_type").and_then(Value::as_str).unwrap_or("local_agent");
        let is_agent = task_type == "local_agent";
        if !is_agent {
            self.commands.push(call.to_string());
            return;
        }
        let is_known = self.agents.iter().any(|agent| agent.call == call);
        if !is_known {
            self.agents.push(Agent::from_fields(call, event, now));
        }
        let background = event.get("is_backgrounded").and_then(Value::as_bool);
        let agent = self.agents.iter_mut().find(|agent| agent.call == call);
        if let (Some(agent), Some(background)) = (agent, background) {
            agent.background = background;
        }
    }

    fn start_agent(&mut self, block: &Value, now: Instant) {
        let call = block.get("id").and_then(Value::as_str).unwrap_or("");
        let input = block.get("input").and_then(Value::as_object);
        let empty = Map::new();
        let fields = input.unwrap_or(&empty);
        let mut agent = Agent::from_fields(call, fields, now);
        let asks_background = fields.get("run_in_background").and_then(Value::as_bool);
        agent.background = asks_background.unwrap_or(false);
        self.agents.push(agent);
    }

    fn end_agent(&mut self, call: &str, ok: bool, reason: Option<String>, now: Instant, said: &mut Vec<Said>) {
        let Some(index) = self.agents.iter().position(|agent| agent.call == call) else {
            return;
        };
        let agent = self.agents.remove(index);
        said.extend(self.flush_tools());
        said.push(agent.done(ok, reason, now));
    }

    fn count_tool(&mut self, name: &str) {
        let counted = TOOL_COUNTS.iter().find(|(tool, _, _, _)| *tool == name);
        let (verb, one, many) = match counted {
            Some((_, verb, one, many)) => (*verb, *one, *many),
            None => OTHER_TOOLS,
        };
        let same = self.tools.iter_mut().find(|count| count.verb == verb && count.one == one);
        match same {
            Some(count) => count.calls += 1,
            None => self.tools.push(ToolCount { verb, one, many, calls: 1 }),
        }
    }

    fn release(&mut self) -> Option<Said> {
        self.held.take().map(Said::Message)
    }

    fn flush_tools(&mut self) -> Option<Said> {
        let failed = std::mem::take(&mut self.failed);
        if self.tools.is_empty() {
            return None;
        }
        let parts: Vec<String> = self.tools.iter().map(ToolCount::text).collect();
        self.tools.clear();
        let mut line = capitalized(&parts.join(", "));
        if failed > 0 {
            line.push_str(&format!(" · {failed} failed"));
        }
        Some(Said::Tools(line))
    }
}

impl ToolCount {
    fn text(&self) -> String {
        let mut thing = self.many;
        if self.calls == 1 {
            thing = self.one;
        }
        format!("{} {} {thing}", self.verb, self.calls)
    }
}

impl Agent {
    /// The fields an Agent call's input and a `task_started` event share.
    fn from_fields(call: &str, fields: &Map<String, Value>, now: Instant) -> Self {
        let text_of = |key: &str| fields.get(key).and_then(Value::as_str).unwrap_or("").trim().to_string();
        let mut kind = text_of("subagent_type");
        if kind.is_empty() {
            kind = "agent".to_string();
        }
        let description = text_of("description");
        let mut activity = description.clone();
        if activity.is_empty() {
            activity = "Starting".to_string();
        }
        let started = now;
        Agent { call: call.to_string(), kind, description, activity, started, background: false, written: 0, task_tokens: None }
    }

    fn tokens(&self) -> u64 {
        if let Some(tokens) = self.task_tokens {
            return tokens;
        }
        let tokens = self.written / CHARACTERS_PER_TOKEN;
        tokens as u64
    }

    fn running(&self, now: Instant) -> Running {
        let elapsed = now.saturating_duration_since(self.started);
        Running { kind: self.kind.clone(), activity: self.activity.clone(), elapsed, tokens: self.tokens() }
    }

    fn done(self, ok: bool, reason: Option<String>, now: Instant) -> Said {
        let elapsed = now.saturating_duration_since(self.started);
        let tokens = self.tokens();
        Said::AgentDone { description: self.description, ok, elapsed, tokens, reason }
    }
}

/// Claude Code's words: "Waiting for 2 background agents to finish".
fn waiting_text(running: usize, all_background: bool) -> String {
    let mut agents = "agents";
    if running == 1 {
        agents = "agent";
    }
    let mut kind = "";
    if all_background {
        kind = "background ";
    }
    format!("Waiting for {running} {kind}{agents} to finish")
}

fn task_tokens(event: &Event) -> Option<u64> {
    let usage = event.get("usage")?;
    usage.get("total_tokens").and_then(Value::as_u64)
}

/// A failed tool's result as one line: its text, or the text of its first block.
fn first_line_of_result(block: &Value) -> Option<String> {
    let content = block.get("content")?;
    let mut text = content.as_str();
    if let Some(blocks) = content.as_array() {
        let first_text = blocks.iter().find_map(|inner| inner.get("text"));
        text = first_text.and_then(Value::as_str);
    }
    let line = text?.lines().map(str::trim).find(|line| !line.is_empty())?;
    Some(line.to_string())
}

/// The characters Claude wrote in one block: its text, or a tool call's input. A thinking block
/// carries no text; its tokens come in `thinking_tokens` events.
fn written_characters(block: &Value) -> usize {
    let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "text" => block.get("text").and_then(Value::as_str).map_or(0, |text| text.chars().count()),
        "tool_use" => block.get("input").map_or(0, |input| input.to_string().chars().count()),
        _ => 0,
    }
}

fn capitalized(text: &str) -> String {
    let mut characters = text.chars();
    let Some(first) = characters.next() else {
        return String::new();
    };
    let rest: String = characters.collect();
    format!("{}{rest}", first.to_uppercase())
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
    fn every_event_is_handed_on_in_order_the_result_too() {
        let text = format!("{}\n{RESULT}\n{}\n", r#"{"type":"system","n":1}"#, r#"{"type":"system","n":2}"#);
        let mut seen = Vec::new();
        read(text.as_bytes(), |event| seen.push(event.get("type").cloned())).unwrap();
        let kinds = ["system", "result", "system"].map(|kind| Some(Value::from(kind)));
        assert_eq!(seen, kinds);
    }

    #[test]
    fn only_a_background_agent_keeps_the_session_waiting() {
        let start = Instant::now();
        let mut tally = Tally::default();
        let shell = r#"{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"k","task_type":"local_bash"}]}"#;
        said_by(&mut tally, shell, start);
        assert!(!tally.waits_for_background());
        let input = r#"{"description":"check the docs","subagent_type":"general-purpose","prompt":"Read.","run_in_background":true}"#;
        said_by(&mut tally, &calls("null", "a2", "Agent", input), start);
        said_by(&mut tally, &task_started("a2", "check the docs"), start);
        said_by(&mut tally, &returns("null", "a2"), start);
        assert!(tally.waits_for_background());
        let notice = r#"{"type":"system","subtype":"task_notification","task_id":"k-a2","tool_use_id":"a2","status":"completed","summary":"ok"}"#;
        said_by(&mut tally, notice, start);
        assert!(!tally.waits_for_background());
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
    fn an_empty_last_result_keeps_the_answer_before_it() {
        let answer = r#"{"type":"result","result":"Two files.","total_cost_usd":0.02,"session_id":"s1"}"#;
        let empty = r#"{"type":"result","result":"","total_cost_usd":0.03,"session_id":"s1"}"#;
        let stream = read_text(&format!("{answer}\n{empty}\n"));
        let result = stream.result.unwrap();
        assert_eq!(result.get("result").and_then(Value::as_str), Some("Two files."));
        assert_eq!(result.get("total_cost_usd").and_then(Value::as_f64), Some(0.03));
        let only_empty = read_text(&format!("{empty}\n")).result.unwrap();
        assert_eq!(only_empty.get("result").and_then(Value::as_str), Some(""));
    }

    #[test]
    fn the_last_block_of_a_message_wins() {
        let text = r#"{"type":"assistant","message":{"content":[{"type":"thinking"},{"type":"tool_use","name":"Read","input":{"file_path":"/work/shop/a.rs"}},{"type":"text","text":"x"}]}}"#;
        assert_eq!(activity_in_project(&event(text)).as_deref(), Some("Reading a.rs"));
    }

    fn said_by(tally: &mut Tally, line: &str, at: Instant) -> Vec<Said> {
        tally.take(&event(line), Path::new("/work/shop"), at)
    }

    /// Claude's words; `parent` is `null` on the main thread, else the agent's call id in quotes.
    fn says_in(parent: &str, id: &str, text: &str) -> String {
        format!(
            r#"{{"type":"assistant","parent_tool_use_id":{parent},"message":{{"id":"{id}","content":[{{"type":"text","text":"{text}"}}],"usage":{{"output_tokens":6}}}}}}"#
        )
    }

    fn says(id: &str, text: &str) -> String {
        says_in("null", id, text)
    }

    /// A tool call; `parent` as in `says_in`.
    fn calls(parent: &str, id: &str, tool: &str, input: &str) -> String {
        format!(
            r#"{{"type":"assistant","parent_tool_use_id":{parent},"message":{{"id":"m-{id}","content":[{{"type":"tool_use","id":"{id}","name":"{tool}","input":{input}}}],"usage":{{"output_tokens":6}}}}}}"#
        )
    }

    fn returns(parent: &str, id: &str) -> String {
        format!(
            r#"{{"type":"user","parent_tool_use_id":{parent},"message":{{"content":[{{"type":"tool_result","tool_use_id":"{id}","content":"ok"}}]}}}}"#
        )
    }

    /// The `task_started` event of a real session, trimmed.
    fn task_started(call: &str, description: &str) -> String {
        format!(
            r#"{{"type":"system","subtype":"task_started","task_id":"k-{call}","tool_use_id":"{call}","description":"{description}","subagent_type":"general-purpose","is_backgrounded":true,"spawn_depth":1,"task_type":"local_agent"}}"#
        )
    }

    fn message(text: &str) -> Said {
        Said::Message(text.to_string())
    }

    fn tools(text: &str) -> Said {
        Said::Tools(text.to_string())
    }

    fn seconds(count: u64) -> Duration {
        Duration::from_secs(count)
    }

    #[test]
    fn claudes_words_on_the_main_thread_become_a_message() {
        let start = Instant::now();
        let mut tally = Tally::default();
        let held = said_by(&mut tally, &says("m1", "I start with the header."), start);
        assert_eq!(held, Vec::new());
        let next = calls("null", "t1", "Read", r#"{"file_path":"/work/shop/src/a.rs"}"#);
        assert_eq!(said_by(&mut tally, &next, start), vec![message("I start with the header.")]);
    }

    #[test]
    fn a_question_to_the_owner_is_not_counted_as_a_tool() {
        let start = Instant::now();
        let mut tally = Tally::default();
        said_by(&mut tally, &says("m1", "I ask first."), start);
        said_by(&mut tally, &calls("null", "q1", "AskUserQuestion", r#"{"questions":[]}"#), start);
        said_by(&mut tally, &calls("null", "t1", "Edit", r#"{"file_path":"/work/shop/a.rs"}"#), start);
        let summed = said_by(&mut tally, &says("m3", "Done."), start);
        assert_eq!(summed, vec![tools("Edited 1 file")]);
    }

    #[test]
    fn tools_between_two_messages_add_up_to_one_line() {
        let start = Instant::now();
        let mut tally = Tally::default();
        said_by(&mut tally, &says("m1", "I look first."), start);
        said_by(&mut tally, &calls("null", "t1", "Read", r#"{"file_path":"/work/shop/a.rs"}"#), start);
        said_by(&mut tally, &calls("null", "t2", "Bash", r#"{"command":"cargo test"}"#), start);
        said_by(&mut tally, &calls("null", "t3", "Read", r#"{"file_path":"/work/shop/b.rs"}"#), start);
        said_by(&mut tally, &returns("null", "t3"), start);
        let summed = said_by(&mut tally, &says("m5", "Both files agree."), start);
        assert_eq!(summed, vec![tools("Read 2 files, ran 1 shell command")]);
        let next = calls("null", "t4", "Grep", r#"{"pattern":"theme"}"#);
        assert_eq!(said_by(&mut tally, &next, start), vec![message("Both files agree.")]);
    }

    #[test]
    fn live_tokens_are_estimated_from_what_claude_writes() {
        let start = Instant::now();
        let mut tally = Tally::default();
        let thinking =
            r#"{"type":"system","subtype":"thinking_tokens","estimated_tokens":250,"estimated_tokens_delta":200}"#;
        said_by(&mut tally, thinking, start);
        let signed = r#"{"type":"assistant","parent_tool_use_id":null,"message":{"id":"m1","content":[{"type":"thinking","thinking":"","signature":"abc"}],"usage":{"output_tokens":6}}}"#;
        said_by(&mut tally, signed, start);
        said_by(&mut tally, &says("m1", &"abcd".repeat(10)), start);
        said_by(&mut tally, &calls("null", "t1", "Bash", r#"{"command":"cargo test"}"#), start);
        assert_eq!(tally.tokens(), 200 + (40 + 24) / 4);
    }

    #[test]
    fn the_last_tool_group_comes_out_at_the_end() {
        let start = Instant::now();
        let mut tally = Tally::default();
        said_by(&mut tally, &calls("null", "t1", "Edit", r#"{"file_path":"/work/shop/a.rs"}"#), start);
        said_by(&mut tally, &returns("null", "t1"), start);
        assert_eq!(tally.finish(), vec![tools("Edited 1 file")]);
        assert_eq!(tally.finish(), Vec::new());
    }

    #[test]
    fn the_last_words_come_out_when_asked() {
        let start = Instant::now();
        let mut tally = Tally::default();
        said_by(&mut tally, &says("m1", "Three tests fail on the header."), start);
        assert_eq!(tally.finish(), Vec::new());
        assert_eq!(tally.last_words(), Some(Said::Message("Three tests fail on the header.".to_string())));
        assert_eq!(tally.last_words(), None);
    }

    #[test]
    fn the_last_message_is_held_back_as_the_result() {
        let start = Instant::now();
        let mut tally = Tally::default();
        said_by(&mut tally, &calls("null", "t1", "Bash", r#"{"command":"cargo test"}"#), start);
        said_by(&mut tally, &returns("null", "t1"), start);
        let said = said_by(&mut tally, &says("m2", "Step 1 is done."), start);
        assert_eq!(said, vec![tools("Ran 1 shell command")]);
        assert_eq!(tally.finish(), Vec::new());
    }

    #[test]
    fn an_agent_shows_its_own_activity_and_leaves_with_its_result() {
        let start = Instant::now();
        let mut tally = Tally::default();
        let input = r#"{"description":"map the theme code","subagent_type":"shield-scout","prompt":"Find the theme."}"#;
        said_by(&mut tally, &calls("null", "a1", "Agent", input), start);
        let inside = calls("\"a1\"", "t1", "Read", r#"{"file_path":"/work/shop/src/stream.rs"}"#);
        said_by(&mut tally, &inside, start + seconds(5));
        assert_eq!(said_by(&mut tally, &says_in("\"a1\"", "m3", "Found it"), start + seconds(9)), Vec::new());
        let running = Running {
            kind: "shield-scout".to_string(),
            activity: "Reading src/stream.rs".to_string(),
            elapsed: seconds(32),
            tokens: (40 + 8) / 4,
        };
        assert_eq!(tally.agents(start + seconds(32)), vec![running]);
        assert_eq!(tally.activity().as_deref(), Some("Waiting for 1 agent to finish"));
        let said = said_by(&mut tally, &returns("null", "a1"), start + seconds(40));
        let description = "map the theme code".to_string();
        let done = Said::AgentDone { description, ok: true, elapsed: seconds(40), tokens: 12, reason: None };
        assert_eq!(said, vec![done]);
        assert!(tally.agents(start + seconds(41)).is_empty());
        assert_eq!(tally.finish(), Vec::new());
        assert_eq!(tally.tokens(), (input.len() + 40 + 8) as u64 / 4);
    }

    #[test]
    fn a_background_agent_stays_until_its_notification() {
        let start = Instant::now();
        let mut tally = Tally::default();
        let input = r#"{"description":"check the docs","subagent_type":"general-purpose","prompt":"Read.","run_in_background":true}"#;
        said_by(&mut tally, &calls("null", "a2", "Agent", input), start);
        said_by(&mut tally, &task_started("a2", "check the docs"), start);
        assert_eq!(said_by(&mut tally, &returns("null", "a2"), start), Vec::new());
        assert_eq!(tally.agents(start + seconds(3))[0].activity, "check the docs");
        let progress = r#"{"type":"system","subtype":"task_progress","task_id":"k-a2","tool_use_id":"a2","description":"Reading README.md","subagent_type":"general-purpose","usage":{"total_tokens":46483,"tool_uses":1,"duration_ms":2846},"last_tool_name":"Read"}"#;
        said_by(&mut tally, progress, start + seconds(4));
        assert_eq!(tally.agents(start + seconds(5))[0].activity, "Reading README.md");
        assert_eq!(tally.agents(start + seconds(5))[0].tokens, 46_483);
        said_by(&mut tally, &says("m4", "I wait."), start + seconds(6));
        let notice = r#"{"type":"system","subtype":"task_notification","task_id":"k-a2","tool_use_id":"a2","status":"failed","description":"check the docs","summary":"x"}"#;
        let said = said_by(&mut tally, notice, start + seconds(70));
        let description = "check the docs".to_string();
        let done = Said::AgentDone { description, ok: false, elapsed: seconds(70), tokens: 46_483, reason: Some("x".to_string()) };
        assert_eq!(said, vec![message("I wait."), done]);
        assert!(tally.agents(start + seconds(71)).is_empty());
    }

    #[test]
    fn the_session_waits_for_its_agents_when_its_turn_is_over() {
        let start = Instant::now();
        let mut tally = Tally::default();
        let asked = r#"{"description":"read readme","subagent_type":"general-purpose","prompt":"Read.","run_in_background":true}"#;
        let not_asked = r#"{"description":"count files","subagent_type":"general-purpose","prompt":"Count."}"#;
        for (id, input) in [("a1", asked), ("a2", not_asked)] {
            said_by(&mut tally, &calls("null", id, "Agent", input), start);
            said_by(&mut tally, &task_started(id, "look"), start);
            said_by(&mut tally, &returns("null", id), start);
        }
        assert_eq!(tally.agents(start).len(), 2);
        said_by(&mut tally, &says("m9", "I wait for both agents."), start);
        assert_eq!(tally.activity().as_deref(), Some("Waiting for 2 background agents to finish"));
        let inside = calls("\"a1\"", "t1", "Read", r#"{"file_path":"/work/shop/README.md"}"#);
        assert_eq!(said_by(&mut tally, &inside, start), vec![message("I wait for both agents.")]);
    }

    #[test]
    fn the_mode_and_the_background_tasks_come_from_their_events() {
        let start = Instant::now();
        let mut tally = Tally::default();
        said_by(&mut tally, r#"{"type":"system","subtype":"init","permissionMode":"auto","tools":["Bash"]}"#, start);
        assert_eq!(tally.mode(), Some("auto"));
        let two = r#"{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"k1","task_type":"local_agent","description":"read readme"},{"task_id":"k2","task_type":"local_bash","description":"wait two seconds"}]}"#;
        said_by(&mut tally, two, start);
        assert_eq!(tally.background_tasks(), 2);
        said_by(&mut tally, r#"{"type":"system","subtype":"background_tasks_changed","tasks":[]}"#, start);
        assert_eq!(tally.background_tasks(), 0);
        let summary = r#"{"type":"system","subtype":"task_summary","detail":"Appending decision entry to DECISIONS.md"}"#;
        said_by(&mut tally, summary, start);
        assert_eq!(tally.activity().as_deref(), Some("Appending decision entry to DECISIONS.md"));
    }

    #[test]
    fn a_background_command_ends_with_claudes_own_line() {
        let start = Instant::now();
        let mut tally = Tally::default();
        let input = r#"{"command":"sleep 2; echo waited","description":"wait two seconds","run_in_background":true}"#;
        said_by(&mut tally, &calls("null", "b1", "Bash", input), start);
        let started = r#"{"type":"system","subtype":"task_started","task_id":"bg1","tool_use_id":"b1","description":"wait two seconds","is_backgrounded":true,"task_type":"local_bash"}"#;
        said_by(&mut tally, started, start);
        said_by(&mut tally, &returns("null", "b1"), start);
        assert!(tally.agents(start).is_empty());
        let notice = r#"{"type":"system","subtype":"task_notification","task_id":"bg1","tool_use_id":"b1","status":"completed","summary":"Background command \"wait two seconds\" completed (exit code 0)"}"#;
        let text = "Background command \"wait two seconds\" completed (exit code 0)".to_string();
        let said = said_by(&mut tally, notice, start);
        assert_eq!(said, vec![tools("Ran 1 shell command"), Said::TaskDone { text, ok: true }]);
    }

    #[test]
    fn a_failed_command_counts_in_its_tools_line() {
        let start = Instant::now();
        let mut tally = Tally::default();
        said_by(&mut tally, &calls("null", "t1", "Bash", r#"{"command":"ls /no/such/folder"}"#), start);
        let failed = r#"{"type":"user","parent_tool_use_id":null,"message":{"content":[{"type":"tool_result","tool_use_id":"t1","is_error":true,"content":"Exit code 1\nls: /no/such/folder: No such file or directory"}]}}"#;
        said_by(&mut tally, failed, start);
        said_by(&mut tally, &calls("null", "t2", "Bash", r#"{"command":"ls"}"#), start);
        said_by(&mut tally, &returns("null", "t2"), start);
        let said = said_by(&mut tally, &says("m3", "The folder is missing."), start);
        assert_eq!(said, vec![tools("Ran 2 shell commands · 1 failed")]);
    }

    #[test]
    fn an_agent_that_failed_says_why() {
        let start = Instant::now();
        let mut tally = Tally::default();
        let input = r#"{"description":"plan the day","subagent_type":"general-purpose","prompt":"Plan."}"#;
        said_by(&mut tally, &calls("null", "a3", "Agent", input), start);
        said_by(&mut tally, &task_started("a3", "plan the day"), start);
        said_by(&mut tally, &returns("null", "a3"), start);
        let reason = "Agent terminated early due to an API error: API Error: 502 Upstream service error.";
        let notice = format!(
            r#"{{"type":"system","subtype":"task_notification","task_id":"k-a3","tool_use_id":"a3","status":"failed","summary":"{reason}","usage":{{"total_tokens":51614,"tool_uses":1,"duration_ms":7425}}}}"#
        );
        let said = said_by(&mut tally, &notice, start + seconds(9));
        let description = "plan the day".to_string();
        let done = Said::AgentDone { description, ok: false, elapsed: seconds(9), tokens: 51_614, reason: Some(reason.to_string()) };
        assert_eq!(said, vec![done]);
    }
}
