//! Claude Code hook entry point: one binary for every event.
//!
//! Fail-safe by design: any error or panic is logged to ~/.claude-shield/logs/hook-errors.log and
//! the hook exits 0 with no output, so a claude-shield bug can never block the session. An event
//! with no handler below is ignored.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::commands;
use crate::config::load_config_safe;
use crate::deny_rules;
use crate::error::Result;
use crate::fail;
use crate::facts;
use crate::jsonio::{read_json_or, write_json_atomic};
use crate::memory;
use crate::paths;
use crate::project;
use crate::prune::{self, Mode, Pass, PruneState};
use crate::repository;
use crate::numeric::{self, Num};
use crate::{json_value, strings, system};
use crate::rules;
use crate::transcript::{self, Usage};
use crate::window::{self, Window};

const LOG_MAX_BYTES: u64 = 1_000_000;
const SECOND_LEVEL_RATIO_STEP: f64 = 0.15;
const STATE_MAX_AGE_SECONDS: f64 = 7.0 * 24.0 * 3600.0;
const EDIT_TOOLS: [&str; 4] = ["Edit", "Write", "MultiEdit", "NotebookEdit"];
/// Past the hard budget, a session may still read, load the shield-handoff skill and write in
/// .claude-shield/.
const ALLOWED_AFTER_BUDGET: [&str; 4] = ["Read", "Glob", "Grep", "Skill"];

static NOT_A_LOOP: LazyLock<Regex> = LazyLock::new(|| {
    strings::regex(
        r"(?i)user (rejected|denied|declined)|doesn't want to proceed|interrupted by user|permission (request|prompt)|was denied|blocked by",
    )
});
static UNSAFE_NAME_CHARS: LazyLock<Regex> = LazyLock::new(|| strings::regex(r"[^A-Za-z0-9_-]"));

/// Nothing is printed when the handler fails.
#[derive(Default)]
struct Output {
    code: u8,
    stdout: String,
    stderr: String,
}

impl Output {
    fn none() -> Output {
        Output::default()
    }

    fn json(payload: &Value) -> Result<Output> {
        let mut stdout = serde_json::to_string(payload)?;
        stdout.push('\n');
        Ok(Output { stdout, ..Output::default() })
    }

    fn context(event: &str, text: &str) -> Result<Output> {
        let payload = json!({"hookSpecificOutput": {"hookEventName": event, "additionalContext": text}});
        Output::json(&payload)
    }

    fn deny(reason: &str) -> Result<Output> {
        let payload = json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": reason,
            }
        });
        Output::json(&payload)
    }
}

/// The text of the last panic, caught by the silent panic hook so nothing reaches stderr.
static LAST_PANIC: Mutex<String> = Mutex::new(String::new());

pub fn main(args: &[String]) -> u8 {
    panic::set_hook(Box::new(|info| {
        if let Ok(mut last) = LAST_PANIC.lock() {
            *last = info.to_string();
        }
    }));
    let budget_mode = args.iter().any(|arg| arg == "budget");
    let outcome = panic::catch_unwind(|| run(budget_mode));
    let output = match outcome {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => {
            log_error(&format!("Error: {error}"));
            Output::none()
        }
        Err(_) => {
            let text = last_panic();
            log_error(&format!("panic: {text}"));
            Output::none()
        }
    };
    let _ = io::stdout().write_all(output.stdout.as_bytes());
    let _ = io::stderr().write_all(output.stderr.as_bytes());
    output.code
}

fn last_panic() -> String {
    let last = LAST_PANIC.lock().map(|last| last.clone());
    last.unwrap_or_default()
}

fn log_error(text: &str) {
    let _ = append_to_error_log(text);
}

fn append_to_error_log(text: &str) -> io::Result<()> {
    let log_file = paths::logs_dir().join("hook-errors.log");
    if let Some(parent) = log_file.parent() {
        fs::create_dir_all(parent)?;
    }
    let size = fs::metadata(&log_file).map(|metadata| metadata.len());
    let too_big = size.is_ok_and(|size| size > LOG_MAX_BYTES);
    if too_big {
        fs::remove_file(&log_file)?;
    }
    let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let mut handle = OpenOptions::new().create(true).append(true).open(&log_file)?;
    writeln!(handle, "[{stamp}] {text}")?;
    Ok(())
}

/// Set by the run on a session whose questions the owner answers as they come.
pub const LIVE_QUESTIONS_ENV: &str = "CLAUDE_SHIELD_LIVE_QUESTIONS";

fn is_headless() -> bool {
    env::var("CLAUDE_SHIELD_ORCHESTRATED").is_ok_and(|value| value == "1")
}

fn session_rules() -> String {
    let headless = is_headless();
    let live = env::var(LIVE_QUESTIONS_ENV).is_ok_and(|value| value == "1");
    if headless && live {
        return rules::live_session_rules();
    }
    rules::session_rules(headless)
}

fn session_id(data: &Value) -> String {
    json_value::field_text_or(data.get("session_id"), "unknown")
}

pub(crate) fn state_file(session_id: &str) -> PathBuf {
    let replaced = UNSAFE_NAME_CHARS.replace_all(session_id, "_");
    let mut safe = strings::take_chars(&replaced, 80);
    if safe.is_empty() {
        safe = "unknown";
    }
    paths::sessions_state_dir().join(format!("{safe}.json"))
}

type State = Map<String, Value>;

/// Loads one session's state under an exclusive lock, runs `work` on it and saves it. An error from
/// `work` skips the save.
fn with_session_state<T>(session_id: &str, work: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
    let state_file = state_file(session_id);
    if let Some(parent) = state_file.parent() {
        fs::create_dir_all(parent)?;
    }
    let lock_file = state_file.with_extension("lock");
    let lock = OpenOptions::new().create(true).append(true).open(&lock_file)?;
    lock.lock()?;
    let loaded = read_json_or(&state_file, Value::Object(Map::new()));
    let mut state = match loaded {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    let result = work(&mut state)?;
    state.insert("updated_at".to_string(), Value::from(system::unix_time()));
    write_json_atomic(&state_file, &Value::Object(state))?;
    drop(lock);
    Ok(result)
}

/// The number stored under `key`: 0 when missing, an error when it is not a number.
fn count_in(state: &State, key: &str) -> Result<Num> {
    match state.get(key) {
        None => Ok(Num::Int(0)),
        Some(value) => Num::require(Some(value), &format!("{key:?} in the session state")),
    }
}

/// The object stored under `key`, created empty when missing. An error when the value is not an
/// object.
fn dict_in<'a>(state: &'a mut State, key: &str) -> Result<&'a mut Map<String, Value>> {
    let value = state.entry(key.to_string()).or_insert_with(|| Value::Object(Map::new()));
    match value {
        Value::Object(map) => Ok(map),
        other => Err(json_value::wrong_kind(&format!("{key:?} in the session state"), "an object", other)),
    }
}

/// Removes the state files of sessions untouched for a week. A file that cannot be read or
/// removed is skipped.
fn cleanup_old_states() -> Result<()> {
    let directory = paths::sessions_state_dir();
    if !system::exists(&directory) {
        return Ok(());
    }
    let now = system::unix_time();
    for entry in fs::read_dir(&directory)? {
        let path = entry?.path();
        let Ok(mtime) = system::mtime(&path) else {
            continue;
        };
        if now - mtime > STATE_MAX_AGE_SECONDS {
            let _ = fs::remove_file(&path);
        }
    }
    Ok(())
}

fn run(budget_mode: bool) -> Result<Output> {
    let mut raw = Vec::new();
    io::stdin().read_to_end(&mut raw)?;
    let data: Value = serde_json::from_slice(&raw)?;
    if !data.is_object() {
        return Ok(Output::none());
    }
    let event = match data.get("hook_event_name") {
        Some(value) => json_value::text_of(value),
        None => "None".to_string(),
    };
    let handler = pick_handler(&event, budget_mode);
    let Some(handler) = handler else {
        return Ok(Output::none());
    };
    let config = load_config_safe()?;
    handler(&data, &config)
}

type Handler = fn(&Value, &Value) -> Result<Output>;

/// In budget mode only PreToolUse counts; any other event is ignored before the config loads.
fn pick_handler(event: &str, budget_mode: bool) -> Option<Handler> {
    if budget_mode {
        let budget: Option<Handler> = match event {
            "PreToolUse" => Some(on_budget),
            _ => None,
        };
        return budget;
    }
    match event {
        "SessionStart" => Some(on_session_start),
        "UserPromptSubmit" => Some(on_prompt),
        "PreToolUse" => Some(on_pre_tool),
        "PostToolUse" => Some(on_post_tool),
        "PostToolUseFailure" => Some(on_tool_failure),
        "PreCompact" => Some(on_pre_compact),
        _ => None,
    }
}

/// Latest usage of this session, ignoring entries older than the session start.
fn current_usage(data: &Value, state: &State) -> Result<Option<Usage>> {
    let usage = transcript::latest_usage(data.get("transcript_path"))?;
    let Some(usage) = usage else {
        return Ok(None);
    };
    let started_at = Num::of(state.get("started_at"));
    let is_stale = match (started_at, usage.timestamp) {
        (Some(started_at), Some(stamp)) => stamp < started_at.as_f64(),
        _ => false,
    };
    if is_stale {
        return Ok(None);
    }
    Ok(Some(usage))
}

fn session_window(data: &Value, config: &Value, usage: &Usage) -> Result<Window> {
    let root = settings_root(data)?;
    let sources = window::read_sources(config, &root)?;
    let model = usage.model.as_str().unwrap_or("");
    Ok(window::compaction_window(model, &sources))
}

fn meter_check(state: &mut State, usage: &Usage, config: &Value, data: &Value) -> Result<Option<String>> {
    let tokens = Num::Int(usage.tokens);
    if !state.contains_key("baseline") {
        state.insert("baseline".to_string(), tokens.to_value());
    }
    let baseline = Num::require(state.get("baseline"), "baseline")?;
    let difference = tokens - baseline;
    let mut growth = Num::Int(0);
    if difference > Num::Int(0) {
        growth = difference;
    }
    let window = session_window(data, config, usage)?;
    let point = window.compaction_point();
    let guards = json_value::item(config, "guards")?;
    let mut growth_limit_value = json_value::item(guards, "handoff_growth_tokens")?;
    if is_headless() {
        let run_config = json_value::item(config, "run")?;
        growth_limit_value = json_value::item(run_config, "session_growth_tokens")?;
    }
    let ratio_limit_value = json_value::item(guards, "handoff_window_ratio")?;
    let growth_limit = Num::require(Some(growth_limit_value), "handoff growth limit")?;
    // The ratio limit is read, and checked as a number, only when the growth test is false and
    // the compaction point is known.
    let mut first_level = growth >= growth_limit;
    let mut second_level = growth >= growth_limit * Num::Int(2);
    if let Some(size) = point {
        let ratio = usage.tokens as f64 / size as f64;
        if !first_level {
            let ratio_limit = Num::require(Some(ratio_limit_value), "handoff window ratio")?;
            first_level = Num::Float(ratio) >= ratio_limit;
        }
        if !second_level {
            let ratio_limit = Num::require(Some(ratio_limit_value), "handoff window ratio")?;
            second_level = Num::Float(ratio) >= ratio_limit + Num::Float(SECOND_LEVEL_RATIO_STEP);
        }
    }
    let mut level = 0;
    if second_level {
        level = 2;
    } else if first_level {
        level = 1;
    }
    let already_warned = count_in(state, "warned_level")?;
    if Num::Int(level) <= already_warned {
        return Ok(None);
    }
    state.insert("warned_level".to_string(), Value::from(level));
    let message = rules::context_message(level, usage.tokens, point, growth, is_headless());
    Ok(Some(message))
}

fn cold_cache_check(state: &mut State, usage: &Usage, config: &Value) -> Result<Option<String>> {
    let Some(stamp) = usage.timestamp else {
        return Ok(None);
    };
    let guards = json_value::item(config, "guards")?;
    let idle_minutes = numeric::floor_div(system::unix_time() - stamp, 60.0) as i64;
    let idle_limit = Num::require(Some(json_value::item(guards, "cold_cache_minutes")?), "cold_cache_minutes")?;
    let is_idle = Num::Int(idle_minutes) >= idle_limit;
    let size_limit = Num::require(Some(json_value::item(guards, "cold_cache_min_tokens")?), "cold_cache_min_tokens")?;
    let is_big = Num::Int(usage.tokens) >= size_limit;
    if !is_idle || !is_big {
        return Ok(None);
    }
    let marker = stamp.trunc() as i64;
    if Num::Int(marker).equals(state.get("cold_warned_for")) {
        return Ok(None);
    }
    state.insert("cold_warned_for".to_string(), Value::from(marker));
    let message = rules::cold_cache_message(usage.tokens, idle_minutes);
    Ok(Some(message))
}

/// The text of the first of `keys` that is set and not falsy in the tool input, or "" when none is.
fn first_truthy(input: &Map<String, Value>, keys: &[&str]) -> String {
    let found = keys.iter().find_map(|key| input.get(*key).filter(|value| json_value::truthy(Some(value))));
    match found {
        Some(value) => json_value::text_of(value),
        None => String::new(),
    }
}

fn tool_input(data: &Value) -> Map<String, Value> {
    let input = data.get("tool_input").and_then(Value::as_object);
    input.cloned().unwrap_or_default()
}

fn tool_signature(data: &Value) -> String {
    let tool = json_value::field_text_or(data.get("tool_name"), "");
    let input = tool_input(data);
    if tool == "Bash" {
        let command = json_value::field_text_or(input.get("command"), "");
        return format!("bash:{}", commands::command_signature(&command));
    }
    if EDIT_TOOLS.contains(&tool.as_str()) {
        let target = first_truthy(&input, &["file_path", "notebook_path"]);
        return format!("edit:{target}");
    }
    let target = first_truthy(&input, &["file_path", "path", "pattern"]);
    format!("{tool}:{target}")
}

fn describe(signature: &str) -> String {
    let (kind, target) = signature.split_once(':').unwrap_or((signature, ""));
    if kind == "bash" {
        return format!("`{target}`");
    }
    if kind == "edit" {
        return format!("the edit of {target}");
    }
    let joined = format!("{kind} {target}");
    strings::strip(&joined).to_string()
}

/// The event's `cwd` as a path, or the current folder when it is missing or falsy.
fn event_cwd(data: &Value) -> Result<PathBuf> {
    let Some(cwd) = data.get("cwd").filter(|value| json_value::truthy(Some(value))) else {
        return Ok(env::current_dir()?);
    };
    Ok(PathBuf::from(json_value::text_of(cwd)))
}

/// The folder whose .claude/ settings apply: CLAUDE_PROJECT_DIR, which Claude Code sets for its
/// hooks, else the repository of the event's cwd, else that cwd.
fn settings_root(data: &Value) -> Result<PathBuf> {
    let from_claude = env::var("CLAUDE_PROJECT_DIR").ok().filter(|text| !text.is_empty());
    if let Some(root) = from_claude {
        return Ok(PathBuf::from(root));
    }
    let cwd = event_cwd(data)?;
    let repository = project::find_git_root(&cwd)?;
    Ok(repository.unwrap_or(cwd))
}

/// The folder whose .claude-shield/ this session uses, the project text to inject, and whether
/// that folder is a workspace of several repos.
struct ProjectContext {
    base: PathBuf,
    text: Option<String>,
    is_workspace: bool,
}

impl ProjectContext {
    fn bare(base: &Path) -> ProjectContext {
        ProjectContext { base: base.to_path_buf(), text: None, is_workspace: false }
    }
}

fn purge(base: &Path, config: &Value) -> Result<()> {
    let cleanup = json_value::item(config, "cleanup")?;
    let tmp_days = json_value::item(cleanup, "tmp_days")?;
    let archive_days = json_value::item(cleanup, "archive_days")?;
    memory::purge_by_age(base, tmp_days, archive_days)
}

/// `project.auto_init` from the config as a truth value, true when the key is missing.
fn auto_init_on(config: &Value) -> Result<bool> {
    let project_config = json_value::item(config, "project")?;
    let Some(auto_init) = json_value::get(project_config, "auto_init")? else {
        return Ok(true);
    };
    Ok(json_value::truthy(Some(auto_init)))
}

fn project_context(cwd: &Path, config: &Value) -> Result<ProjectContext> {
    let root = project::find_git_root(cwd)?;
    let auto_init = auto_init_on(config)?;
    let Some(root) = root else {
        return workspace_context(cwd, config, auto_init);
    };
    if !project::is_initializable(&root)? {
        return Ok(ProjectContext::bare(cwd));
    }
    if !auto_init {
        return Ok(ProjectContext::bare(&root));
    }
    let (stacks, graph) = project::ensure_initialized(&root, config)?;
    purge(&root, config)?;
    let text = project::context_lines(&stacks, &graph);
    Ok(ProjectContext { base: root, text: Some(text), is_workspace: false })
}

/// Outside any repo: a folder holding repos gets a workspace profile, any other folder nothing.
fn workspace_context(cwd: &Path, config: &Value, auto_init: bool) -> Result<ProjectContext> {
    if !auto_init {
        return Ok(ProjectContext::bare(cwd));
    }
    let workspace = system::realpath(cwd)?;
    let repos = project::workspace_repos(&workspace)?;
    if repos.is_empty() {
        return Ok(ProjectContext::bare(cwd));
    }
    let entries = project::ensure_workspace(&workspace, &repos)?;
    purge(&workspace, config)?;
    let text = project::workspace_context_lines(&entries);
    Ok(ProjectContext { base: workspace, text: Some(text), is_workspace: true })
}

/// Runs a part of the SessionStart that must never fail the hook: an error or a panic is logged
/// under `what`, and the session starts without that part.
fn guarded<T>(what: &str, work: impl FnOnce() -> Result<T>) -> Option<T> {
    let outcome = panic::catch_unwind(AssertUnwindSafe(work));
    match outcome {
        Ok(Ok(value)) => Some(value),
        Ok(Err(error)) => {
            log_error(&format!("{what}: {error}"));
            None
        }
        Err(_) => {
            let text = last_panic();
            log_error(&format!("{what} panic: {text}"));
            None
        }
    }
}

const REPOSITORY_READING: &str = "repository reading";
const TOOL_PRUNING: &str = "tool pruning";
const GIVING_BACK: &str = "tool pruning give-back";
const COMMAND_FACTS: &str = "command facts";

fn in_force_line(state: &PruneState) -> Option<String> {
    let hidden = prune::applied_rules(state);
    if hidden.is_empty() {
        return None;
    }
    let names: Vec<String> = hidden.into_iter().collect();
    Some(rules::prune_in_force(&names))
}

fn in_force_lines(state: &PruneState) -> Vec<String> {
    let line = in_force_line(state);
    line.into_iter().collect()
}

/// The in-force line from a plain read of the state, for a session that does not register.
fn in_force_only(main: &Path) -> Result<Vec<String>> {
    let state = prune::load(main)?;
    let line = in_force_line(&state);
    Ok(line.into_iter().collect())
}

/// The repository whose shared state a SessionStart uses, and which mechanisms are on there.
struct RepositoryScope {
    main: PathBuf,
    settings: prune::Settings,
    facts_on: bool,
    /// TokenEconomizer runs in Claude Code's sessions: both mechanisms step aside.
    steps_aside: bool,
}

/// None where a SessionStart touches no repository state: in a session of `claude-shield run`,
/// outside git, in a repository at HOME (whose state folder would be ~/.claude-shield itself), and
/// with `project.auto_init` false in a repository without a state folder yet, since that setting
/// means claude-shield creates no file there by itself.
fn repository_scope(config: &Value, cwd: &Path) -> Result<Option<RepositoryScope>> {
    if is_headless() {
        return Ok(None);
    }
    let Some(main) = repository::main_checkout(cwd) else {
        return Ok(None);
    };
    if !project::is_initializable(&main)? {
        return Ok(None);
    }
    let auto_init = auto_init_on(config)?;
    let state_dir = repository::state_dir(&main);
    let has_state = system::is_dir(&state_dir);
    let keeps_out = !auto_init && !has_state;
    if keeps_out {
        return Ok(None);
    }
    let settings = prune::settings(config);
    let facts_on = facts::enabled(config);
    let steps_aside = prune::tokeneconomizer_prunes()?;
    Ok(Some(RepositoryScope { main, settings, facts_on, steps_aside }))
}

/// A session registered in its repository, with the pass that read the quiet sessions.
struct Registered {
    id: String,
    current: PathBuf,
    now: f64,
    pass: Pass,
}

/// Registers the session and reads the quiet ones while either mechanism is on, since both learn
/// from the same reading. None with both off, when the event names no session or transcript, or
/// while another session holds the lock.
fn register(data: &Value, cwd: &Path, scope: &RepositoryScope) -> Result<Option<Registered>> {
    let prune_on = scope.settings.mode != Mode::Off;
    let registers = prune_on || scope.facts_on;
    if !registers {
        return Ok(None);
    }
    let Some(current) = project::find_git_root(cwd)? else {
        return Ok(None);
    };
    let id = json_value::field_text_or(data.get("session_id"), "");
    let transcript = json_value::field_text_or(data.get("transcript_path"), "");
    let incomplete = id.is_empty() || transcript.is_empty();
    if incomplete {
        return Ok(None);
    }
    let now = system::unix_time();
    let transcript = PathBuf::from(transcript);
    let pass = prune::register_and_read(&scope.main, &id, &transcript, now, &prune::READ_BUDGET)?;
    let Some(pass) = pass else {
        return Ok(None);
    };
    Ok(Some(Registered { id, current, now, pass }))
}

/// The tool pruning lines: a new proposal once, auto mode's write, and the in-force line. A session
/// that did not register, or runs with `prune.mode: off`, gets the in-force line only.
fn session_pruning(scope: &RepositoryScope, registered: Option<Registered>) -> Result<Vec<String>> {
    let Some(registered) = registered else {
        return in_force_only(&scope.main);
    };
    let Registered { id, current, now, mut pass } = registered;
    let settings = &scope.settings;
    if settings.mode == Mode::Off {
        let line = in_force_line(&pass.state);
        return Ok(line.into_iter().collect());
    }
    let main = &scope.main;
    let checkouts = [main.as_path(), current.as_path()];
    let proposal = deny_rules::open_proposal(&pass.state, &settings.protect, &checkouts);
    prune::update_pending(&mut pass.state, &proposal, now);
    // TokenEconomizer is off now, so a later give-back counts its day from when it is seen on again.
    pass.state.tokeneconomizer_seen = None;
    let auto = settings.mode == Mode::Auto;
    let writes_now = auto && prune::may_write(&pass.state, &id, now);
    let mut written = false;
    if writes_now {
        let target = AutoTarget { main, current: &current, protect: &settings.protect };
        written = write_by_itself(&target, &mut pass.state, &proposal, now)?;
    }
    let mut lines = Vec::new();
    let announces = !written && prune::is_new(&pass.state, &proposal);
    if announces {
        lines.push(rules::prune_proposal(&proposal, auto));
        prune::mark_announced(&mut pass.state, &proposal);
    }
    prune::save(main, &pass.state)?;
    lines.extend(in_force_line(&pass.state));
    Ok(lines)
}

/// With TokenEconomizer on, the rules claude-shield wrote here go back, so one repository never
/// keeps two deny lists. They wait for the other registered sessions to be quiet, or for a day, and
/// the in-force line names them until then. A repository where claude-shield holds no rule is
/// neither locked nor written.
fn give_back(data: &Value, cwd: &Path, main: &Path) -> Result<Vec<String>> {
    let known = prune::load(main)?;
    let hidden = prune::applied_rules(&known);
    if hidden.is_empty() {
        return Ok(Vec::new());
    }
    let pass = prune::open(main, Duration::ZERO)?;
    let Some(mut pass) = pass else {
        return Ok(in_force_lines(&known));
    };
    let state = &mut pass.state;
    let hidden = prune::applied_rules(state);
    if hidden.is_empty() {
        return Ok(Vec::new());
    }
    let id = json_value::field_text_or(data.get("session_id"), "");
    let now = system::unix_time();
    prune::note_tokeneconomizer(state, now);
    let gives_back = prune::may_give_back(state, &id, now);
    if !gives_back {
        prune::save(main, state)?;
        return Ok(in_force_lines(state));
    }
    let current = project::find_git_root(cwd)?;
    let index = deny_rules::index_path();
    let outcome = deny_rules::restore_everywhere(main, state, current.as_deref(), &hidden, false, &index)?;
    for refusal in &outcome.refused {
        log_error(&format!("{GIVING_BACK}: {refusal}"));
    }
    let all_clean = outcome.refused.is_empty();
    if !all_clean {
        return Ok(in_force_lines(state));
    }
    prune::gave_back(state, &hidden);
    prune::save(main, state)?;
    Ok(vec![rules::PRUNE_GIVEN_BACK.to_string()])
}

/// What a SessionStart adds from its repository's shared state.
#[derive(Default)]
struct RepositoryNotes {
    /// The command facts block, which goes with the project text.
    facts: Option<String>,
    pruning: Vec<String>,
}

/// The reading saves each session's new offset at once, so the facts learn from it before any
/// pruning step can fail. Each mechanism fails alone, and the facts block comes from a plain read,
/// so it shows while the lock is busy too.
fn repository_notes(data: &Value, config: &Value, cwd: &Path) -> RepositoryNotes {
    let scope = guarded(REPOSITORY_READING, || repository_scope(config, cwd));
    let Some(Some(scope)) = scope else {
        return RepositoryNotes::default();
    };
    if scope.steps_aside {
        let given_back = guarded(GIVING_BACK, || give_back(data, cwd, &scope.main));
        let pruning = given_back.unwrap_or_default();
        return RepositoryNotes { facts: None, pruning };
    }
    let registered = guarded(REPOSITORY_READING, || register(data, cwd, &scope));
    let registered = registered.flatten();
    let reads = registered.as_ref().map(|registered| registered.pass.reads.as_slice());
    if let (true, Some(reads)) = (scope.facts_on, reads) {
        guarded(COMMAND_FACTS, || facts::learn_and_save(&scope.main, reads));
    }
    let pruning = guarded(TOOL_PRUNING, || session_pruning(&scope, registered));
    let pruning = pruning.unwrap_or_default();
    let mut notes = RepositoryNotes { facts: None, pruning };
    if scope.facts_on {
        let block = guarded(COMMAND_FACTS, || facts::session_block(&scope.main));
        notes.facts = block.flatten();
    }
    notes
}

/// Where auto mode writes, and what it never proposes.
struct AutoTarget<'a> {
    main: &'a Path,
    current: &'a Path,
    protect: &'a [String],
}

/// Auto mode: writes the proposal into the main checkout's file and, from another checkout, into
/// that one's too. A refused file is logged; when nothing could be written, the caller names the
/// proposal instead. Returns whether any rule was written.
fn write_by_itself(target: &AutoTarget, state: &mut PruneState, proposal: &[prune::ProposedRule], now: f64) -> Result<bool> {
    let rules = prune::rule_names(proposal);
    let index = deny_rules::index_path();
    let outcome = deny_rules::apply_everywhere(target.main, state, target.current, &rules, &index)?;
    for refusal in &outcome.refused {
        log_error(&format!("tool pruning: {refusal}"));
    }
    let checkouts = [target.main, target.current];
    let rest = deny_rules::open_proposal(state, target.protect, &checkouts);
    prune::update_pending(state, &rest, now);
    let wrote = !outcome.rules.is_empty();
    Ok(wrote)
}

fn on_session_start(data: &Value, config: &Value) -> Result<Output> {
    let source = json_value::field_text_or(data.get("source"), "startup");
    let cwd = event_cwd(data)?;
    let mut parts = vec![session_rules()];
    let context = project_context(&cwd, config)?;
    let base = &context.base;
    parts.extend(context.text.clone().filter(|text| !text.is_empty()));
    let facts_place = parts.len();
    let epic_title = memory::epic_title(base)?;
    if let Some(title) = epic_title.filter(|title| !title.is_empty()) {
        parts.push(rules::epic_notice(&title));
    }
    if let Some((number, total, task)) = memory::epic_task_place(base)? {
        parts.push(rules::epic_task_notice(number, total, &task));
    }
    parts.extend(project::handoff_notice(base, &source)?);
    // Kept after the notices that can fail the hook: the pass marks a new proposal as announced,
    // and a hook that fails after it loses that line for good.
    let repository = repository_notes(data, config, &cwd);
    if let Some(block) = repository.facts {
        parts.insert(facts_place, block);
    }
    parts.extend(repository.pruning);
    let continues_after_clear = source == "clear" && project::handoff_is_fresh(base)?;
    if continues_after_clear {
        memory::stamp_handoff(base, &[])?;
    }
    let keeps_history = source == "resume" || source == "fork";
    with_session_state(&session_id(data), |state| {
        state.clear();
        state.insert("source".to_string(), Value::from(source.as_str()));
        // The orchestrator counts the session's requests in it (transcript::reply_count).
        if let Some(transcript) = data.get("transcript_path").and_then(Value::as_str) {
            state.insert("transcript".to_string(), Value::from(transcript));
        }
        // A resumed or forked conversation carries its old context: its last usage counts.
        if !keeps_history {
            state.insert("started_at".to_string(), Value::from(system::unix_time()));
        }
        if context.is_workspace {
            let workspace = base.to_string_lossy().to_string();
            state.insert("workspace".to_string(), Value::from(workspace));
        }
        Ok(())
    })?;
    cleanup_old_states()?;
    Output::context("SessionStart", &parts.join("\n"))
}

fn on_prompt(data: &Value, config: &Value) -> Result<Output> {
    let notes = with_session_state(&session_id(data), |state| {
        let Some(usage) = current_usage(data, state)? else {
            return Ok((None, None));
        };
        let cold = cold_cache_check(state, &usage, config)?;
        let context = meter_check(state, &usage, config, data)?;
        Ok((cold, context))
    })?;
    let (cold, context) = notes;
    let mut payload = Map::new();
    if let Some(cold) = cold.filter(|text| !text.is_empty()) {
        payload.insert("systemMessage".to_string(), Value::from(cold));
    }
    if let Some(context) = context.filter(|text| !text.is_empty()) {
        let specific = json!({"hookEventName": "UserPromptSubmit", "additionalContext": context});
        payload.insert("hookSpecificOutput".to_string(), specific);
    }
    if payload.is_empty() {
        return Ok(Output::none());
    }
    Output::json(&Value::Object(payload))
}

/// Denies a Bash command that would flood the context, with a quieter one to run instead.
fn on_pre_tool(data: &Value, config: &Value) -> Result<Output> {
    let is_bash = data.get("tool_name") == Some(&json!("Bash"));
    if !is_bash {
        return Ok(Output::none());
    }
    let guards = json_value::item(config, "guards")?;
    let noise_guard = json_value::get(guards, "noise_guard")?;
    if noise_guard == Some(&json!("off")) {
        return Ok(Output::none());
    }
    let Some(tool_input) = data.get("tool_input").filter(|value| value.is_object()) else {
        return Ok(Output::none());
    };
    if json_value::truthy(tool_input.get("run_in_background")) {
        return Ok(Output::none());
    }
    let command = json_value::field_text_or(tool_input.get("command"), "");
    let Some(suggestion) = commands::noisy_suggestion(&command) else {
        return Ok(Output::none());
    };
    let reason = rules::noise_message(&command, &suggestion)?;
    Output::deny(&reason)
}

fn handoff_still_allowed(data: &Value) -> bool {
    let tool = json_value::field_text_or(data.get("tool_name"), "");
    if ALLOWED_AFTER_BUDGET.contains(&tool.as_str()) {
        return true;
    }
    if !EDIT_TOOLS.contains(&tool.as_str()) {
        return false;
    }
    let Some(input) = data.get("tool_input").and_then(Value::as_object) else {
        return false;
    };
    let target = json_value::field_text_or(input.get("file_path"), "");
    let memory_folder = format!("{}/", paths::PROJECT_DIR_NAME);
    target.contains(&memory_folder)
}

/// Headless runs only: count tool calls and close the session when its budget is used.
fn on_budget(data: &Value, config: &Value) -> Result<Output> {
    if !is_headless() {
        return Ok(Output::none());
    }
    let calls = with_session_state(&session_id(data), |state| {
        let calls = count_in(state, "tool_calls")? + Num::Int(1);
        state.insert("tool_calls".to_string(), calls.to_value());
        Ok(calls)
    })?;
    let run_config = json_value::item(config, "run")?;
    let limit_value = json_value::item(run_config, "max_tool_calls_per_session")?;
    let limit = Num::require(Some(limit_value), "max_tool_calls_per_session")?;
    let grace = Num::require(Some(json_value::item(run_config, "tool_call_grace")?), "tool_call_grace")?;
    let hard_limit = limit + grace;
    if calls == limit {
        return Output::context("PreToolUse", &rules::budget_message(limit_value));
    }
    let over_hard_limit = calls > hard_limit;
    if over_hard_limit && !handoff_still_allowed(data) {
        return Output::deny(rules::budget_exceeded_message());
    }
    Ok(Output::none())
}

fn is_file_tool(tool: &str) -> bool {
    let is_edit = EDIT_TOOLS.contains(&tool);
    is_edit || tool == "Read"
}

/// The file a Read or edit tool touched, made absolute against the event's cwd.
fn touched_file(data: &Value) -> Result<Option<PathBuf>> {
    let tool = json_value::field_text_or(data.get("tool_name"), "");
    if !is_file_tool(&tool) {
        return Ok(None);
    }
    let Some(input) = data.get("tool_input").and_then(Value::as_object) else {
        return Ok(None);
    };
    let target = first_truthy(input, &["file_path", "notebook_path"]);
    if target.is_empty() {
        return Ok(None);
    }
    let path = PathBuf::from(target);
    if path.is_absolute() {
        return Ok(Some(path));
    }
    Ok(Some(event_cwd(data)?.join(path)))
}

/// A workspace repo touched for the first time in this session, and its path in the workspace.
struct FirstTouch {
    workspace: PathBuf,
    repo: PathBuf,
    repo_path: String,
}

fn first_touched_repo(data: &Value, state: &mut State) -> Result<Option<FirstTouch>> {
    let workspace_value = state.get("workspace").cloned();
    let Some(workspace_value) = workspace_value.filter(|value| json_value::truthy(Some(value))) else {
        return Ok(None);
    };
    let Some(target) = touched_file(data)? else {
        return Ok(None);
    };
    let Some(repo) = project::find_git_root(&target)? else {
        return Ok(None);
    };
    let Some(workspace_text) = workspace_value.as_str() else {
        return Err(json_value::wrong_kind("\"workspace\" in the session state", "a string", &workspace_value));
    };
    let workspace = PathBuf::from(workspace_text);
    let Ok(repo_path) = system::relative_posix(&repo, &workspace) else {
        return Ok(None);
    };
    let touched = state.entry("touched_repos".to_string()).or_insert_with(|| json!([]));
    if json_value::contains(touched, &repo_path)? {
        return Ok(None);
    }
    let kind = json_value::kind_of(touched);
    let Value::Array(list) = touched else {
        fail!("\"touched_repos\" in the session state should be an array, found {kind}.");
    };
    list.push(Value::from(repo_path.as_str()));
    Ok(Some(FirstTouch { workspace, repo, repo_path }))
}

fn map_on_first_touch(first_touch: Option<FirstTouch>, config: &Value) -> Result<Option<String>> {
    let Some(touch) = first_touch else {
        return Ok(None);
    };
    let lock = project::workspace_graph_lock(&touch.workspace, &touch.repo_path);
    let status = project::refresh_graph(&touch.repo, config, Some(lock))?;
    Ok(project::graph_notice(&touch.repo_path, &status))
}

fn on_post_tool(data: &Value, config: &Value) -> Result<Output> {
    let signature = tool_signature(data);
    let (meter, first_touch) = with_session_state(&session_id(data), |state| {
        let failures = dict_in(state, "failures")?;
        failures.shift_remove(&signature);
        state.insert("streak".to_string(), Value::from(0));
        let mut meter = None;
        if let Some(usage) = current_usage(data, state)? {
            meter = meter_check(state, &usage, config, data)?;
        }
        let first_touch = first_touched_repo(data, state)?;
        Ok((meter, first_touch))
    })?;
    // The graph job starts outside the state lock: other hooks of this session need not wait for
    // it.
    let map_note = map_on_first_touch(first_touch, config)?;
    let mut notes = Vec::new();
    for note in [map_note, meter].into_iter().flatten() {
        if !note.is_empty() {
            notes.push(note);
        }
    }
    if notes.is_empty() {
        return Ok(Output::none());
    }
    Output::context("PostToolUse", &notes.join("\n"))
}

struct FailureCount {
    tripped: bool,
    same_limit_hit: bool,
    count: Num,
    streak: Num,
    context: Option<String>,
}

fn record_failure(state: &mut State, signature: &str, fingerprint: &str, data: &Value, config: &Value) -> Result<FailureCount> {
    let guards = json_value::item(config, "guards")?;
    let failures = dict_in(state, "failures")?;
    let entry = failures.get(signature);
    let same_error = entry.and_then(|entry| entry.get("fingerprint")) == Some(&Value::from(fingerprint));
    let is_dict = entry.is_some_and(Value::is_object);
    let mut new_entry = Map::new();
    if same_error && is_dict {
        new_entry = entry.and_then(Value::as_object).cloned().unwrap_or_default();
        let count = count_in(&new_entry, "count")? + Num::Int(1);
        new_entry.insert("count".to_string(), count.to_value());
    } else {
        new_entry.insert("count".to_string(), Value::from(1));
        new_entry.insert("fingerprint".to_string(), Value::from(fingerprint));
    }
    let count = Num::require(new_entry.get("count"), "count")?;
    failures.insert(signature.to_string(), Value::Object(new_entry));
    let streak = count_in(state, "streak")? + Num::Int(1);
    state.insert("streak".to_string(), streak.to_value());
    let same_limit = Num::require(Some(json_value::item(guards, "max_same_failures")?), "max_same_failures")?;
    let same_limit_hit = count >= same_limit;
    let streak_limit = Num::require(Some(json_value::item(guards, "max_failures_in_a_row")?), "max_failures_in_a_row")?;
    let streak_limit_hit = streak >= streak_limit;
    let tripped = same_limit_hit || streak_limit_hit;
    if tripped {
        reset_failure_count(state, signature)?;
        state.insert("streak".to_string(), Value::from(0));
    }
    let usage = current_usage(data, state)?;
    let mut context = None;
    if let Some(usage) = usage.filter(|_| !tripped) {
        context = meter_check(state, &usage, config, data)?;
    }
    Ok(FailureCount { tripped, same_limit_hit, count, streak, context })
}

fn reset_failure_count(state: &mut State, signature: &str) -> Result<()> {
    let failures = dict_in(state, "failures")?;
    let Some(Value::Object(entry)) = failures.get_mut(signature) else {
        fail!("the failure entry vanished");
    };
    entry.insert("count".to_string(), Value::from(0));
    Ok(())
}

fn on_tool_failure(data: &Value, config: &Value) -> Result<Output> {
    let error = json_value::field_text_or(data.get("error"), "");
    let is_user_stop = json_value::truthy(data.get("is_interrupt")) || NOT_A_LOOP.is_match(&error);
    if is_user_stop {
        return Ok(Output::none());
    }
    let signature = tool_signature(data);
    let fingerprint = commands::error_fingerprint(&error);
    json_value::item(config, "guards")?;
    let failure = with_session_state(&session_id(data), |state| {
        record_failure(state, &signature, &fingerprint, data, config)
    })?;
    if failure.tripped {
        let (what, times) = if failure.same_limit_hit {
            let what = format!("{} failed {} times with the same error.", describe(&signature), failure.count);
            (what, failure.count)
        } else {
            let what = format!("{} tool calls failed in a row.", failure.streak);
            (what, failure.streak)
        };
        let mut stderr = rules::unstuck_message(times, &what, is_headless());
        stderr.push('\n');
        return Ok(Output { code: 2, stderr, ..Output::default() });
    }
    match failure.context.filter(|text| !text.is_empty()) {
        Some(context) => Output::context("PostToolUseFailure", &context),
        None => Ok(Output::none()),
    }
}

fn on_pre_compact(data: &Value, _config: &Value) -> Result<Output> {
    let mut stdout = rules::compact_instructions(data.get("custom_instructions"));
    stdout.push('\n');
    Ok(Output { stdout, ..Output::default() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_file_names_are_safe() {
        let name = |id: &str| state_file(id).file_name().unwrap().to_string_lossy().to_string();
        assert_eq!(name("sess-1_a"), "sess-1_a.json");
        assert_eq!(name("a/b c.Ω"), "a_b_c__.json");
        assert_eq!(name(""), "unknown.json");
        assert_eq!(name(&"x".repeat(100)), format!("{}.json", "x".repeat(80)));
    }

    #[test]
    fn tool_signatures_and_descriptions() {
        let bash = json!({"tool_name": "Bash", "tool_input": {"command": "npm test -- --watch"}});
        assert_eq!(tool_signature(&bash), "bash:npm test");
        let edit = json!({"tool_name": "Edit", "tool_input": {"file_path": "", "notebook_path": "/n.ipynb"}});
        assert_eq!(tool_signature(&edit), "edit:/n.ipynb");
        let grep = json!({"tool_name": "Grep", "tool_input": {"pattern": "todo"}});
        assert_eq!(tool_signature(&grep), "Grep:todo");
        let odd = json!({"tool_name": 5, "tool_input": "x"});
        assert_eq!(tool_signature(&odd), "5:");
        assert_eq!(describe("bash:npm test"), "`npm test`");
        assert_eq!(describe("edit:/a.py"), "the edit of /a.py");
        assert_eq!(describe("Grep:"), "Grep");
    }
}
