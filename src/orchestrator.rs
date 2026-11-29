//! `claude-shield run`: a strong model plans, a cheaper one builds, in short fresh sessions.
//!
//! Each build session starts clean (the headless equivalent of /clear). A session ends when its
//! budget is used up (tokens or tool calls, enforced by hooks), after writing
//! .claude-shield/HANDOFF.md; the next session starts from that handoff with facts from disk
//! appended by claude-shield, so it does not have to trust the previous model's memory.

use std::collections::HashMap;
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::checks::{self, BuildChecks, CheckResult, TEST_TIMEOUT};
use crate::cli::{spawn_tracked, CHILD_PID};
use crate::config::active_profile;
use crate::dialogue::{self, Question, Request as Asked};
use crate::error::{Error, Result};
use crate::hook::LIVE_QUESTIONS_ENV;
use crate::jsonio::{inline_json, read_json_or, write_json_atomic};
use crate::memory::{PlanStep, StepLevel};
use crate::progress::{self, RunQuestion};
use crate::savings::{self, Estimate, ModelUsage, RunCall};
use crate::stream::{self, Said, Stream, Tally};
use crate::window;
use crate::{
    assets, cli, fail, hints, json_value, memory, numeric, paths, project, settings_file, strings, system, tokeneconomizer, tools, transcript,
    typing,
};

pub const EXIT_OK: i32 = 0;
pub const EXIT_ERROR: i32 = 1;
pub const EXIT_NEEDS_USER: i32 = 2;
pub const EXIT_STOPPED: i32 = 3;

const DONE_MARKER: &str = "SHIELD_DONE";
/// Claude Code runs another model in plan mode when the session model is this bare alias (its own
/// text, 2.1.332: "A session whose model setting is 'opusplan', 'opusplan[1m]' or 'haiku' runs a
/// different model in plan mode"). A plan-mode Haiku review ran on Sonnet at 20 times the cost.
const PLAN_SWITCHED_ALIAS: &str = "haiku";
/// The user's own model behind the haiku alias, which Claude Code uses in place of its default.
const OWN_HAIKU_ENV: &str = "ANTHROPIC_DEFAULT_HAIKU_MODEL";
/// Model ids under these providers are not the price table's.
const PROVIDER_ENVS: [&str; 3] = ["CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX", "CLAUDE_CODE_USE_FOUNDRY"];
/// The values Claude Code reads as "on" in a switch variable.
const ENV_TRUE: [&str; 4] = ["1", "true", "yes", "on"];
/// A model belongs to a family when its id holds the name.
const MODEL_FAMILIES: [&str; 4] = ["fable", "opus", "sonnet", "haiku"];
/// The setting that runs Opus in plan mode and Sonnet elsewhere on purpose.
const OPUSPLAN: &str = "opusplan";
const STEP_MODEL: &str = "the model of this step in config.json";
const GO_WORDS: [&str; 5] = ["go", "g", "yes", "y", "ok"];
const QUIT_WORDS: [&str; 5] = ["q", "quit", "stop", "no", "n"];
const TRIVIAL_VERBS: [&str; 9] = ["rename", "typo", "format", "reformat", "bump", "comment", "reword", "translate", "sort"];
const TRIVIAL_MAX_WORDS: usize = 12;
pub const DIFF_LIMIT_CHARS: usize = 80_000;
const UNTRACKED_FILE_LIMIT_CHARS: usize = 20_000;
const CUT_FILES_NAMED: usize = 30;
pub const UNTRACKED_TOTAL_LIMIT_CHARS: usize = 120_000;

const ERROR_TAIL_CHARS: usize = 600;
const FAILURE_TEXT_CHARS: usize = 1500;
const PLAN_REVIEW_WARNING_CHARS: usize = 200;
const PLAN_UPDATE_FAILURE_CHARS: usize = 300;
const FINAL_REVIEW_FAILURE_CHARS: usize = 300;
const DEFAULT_MAX_ROTATIONS: i64 = 6;
const BUDGET_HOOK_TIMEOUT: i64 = 10;
const CLAUDE_BIN_ENV: &str = "CLAUDE_SHIELD_CLAUDE_BIN";
const ORCHESTRATED_ENV: &str = "CLAUDE_SHIELD_ORCHESTRATED";
const NO_RESULT_TEXT: &str = "claude returned no result.";
const REVIEW_EFFORT: &str = "high";
const GRAPH_WAIT: Duration = Duration::from_secs(30);
const SHIP_TASK: &str = "the current uncommitted changes";
const SMALL_PLAN_STEPS: usize = 2;

/// A macro so the prompts can be built with concat!.
macro_rules! done_rule {
    () => {
        "Tick each step in PLAN.md (`- [x]`) as soon as it is done and checked. When every step is done and checked, delete .claude-shield/HANDOFF.md if it exists and end your reply with the line SHIELD_DONE."
    };
}

const PLAN_HEADLESS: &str = concat!(
    "Headless claude-shield run: write the plan to .claude-shield/PLAN.md. ",
    "Split the work into numbered checkbox steps (`- [ ] 1. ...`), each small enough for one ",
    "short session of about 15 tool calls. Do not wait for my go inside this session: the run ",
    "asks me once you finish. End your reply with the recommendation in the claude-shield answer style."
);
const PLAN_FEEDBACK: &str = concat!(
    "My changes to the plan: {feedback}\n",
    "Update .claude-shield/PLAN.md accordingly, keep the checkbox steps, ",
    "and end with the new recommendation in the claude-shield answer style."
);
const PLAN_REVIEW: &str = concat!(
    "Review .claude-shield/PLAN.md for this task: {task}\n",
    "Read only the files the plan names. Look for wrong assumptions, missing cases, a simpler option, ",
    "and regression risks. Append your findings under '## Review' at the end of PLAN.md: 10 lines at most, ",
    "most important first. If a finding changes the recommendation, say so on the first line. ",
    "Do not change any other file."
);
const EXEC_PROMPT: &str = concat!(
    "Read .claude-shield/PLAN.md, and .claude-shield/DECISIONS.md if it exists. ",
    "Work through the unticked steps in order. Give mechanical steps to the shield-builder agent ",
    "when that is cheaper. Make reversible choices yourself and log each one in .claude-shield/DECISIONS.md. ",
    done_rule!()
);
const ROTATE_PROMPT: &str = concat!("Read .claude-shield/HANDOFF.md and go on. ", done_rule!());
const CONTINUE_PROMPT: &str = concat!(
    "Read .claude-shield/PLAN.md and .claude-shield/DECISIONS.md, then go on with the next unticked step. ",
    done_rule!()
);
const REPAIR_PROMPT: &str = concat!(
    "claude-shield ran the tests after the last session, and they fail:\n{lines}\n",
    "Read the log named on each line, find the cause and fix it, then run the same command again to check. ",
    "Never weaken, skip or delete a test to make it pass. ",
    done_rule!()
);
const MAX_REPAIRS: usize = 2;
const BOUND_LINE: &str = concat!(
    "This session runs on {model}: do only {steps}, marked {level}, then end your turn. ",
    "A fresh session on another model does the steps after them, so do not end with SHIELD_DONE."
);
const ANSWER_PROMPT: &str = concat!(
    "Read .claude-shield/HANDOFF.md. The user's answer to its '## Blocked' or '## Needs you' section: {answer}\n",
    "Remove that section from the handoff, then go on. ",
    done_rule!()
);
const FINAL_REVIEW: &str = concat!(
    "Review the changes below for this task: {task}\n",
    "The plan is in .claude-shield/PLAN.md if it exists. Report only real bugs, regressions and missing tests: ",
    "one line each with file:line, most severe first. If you find none, say so in one line. Do not edit files."
);
/// After the final review's prompt when the owner changed the plan before the build.
const OWNER_CHANGES: &str = "\nThe owner asked for these changes to the plan, so they are part of the task:\n";
const QUICK_SUFFIX: &str = concat!(
    "\n\nSmall task: do it directly, without a plan. Log reversible choices in .claude-shield/DECISIONS.md. ",
    "Answer in the claude-shield style."
);

const ARCHIVE_QUESTION_END: &str = "Type \"archive\" to archive it and start this task, or \"q\" to stop: ";
const APPROVAL_QUESTION: &str = "Type \"go\" to build it, write changes to adjust the plan, or \"q\" to stop: ";
const ATTENTION_QUESTION: &str = "Your answer (an idea number, a direction, or q to stop): ";
/// The same three questions on the rail: what each asks, then how to answer it.
const ARCHIVE_HINT: &str = "archive to archive it and go on, q to stop";
const APPROVAL_TITLE: &str = "Build this plan?";
const APPROVAL_HINT: &str = "go to build it, your changes to adjust it, q to stop";
const ATTENTION_TITLE: &str = "What should the build do next?";
const ATTENTION_HINT: &str = "an idea number, a direction, or q to stop";
const WRAP_UP_NEXT: &str = concat!(
    "Next: type /code-review in Claude for a second look, then /ship when the branch is ready. ",
    "Run `claude-shield done` once it is merged, to archive the task memory."
);
const EPIC_NEXT: &str = concat!(
    "Next: type /code-review in Claude, then /ship. ",
    "Close the epic with `claude-shield epic --close` once it is merged."
);
const NO_EPIC: &str = "Result: no epic is open. Open one with `claude-shield epic KEY \"title\"`.";
const NO_OPEN_TASK: &str = concat!(
    "Result: the epic has no open task. Put one `- [ ] task` line per task, in order, ",
    "under a `## Tasks` line in .claude-shield/EPIC.md."
);
const EPIC_RESTART: &str = "Next: type `claude-shield epic --run` to continue this task and the ones after it.";
const EPIC_RED_RESTART: &str =
    "Next: fix the red tests, then type `claude-shield epic --run`: it closes this task and goes on.";
const EPIC_REVIEW_FALLBACK: &str = "the open epic";

const SPEND_HEADER: &str = "Cost per session:";

#[derive(Clone, Debug)]
struct Call {
    phase: String,
    model: String,
    ok: bool,
    text: String,
    session_id: String,
    /// 0 when unknown.
    tokens: i64,
    spend: Spend,
    /// The requests this call sent to the model, from its session transcript; num_turns when the
    /// transcript cannot be read, 0 when both are missing.
    turns: i64,
    /// The session's token count at its start, from the hook's baseline.
    start_tokens: Option<i64>,
    models: Vec<ModelUsage>,
}

impl Call {
    fn to_value(&self) -> Value {
        json!({
            "phase": self.phase,
            "model": self.model,
            "ok": self.ok,
            "text": self.text,
            "session_id": self.session_id,
            "tokens": self.tokens,
            "new_tokens": self.spend.new_tokens,
            "cache_reads": self.spend.cache_reads,
            "cost": self.spend.cost,
            "turns": self.turns,
            "start_tokens": self.start_tokens,
            "models": self.models_value(),
        })
    }

    fn models_value(&self) -> Value {
        let mut models = Map::new();
        for usage in &self.models {
            models.insert(usage.model.clone(), usage.to_value());
        }
        Value::Object(models)
    }
}

impl ModelUsage {
    /// One modelUsage entry. A missing or non-integer count is 0. With no split of the cache
    /// writes, all cacheCreationInputTokens count as 5-minute writes.
    fn of_entry(model: &str, usage: &Value) -> ModelUsage {
        let write_5m = usage.get("cacheCreationEphemeral5mInputTokens");
        let write_1h = usage.get("cacheCreationEphemeral1hInputTokens");
        let has_split = write_5m.is_some() || write_1h.is_some();
        let mut cache_write_5m = token_field(usage, "cacheCreationEphemeral5mInputTokens");
        let cache_write_1h = token_field(usage, "cacheCreationEphemeral1hInputTokens");
        if !has_split {
            cache_write_5m = token_field(usage, "cacheCreationInputTokens");
        }
        ModelUsage {
            model: model.to_string(),
            input: token_field(usage, "inputTokens"),
            output: token_field(usage, "outputTokens"),
            cache_write_5m,
            cache_write_1h,
            cache_read: token_field(usage, MODEL_CACHE_READ_KEY),
            cost: cost_of(usage.get("costUSD")),
            context_window: token_field(usage, "contextWindow"),
        }
    }

    fn of_result(data: &Map<String, Value>) -> Vec<ModelUsage> {
        let Some(Value::Object(entries)) = data.get("modelUsage") else {
            return Vec::new();
        };
        let mut models = Vec::new();
        for (model, usage) in entries {
            models.push(ModelUsage::of_entry(model, usage));
        }
        models
    }

    /// A resumed session's result reports its earlier calls again, so their earlier report is
    /// taken off. A model absent from the earlier report is kept whole.
    fn since(models: &[ModelUsage], earlier: &[ModelUsage]) -> Vec<ModelUsage> {
        let mut own = Vec::new();
        for usage in models {
            let before = earlier.iter().find(|candidate| candidate.model == usage.model);
            match before {
                Some(before) => own.push(usage.minus(before)),
                None => own.push(usage.clone()),
            }
        }
        own
    }

    fn minus(&self, before: &ModelUsage) -> ModelUsage {
        ModelUsage {
            model: self.model.clone(),
            input: self.input.saturating_sub(before.input),
            output: self.output.saturating_sub(before.output),
            cache_write_5m: self.cache_write_5m.saturating_sub(before.cache_write_5m),
            cache_write_1h: self.cache_write_1h.saturating_sub(before.cache_write_1h),
            cache_read: self.cache_read.saturating_sub(before.cache_read),
            cost: self.cost - before.cost,
            context_window: self.context_window,
        }
    }

    fn to_value(&self) -> Value {
        json!({
            "input": self.input,
            "output": self.output,
            "cache_write_5m": self.cache_write_5m,
            "cache_write_1h": self.cache_write_1h,
            "cache_read": self.cache_read,
            "cost": self.cost,
            "context_window": self.context_window,
        })
    }
}

fn session_transcript(session_id: &str) -> Option<Value> {
    let file = crate::hook::state_file(session_id);
    let state = read_json_or(&file, Value::Null);
    state.get("transcript").cloned()
}

fn session_replies(transcript_path: Option<&Value>) -> Option<i64> {
    let path = transcript_path?.as_str()?;
    transcript::reply_count(Path::new(path)).ok()
}

/// What the next request would re-read; 0 when the transcript is missing or holds none. The
/// result's own usage adds up every request of the call, so it is not the session's size.
fn session_context(transcript_path: Option<&Value>) -> i64 {
    let latest = transcript::latest_usage(transcript_path);
    match latest {
        Ok(Some(usage)) => usage.tokens,
        _ => 0,
    }
}

fn session_baseline(session_id: &str) -> Option<i64> {
    let file = crate::hook::state_file(session_id);
    let state = read_json_or(&file, Value::Null);
    let baseline = state.get("baseline")?;
    baseline.as_i64()
}

const MODEL_NEW_KEYS: [&str; 3] = ["inputTokens", "cacheCreationInputTokens", "outputTokens"];
const MODEL_CACHE_READ_KEY: &str = "cacheReadInputTokens";
const USAGE_NEW_KEYS: [&str; 3] = ["input_tokens", "cache_creation_input_tokens", "output_tokens"];
const USAGE_CACHE_READ_KEY: &str = "cache_read_input_tokens";

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Spend {
    new_tokens: i64,
    cache_reads: i64,
    cost: f64,
    /// The tokens came from modelUsage, which counts the whole session and its subagents. usage
    /// counts the last call only. total_cost_usd always counts the whole session.
    tokens_cover_session: bool,
}

impl Spend {
    fn of_result(data: &Map<String, Value>) -> Spend {
        let cost = cost_of(data.get("total_cost_usd"));
        if let Some(Value::Object(models)) = data.get("modelUsage") {
            let mut spend = Spend { cost, tokens_cover_session: true, ..Spend::default() };
            for usage in models.values() {
                let model_spend = token_counts(usage, &MODEL_NEW_KEYS, MODEL_CACHE_READ_KEY);
                spend = spend.plus(model_spend);
            }
            return spend;
        }
        let usage = data.get("usage").unwrap_or(&Value::Null);
        let tokens = token_counts(usage, &USAGE_NEW_KEYS, USAGE_CACHE_READ_KEY);
        Spend { cost, ..tokens }
    }

    fn plus(self, other: Spend) -> Spend {
        Spend {
            new_tokens: self.new_tokens.saturating_add(other.new_tokens),
            cache_reads: self.cache_reads.saturating_add(other.cache_reads),
            cost: self.cost + other.cost,
            tokens_cover_session: self.tokens_cover_session,
        }
    }

    fn since(self, earlier: Spend) -> Spend {
        let cost = self.cost - earlier.cost;
        if !self.tokens_cover_session {
            return Spend { cost, ..self };
        }
        let new_tokens = self.new_tokens.saturating_sub(earlier.new_tokens);
        let cache_reads = self.cache_reads.saturating_sub(earlier.cache_reads);
        Spend { new_tokens, cache_reads, cost, tokens_cover_session: true }
    }
}

/// A missing or non-integer count is 0.
fn token_counts(usage: &Value, new_keys: &[&str], cache_read_key: &str) -> Spend {
    let mut new_tokens: i64 = 0;
    for key in new_keys {
        let count = token_field(usage, key);
        new_tokens = new_tokens.saturating_add(count);
    }
    let cache_reads = token_field(usage, cache_read_key);
    Spend { new_tokens, cache_reads, ..Spend::default() }
}

fn token_field(usage: &Value, key: &str) -> i64 {
    let field = usage.get(key);
    field.and_then(Value::as_i64).unwrap_or(0)
}

/// Model and effort stay JSON values so a value that is not text fails when the arguments are built.
struct Request {
    phase: String,
    prompt: String,
    model: Value,
    effort: Value,
    permission_mode: Option<String>,
    resume: Option<String>,
    stdin_text: String,
    allowed_tools: Vec<String>,
}

impl Request {
    fn new(phase: &str, prompt: String, model: Value, effort: Value) -> Request {
        Request {
            phase: phase.to_string(),
            prompt,
            model,
            effort,
            permission_mode: None,
            resume: None,
            stdin_text: String::new(),
            allowed_tools: Vec::new(),
        }
    }
}

struct Completed {
    status: ExitStatus,
    result: Option<Map<String, Value>>,
    /// stdout without its events.
    stdout: String,
    stderr: String,
}

/// How a live session ended, and whether claude started at all: an older one refuses the live
/// options before its `init` event.
struct LiveRun {
    completed: Completed,
    started: bool,
}

/// What a live session's reader tells the main thread, the only one that talks to the owner.
enum Heard {
    Asked { id: String, questions: Vec<Question>, input: Value },
    /// A line the owner typed while the session worked.
    Typed(String),
    Exited(io::Result<ExitStatus>),
}

/// A line for a live session's stdin, or its end.
enum Input {
    Line(String),
    Close,
}

/// Where a live session's reader sends what it cannot settle itself.
struct Owner {
    input: Sender<Input>,
    heard: Sender<Heard>,
    /// Shared with the owner's typed lines: true until stdin closes. Held while a line or the
    /// close is queued, so no typed line goes after the close, where Claude would never read it.
    open: Arc<Mutex<bool>>,
    result_seen: bool,
    closed: bool,
}

/// A session's stream, and whether claude said it started.
struct Followed {
    stream: Stream,
    started: bool,
}

/// What Claude reads when a question came without text.
const NO_QUESTION: &str = "The question had no text, so nobody could answer it.";

/// What Claude reads when the owner's input ended before an answer.
const NO_ANSWER: &str = concat!(
    "The owner did not answer. Decide yourself when the choice can be undone; otherwise list it ",
    "under \"## Needs you\" in .claude-shield/HANDOFF.md and end your turn."
);

/// "1 build session", "3 build sessions".
fn counted(count: usize, noun: &str) -> String {
    if count == 1 {
        return format!("1 {noun}");
    }
    format!("{count} {noun}s")
}

fn archive_title(still_open: usize) -> String {
    let mut steps = "steps";
    if still_open == 1 {
        steps = "step";
    }
    format!("Archive the unfinished plan ({still_open} {steps} open) and start this task?")
}

/// An empty task is not trivial.
fn is_trivial(task: &str) -> bool {
    let words = strings::split_whitespace(task);
    let Some(first) = words.first() else {
        return false;
    };
    let is_short = words.len() <= TRIVIAL_MAX_WORDS;
    let first_word = first.to_lowercase();
    let starts_trivially = TRIVIAL_VERBS.contains(&first_word.as_str());
    let lowered = task.to_lowercase();
    let is_single_job = !lowered.contains(" and ");
    is_short && starts_trivially && is_single_job
}

fn fill(template: &str, placeholder: &str, value: &str) -> String {
    template.replacen(placeholder, value, 1)
}

fn text_or<'a>(text: &'a str, default: &'a str) -> &'a str {
    if text.is_empty() {
        return default;
    }
    text
}

fn last_chars(text: &str, count: usize) -> &str {
    let total = text.chars().count();
    if total <= count {
        return text;
    }
    let skipped = total - count;
    let cut = text.char_indices().nth(skipped);
    match cut {
        Some((index, _)) => &text[index..],
        None => "",
    }
}

fn os_error(error: &io::Error, path: &Path) -> Error {
    let name = path.to_string_lossy();
    tools::os_error(error, &name)
}

fn read_replacing(path: &Path) -> Result<String> {
    let bytes = fs::read(path).map_err(|error| os_error(&error, path))?;
    let text = String::from_utf8_lossy(&bytes);
    Ok(strings::universal_newlines(&text))
}

fn skill_body(name: &str) -> Result<String> {
    let Some(shipped) = assets::skill(name) else {
        fail!("claude-shield ships no skill named {name}.");
    };
    let text = strings::universal_newlines(shipped);
    if !text.starts_with("---") {
        return Ok(text);
    }
    let Some(found) = text[3..].find("\n---") else {
        return Ok(text);
    };
    let end = 3 + found;
    let body = &text[end + 4..];
    Ok(body.trim_start_matches('\n').to_string())
}

/// In plan mode, an alias Claude Code would swap for another model becomes an id, so the asked
/// model runs (see plan_haiku).
fn model_for_mode(model: &str, mode: &str, variable: impl Fn(&str) -> Option<String>) -> String {
    let is_plan = mode == "plan";
    if !is_plan {
        return model.to_string();
    }
    let trimmed = model.trim();
    let is_switched = trimmed.eq_ignore_ascii_case(PLAN_SWITCHED_ALIAS);
    if !is_switched {
        return model.to_string();
    }
    match plan_haiku(variable) {
        Some(id) => id,
        None => model.to_string(),
    }
}

/// None on Bedrock, Vertex AI or Foundry with no own Haiku: their ids differ from the price table's,
/// so the alias stays and the session runs on Claude Code's pick instead of failing on an unknown id.
fn plan_haiku(variable: impl Fn(&str) -> Option<String>) -> Option<String> {
    let own = variable(OWN_HAIKU_ENV).unwrap_or_default();
    let own_id = own.trim();
    if !own_id.is_empty() {
        return Some(own_id.to_string());
    }
    let on_provider = PROVIDER_ENVS.iter().any(|name| is_on(variable(name)));
    if on_provider {
        return None;
    }
    savings::alias_target(PLAN_SWITCHED_ALIAS)
}

fn is_on(value: Option<String>) -> bool {
    let Some(text) = value else {
        return false;
    };
    let lowered = text.trim().to_ascii_lowercase();
    ENV_TRUE.contains(&lowered.as_str())
}

/// The settings.json "env" wins over this process's environment, which the session inherits.
fn session_variable(settings: &Map<String, Value>, name: &str) -> Option<String> {
    let settings_env = settings.get("env").and_then(Value::as_object);
    let configured = settings_env.and_then(|env| env.get(name));
    if let Some(text) = configured.and_then(Value::as_str) {
        return Some(text.to_string());
    }
    std::env::var(name).ok()
}

fn user_settings() -> Map<String, Value> {
    let read_settings = read_json_or(&paths::settings_path(), Value::Object(Map::new()));
    match read_settings {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn model_family(model: &str) -> Option<&'static str> {
    let lowered = model.to_ascii_lowercase();
    if lowered.contains(OPUSPLAN) {
        return None;
    }
    MODEL_FAMILIES.iter().copied().find(|family| lowered.contains(family))
}

/// Subagents and helper requests add other models to a session, so only a missing family counts.
fn model_switch_warning(phase: &str, asked: &str, ran: &[ModelUsage]) -> Option<String> {
    let family = model_family(asked)?;
    if ran.is_empty() {
        return None;
    }
    let asked_ran = ran.iter().any(|usage| usage.model.to_ascii_lowercase().contains(family));
    if asked_ran {
        return None;
    }
    let names: Vec<&str> = ran.iter().map(|usage| usage.model.as_str()).collect();
    let ran_text = names.join(", ");
    Some(format!("Warning: the {phase} step asked for {asked} but Claude Code ran {ran_text}; its cost is that model's."))
}

fn kilo_tokens(tokens: i64) -> String {
    let thousands = tokens as f64 / 1000.0;
    let rounded = numeric::round_half_even(thousands);
    format!("{rounded}k")
}

/// A bool counts as 0 or 1.
fn cost_of(value: Option<&Value>) -> f64 {
    let number = numeric::Num::of(value);
    number.map(numeric::Num::as_f64).unwrap_or(0.0)
}

fn int_of(value: &Value, place: &str) -> Result<i64> {
    match value {
        Value::Bool(flag) => Ok(i64::from(*flag)),
        Value::Number(number) => int_of_number(number, place),
        Value::String(text) => int_of_text(text, place),
        other => Err(json_value::wrong_kind(place, "a whole number", other)),
    }
}

fn int_of_number(number: &serde_json::Number, place: &str) -> Result<i64> {
    if let Some(int) = number.as_i64() {
        return Ok(int);
    }
    let float = number.as_f64().unwrap_or(f64::NAN);
    if !float.is_finite() {
        fail!("{place} should be a whole number, found {float}.");
    }
    Ok(float.trunc() as i64)
}

fn int_of_text(text: &str, place: &str) -> Result<i64> {
    let stripped = strings::strip(text);
    let parsed = stripped.parse::<i64>();
    match parsed {
        Ok(int) => Ok(int),
        Err(_) => fail!("{place} should be a whole number, found {text:?}."),
    }
}

fn argument_text(value: &Value, place: &str) -> Result<String> {
    match value {
        Value::String(text) => Ok(text.clone()),
        other => Err(json_value::wrong_kind(place, "a string", other)),
    }
}

fn claude_binary() -> Option<PathBuf> {
    let configured = std::env::var_os(CLAUDE_BIN_ENV);
    let configured = configured.filter(|value| !value.is_empty());
    match configured {
        Some(value) => Some(PathBuf::from(value)),
        None => system::which("claude"),
    }
}

/// The headless hooks run the binary as `hook`.
fn running_binary() -> Result<PathBuf> {
    let executable = std::env::current_exe()?;
    let resolved = fs::canonicalize(&executable).unwrap_or(executable);
    Ok(resolved)
}

fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> JoinHandle<io::Result<Vec<u8>>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            pipe.read_to_end(&mut bytes)?;
        }
        Ok(bytes)
    })
}

/// A broken pipe from a child that exited without reading is ignored.
fn feed(stdin: Option<ChildStdin>, text: String) -> JoinHandle<()> {
    thread::spawn(move || {
        let Some(mut stdin) = stdin else {
            return;
        };
        let _ = stdin.write_all(text.as_bytes());
    })
}

/// A live session's stdin: each line as it comes, closed at `Close` or once nothing can send any
/// more. A broken pipe, from a child that exited, ends it.
fn write_input(stdin: Option<ChildStdin>, inputs: Receiver<Input>) -> JoinHandle<()> {
    thread::spawn(move || {
        let Some(mut stdin) = stdin else {
            return;
        };
        for input in inputs {
            let Input::Line(line) = input else {
                return;
            };
            let written = stdin.write_all(line.as_bytes()).and_then(|()| stdin.flush());
            if written.is_err() {
                return;
            }
        }
    })
}

/// Each event goes to the session's tally; what it settles and how the session stands go to the
/// progress view while it runs. In a live session a permission request goes to `owner` instead.
fn read_stream<R: Read + Send + 'static>(pipe: Option<R>, root: PathBuf, owner: Option<Owner>) -> JoinHandle<io::Result<Followed>> {
    thread::spawn(move || {
        let Some(pipe) = pipe else {
            return Ok(Followed { stream: Stream::default(), started: false });
        };
        let mut tally = Tally::default();
        let mut started = false;
        let mut owner = owner;
        let show = |event: &Map<String, Value>| {
            if let Some(owner) = owner.as_mut() {
                if let Some(request) = dialogue::request_of(event) {
                    let refused = owner.answer(request);
                    progress::follow(&tally, refused.into_iter().collect());
                    return;
                }
            }
            started = started || is_init(event);
            let said = tally.take(event, &root, Instant::now());
            progress::follow(&tally, said);
            if let Some(owner) = owner.as_mut() {
                owner.close_when_done(event, &tally);
            }
        };
        let read = stream::read(pipe, show);
        let mut rest = tally.finish();
        let answered = read.as_ref().is_ok_and(answered);
        if !answered {
            rest.extend(tally.last_words());
        }
        progress::follow(&tally, rest);
        let stream = read?;
        Ok(Followed { stream, started })
    })
}

fn is_init(event: &Map<String, Value>) -> bool {
    let kind = event.get("type").and_then(Value::as_str);
    let subtype = event.get("subtype").and_then(Value::as_str);
    kind == Some("system") && subtype == Some("init")
}

impl Owner {
    fn new(input: Sender<Input>, heard: Sender<Heard>, open: Arc<Mutex<bool>>) -> Owner {
        Owner { input, heard, open, result_seen: false, closed: false }
    }

    /// Every request gets its answer at once, except a question, which waits for the owner. A
    /// refused tool comes back as a line for the owner, in the order the session asked.
    fn answer(&self, request: Asked) -> Option<Said> {
        match request {
            Asked::Ask { id, questions, input } => {
                if questions.is_empty() {
                    self.send(dialogue::denied(&id, NO_QUESTION));
                    return None;
                }
                let _ = self.heard.send(Heard::Asked { id, questions, input });
                None
            }
            Asked::Tool { id, name } => {
                let refusal = dialogue::refusal(&name);
                self.send(dialogue::denied(&id, &refusal));
                Some(Said::Refused { tool: name })
            }
            Asked::Other { id } => {
                self.send(dialogue::unhandled(&id));
                None
            }
        }
    }

    /// Claude waits for more input after a result, so stdin closes once a result came and no
    /// background agent runs: one that ends after the result closes it too, and Claude's
    /// follow-up turn then runs as in `-p`, whose stdin is closed from the start (unchecked with
    /// stream-json input). After an error result stdin closes whatever still runs.
    fn close_when_done(&mut self, event: &Map<String, Value>, tally: &Tally) {
        if self.closed {
            return;
        }
        let kind = event.get("type").and_then(Value::as_str);
        let is_result = kind == Some("result");
        self.result_seen = self.result_seen || is_result;
        let reported_error = event.get("is_error") == Some(&Value::Bool(true));
        let failed = is_result && reported_error;
        let waits = tally.waits_for_background();
        let done = self.result_seen && !waits;
        if failed || done {
            let mut open = lock_open(&self.open);
            let _ = self.input.send(Input::Close);
            *open = false;
            self.closed = true;
        }
    }

    fn send(&self, line: String) {
        let _ = self.input.send(Input::Line(line));
    }
}

fn lock_open(open: &Mutex<bool>) -> MutexGuard<'_, bool> {
    open.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A line the owner typed goes to Claude as a user message, which Claude reads after its running
/// tools. False when stdin had already closed.
fn send_typed(input: &Sender<Input>, open: &Mutex<bool>, line: &str) -> bool {
    let open = lock_open(open);
    if !*open {
        return false;
    }
    let message = dialogue::user_message(line);
    input.send(Input::Line(message)).is_ok()
}

/// A result that is not an error says Claude's last words itself; an error or no result at all
/// does not.
fn answered(stream: &Stream) -> bool {
    let Some(result) = &stream.result else {
        return false;
    };
    let is_error = result.get("is_error") == Some(&Value::Bool(true));
    !is_error
}

/// What the session wrote, the count Claude Code shows next to its timer.
fn written_tokens(models: &[ModelUsage]) -> u64 {
    let mut written: u64 = 0;
    for usage in models {
        let output = u64::try_from(usage.output).unwrap_or(0);
        written = written.saturating_add(output);
    }
    written
}

fn streamed(reader: JoinHandle<io::Result<Followed>>) -> Result<Followed> {
    let Ok(read) = reader.join() else {
        fail!("the claude output reader panicked");
    };
    Ok(read?)
}

fn decoded(reader: JoinHandle<io::Result<Vec<u8>>>) -> Result<String> {
    let Ok(read) = reader.join() else {
        fail!("the claude output reader panicked");
    };
    let text = String::from_utf8(read?)?;
    Ok(strings::universal_newlines(&text))
}

/// A claude session of the run. TokenEconomizer is turned off in it: its pruning would count the
/// run's sessions with the owner's own, and its loop judge's model calls would escape the run's
/// budget.
fn session_command(program: &Path, args: &[String], cwd: &Path) -> Command {
    let mut command = Command::new(program);
    command.args(args);
    command.current_dir(cwd);
    command.env(ORCHESTRATED_ENV, "1");
    command.env(tokeneconomizer::DISABLE_ENV, "1");
    command
}

/// The child leads its own process group, and minus its pid sits in CHILD_PID while it runs:
/// Ctrl-C kills the group, so nothing the session started (a shell, a test run, the real claude
/// behind a wrapper script) keeps running or spending.
fn run_child(program: &Path, args: &[String], cwd: &Path, stdin_text: &str) -> Result<Completed> {
    let mut command = session_command(program, args, cwd);
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match spawn_tracked(&mut command) {
        Ok(child) => child,
        Err(error) => {
            let program_text = program.to_string_lossy();
            return Err(tools::start_error(&error, &program_text));
        }
    };
    let writer = feed(child.stdin.take(), stdin_text.to_string());
    let stdout = read_stream(child.stdout.take(), cwd.to_path_buf(), None);
    let stderr = drain(child.stderr.take());
    let waited = child.wait();
    CHILD_PID.store(0, Ordering::SeqCst);
    let status = waited?;
    let _ = writer.join();
    let stream = streamed(stdout)?.stream;
    let stderr = decoded(stderr)?;
    Ok(Completed { status, result: stream.result, stdout: stream.other, stderr })
}

/// The owner's answer to one of a session's questions, given its place among them.
type OwnerAnswer<'a> = dyn FnMut(&Question, &str) -> Option<String> + 'a;

/// A session run the SDK's way: the prompt goes on stdin, and a question Claude asks goes to
/// `answer` while the session waits, then on in the same session. Only this thread talks to the
/// owner; the reader never waits for an answer, so the session's output keeps flowing. With no
/// `answer` (`--yes`), the session's rules say nobody answers, and a question asked anyway is
/// denied at once and shows as Not asked.
fn run_live(
    program: &Path,
    args: &[String],
    cwd: &Path,
    prompt: &str,
    answer: Option<&mut OwnerAnswer<'_>>,
) -> Result<LiveRun> {
    let mut command = session_command(program, args, cwd);
    // Removed, not only left unset: a run started from a live session would pass it on.
    command.env_remove(LIVE_QUESTIONS_ENV);
    if answer.is_some() {
        command.env(LIVE_QUESTIONS_ENV, "1");
    }
    let mut nobody = |question: &Question, _: &str| {
        progress::unasked(&question.text);
        None
    };
    let answer: &mut OwnerAnswer<'_> = match answer {
        Some(owner) => owner,
        None => &mut nobody,
    };
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match spawn_tracked(&mut command) {
        Ok(child) => child,
        Err(error) => {
            let program_text = program.to_string_lossy();
            return Err(tools::start_error(&error, &program_text));
        }
    };
    let (input, inputs) = mpsc::channel();
    let (heard_by_waiter, heard) = mpsc::channel();
    let writer = write_input(child.stdin.take(), inputs);
    let _ = input.send(Input::Line(dialogue::initialize()));
    let _ = input.send(Input::Line(dialogue::user_message(prompt)));
    let open = Arc::new(Mutex::new(true));
    let owner = Owner::new(input.clone(), heard_by_waiter.clone(), Arc::clone(&open));
    let typed_to = heard_by_waiter.clone();
    let routed = typing::route(Box::new(move |line| {
        let _ = typed_to.send(Heard::Typed(line));
    }));
    // A run that came back to the front since it started gets its typing line here.
    typing::listen();
    let stdout = read_stream(child.stdout.take(), cwd.to_path_buf(), Some(owner));
    let stderr = drain(child.stderr.take());
    let waiter = thread::spawn(move || {
        let waited = child.wait();
        CHILD_PID.store(0, Ordering::SeqCst);
        let _ = heard_by_waiter.send(Heard::Exited(waited));
    });
    let owner_side = OwnerSide { input: &input, open: &open };
    let waited = owner_turns(&heard, &owner_side, answer);
    drop(routed);
    show_unsent(&heard);
    drop(input);
    let _ = waiter.join();
    let followed = streamed(stdout)?;
    let _ = writer.join();
    let stderr = decoded(stderr)?;
    let Some(waited) = waited else {
        fail!("the thread that waits for claude stopped before the session ended");
    };
    let status = waited?;
    let stream = followed.stream;
    let completed = Completed { status, result: stream.result, stdout: stream.other, stderr };
    Ok(LiveRun { completed, started: followed.started })
}

/// Lines the owner sent after the session exited and before its route closed: none reached it.
fn show_unsent(heard: &Receiver<Heard>) {
    for message in heard.try_iter() {
        if let Heard::Typed(line) = message {
            progress::typed_line(&line, false);
        }
    }
}

/// What the owner's side of a live session talks to: the session's stdin, and whether it is
/// still open. The typing line steps aside by itself while a question reads the owner's answer.
struct OwnerSide<'a> {
    input: &'a Sender<Input>,
    open: &'a Mutex<bool>,
}

/// Answers the session's questions and passes on the owner's typed lines until it exits. None
/// when the thread that waits for it died.
fn owner_turns(
    heard: &Receiver<Heard>,
    side: &OwnerSide,
    answer: &mut dyn FnMut(&Question, &str) -> Option<String>,
) -> Option<io::Result<ExitStatus>> {
    for message in heard {
        match message {
            Heard::Asked { id, questions, input: asked } => {
                let reply = owner_reply(&id, &questions, &asked, answer);
                let _ = side.input.send(Input::Line(reply));
            }
            Heard::Typed(line) => {
                let sent = send_typed(side.input, side.open, &line);
                progress::typed_line(&line, sent);
            }
            Heard::Exited(waited) => return Some(waited),
        }
    }
    None
}

/// Claude did nothing: no `init` event, and an exit that is no success.
fn refused_live(run: &LiveRun) -> bool {
    let failed = !run.completed.status.success();
    !run.started && failed
}

/// One answer per question, keyed by its text; a question left without an answer denies them all.
fn owner_reply(
    id: &str,
    questions: &[Question],
    asked: &Value,
    answer: &mut dyn FnMut(&Question, &str) -> Option<String>,
) -> String {
    let total = questions.len();
    let mut answers = Vec::new();
    for (index, question) in questions.iter().enumerate() {
        let mut place = String::new();
        if total > 1 {
            place = format!("{} of {total}", index + 1);
        }
        let Some(text) = answer(question, &place) else {
            return dialogue::denied(id, NO_ANSWER);
        };
        answers.push((question.text.clone(), text));
    }
    dialogue::allowed(id, asked, &answers)
}

/// The owner's answer on the terminal; an empty line asks again. None at the end of the input.
fn owner_answer(question: &Question, place: &str) -> Option<String> {
    let mut prompt = progress::ask_owner(question, place);
    let answer = loop {
        let Some(typed) = cli::answer(&prompt) else {
            break None;
        };
        let answer = dialogue::answer_of(question, &typed);
        if answer.is_some() {
            break answer;
        }
        prompt = progress::answer_prompt();
    };
    progress::resume();
    if let Some(text) = &answer {
        progress::step(&format!("Answered: {text}"));
    }
    answer
}

fn failure_text(completed: &Completed) -> String {
    let output = text_or(&completed.stderr, &completed.stdout);
    let stripped = strings::strip(output);
    let tail = last_chars(stripped, ERROR_TAIL_CHARS);
    text_or(tail, NO_RESULT_TEXT).to_string()
}

/// One budget shared by every repo of a review.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReviewBudget {
    pub diff: usize,
    pub untracked: usize,
}

pub fn new_review_budget() -> ReviewBudget {
    ReviewBudget { diff: DIFF_LIMIT_CHARS, untracked: UNTRACKED_TOTAL_LIMIT_CHARS }
}

fn diff_header_path(line: &str) -> Option<String> {
    let rest = line.strip_prefix("diff --git ")?;
    if let Some((_, quoted)) = rest.rsplit_once(" \"b/") {
        let path = quoted.strip_suffix('"').unwrap_or(quoted);
        return Some(path.to_string());
    }
    let (_, path) = rest.rsplit_once(" b/")?;
    Some(path.to_string())
}

fn files_not_shown_whole(diff: &str, kept: usize) -> Vec<String> {
    let mut sections = Vec::new();
    let mut offset = 0;
    for line in diff.split_inclusive('\n') {
        let content = line.trim_end_matches('\n');
        if let Some(path) = diff_header_path(content) {
            sections.push((offset, path));
        }
        offset += line.chars().count();
    }
    let mut names = Vec::new();
    for (index, (_, path)) in sections.iter().enumerate() {
        let end = match sections.get(index + 1) {
            Some((next_start, _)) => *next_start,
            None => offset,
        };
        if end > kept {
            names.push(path.clone());
        }
    }
    names
}

fn cut_note(mut names: Vec<String>) -> String {
    if names.is_empty() {
        return "[diff cut by claude-shield. Run `git diff HEAD` to read the rest.]\n".to_string();
    }
    let total = names.len();
    names.truncate(CUT_FILES_NAMED);
    let mut listed = names.join(", ");
    if total > CUT_FILES_NAMED {
        let more = total - CUT_FILES_NAMED;
        listed = format!("{listed} and {more} more");
    }
    format!("[diff cut by claude-shield. Not shown whole: {listed}. Run `git diff HEAD -- <file>` to read their changes.]\n")
}

fn cut_diff(diff: &str, budget: &mut ReviewBudget) -> String {
    let remaining = budget.diff;
    let length = diff.chars().count();
    if length <= remaining {
        budget.diff = remaining - length;
        return diff.to_string();
    }
    budget.diff = 0;
    let kept = strings::take_chars(diff, remaining);
    let note = cut_note(files_not_shown_whole(diff, remaining));
    format!("{kept}\n{note}")
}

fn new_file_chunks(repo: &Path, budget: &mut ReviewBudget) -> Result<Vec<String>> {
    let untracked = memory::run_git(repo, &["ls-files", "--others", "--exclude-standard"])?;
    let untracked = untracked.unwrap_or_default();
    let mut chunks = Vec::new();
    for name in strings::splitlines(&untracked) {
        let path = repo.join(name);
        if !system::is_file(&path) {
            continue;
        }
        let text = read_replacing(&path)?;
        let content = strings::take_chars(&text, UNTRACKED_FILE_LIMIT_CHARS);
        let length = content.chars().count();
        if length > budget.untracked {
            chunks.push(format!("\n[new file {name} not shown: size limit]\n"));
            continue;
        }
        budget.untracked -= length;
        chunks.push(format!("\n--- new file: {name}\n{content}\n"));
        let was_cut = text.chars().count() > UNTRACKED_FILE_LIMIT_CHARS;
        if was_cut {
            chunks.push(format!("[new file {name} cut at {UNTRACKED_FILE_LIMIT_CHARS} characters: read the rest with the Read tool]\n"));
        }
    }
    Ok(chunks)
}

/// The plain diff stands in when `git diff HEAD` gives nothing.
pub fn repo_changes(repo: &Path, budget: &mut ReviewBudget) -> Result<String> {
    let diff = match memory::run_git(repo, &["diff", "HEAD"])? {
        Some(diff) => diff,
        None => memory::run_git(repo, &["diff"])?.unwrap_or_default(),
    };
    let mut chunks = vec![cut_diff(&diff, budget)];
    chunks.extend(new_file_chunks(repo, budget)?);
    let joined = chunks.concat();
    Ok(strings::strip(&joined).to_string())
}

pub fn workspace_changes(root: &Path, budget: &mut ReviewBudget) -> Result<String> {
    let workspace = system::realpath(root)?;
    let repos = project::workspace_repos(&workspace)?;
    let mut sections = Vec::new();
    for repo in &repos {
        let changes = repo_changes(repo, budget)?;
        if changes.is_empty() {
            continue;
        }
        let name = system::relative_posix(repo, &workspace)?;
        sections.push(format!("=== repo {name}/ ===\n{changes}"));
    }
    let cap_note = project::workspace_cap_note(repos.len());
    let has_changes = !sections.is_empty();
    if let Some(note) = cap_note.filter(|_| has_changes) {
        sections.push(format!("[{note}]"));
    }
    Ok(sections.join("\n\n"))
}

pub fn gather_changes(root: &Path) -> Result<Option<String>> {
    let mut budget = new_review_budget();
    let git_dir = memory::run_git(root, &["rev-parse", "--git-dir"])?;
    let is_repo = git_dir.is_some();
    let changes = if is_repo {
        repo_changes(root, &mut budget)?
    } else {
        workspace_changes(root, &mut budget)?
    };
    if changes.is_empty() {
        return Ok(None);
    }
    Ok(Some(changes))
}

fn is_archive_answer(answer: Option<&str>) -> bool {
    let Some(answer) = answer else {
        return false;
    };
    let normalized = strings::strip(answer).to_lowercase();
    normalized == "archive"
}

fn spend_text(spend: &Spend) -> String {
    let new_tokens = token_count(spend.new_tokens);
    let cache_reads = token_count(spend.cache_reads);
    format!("{new_tokens} new, {cache_reads} cache reads, ${:.2}", spend.cost)
}

fn token_count(tokens: i64) -> String {
    if tokens < 1000 {
        return tokens.to_string();
    }
    kilo_tokens(tokens)
}

fn line_texts(checks: &[CheckResult]) -> Vec<String> {
    checks.iter().map(|check| check.line.clone()).collect()
}

fn any_failed(checks: &[CheckResult]) -> bool {
    checks.iter().any(|check| !check.passed)
}

fn repair_prompt(checks: &[CheckResult]) -> String {
    let mut red_lines = Vec::new();
    for check in checks {
        if !check.passed {
            red_lines.push(check.line.as_str());
        }
    }
    let lines = red_lines.join("\n");
    fill(REPAIR_PROMPT, "{lines}", &lines)
}

fn session_phase(number: i64, repair: Option<usize>) -> String {
    let phase = format!("build session {number}");
    let Some(repair) = repair else {
        return phase;
    };
    format!("{phase} (repair {repair})")
}

fn level_keys(level: StepLevel) -> (&'static str, &'static str) {
    match level {
        StepLevel::Simple => ("quick_model", "quick_effort"),
        StepLevel::Normal => ("exec_model", "exec_effort"),
        StepLevel::Hard => ("plan_model", "plan_effort"),
    }
}

fn session_steps(open_steps: &[PlanStep]) -> Vec<PlanStep> {
    let Some(first) = open_steps.first() else {
        return Vec::new();
    };
    let mut steps = Vec::new();
    for step in open_steps {
        if step.level != first.level {
            break;
        }
        steps.push(step.clone());
    }
    steps
}

/// The level of the next build session: one above the last session for a repair, else the
/// level of its steps, else the last session's level.
fn next_level(last: StepLevel, repair: Option<usize>, steps: &[PlanStep]) -> StepLevel {
    if repair.is_some() {
        return last.up();
    }
    match steps.first() {
        Some(step) => step.level,
        None => last,
    }
}

fn steps_text(steps: &[PlanStep]) -> String {
    let numbers: Vec<&str> = steps.iter().map(|step| step.number.as_str()).collect();
    let joined = numbers.join(", ");
    if steps.len() == 1 {
        return format!("step {joined}");
    }
    format!("steps {joined}")
}

fn bound_line(model_name: &str, steps: &[PlanStep], level: StepLevel) -> String {
    let with_model = fill(BOUND_LINE, "{model}", model_name);
    let with_steps = fill(&with_model, "{steps}", &steps_text(steps));
    fill(&with_steps, "{level}", level.name())
}

fn session_line(number: i64, model_name: &str, repair: Option<usize>, steps: &[PlanStep], level: StepLevel) -> String {
    let lead = format!("Session {number} on {model_name}");
    if let Some(repair) = repair {
        return format!("{lead}: repair {repair} of {MAX_REPAIRS}.");
    }
    if steps.is_empty() {
        return format!("{lead}.");
    }
    let steps = steps_text(steps);
    let level = level.name();
    format!("{lead}: {steps} ({level}).")
}

fn continue_prompt(checks: &[CheckResult]) -> String {
    if checks.is_empty() {
        return CONTINUE_PROMPT.to_string();
    }
    let lines = line_texts(checks).join("\n");
    format!("{CONTINUE_PROMPT}\nTests claude-shield ran after the last session:\n{lines}")
}

fn review_input(checks: &[CheckResult], changes: String) -> String {
    if checks.is_empty() {
        return changes;
    }
    let lines = line_texts(checks).join("\n");
    format!("{lines}\n\n{changes}")
}

fn resume_hint(session_id: &str) -> String {
    let mut hint = "Continue later with `claude-shield resume`".to_string();
    if !session_id.is_empty() {
        hint.push_str(&format!(", or open this session with `claude --resume {session_id}`"));
    }
    hint + "."
}

fn open_epic_tasks(root: &Path) -> Result<Vec<String>> {
    let mut open = Vec::new();
    for task in memory::epic_tasks(root)? {
        if !task.done {
            open.push(task.text);
        }
    }
    Ok(open)
}

/// A fresh Orchestrator per task, so each has its own sessions, cost and run log.
/// A task that ends green gets its line ticked, then its memory archived; the first that does
/// not stops the epic.
pub fn run_epic(root: PathBuf, config: Value, yes: bool) -> Result<i32> {
    let mut epic = Orchestrator::new(root.clone(), config.clone());
    epic.check_settings()?;
    if !memory::epic_open(&root) {
        epic.say(NO_EPIC);
        return Ok(EXIT_ERROR);
    }
    let open_tasks = open_epic_tasks(&root)?;
    if open_tasks.is_empty() {
        epic.say(NO_OPEN_TASK);
        return Ok(EXIT_ERROR);
    }
    let total = open_tasks.len();
    for (index, task) in open_tasks.iter().enumerate() {
        let number = index + 1;
        let label = format!("Task {number} of {total}");
        progress::step(&format!("{label}: {task}"));
        let mut worker = Orchestrator::new(root.clone(), config.clone());
        worker.epic_task = Some(label);
        let code = worker.run_epic_task(task, yes)?;
        epic.calls.append(&mut worker.calls);
        let stopped = format!("Epic stopped at task {number} of {total}: {task}.");
        match worker.task_end {
            TaskEnd::Green => {}
            TaskEnd::Red => {
                epic.say(&stopped);
                // Through next, so on the rail it replaces the task's own "Next:" at the end.
                progress::next(EPIC_RED_RESTART);
                return Ok(EXIT_NEEDS_USER);
            }
            TaskEnd::Open => {
                epic.say(&stopped);
                progress::next(EPIC_RESTART);
                return Ok(code);
            }
        }
        memory::tick_epic_task(&root, task)?;
        memory::archive_task(&root, task)?;
    }
    epic.end_epic(total)
}

/// The exit code cannot tell: a wrap-up over red tests exits 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskEnd {
    Open,
    Green,
    Red,
}

pub struct Orchestrator {
    pub root: PathBuf,
    pub config: Value,
    calls: Vec<Call>,
    session_spend: HashMap<String, Spend>,
    session_models: HashMap<String, Vec<ModelUsage>>,
    /// Lets a resumed call count only its own requests.
    session_replies: HashMap<String, i64>,
    claude: Option<PathBuf>,
    /// Names the run log.
    started: String,
    /// None at the end of the input.
    ask: fn(&RunQuestion) -> Option<String>,
    epic_task: Option<String>,
    task_end: TaskEnd,
    /// Decided after planning (run) or at the start of go; resume never knows the plan's size.
    small_plan: bool,
    /// `--yes`: nobody answers, so sessions keep their questions for the handoff.
    assume_yes: bool,
    /// This claude refused the live options once: later sessions run as `-p`.
    old_claude: bool,
    /// What the owner wrote to change the plan, for the final review.
    plan_changes: Vec<String>,
}

impl Orchestrator {
    /// A new orchestrator. It reads no config, so it cannot fail: each command starts with
    /// check_settings, which stops on a missing key before any output.
    pub fn new(root: PathBuf, config: Value) -> Self {
        let started = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
        let claude = claude_binary();
        let session_spend = HashMap::new();
        let session_models = HashMap::new();
        let session_replies = HashMap::new();
        Orchestrator {
            root,
            config,
            calls: Vec::new(),
            session_spend,
            session_models,
            session_replies,
            claude,
            started,
            ask: crate::cli::ask_run,
            epic_task: None,
            task_end: TaskEnd::Open,
            small_plan: false,
            assume_yes: false,
            old_claude: false,
            plan_changes: Vec::new(),
        }
    }

    /// A missing key or an unknown profile fails here, before any output.
    fn check_settings(&self) -> Result<()> {
        self.run_config()?;
        self.models()?;
        Ok(())
    }

    fn run_config(&self) -> Result<&Value> {
        json_value::item(&self.config, "run")
    }

    fn models(&self) -> Result<&Value> {
        let profile = active_profile(&self.config)?;
        json_value::item(profile, "run")
    }

    fn model_setting(&self, key: &str) -> Result<Value> {
        let models = self.models()?;
        let value = json_value::item(models, key)?;
        Ok(value.clone())
    }

    fn run_switch(&self, key: &str, default: bool) -> Result<bool> {
        let run_config = self.run_config()?;
        let found = json_value::get(run_config, key)?;
        let switched_on = match found {
            Some(value) => json_value::truthy(Some(value)),
            None => default,
        };
        Ok(switched_on)
    }

    fn say(&self, text: &str) {
        progress::say(text);
    }

    /// Child sessions also get the full set of shield hooks when claude-shield is not installed.
    fn headless_settings(&self) -> Result<String> {
        let binary = running_binary()?;
        let base_command = settings_file::hook_command(&binary, "");
        let budget_command = settings_file::hook_command(&binary, "budget");
        let budget_hook = json!({"type": "command", "command": budget_command, "timeout": BUDGET_HOOK_TIMEOUT});
        let mut holder = Map::new();
        holder.insert("hooks".to_string(), json!({"PreToolUse": [{"hooks": [budget_hook]}]}));
        // Fable can bill usage credits, and -p bills it without asking. An empty value falls
        // back to Opus; no value turns the advisor off.
        holder.insert("advisorModel".to_string(), json!(""));
        let user_settings = user_settings();
        let shield_events = settings_file::shield_events(&user_settings);
        let installed = !shield_events.is_empty();
        if !installed {
            let guards = json_value::item(&self.config, "guards")?;
            let noise_setting = json_value::get(guards, "noise_guard")?;
            let noise_wanted = noise_setting != Some(&Value::from("off"));
            let rtk_present = settings_file::has_rtk_hook(&user_settings);
            let noise_guard = noise_wanted && !rtk_present;
            settings_file::add_shield_hooks(&mut holder, &base_command, noise_guard)?;
        }
        Ok(inline_json(&Value::Object(holder)))
    }

    /// A live session gets its prompt on stdin, so none follows `-p`.
    fn claude_arguments(&self, request: &Request, mode: &Value, settings: String, live: bool) -> Result<Vec<String>> {
        let model = argument_text(&request.model, STEP_MODEL)?;
        let mode_text = argument_text(mode, "\"run\".\"permission_mode\" in config.json")?;
        let user_settings = user_settings();
        let variable = |name: &str| session_variable(&user_settings, name);
        let session_model = model_for_mode(&model, &mode_text, variable);
        let mut args = vec!["-p".to_string()];
        if live {
            args.extend(dialogue::ARGUMENTS.map(String::from));
        } else {
            args.push(request.prompt.clone());
        }
        args.extend([
            "--model".to_string(),
            session_model,
            "--effort".to_string(),
            argument_text(&request.effort, "the effort of this step in config.json")?,
            "--permission-mode".to_string(),
            mode_text,
            // Events as they happen, so the run can show what the session is doing.
            "--output-format".to_string(),
            "stream-json".to_string(),
            // Claude Code refuses stream-json in print mode without it.
            "--verbose".to_string(),
            "--exclude-dynamic-system-prompt-sections".to_string(),
            "--settings".to_string(),
            settings,
        ]);
        if let Some(session_id) = &request.resume {
            args.push("--resume".to_string());
            args.push(session_id.clone());
        }
        // Last, because the option takes every argument after it.
        if !request.allowed_tools.is_empty() {
            args.push("--allowedTools".to_string());
            args.extend(request.allowed_tools.iter().cloned());
        }
        Ok(args)
    }

    fn permission_mode(&self, request: &Request) -> Result<Value> {
        if let Some(mode) = &request.permission_mode {
            return Ok(Value::from(mode.as_str()));
        }
        let run_config = self.run_config()?;
        let configured = json_value::item(run_config, "permission_mode")?;
        Ok(configured.clone())
    }

    /// A session runs live, with the owner's typing line under it, only on the rail, with the
    /// owner at a terminal, no piped input, and a claude that has not refused the live options.
    /// Whether the owner also answers its questions is `--yes`'s call, apart from this.
    fn runs_live(&self, request: &Request) -> bool {
        let on_rail = progress::is_open();
        let owner_there = io::stdin().is_terminal();
        let input_free = request.stdin_text.is_empty();
        let claude_can = !self.old_claude;
        on_rail && owner_there && input_free && claude_can
    }

    /// A claude that refuses the live options exits before its `init` event; it runs again as
    /// `-p`, and so does every later session of the run.
    fn run_session(&mut self, claude: &Path, request: &Request, mode: &Value, settings: String) -> Result<Completed> {
        let live = self.runs_live(request);
        if !live {
            let args = self.claude_arguments(request, mode, settings, false)?;
            return run_child(claude, &args, &self.root, &request.stdin_text);
        }
        let args = self.claude_arguments(request, mode, settings.clone(), true)?;
        let mut owner = owner_answer;
        let mut answer: Option<&mut OwnerAnswer<'_>> = None;
        if !self.assume_yes {
            answer = Some(&mut owner);
        }
        let run = run_live(claude, &args, &self.root, &request.prompt, answer)?;
        if !refused_live(&run) {
            return Ok(run.completed);
        }
        self.old_claude = true;
        let args = self.claude_arguments(request, mode, settings, false)?;
        run_child(claude, &args, &self.root, &request.stdin_text)
    }

    fn call(&mut self, request: Request) -> Result<Call> {
        let Some(claude) = self.claude.clone() else {
            fail!("{}", hints::claude_missing());
        };
        let mode = self.permission_mode(&request)?;
        let settings = self.headless_settings()?;
        let model_text = json_value::text_of(&request.model);
        let effort_text = json_value::text_of(&request.effort);
        let label = format!("{}: {model_text}, effort {effort_text}", request.phase);
        self.show_position();
        let wait = progress::session(&label);
        // On an error, the drop of `wait` erases its frame before the error is printed.
        let mut completed = self.run_session(&claude, &request, &mode, settings)?;
        let Some(data) = completed.result.take() else {
            wait.done(false);
            let text = failure_text(&completed);
            let result = Call {
                phase: request.phase,
                model: model_text,
                ok: false,
                text,
                session_id: String::new(),
                tokens: 0,
                spend: Spend::default(),
                turns: 0,
                start_tokens: None,
                models: Vec::new(),
            };
            self.calls.push(result.clone());
            return Ok(result);
        };
        let reported_error = data.get("is_error") == Some(&Value::Bool(true));
        let failed = reported_error || !completed.status.success();
        let reported_models = ModelUsage::of_result(&data);
        let models = self.own_models(&request, &reported_models);
        let written = written_tokens(&models);
        wait.finish(!failed, written);
        let text = json_value::field_text_or(data.get("result"), "");
        let session_id = json_value::field_text_or(data.get("session_id"), "");
        let reported = Spend::of_result(&data);
        let spend = self.own_spend(&request, reported);
        self.session_spend.insert(session_id.clone(), reported);
        self.session_models.insert(session_id.clone(), reported_models);
        if let Some(warning) = model_switch_warning(&request.phase, &model_text, &models) {
            progress::warn(&warning);
        }
        let turns_value = data.get("num_turns").and_then(Value::as_i64);
        let num_turns = turns_value.unwrap_or(0);
        let transcript_path = session_transcript(&session_id);
        let tokens = session_context(transcript_path.as_ref());
        let replies = session_replies(transcript_path.as_ref());
        let turns = self.own_replies(&request, replies, num_turns);
        if let Some(total) = replies {
            self.session_replies.insert(session_id.clone(), total);
        }
        let start_tokens = session_baseline(&session_id);
        let result = Call {
            phase: request.phase,
            model: model_text,
            ok: !failed,
            text,
            session_id,
            tokens,
            spend,
            turns,
            start_tokens,
            models,
        };
        self.calls.push(result.clone());
        Ok(result)
    }

    /// Where the run stands, for the row under the next session's live view; only on the rail,
    /// where it shows. A part that cannot be read is left out.
    fn show_position(&self) {
        if !progress::is_open() {
            return;
        }
        let mut parts = Vec::new();
        if let Some(task) = &self.epic_task {
            parts.push(task.clone());
        }
        if let Ok((ticked, still_open)) = memory::plan_steps(&self.root) {
            let total = ticked + still_open;
            if total > 0 {
                parts.push(format!("{ticked} of {total} steps done"));
            }
        }
        if let Some(saved) = self.saved_so_far() {
            parts.push(saved);
        }
        progress::position(&parts);
    }

    fn saved_so_far(&self) -> Option<String> {
        let estimate = self.estimate().ok()?;
        savings::so_far_text(&estimate)
    }

    /// The reported spend, less what the resumed session had already reported: on `--resume`,
    /// claude counts the cost and modelUsage of the whole session (probe of 2026-11-26).
    fn own_spend(&self, request: &Request, reported: Spend) -> Spend {
        let Some(resumed) = &request.resume else {
            return reported;
        };
        let Some(earlier) = self.session_spend.get(resumed) else {
            return reported;
        };
        reported.since(*earlier)
    }

    /// The requests of this call: the transcript's, less those of the resumed session (a resumed
    /// call writes to the same transcript), never more than num_turns, which counts at least one
    /// turn per request. num_turns itself when the transcript gave no count.
    fn own_replies(&self, request: &Request, replies: Option<i64>, num_turns: i64) -> i64 {
        let Some(total) = replies else {
            return num_turns;
        };
        let resumed = request.resume.as_ref();
        let earlier = resumed.and_then(|session| self.session_replies.get(session)).copied().unwrap_or(0);
        let own = (total - earlier).max(0);
        if num_turns > 0 {
            return own.min(num_turns);
        }
        own
    }

    fn own_models(&self, request: &Request, reported: &[ModelUsage]) -> Vec<ModelUsage> {
        let Some(resumed) = &request.resume else {
            return reported.to_vec();
        };
        let Some(earlier) = self.session_models.get(resumed) else {
            return reported.to_vec();
        };
        ModelUsage::since(reported, earlier)
    }

    fn save_run_log(&self, outcome: &str) -> Result<()> {
        let name = format!("{}.json", self.started);
        let log = paths::project_dir(&self.root).join("runs").join(name);
        let calls: Vec<Value> = self.calls.iter().map(Call::to_value).collect();
        let payload = json!({"outcome": outcome, "calls": calls});
        write_json_atomic(&log, &payload)
    }

    /// An open plan or handoff is archived only when the user answers "archive" or `assume_yes` is set;
    /// false when the user declines. A finished plan is archived without a question.
    fn prepare_new_task(&mut self, assume_yes: bool) -> Result<bool> {
        let plan = memory::file(&self.root, memory::PLAN);
        if !system::exists(&plan) {
            return Ok(true);
        }
        let (_ticked, still_open) = memory::plan_steps(&self.root)?;
        let handoff_exists = system::exists(&memory::file(&self.root, memory::HANDOFF));
        let unfinished = still_open > 0 || handoff_exists;
        if unfinished && !assume_yes {
            let plain = format!(
                "An unfinished plan is in .claude-shield/PLAN.md ({still_open} steps open). {ARCHIVE_QUESTION_END}"
            );
            let title = archive_title(still_open);
            let question = RunQuestion { title: &title, hint: ARCHIVE_HINT, plain: &plain };
            let answer = (self.ask)(&question);
            let wants_archive = is_archive_answer(answer.as_deref());
            if !wants_archive {
                self.say("Stopped. Continue the open plan with `claude-shield resume`.");
                return Ok(false);
            }
        }
        let target = memory::archive_task(&self.root, "")?;
        if let Some(target) = target {
            let relative = system::relative_posix(&target, &self.root)?;
            self.say(&format!("Previous task memory archived to {relative}."));
        }
        Ok(true)
    }

    pub fn run(&mut self, task: &str, yes: bool, always_plan: bool) -> Result<i32> {
        self.assume_yes = yes;
        self.check_settings()?;
        if !self.prepare_new_task(yes)? {
            return Ok(EXIT_STOPPED);
        }
        let goes_quick = !always_plan && is_trivial(task);
        if goes_quick {
            self.say("Small task: quick mode, no plan. Use --plan to force a plan.");
            return self.quick(task);
        }
        progress::step(&format!("Plan: {task}"));
        let plan_call = self.plan(task)?;
        if !plan_call.ok {
            return self.fail(&plan_call);
        }
        let review_wanted = self.run_switch("plan_review", true)?;
        self.small_plan = self.plan_is_small()?;
        if review_wanted && self.small_plan {
            self.say("Small plan: no plan review.");
        }
        if review_wanted && !self.small_plan {
            self.review_plan(task)?;
        }
        let approved = self.approve(plan_call, yes)?;
        if !approved {
            self.save_run_log("plan-only")?;
            self.say("Plan kept in .claude-shield/PLAN.md.");
            progress::next("Next: build it later with `claude-shield go`.");
            return Ok(EXIT_STOPPED);
        }
        self.build(task, EXEC_PROMPT)
    }

    /// Ticked steps do not count: the planner ticks its own tests step.
    /// A plan without steps has an unknown size, so it is not small.
    fn plan_is_small(&self) -> Result<bool> {
        let (_ticked, still_open) = memory::plan_steps(&self.root)?;
        Ok((1..=SMALL_PLAN_STEPS).contains(&still_open))
    }

    fn wrap_up_review_model(&self) -> Result<Value> {
        if self.small_plan {
            return self.model_setting("exec_model");
        }
        self.model_setting("review_model")
    }

    /// A failure only prints a warning.
    fn review_plan(&mut self, task: &str) -> Result<()> {
        let prompt = fill(PLAN_REVIEW, "{task}", task);
        let model = self.model_setting("review_model")?;
        let request = Request::new("plan review", prompt, model, Value::from(REVIEW_EFFORT));
        let review_call = self.call(request)?;
        if !review_call.ok {
            let shown = strings::take_chars(&review_call.text, PLAN_REVIEW_WARNING_CHARS);
            progress::warn(&format!("Warning: the plan review failed ({shown}). Continuing without it."));
        }
        Ok(())
    }

    fn plan(&mut self, task: &str) -> Result<Call> {
        let skill = skill_body("shield-plan")?;
        let with_task = skill.replace("$ARGUMENTS", task);
        let prompt = format!("{with_task}\n\n{PLAN_HEADLESS}");
        let model = self.model_setting("plan_model")?;
        let effort = self.model_setting("plan_effort")?;
        let request = Request::new("plan", prompt, model, effort);
        self.call(request)
    }

    /// The plan review is shown with the first version only: after the owner's changes it
    /// reviewed a plan that is gone.
    fn show_plan(&self, plan_call: &Call, with_review: bool) -> Result<()> {
        self.say("");
        let summary = strings::strip(&plan_call.text);
        self.say(text_or(summary, "(no summary returned)"));
        let plan_text = memory::read(&self.root, memory::PLAN)?;
        let review_at = plan_text.find("## Review").filter(|_| with_review);
        if let Some(review_at) = review_at {
            self.say("");
            self.say(strings::strip(&plan_text[review_at..]));
        }
        self.say("");
        self.say("Full plan: .claude-shield/PLAN.md");
        Ok(())
    }

    fn approve(&mut self, plan_call: Call, assume_yes: bool) -> Result<bool> {
        let mut current = plan_call;
        let mut updated = false;
        loop {
            self.show_plan(&current, !updated)?;
            if assume_yes {
                return Ok(true);
            }
            let question = RunQuestion { title: APPROVAL_TITLE, hint: APPROVAL_HINT, plain: APPROVAL_QUESTION };
            let Some(answer) = (self.ask)(&question) else {
                return Ok(false);
            };
            let feedback = strings::strip(&answer);
            let normalized = feedback.to_lowercase();
            if GO_WORDS.contains(&normalized.as_str()) {
                return Ok(true);
            }
            let stops = normalized.is_empty() || QUIT_WORDS.contains(&normalized.as_str());
            if stops {
                return Ok(false);
            }
            self.plan_changes.push(feedback.to_string());
            let prompt = fill(PLAN_FEEDBACK, "{feedback}", feedback);
            let model = self.model_setting("plan_model")?;
            let effort = self.model_setting("plan_effort")?;
            let mut request = Request::new("plan update", prompt, model, effort);
            let has_session = !current.session_id.is_empty();
            if has_session {
                request.resume = Some(current.session_id.clone());
            }
            let revised = self.call(request)?;
            if !revised.ok {
                let shown = strings::take_chars(&revised.text, PLAN_UPDATE_FAILURE_CHARS);
                self.say(&format!("The plan update failed: {shown}"));
                return Ok(false);
            }
            current = revised;
            updated = true;
        }
    }

    fn session_limit(&self) -> Result<i64> {
        let run_config = self.run_config()?;
        let found = json_value::get(run_config, "max_rotations")?;
        let rotations = match found {
            Some(value) => int_of(value, "\"run\".\"max_rotations\" in config.json")?,
            None => DEFAULT_MAX_ROTATIONS,
        };
        Ok(rotations.saturating_add(1))
    }

    fn start_checks(&self) -> Result<Option<BuildChecks>> {
        if !self.run_switch("tests_between_sessions", true)? {
            return Ok(None);
        }
        let checks = BuildChecks::start(&self.root)?;
        Ok(Some(checks))
    }

    fn allowed_checks(&self) -> Result<Vec<String>> {
        if !self.run_switch("allowed_checks", false)? {
            return Ok(Vec::new());
        }
        let repos = checks::repos_of(&self.root)?;
        checks::allowed_rules(&repos)
    }

    /// A done over red tests gets up to MAX_REPAIRS repair sessions, on top of the limit.
    fn build(&mut self, task: &str, first_prompt: &str) -> Result<i32> {
        let mut limit = self.session_limit()?;
        let mut prompt = first_prompt.to_string();
        let handoff = memory::file(&self.root, memory::HANDOFF);
        let mut last_session_id = String::new();
        let mut build_checks = self.start_checks()?;
        let allowed_tools = self.allowed_checks()?;
        let mut checks = Vec::new();
        let mut repairs: usize = 0;
        let mut next_repair = None;
        let mut number: i64 = 0;
        let mut level = StepLevel::Normal;
        while number < limit {
            number += 1;
            let before = memory::mtime(&handoff);
            let (ticked_before, _) = memory::plan_steps(&self.root)?;
            let repair = next_repair.take();
            let phase = session_phase(number, repair);
            let plan_steps = memory::plan_step_list(&self.root)?;
            let plan_marked = plan_steps.iter().any(|step| step.marked);
            let open_steps: Vec<PlanStep> = plan_steps.into_iter().filter(|step| !step.done).collect();
            let steps = session_steps(&open_steps);
            level = next_level(level, repair, &steps);
            let (model_key, effort_key) = level_keys(level);
            let model = self.model_setting(model_key)?;
            let effort = self.model_setting(effort_key)?;
            let mut session_prompt = prompt.clone();
            let other_levels_follow = steps.len() < open_steps.len();
            let bounded = repair.is_none() && other_levels_follow;
            // Levels differ only through marks, so an unmarked plan keeps today's prompt and
            // output.
            if plan_marked {
                let model_name = argument_text(&model, STEP_MODEL)?;
                let line = session_line(number, &model_name, repair, &steps, level);
                progress::step(&line);
                if bounded {
                    let bound = bound_line(&model_name, &steps, level);
                    session_prompt = format!("{prompt}\n{bound}");
                }
            }
            let mut request = Request::new(&phase, session_prompt, model, effort);
            request.allowed_tools = allowed_tools.clone();
            let last = self.call(request)?;
            last_session_id = last.session_id.clone();
            if !last.ok {
                return self.fail(&last);
            }
            if let Some(build_checks) = &mut build_checks {
                let spinner = progress::tests();
                let tested = build_checks.after_session(TEST_TIMEOUT, |check| self.say(&check.line));
                drop(spinner);
                checks = tested?;
            }
            self.refresh_code_map()?;
            let after = memory::mtime(&handoff);
            let handoff_is_new = after.is_some() && after != before;
            let (ticked_after, still_open) = memory::plan_steps(&self.root)?;
            let made_progress = ticked_after > ticked_before;
            let says_done = last.text.contains(DONE_MARKER);
            // A session bounded to its level cannot finish the plan: its done counts as a stop.
            let steps_left_after_bound = bounded && still_open > 0;
            let said_done = says_done && !steps_left_after_bound;
            if handoff_is_new {
                memory::stamp_handoff(&self.root, &line_texts(&checks))?;
                let handoff_text = memory::read(&self.root, memory::HANDOFF)?;
                if let Some(attention) = memory::attention_section(&handoff_text) {
                    let Some(answer) = self.ask_attention(&attention) else {
                        self.save_run_log("needs-user")?;
                        self.say(&resume_hint(&last.session_id));
                        return Ok(EXIT_NEEDS_USER);
                    };
                    prompt = fill(ANSWER_PROMPT, "{answer}", &answer);
                    continue;
                }
            }
            if said_done {
                if still_open > 0 {
                    progress::warn(&format!("Warning: {still_open} steps are still unticked in .claude-shield/PLAN.md."));
                }
                let tests_fail = any_failed(&checks);
                let repairs_left = repairs < MAX_REPAIRS;
                if tests_fail && repairs_left {
                    repairs += 1;
                    limit = limit.saturating_add(1);
                    self.say(&format!("Tests fail after session {number}: starting repair {repairs} of {MAX_REPAIRS}."));
                    prompt = repair_prompt(&checks);
                    next_repair = Some(repairs);
                    continue;
                }
                return self.wrap_up(task, &checks, repairs);
            }
            if handoff_is_new {
                // Its last words are held back as the answer, which a handoff never shows.
                progress::message(&last.text);
                self.say(&format!("Session {number} handed off. Starting a fresh session from the handoff."));
                prompt = ROTATE_PROMPT.to_string();
                continue;
            }
            let keeps_going = made_progress && still_open > 0;
            if keeps_going {
                self.say(&format!("Session {number} ticked steps without a handoff. Starting a fresh session."));
                prompt = continue_prompt(&checks);
                continue;
            }
            self.say("The build stopped without finishing and without a handoff. Its last words:");
            self.say(strings::strip(&last.text));
            self.save_run_log("needs-user")?;
            self.say(&resume_hint(&last.session_id));
            return Ok(EXIT_NEEDS_USER);
        }
        progress::error(&format!("Stopped after {limit} build sessions, the limit in config (run.max_rotations)."));
        self.save_run_log("rotation-limit")?;
        self.say(&resume_hint(&last_session_id));
        Ok(EXIT_NEEDS_USER)
    }

    /// Brings the code map up to date after a build session and waits for it, at most GRAPH_WAIT:
    /// otherwise the next session or the final review would explore with a map of the old code.
    fn refresh_code_map(&self) -> Result<()> {
        let locks = project::refresh_graphs_after_session(&self.root, &self.config)?;
        let ready = project::wait_for_graph_jobs(&locks, GRAPH_WAIT);
        if !ready {
            self.say("The code map is still being updated; the next session starts without waiting for it.");
        }
        Ok(())
    }

    fn ask_attention(&self, section: &str) -> Option<String> {
        self.say("");
        self.say("The build needs you:");
        self.say(section);
        let question = RunQuestion { title: ATTENTION_TITLE, hint: ATTENTION_HINT, plain: ATTENTION_QUESTION };
        let answer = (self.ask)(&question)?;
        let stripped = strings::strip(&answer);
        let lowered = stripped.to_lowercase();
        if QUIT_WORDS.contains(&lowered.as_str()) {
            return None;
        }
        Some(stripped.to_string())
    }

    pub fn quick(&mut self, task: &str) -> Result<i32> {
        self.check_settings()?;
        let prompt = format!("{task}{QUICK_SUFFIX}");
        let model = self.model_setting("quick_model")?;
        let effort = self.model_setting("quick_effort")?;
        let request = Request::new("quick", prompt, model, effort);
        let result = self.call(request)?;
        if !result.ok {
            return self.fail(&result);
        }
        self.say(strings::strip(&result.text));
        self.task_end = TaskEnd::Green;
        if let Some(label) = &self.epic_task {
            self.say(&format!("{label} done (quick mode)."));
        }
        self.save_run_log("quick")?;
        self.say(&self.totals());
        self.report_savings();
        Ok(EXIT_OK)
    }

    fn wrap_up(&mut self, task: &str, checks: &[CheckResult], repairs: usize) -> Result<i32> {
        let tests_fail = any_failed(checks);
        self.task_end = TaskEnd::Green;
        if tests_fail {
            self.task_end = TaskEnd::Red;
        }
        if let Some(label) = self.epic_task.clone() {
            return self.wrap_up_epic_task(&label, checks, repairs);
        }
        let mut review = None;
        if self.run_switch("final_review", true)? {
            let model = self.wrap_up_review_model()?;
            review = self.final_review(task, model, checks)?;
        }
        let done = self.build_result("Result: done", checks, repairs);
        match &review {
            None => self.say(&format!("{done}. No final review ran.")),
            Some(_) => self.say(&format!("{done}. Final review below.")),
        }
        if tests_fail {
            self.say(&line_texts(checks).join("\n"));
        }
        if let Some(review) = review {
            self.say("");
            self.say(strings::strip(&review));
        }
        self.show_decisions()?;
        self.say(&self.totals());
        self.save_run_log("done")?;
        self.report_savings();
        progress::next(WRAP_UP_NEXT);
        Ok(EXIT_OK)
    }

    /// The final review, the decisions and the next step wait for the end of the epic.
    fn wrap_up_epic_task(&mut self, label: &str, checks: &[CheckResult], repairs: usize) -> Result<i32> {
        let lead = format!("{label} done");
        let done = self.build_result(&lead, checks, repairs);
        self.say(&format!("{done}."));
        if any_failed(checks) {
            self.say(&line_texts(checks).join("\n"));
        }
        self.say(&self.totals());
        self.save_run_log("done")?;
        self.report_savings();
        Ok(EXIT_OK)
    }

    fn build_result(&self, lead: &str, checks: &[CheckResult], repairs: usize) -> String {
        let build_calls = self.calls.iter().filter(|call| call.phase.starts_with("build"));
        let build_sessions = build_calls.count();
        let sessions = counted(build_sessions, "build session");
        let mut done = format!("{lead} in {sessions}");
        let tests_fail = any_failed(checks);
        if tests_fail {
            done.push_str(", but tests fail");
        }
        let repairs_failed = tests_fail && repairs > 0;
        if repairs_failed {
            let repair_sessions = counted(repairs, "repair session");
            done.push_str(&format!(" after {repair_sessions}"));
        }
        done
    }

    fn show_decisions(&self) -> Result<()> {
        let text = memory::read(&self.root, memory::DECISIONS)?;
        let decisions = strings::strip(&text);
        self.say("");
        self.say("Decisions (.claude-shield/DECISIONS.md):");
        self.say(text_or(decisions, "(none recorded)"));
        self.say("");
        Ok(())
    }

    fn run_calls(&self) -> Vec<RunCall> {
        let mut calls = Vec::new();
        for call in &self.calls {
            let run_call = RunCall {
                phase: call.phase.clone(),
                requested_model: call.model.clone(),
                session_id: call.session_id.clone(),
                tokens: call.tokens,
                turns: call.turns,
                start_tokens: call.start_tokens,
                models: call.models.clone(),
            };
            calls.push(run_call);
        }
        calls
    }

    fn estimate(&self) -> Result<Estimate> {
        let calls = self.run_calls();
        let sources = window::read_sources(&self.config, &self.root)?;
        let fresh = savings::fresh_sessions(&calls, &sources);
        let manifest = read_json_or(&paths::manifest_path(), Value::Null);
        let settings = read_json_or(&paths::settings_path(), Value::Null);
        let setting = savings::baseline_setting(&manifest, &settings);
        let baseline = savings::baseline_of(setting.as_ref());
        let cheaper = baseline.map(|baseline| savings::cheaper_models(&calls, &baseline));
        let mut spent = 0.0;
        for call in &self.calls {
            spent += call.spend.cost;
        }
        Ok(Estimate { spent, fresh, cheaper })
    }

    /// The run is already done: a failure here is said in one line and never changes its outcome.
    fn report_savings(&self) {
        let estimate = match self.estimate() {
            Ok(estimate) => estimate,
            Err(error) => {
                self.say(&format!("Savings not estimated: {error}"));
                return;
            }
        };
        self.say(&savings::run_text(&estimate));
        if let Err(error) = savings::record(&estimate, &self.root) {
            self.say(&format!("Savings not added to the ledger: {error}"));
        }
    }

    fn totals(&self) -> String {
        let mut lines = vec![SPEND_HEADER.to_string()];
        let mut total = Spend::default();
        for call in &self.calls {
            let call_text = spend_text(&call.spend);
            lines.push(format!("- {}: {call_text}", call.phase));
            total = total.plus(call.spend);
        }
        let total_text = spend_text(&total);
        lines.push(format!("Total: {total_text} at API prices."));
        lines.join("\n")
    }

    fn fail(&self, call: &Call) -> Result<i32> {
        progress::error(&format!("Stopped: the {} step failed.", call.phase));
        let stripped = strings::strip(&call.text);
        self.say(strings::take_chars(stripped, FAILURE_TEXT_CHARS));
        self.save_run_log("error")?;
        self.say(&resume_hint(&call.session_id));
        Ok(EXIT_ERROR)
    }

    pub fn gather_changes(&self) -> Result<Option<String>> {
        gather_changes(&self.root)
    }

    fn final_review(&mut self, task: &str, model: Value, checks: &[CheckResult]) -> Result<Option<String>> {
        let Some(changes) = self.gather_changes()? else {
            return Ok(None);
        };
        let mut prompt = fill(FINAL_REVIEW, "{task}", task);
        if !self.plan_changes.is_empty() {
            let changes = self.plan_changes.join("\n- ");
            prompt.push_str(&format!("{OWNER_CHANGES}- {changes}"));
        }
        let mut request = Request::new("final review", prompt, model, Value::from(REVIEW_EFFORT));
        request.permission_mode = Some("plan".to_string());
        request.stdin_text = review_input(checks, changes);
        let result = self.call(request)?;
        if !result.ok {
            let shown = strings::take_chars(&result.text, FINAL_REVIEW_FAILURE_CHARS);
            return Ok(Some(format!("The final review failed: {shown}")));
        }
        Ok(Some(result.text))
    }

    pub fn go(&mut self) -> Result<i32> {
        self.check_settings()?;
        let plan = memory::file(&self.root, memory::PLAN);
        if !system::exists(&plan) {
            self.say("No plan found: .claude-shield/PLAN.md is missing.");
            progress::next("Next: start with `claude-shield run \"<task>\"`.");
            return Ok(EXIT_ERROR);
        }
        let task = memory::plan_title(&self.root)?;
        self.small_plan = self.plan_is_small()?;
        self.build(&task, EXEC_PROMPT)
    }

    pub fn resume(&mut self) -> Result<i32> {
        self.check_settings()?;
        self.small_plan = false;
        let task = memory::plan_title(&self.root)?;
        let handoff = memory::file(&self.root, memory::HANDOFF);
        if system::exists(&handoff) {
            return self.build(&task, ROTATE_PROMPT);
        }
        let (_ticked, still_open) = memory::plan_steps(&self.root)?;
        if still_open > 0 {
            return self.build(&task, CONTINUE_PROMPT);
        }
        self.say("Nothing to resume: no handoff and no open plan step in .claude-shield/.");
        Ok(EXIT_OK)
    }

    /// The task memory the EPIC_TASK.md marker names is continued, or closed when its plan is done;
    /// other task memory is archived as for any new task.
    fn run_epic_task(&mut self, task: &str, yes: bool) -> Result<i32> {
        // `run` sets it too, but a task continued from its handoff goes to `resume` instead.
        self.assume_yes = yes;
        let marker = memory::epic_task_marker(&self.root)?;
        let marker_names_task = marker.as_deref() == Some(task);
        if marker_names_task {
            match memory::task_memory(&self.root)? {
                memory::TaskMemory::Unfinished => {
                    self.say("Continuing this task from its plan and handoff.");
                    return self.resume();
                }
                memory::TaskMemory::Finished => return self.close_epic_task(),
                memory::TaskMemory::Empty => {}
            }
        }
        if !self.prepare_new_task(yes)? {
            return Ok(EXIT_STOPPED);
        }
        memory::write_epic_task(&self.root, task)?;
        self.run(task, yes, false)
    }

    /// A task whose plan was done before this run, which may have stopped before its own tests
    /// (a failed repair session, Ctrl-C): the tests of the uncommitted repos decide. Green closes
    /// it; red stops the epic again with the red lines.
    fn close_epic_task(&mut self) -> Result<i32> {
        self.say("Its plan is done: testing it before closing it.");
        let mut lines = Vec::new();
        if self.run_switch("tests_between_sessions", true)? {
            let spinner = progress::tests();
            let tested = checks::test_uncommitted_repos(&self.root, TEST_TIMEOUT);
            drop(spinner);
            lines = tested?;
        }
        if any_failed(&lines) {
            self.say(&line_texts(&lines).join("\n"));
            self.task_end = TaskEnd::Red;
            return Ok(EXIT_NEEDS_USER);
        }
        self.task_end = TaskEnd::Green;
        Ok(EXIT_OK)
    }

    fn end_epic(&mut self, total: usize) -> Result<i32> {
        self.say("");
        self.say(&format!("Result: all {total} open tasks done."));
        if self.run_switch("final_review", true)? {
            let title = memory::epic_title(&self.root)?;
            let review_task = title.unwrap_or_else(|| EPIC_REVIEW_FALLBACK.to_string());
            let model = self.model_setting("review_model")?;
            let review = self.final_review(&review_task, model, &[])?;
            if let Some(review) = review {
                self.say("");
                self.say(strings::strip(&review));
            }
        }
        self.show_decisions()?;
        self.say(&self.epic_total());
        progress::next(EPIC_NEXT);
        Ok(EXIT_OK)
    }

    fn epic_total(&self) -> String {
        let mut total = Spend::default();
        for call in &self.calls {
            total = total.plus(call.spend);
        }
        let total_text = spend_text(&total);
        format!("Epic total: {total_text} at API prices.")
    }

    pub fn ship(&mut self) -> Result<i32> {
        self.check_settings()?;
        let model = self.model_setting("review_model")?;
        let Some(review) = self.final_review(SHIP_TASK, model, &[])? else {
            self.say("Result: nothing to review. The working tree has no changes.");
            return Ok(EXIT_OK);
        };
        self.say("Result: local review done.");
        self.say("");
        self.say(strings::strip(&review));
        self.say("");
        self.say(&self.totals());
        progress::next("Next: fix what matters, then type /ship in Claude to commit, push and open the pull request.");
        Ok(EXIT_OK)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;
    use crate::testing::TempDir;

    fn usage_of(model: &str) -> ModelUsage {
        ModelUsage {
            model: model.to_string(),
            input: 0,
            output: 0,
            cache_write_5m: 0,
            cache_write_1h: 0,
            cache_read: 0,
            cost: 0.0,
            context_window: 0,
        }
    }

    #[test]
    fn a_missing_family_is_the_only_model_switch() {
        let sonnet = [usage_of("claude-sonnet-5-5")];
        let warning = model_switch_warning("final review", "haiku", &sonnet).unwrap();
        assert_eq!(warning, "Warning: the final review step asked for haiku but Claude Code ran claude-sonnet-5-5; its cost is that model's.");
        let with_helper = [usage_of("claude-opus-5-5"), usage_of("claude-haiku-5-5")];
        assert_eq!(model_switch_warning("plan", "opus", &with_helper), None);
        assert_eq!(model_switch_warning("plan", "claude-opus-5-5", &with_helper), None);
        assert_eq!(model_switch_warning("plan", "opusplan", &sonnet), None);
        assert_eq!(model_switch_warning("plan", "default", &sonnet), None);
        assert_eq!(model_switch_warning("plan", "haiku", &[]), None);
    }

    fn no_variable(_name: &str) -> Option<String> {
        None
    }

    fn set(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |name| {
            let found = pairs.iter().find(|(key, _)| *key == name);
            found.map(|(_, value)| value.to_string())
        }
    }

    #[test]
    fn only_a_plan_mode_haiku_gets_its_full_id() {
        let haiku_id = savings::alias_target("haiku").unwrap();
        assert!(haiku_id.starts_with("claude-haiku-"), "{haiku_id}");
        assert_eq!(model_for_mode("haiku", "plan", no_variable), haiku_id);
        assert_eq!(model_for_mode(" Haiku ", "plan", no_variable), haiku_id);
        assert_eq!(model_for_mode("haiku", "auto", no_variable), "haiku");
        assert_eq!(model_for_mode("opus", "plan", no_variable), "opus");
        assert_eq!(model_for_mode("opusplan", "plan", no_variable), "opusplan");
        assert_eq!(model_for_mode("claude-haiku-4-5", "plan", no_variable), "claude-haiku-4-5");
    }

    #[test]
    fn a_plan_mode_haiku_follows_the_users_haiku_and_provider() {
        let own = set(&[("ANTHROPIC_DEFAULT_HAIKU_MODEL", " my-haiku "), ("CLAUDE_CODE_USE_BEDROCK", "1")]);
        assert_eq!(model_for_mode("haiku", "plan", own), "my-haiku");
        assert_eq!(model_for_mode("haiku", "plan", set(&[("CLAUDE_CODE_USE_BEDROCK", "1")])), "haiku");
        assert_eq!(model_for_mode("haiku", "plan", set(&[("CLAUDE_CODE_USE_VERTEX", "True")])), "haiku");
        assert_eq!(model_for_mode("haiku", "plan", set(&[("CLAUDE_CODE_USE_FOUNDRY", "on")])), "haiku");
        let haiku_id = savings::alias_target("haiku").unwrap();
        assert_eq!(model_for_mode("haiku", "plan", set(&[("CLAUDE_CODE_USE_BEDROCK", "0")])), haiku_id);
        assert_eq!(model_for_mode("haiku", "plan", set(&[("ANTHROPIC_DEFAULT_HAIKU_MODEL", " ")])), haiku_id);
    }

    #[test]
    fn the_settings_env_comes_before_the_process_env() {
        // PATH is set in every test process, so it is in both places here.
        let process_path = std::env::var("PATH").ok();
        assert!(process_path.is_some(), "the test needs PATH in its environment");
        let settings = json!({"env": {"PATH": "from settings", "CLAUDE_SHIELD_TEST_ONLY_IN_SETTINGS": "only here"}});
        let settings = settings.as_object().unwrap();
        let path = session_variable(settings, "PATH");
        assert_eq!(path.as_deref(), Some("from settings"));
        let only_in_settings = session_variable(settings, "CLAUDE_SHIELD_TEST_ONLY_IN_SETTINGS");
        assert_eq!(only_in_settings.as_deref(), Some("only here"));
        let no_settings = Map::new();
        let path_without_settings = session_variable(&no_settings, "PATH");
        assert_eq!(path_without_settings, process_path);
        assert_eq!(session_variable(settings, "CLAUDE_SHIELD_TEST_NOWHERE"), None);
    }

    #[test]
    fn a_value_that_is_no_whole_number_names_its_place() {
        let place = "\"run\".\"max_rotations\" in config.json";
        assert_eq!(int_of(&json!(" 6 "), place).unwrap(), 6);
        assert_eq!(int_of(&json!(6.9), place).unwrap(), 6);
        let text = int_of(&json!("six"), place).unwrap_err();
        assert_eq!(text.to_string(), "\"run\".\"max_rotations\" in config.json should be a whole number, found \"six\".");
        let list = int_of(&json!([6]), place).unwrap_err();
        assert_eq!(list.to_string(), "\"run\".\"max_rotations\" in config.json should be a whole number, found an array.");
        let model = argument_text(&json!(null), STEP_MODEL).unwrap_err();
        assert_eq!(model.to_string(), "the model of this step in config.json should be a string, found null.");
    }

    fn git(repo: &Path, args: &[&str]) {
        let output = Command::new("git").arg("-C").arg(repo).args(args).output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "git {args:?} failed: {stderr}");
    }

    fn make_repo(base: &Path, name: &str) -> PathBuf {
        let repo = base.join(name);
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        fs::write(repo.join("README.md"), "demo\n").unwrap();
        git(&repo, &["add", "-A"]);
        let identity = ["-c", "user.name=Test", "-c", "user.email=test@example.com"];
        let quiet = ["-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"];
        let commit = ["commit", "-q", "-m", "init"];
        let mut args = identity.to_vec();
        args.extend(quiet);
        args.extend(commit);
        git(&repo, &args);
        repo
    }

    struct Workspace {
        _dir: TempDir,
        work: PathBuf,
    }

    fn workspace() -> Workspace {
        let dir = TempDir::new();
        let work = dir.path().join("work");
        let api = make_repo(dir.path(), "work/api");
        let web = make_repo(dir.path(), "work/web");
        make_repo(dir.path(), "work/docs");
        fs::write(api.join("README.md"), "api changed\n").unwrap();
        fs::write(web.join("page.ts"), "export const page = 1\n").unwrap();
        Workspace { _dir: dir, work }
    }

    #[test]
    fn review_reads_every_changed_repo_under_its_name() {
        let workspace = workspace();
        let runner = Orchestrator::new(workspace.work.clone(), config::load_defaults().unwrap());
        let changes = runner.gather_changes().unwrap().unwrap();
        assert!(changes.contains("=== repo api/ ==="), "{changes}");
        assert!(changes.contains("+api changed"), "{changes}");
        assert!(changes.contains("=== repo web/ ==="), "{changes}");
        assert!(changes.contains("--- new file: page.ts"), "{changes}");
        assert!(!changes.contains("=== repo docs/"), "{changes}");
    }

    #[test]
    fn review_says_when_the_scan_hit_its_cap() {
        let workspace = workspace();
        for index in 0..20 {
            let fake_repo = workspace.work.join(format!("z{index:02}"));
            fs::create_dir_all(fake_repo.join(".git")).unwrap();
        }
        let mut budget = new_review_budget();
        let changes = workspace_changes(&workspace.work, &mut budget).unwrap();
        assert!(changes.contains("=== repo api/ ==="), "{changes}");
        assert!(changes.ends_with("[Only the first 20 git repos below this folder were checked.]"), "{changes}");
    }

    #[test]
    fn repos_share_one_size_budget() {
        let workspace = workspace();
        let mut budget = ReviewBudget { diff: 50, untracked: 0 };
        let changes = workspace_changes(&workspace.work, &mut budget).unwrap();
        assert_eq!(budget.diff, 0);
        assert!(changes.contains("[diff cut by claude-shield. Not shown whole: README.md."), "{changes}");
        assert!(changes.contains("[new file page.ts not shown: size limit]"), "{changes}");
        assert!(!changes.contains("+api changed"), "{changes}");
    }

    const DIFF_A: &str = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1 @@\n-old\n+new\n";
    const DIFF_B: &str = "diff --git a/src/b.rs b/src/b.rs\n--- a/src/b.rs\n+++ b/src/b.rs\n@@ -1 +1 @@\n-old b\n+new b\n";
    const DIFF_C: &str = "diff --git \"a/docs/c d.md\" \"b/docs/c d.md\"\n@@ -1 +1 @@\n-x\n+y\n";

    #[test]
    fn a_cut_diff_names_the_files_the_review_did_not_see_whole() {
        let diff = format!("{DIFF_A}{DIFF_B}{DIFF_C}");
        let inside_b = DIFF_A.chars().count() + 10;
        let mut budget = ReviewBudget { diff: inside_b, untracked: 0 };
        let cut = cut_diff(&diff, &mut budget);
        assert!(cut.starts_with(DIFF_A), "{cut}");
        let note = "[diff cut by claude-shield. Not shown whole: src/b.rs, docs/c d.md. \
                    Run `git diff HEAD -- <file>` to read their changes.]\n";
        assert!(cut.ends_with(note), "{cut}");
        let at_b = DIFF_A.chars().count();
        let mut budget = ReviewBudget { diff: at_b, untracked: 0 };
        let cut = cut_diff(&diff, &mut budget);
        assert!(cut.contains("Not shown whole: src/b.rs, docs/c d.md."), "{cut}");
    }

    #[test]
    fn a_new_file_cut_to_its_limit_says_so() {
        let dir = TempDir::new();
        let repo = make_repo(dir.path(), "repo");
        let long = "x".repeat(UNTRACKED_FILE_LIMIT_CHARS + 5);
        fs::write(repo.join("big.txt"), &long).unwrap();
        let mut budget = new_review_budget();
        let chunks = new_file_chunks(&repo, &mut budget).unwrap().join("");
        let note = format!("[new file big.txt cut at {UNTRACKED_FILE_LIMIT_CHARS} characters: read the rest with the Read tool]");
        assert!(chunks.contains(&note), "{}", strings::take_chars(&chunks, 200));
    }

    fn result_of(text: &str) -> Map<String, Value> {
        let value: Value = serde_json::from_str(text).unwrap();
        value.as_object().unwrap().clone()
    }

    #[test]
    fn a_resume_without_model_usage_keeps_its_tokens_and_subtracts_the_cost() {
        let first = result_of(r#"{"usage": {"input_tokens": 100, "cache_read_input_tokens": 5000}, "total_cost_usd": 1.0}"#);
        let resumed = result_of(r#"{"usage": {"input_tokens": 40, "cache_read_input_tokens": 6000}, "total_cost_usd": 1.25}"#);
        let earlier = Spend::of_result(&first);
        let own = Spend::of_result(&resumed).since(earlier);
        assert_eq!((own.new_tokens, own.cache_reads, own.cost), (40, 6000, 0.25));
    }

    #[test]
    fn models_are_parsed_with_the_cache_write_split() {
        let text = r#"{"modelUsage": {"m": {"inputTokens": 2, "outputTokens": 4, "cacheReadInputTokens": 24494, "cacheCreationInputTokens": 39281, "costUSD": 0.5, "contextWindow": 1000000, "cacheCreationEphemeral5mInputTokens": 1, "cacheCreationEphemeral1hInputTokens": 39280}}}"#;
        let models = ModelUsage::of_result(&result_of(text));
        let expected = ModelUsage {
            model: "m".to_string(),
            input: 2,
            output: 4,
            cache_write_5m: 1,
            cache_write_1h: 39280,
            cache_read: 24494,
            cost: 0.5,
            context_window: 1000000,
        };
        assert_eq!(models, vec![expected]);
    }

    #[test]
    fn without_the_split_all_cache_writes_count_as_5m() {
        let text = r#"{"modelUsage": {"m": {"cacheCreationInputTokens": 700}}}"#;
        let models = ModelUsage::of_result(&result_of(text));
        assert_eq!((models[0].cache_write_5m, models[0].cache_write_1h), (700, 0));
        assert_eq!((models[0].cost, models[0].context_window), (0.0, 0));
    }

    #[test]
    fn a_result_without_model_usage_has_no_models() {
        assert!(ModelUsage::of_result(&result_of("{}")).is_empty());
    }

    #[test]
    fn only_a_result_that_is_no_error_says_the_last_words() {
        let ok = Stream { result: Some(result_of(r#"{"is_error": false, "result": "Done."}"#)), other: String::new() };
        assert!(answered(&ok));
        let failed = Stream { result: Some(result_of(r#"{"is_error": true, "result": "API Error"}"#)), other: String::new() };
        assert!(!answered(&failed));
        assert!(!answered(&Stream::default()));
    }

    #[test]
    fn a_resumed_call_subtracts_each_model_and_keeps_a_new_one_whole() {
        let first = result_of(r#"{"modelUsage": {"a": {"inputTokens": 10, "cacheReadInputTokens": 100, "costUSD": 1.0}}}"#);
        let second = result_of(r#"{"modelUsage": {"a": {"inputTokens": 15, "cacheReadInputTokens": 130, "costUSD": 1.5, "contextWindow": 200}, "b": {"inputTokens": 7}}}"#);
        let earlier = ModelUsage::of_result(&first);
        let own = ModelUsage::since(&ModelUsage::of_result(&second), &earlier);
        assert_eq!((own[0].input, own[0].cache_read, own[0].cost, own[0].context_window), (5, 30, 0.5, 200));
        assert_eq!((own[1].model.as_str(), own[1].input), ("b", 7));
    }

    #[test]
    fn num_turns_is_read_and_missing_is_0() {
        let with_turns = Value::Object(result_of(r#"{"num_turns": 3}"#));
        let without = Value::Object(result_of("{}"));
        assert_eq!(token_field(&with_turns, "num_turns"), 3);
        assert_eq!(token_field(&without, "num_turns"), 0);
    }

    #[test]
    fn model_usage_adds_up_every_model() {
        let both = r#"{"modelUsage": {"a": {"inputTokens": 1, "outputTokens": 2, "cacheCreationInputTokens": 3, "cacheReadInputTokens": 10}, "b": {"inputTokens": 4, "cacheReadInputTokens": 20}}}"#;
        let spend = Spend::of_result(&result_of(both));
        assert_eq!((spend.new_tokens, spend.cache_reads), (10, 30));
        assert_eq!(spend_text(&spend), "10 new, 30 cache reads, $0.00");
    }

    /// A claude that logs each line it reads, asks a question, asks for a refused tool, sends an
    /// unknown request, then a result, and logs whether its stdin closed after it.
    const ASKING_CLAUDE: &str = r#"#!/bin/sh
log="$1"
shift
read -r line; printf '%s\n' "$line" >> "$log"
read -r line; printf '%s\n' "$line" >> "$log"
echo '{"type":"system","subtype":"init","session_id":"s","tools":["AskUserQuestion"]}'
echo '{"type":"control_request","request_id":"r-1","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","input":{"questions":[{"question":"Which color?","header":"Color","options":[{"label":"red"},{"label":"blue"}],"multiSelect":false}]}}}'
read -r line; printf '%s\n' "$line" >> "$log"
echo '{"type":"control_request","request_id":"r-2","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"git push"}}}'
read -r line; printf '%s\n' "$line" >> "$log"
echo '{"type":"control_request","request_id":"r-3","request":{"subtype":"mcp_message"}}'
read -r line; printf '%s\n' "$line" >> "$log"
echo '{"type":"result","subtype":"success","is_error":false,"result":"Blue it is.","session_id":"s"}'
if read -r line; then printf 'open: %s\n' "$line" >> "$log"; fi
echo closed >> "$log"
"#;

    fn fake_claude(dir: &Path, text: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("claude");
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// Runs `run_live` on its own thread, so a stdin left open fails the test instead of hanging it.
    fn live_run(program: PathBuf, args: Vec<String>, cwd: PathBuf, typed: &'static str) -> (LiveRun, Vec<Question>) {
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let mut asked = Vec::new();
            let mut answer = |question: &Question, place: &str| {
                assert_eq!(place, "");
                asked.push(question.clone());
                dialogue::answer_of(question, typed)
            };
            let run = run_live(&program, &args, &cwd, "fix the toggle", Some(&mut answer)).unwrap();
            let _ = sender.send((run, asked));
        });
        receiver.recv_timeout(Duration::from_secs(30)).expect("the live session never ended")
    }

    fn logged(path: &Path) -> Vec<Value> {
        let text = fs::read_to_string(path).unwrap();
        let mut lines = Vec::new();
        for line in text.lines() {
            let parsed = serde_json::from_str(line).unwrap_or_else(|_| Value::from(line));
            lines.push(parsed);
        }
        lines
    }

    #[test]
    fn a_live_session_gets_its_prompt_and_its_answers_on_stdin() {
        let dir = TempDir::new();
        let claude = fake_claude(dir.path(), ASKING_CLAUDE);
        let log = dir.path().join("stdin.log");
        let args = vec![log.to_string_lossy().to_string()];
        let (run, asked) = live_run(claude, args, dir.path().to_path_buf(), "2");
        assert!(run.started);
        assert!(run.completed.status.success());
        let result = run.completed.result.unwrap();
        assert_eq!(result["result"], "Blue it is.");
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].header, "Color");
        let lines = logged(&log);
        assert_eq!(lines.len(), 6, "{lines:?}");
        assert_eq!(lines[0]["request"]["subtype"], "initialize");
        assert_eq!(lines[1]["message"]["content"][0]["text"], "fix the toggle");
        let allowed = &lines[2]["response"];
        assert_eq!(allowed["request_id"], "r-1");
        assert_eq!(allowed["response"]["behavior"], "allow");
        assert_eq!(allowed["response"]["updatedInput"]["answers"]["Which color?"], "blue");
        let denied = &lines[3]["response"];
        assert_eq!(denied["request_id"], "r-2");
        assert_eq!(denied["response"]["behavior"], "deny");
        assert_eq!(lines[4]["response"]["subtype"], "error");
        assert_eq!(lines[4]["response"]["request_id"], "r-3");
        assert_eq!(lines[5], "closed");
    }

    #[test]
    fn a_question_left_unanswered_is_denied() {
        let dir = TempDir::new();
        let claude = fake_claude(dir.path(), ASKING_CLAUDE);
        let log = dir.path().join("stdin.log");
        let args = vec![log.to_string_lossy().to_string()];
        let (_, asked) = live_run(claude, args, dir.path().to_path_buf(), "   ");
        assert_eq!(asked.len(), 1);
        let lines = logged(&log);
        let decision = &lines[2]["response"]["response"];
        assert_eq!(decision["behavior"], "deny");
        assert_eq!(decision["message"], NO_ANSWER);
    }

    /// A claude that logs whether the run says the owner answers, asks one question, logs the
    /// reply, then ends.
    const YES_RUN_CLAUDE: &str = r#"#!/bin/sh
log="$1"
shift
printf 'live: %s\n' "${CLAUDE_SHIELD_LIVE_QUESTIONS:-unset}" >> "$log"
read -r line
read -r line
echo '{"type":"system","subtype":"init","session_id":"s","tools":["AskUserQuestion"]}'
echo '{"type":"control_request","request_id":"r-1","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","input":{"questions":[{"question":"Which color?","header":"Color","options":[{"label":"red"},{"label":"blue"}],"multiSelect":false}]}}}'
read -r line; printf '%s\n' "$line" >> "$log"
echo '{"type":"result","subtype":"success","is_error":false,"result":"Picked red.","session_id":"s"}'
"#;

    #[test]
    fn a_question_in_a_yes_run_is_denied_without_waiting() {
        let dir = TempDir::new();
        let claude = fake_claude(dir.path(), YES_RUN_CLAUDE);
        let log = dir.path().join("stdin.log");
        let args = vec![log.to_string_lossy().to_string()];
        let cwd = dir.path().to_path_buf();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let run = run_live(&claude, &args, &cwd, "fix the toggle", None).unwrap();
            let _ = sender.send(run);
        });
        let run = receiver.recv_timeout(Duration::from_secs(30)).expect("the session waited for an answer");
        assert!(run.completed.status.success());
        let lines = logged(&log);
        assert_eq!(lines[0], "live: unset");
        let decision = &lines[1]["response"]["response"];
        assert_eq!(decision["behavior"], "deny");
        assert_eq!(decision["message"], NO_ANSWER);
    }

    /// A claude that logs whether TokenEconomizer is turned off for it, reads the two lines a live
    /// session starts with, then ends.
    const TE_CLAUDE: &str = r#"#!/bin/sh
printf 'te: %s\n' "${TE_DISABLE:-unset}" >> "$1"
read -r line
read -r line
echo '{"type":"result","subtype":"success","is_error":false,"result":"Done.","session_id":"s"}'
"#;

    #[test]
    fn a_run_step_starts_with_tokeneconomizer_off() {
        let dir = TempDir::new();
        let claude = fake_claude(dir.path(), TE_CLAUDE);
        let log = dir.path().join("te.log");
        let args = vec![log.to_string_lossy().to_string()];
        let child = run_child(&claude, &args, dir.path(), "").unwrap();
        assert!(child.status.success());
        let cwd = dir.path().to_path_buf();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let run = run_live(&claude, &args, &cwd, "fix the toggle", None).unwrap();
            let _ = sender.send(run);
        });
        let run = receiver.recv_timeout(Duration::from_secs(30)).expect("the live session never ended");
        assert!(run.completed.status.success());
        assert_eq!(fs::read_to_string(&log).unwrap(), "te: 1\nte: 1\n");
    }

    #[test]
    fn a_claude_that_refuses_the_live_options_is_told_apart() {
        let dir = TempDir::new();
        let text = "#!/bin/sh\necho \"error: unknown option '--input-format'\" >&2\nexit 1\n";
        let claude = fake_claude(dir.path(), text);
        let (run, asked) = live_run(claude, Vec::new(), dir.path().to_path_buf(), "1");
        assert!(asked.is_empty());
        assert!(refused_live(&run));
        assert!(run.completed.stderr.contains("unknown option"));
        let started = "#!/bin/sh\necho '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\"}'\nexit 1\n";
        let claude = fake_claude(dir.path(), started);
        let (run, _) = live_run(claude, Vec::new(), dir.path().to_path_buf(), "1");
        assert!(!refused_live(&run));
    }

    fn event_of(text: &str) -> Map<String, Value> {
        serde_json::from_str(text).unwrap()
    }

    /// A tally with a background agent at work.
    fn waiting_tally(root: &Path, now: Instant) -> Tally {
        let mut tally = Tally::default();
        let call = r#"{"type":"assistant","parent_tool_use_id":null,"message":{"id":"m","content":[{"type":"tool_use","id":"a2","name":"Agent","input":{"description":"check","subagent_type":"general-purpose","prompt":"Read.","run_in_background":true}}]}}"#;
        let started = r#"{"type":"system","subtype":"task_started","task_id":"k-a2","tool_use_id":"a2","description":"check","task_type":"local_agent"}"#;
        let returned = r#"{"type":"user","parent_tool_use_id":null,"message":{"content":[{"type":"tool_result","tool_use_id":"a2","content":"Async agent launched"}]}}"#;
        for text in [call, started, returned] {
            tally.take(&event_of(text), root, now);
        }
        assert!(tally.waits_for_background());
        tally
    }

    const SUCCESS: &str = r#"{"type":"result","subtype":"success","is_error":false}"#;

    #[test]
    fn stdin_closes_once_a_result_came_and_no_background_agent_runs() {
        let (input, inputs) = mpsc::channel();
        let (heard, _heard) = mpsc::channel();
        let mut owner = Owner::new(input, heard, Arc::new(Mutex::new(true)));
        let root = Path::new("/work");
        let now = Instant::now();
        let mut tally = waiting_tally(root, now);
        let shell = event_of(r#"{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"k-b","task_type":"local_bash"}]}"#);
        owner.close_when_done(&shell, &tally);
        owner.close_when_done(&event_of(SUCCESS), &tally);
        assert!(inputs.try_recv().is_err(), "closed while an agent runs");
        let notice = event_of(r#"{"type":"system","subtype":"task_notification","task_id":"k-a2","tool_use_id":"a2","status":"completed","summary":"ok"}"#);
        tally.take(&notice, root, now);
        owner.close_when_done(&notice, &tally);
        assert!(matches!(inputs.try_recv(), Ok(Input::Close)));
        owner.close_when_done(&event_of(SUCCESS), &tally);
        assert!(inputs.try_recv().is_err(), "closed twice");
    }

    #[test]
    fn an_error_result_closes_stdin_whatever_still_runs() {
        let (input, inputs) = mpsc::channel();
        let (heard, _heard) = mpsc::channel();
        let mut owner = Owner::new(input, heard, Arc::new(Mutex::new(true)));
        let root = Path::new("/work");
        let tally = waiting_tally(root, Instant::now());
        let failure = event_of(r#"{"type":"result","subtype":"error_during_execution","is_error":true}"#);
        owner.close_when_done(&failure, &tally);
        assert!(matches!(inputs.try_recv(), Ok(Input::Close)));
    }

    fn exited() -> Heard {
        use std::os::unix::process::ExitStatusExt;
        Heard::Exited(Ok(ExitStatus::from_raw(0)))
    }

    #[test]
    fn a_typed_line_reaches_the_session_as_a_user_message() {
        let (input, inputs) = mpsc::channel();
        let (heard, owner_hears) = mpsc::channel();
        let open = Mutex::new(true);
        heard.send(Heard::Typed("also add tests".to_string())).unwrap();
        heard.send(exited()).unwrap();
        let side = OwnerSide { input: &input, open: &open };
        let mut answer = |_: &Question, _: &str| None;
        let waited = owner_turns(&owner_hears, &side, &mut answer);
        assert!(waited.is_some_and(|status| status.is_ok()));
        let Ok(Input::Line(line)) = inputs.try_recv() else {
            panic!("no line went to the session");
        };
        assert_eq!(line, dialogue::user_message("also add tests"));
    }

    #[test]
    fn a_line_typed_after_stdin_closed_is_not_sent() {
        let (input, inputs) = mpsc::channel();
        let (heard, owner_hears) = mpsc::channel();
        let open = Arc::new(Mutex::new(true));
        let mut owner = Owner::new(input.clone(), heard.clone(), Arc::clone(&open));
        owner.close_when_done(&event_of(SUCCESS), &Tally::default());
        assert!(matches!(inputs.try_recv(), Ok(Input::Close)));
        assert!(!send_typed(&input, &open, "too late"));
        heard.send(Heard::Typed("too late".to_string())).unwrap();
        heard.send(exited()).unwrap();
        let side = OwnerSide { input: &input, open: &open };
        let mut answer = |_: &Question, _: &str| None;
        owner_turns(&owner_hears, &side, &mut answer);
        assert!(inputs.try_recv().is_err(), "a line went after the close");
    }
}
