//! Learned command facts. In one session a command fails because its program, or a module it needs,
//! is missing or cannot run; later in the same session the same program, spelled another way,
//! works. Once 3 sessions of a repository show the same repair, it becomes a fact that each
//! SessionStart names, so the next session does not fail the same way. Every checkout of a
//! repository shares one state, `<main>/.claude-shield/facts.json`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::error::Result;
use crate::jsonio::{read_json, write_json_atomic};
use crate::prune::SessionRead;
use crate::transcript::BashCall;
use crate::{commands, json_value, project, repository, strings};

const STATE_FILE: &str = "facts.json";
pub const HEADER: &str = "Command facts (learned by claude-shield from earlier sessions here):";
const ACTIVE_AFTER_SESSIONS: usize = 3;
const RETIRED_AFTER_SESSIONS: usize = 2;
const BLOCK_FACTS: usize = 4;
/// About 150 tokens with the header.
const BLOCK_CHARS: usize = 600;
const FORM_CHARS: usize = 80;
/// A form holding these may carry a quoted secret or expand differently in another shell.
const FORM_REFUSED: [char; 4] = ['\'', '"', '$', '`'];
/// Enough to tell a session read again after a resume from a new one.
const KEPT_SESSION_IDS: usize = 10;
const KEPT_CANDIDATES: usize = 50;
/// rtk rewrites a command after the transcript recorded it, so its errors say nothing about the
/// command as typed.
const RTK_MARK: &str = "rtk:";
const SHELL_NOT_FOUND: i64 = 127;
const SHELL_NOT_EXECUTABLE: i64 = 126;
/// Programs that run another program named after them.
const LAUNCHERS: [&[&str]; 6] = [
    &["npx"],
    &["uv", "run"],
    &["poetry", "run"],
    &["pipenv", "run"],
    &["bundle", "exec"],
    &["pnpm", "exec"],
];
const PYTHON: &str = "python";
const MODULE_FLAG: &str = "-m";

static VERSIONED_PYTHON: LazyLock<Regex> = LazyLock::new(|| strings::regex(r"^python3(\.\d+)?$"));
/// tsc reports a missing import as `error TS2307: Cannot find module`: a compile error, not a
/// missing program.
static TS_DIAGNOSTIC: LazyLock<Regex> = LazyLock::new(|| strings::regex(r"\berror TS\d+"));

/// Why a command could not run.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Failure {
    NotFound,
    MissingModule,
    NotExecutable,
}

impl Failure {
    fn words(self) -> &'static str {
        match self {
            Failure::NotFound => "command not found",
            Failure::MissingModule => "a missing module",
            Failure::NotExecutable => "permission denied",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Failure::NotFound => "not_found",
            Failure::MissingModule => "missing_module",
            Failure::NotExecutable => "not_executable",
        }
    }

    fn from_key(key: &str) -> Option<Failure> {
        match key {
            "not_found" => Some(Failure::NotFound),
            "missing_module" => Some(Failure::MissingModule),
            "not_executable" => Some(Failure::NotExecutable),
            _ => None,
        }
    }
}

/// How a command names its program: the target is the program after the launchers, by basename,
/// with `python3` and `python3.12` read as `python`; the form is the words up to the target, as
/// typed, without a leading `cd DIR &&`.
#[derive(Clone, Debug, PartialEq)]
struct Spelling {
    target: String,
    form: String,
    /// The words of the form that name a program: each launcher's first word and the target.
    programs: Vec<String>,
}

fn basename(word: &str) -> &str {
    let last = word.rsplit(['/', '\\']).next();
    last.unwrap_or(word)
}

fn target_name(word: &str) -> String {
    let name = basename(word);
    if VERSIONED_PYTHON.is_match(name) {
        return PYTHON.to_string();
    }
    name.to_string()
}

/// The number of words of the launcher `words` starts with, None when it starts with none. A
/// launcher counts only with a word after it.
fn launcher_length(words: &[&str]) -> Option<usize> {
    for launcher in LAUNCHERS {
        let length = launcher.len();
        let has_more = words.len() > length;
        if !has_more {
            continue;
        }
        let starts_with_launcher = words[..length] == launcher[..];
        if starts_with_launcher {
            return Some(length);
        }
    }
    let has_module = words.len() > 2;
    if !has_module {
        return None;
    }
    let is_python = target_name(words[0]) == PYTHON;
    let runs_module = is_python && words[1] == MODULE_FLAG;
    if runs_module {
        return Some(2);
    }
    None
}

fn is_refused_form(form: &str) -> bool {
    let too_long = form.chars().count() > FORM_CHARS;
    let holds_refused = form.contains(FORM_REFUSED);
    too_long || holds_refused
}

/// None for a command this module leaves alone: a chain, one that sets a variable in front (it
/// may carry a secret the fact would leave out), one whose target is a flag, or a form that is too
/// long or holds quotes, `$` or backticks.
fn spelling(command: &str) -> Option<Spelling> {
    if !commands::is_single_segment(command) {
        return None;
    }
    let ran = commands::without_leading_cd(command);
    let words = strings::split_whitespace(ran);
    let mut programs = Vec::new();
    let mut at = 0;
    while let Some(length) = launcher_length(&words[at..]) {
        programs.push(words[at].to_string());
        at += length;
    }
    let program = *words.get(at)?;
    if program.starts_with('-') {
        return None;
    }
    let form_words = &words[..=at];
    let sets_variable = form_words.iter().any(|word| commands::is_env_assignment(word));
    if sets_variable {
        return None;
    }
    let form = form_words.join(" ");
    if is_refused_form(&form) {
        return None;
    }
    programs.push(program.to_string());
    let target = target_name(program);
    Some(Spelling { target, form, programs })
}

/// Characters around a program's name in a shell's error line: `zsh: command not found: pytest`,
/// `'pytest' is not recognized as`, `permission denied: .venv/bin/pytest`.
const NAME_EDGES: [char; 13] = [':', ';', ',', '\'', '"', '`', '(', ')', '[', ']', '/', '\\', '='];

fn is_name_edge(c: char) -> bool {
    let is_space = c.is_whitespace();
    let is_edge = NAME_EDGES.contains(&c);
    is_space || is_edge
}

/// Whether `line` holds the basename of one of the programs of `spelling` as a whole word, so a
/// path such as `.pytest_cache` does not name `pytest`.
fn names_program(line: &str, spelling: &Spelling) -> bool {
    let words: Vec<&str> = line.split(is_name_edge).collect();
    for program in &spelling.programs {
        let name = basename(program);
        let named = words.contains(&name);
        if named {
            return true;
        }
    }
    false
}

fn line_failure(line: &str, spelling: &Spelling) -> Option<Failure> {
    let python_module = line.contains("No module named") || line.contains("ModuleNotFoundError");
    if python_module {
        return Some(Failure::MissingModule);
    }
    let node_module = line.contains("Cannot find module");
    let compile_error = TS_DIAGNOSTIC.is_match(line);
    if node_module && !compile_error {
        return Some(Failure::MissingModule);
    }
    let not_found = line.contains("command not found") || line.contains("is not recognized as");
    let lowered = line.to_lowercase();
    let denied = lowered.contains("permission denied");
    if !not_found && !denied {
        return None;
    }
    if !names_program(line, spelling) {
        return None;
    }
    if not_found {
        return Some(Failure::NotFound);
    }
    Some(Failure::NotExecutable)
}

/// Why a failed call could not run its program; None for any other failure: a test or a compile
/// error, a call refused or interrupted (no exit code), an error printed by rtk.
fn environment_failure(call: &BashCall, spelling: &Spelling) -> Option<Failure> {
    let code = call.exit_code?;
    if code == 0 {
        return None;
    }
    if call.error.contains(RTK_MARK) {
        return None;
    }
    for line in call.error.lines() {
        let found = line_failure(line, spelling);
        if found.is_some() {
            return found;
        }
    }
    match code {
        SHELL_NOT_FOUND => Some(Failure::NotFound),
        SHELL_NOT_EXECUTABLE => Some(Failure::NotExecutable),
        _ => None,
    }
}

/// A failing form and the form of the same target that worked after it.
#[derive(Clone, Debug, PartialEq)]
struct Repair {
    target: String,
    failing: String,
    working: String,
    failure: Failure,
}

/// What one reading of a session shows: its repairs, by (failing form, working form), and the
/// forms that worked as typed.
#[derive(Debug, Default)]
struct Findings {
    repairs: BTreeMap<(String, String), Repair>,
    worked: BTreeSet<String>,
}

/// The first success of a target after its failures decides: another form repairs them, the same
/// form shows they were passing trouble.
fn findings(calls: &[BashCall]) -> Findings {
    let mut found = Findings::default();
    let mut open: BTreeMap<String, Vec<(String, Failure)>> = BTreeMap::new();
    for call in calls {
        let Some(spelling) = spelling(&call.command) else {
            continue;
        };
        let succeeded = call.exit_code == Some(0);
        if !succeeded {
            let Some(failure) = environment_failure(call, &spelling) else {
                continue;
            };
            let failures = open.entry(spelling.target.clone()).or_default();
            failures.push((spelling.form, failure));
            continue;
        }
        found.worked.insert(spelling.form.clone());
        let Some(failures) = open.remove(&spelling.target) else {
            continue;
        };
        for (failing, failure) in failures {
            if failing == spelling.form {
                continue;
            }
            let key = (failing.clone(), spelling.form.clone());
            let target = spelling.target.clone();
            let working = spelling.form.clone();
            let repair = Repair { target, failing, working, failure };
            found.repairs.insert(key, repair);
        }
    }
    found
}

#[derive(Clone, Debug, PartialEq)]
pub struct Fact {
    pub target: String,
    pub failing: String,
    pub working: String,
    pub failure: Failure,
    /// The latest sessions that showed the repair.
    pub confirmed: Vec<String>,
    /// The sessions since the last confirmation where the failing form worked as typed.
    pub contradicted: Vec<String>,
}

impl Fact {
    fn key(&self) -> (String, String) {
        (self.failing.clone(), self.working.clone())
    }

    fn is_key(&self, failing: &str, working: &str) -> bool {
        let same_failing = self.failing == failing;
        let same_working = self.working == working;
        same_failing && same_working
    }

    /// The fact as the SessionStart block and `claude-shield facts` write it.
    pub fn text(&self) -> String {
        let failure = self.failure.words();
        format!("`{} …` fails here with {failure}; `{} …` works.", self.failing, self.working)
    }

    fn from_value(value: &Value) -> Option<Fact> {
        let target = value.get("target").and_then(Value::as_str)?;
        let failing = value.get("failing").and_then(Value::as_str)?;
        let working = value.get("working").and_then(Value::as_str)?;
        let failure_key = value.get("failure").and_then(Value::as_str)?;
        let failure = Failure::from_key(failure_key)?;
        Some(Fact {
            target: target.to_string(),
            failing: failing.to_string(),
            working: working.to_string(),
            failure,
            confirmed: text_list(value.get("confirmed")),
            contradicted: text_list(value.get("contradicted")),
        })
    }

    fn to_value(&self) -> Value {
        json!({
            "target": self.target,
            "failing": self.failing,
            "working": self.working,
            "failure": self.failure.key(),
            "confirmed": self.confirmed,
            "contradicted": self.contradicted,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FactsState {
    /// In the order they became active, which numbers them in `claude-shield facts`.
    pub active: Vec<Fact>,
    /// Repairs seen in fewer than 3 sessions, oldest first.
    pub candidates: Vec<Fact>,
    /// (failing form, working form) of each fact the person forgot: never learned again.
    pub forgotten: BTreeSet<(String, String)>,
}

fn text_list(value: Option<&Value>) -> Vec<String> {
    let mut texts = Vec::new();
    let Some(Value::Array(items)) = value else {
        return texts;
    };
    for item in items {
        if let Some(text) = item.as_str() {
            texts.push(text.to_string());
        }
    }
    texts
}

fn facts_of(value: Option<&Value>) -> Vec<Fact> {
    let mut facts = Vec::new();
    let Some(Value::Array(items)) = value else {
        return facts;
    };
    for item in items {
        facts.extend(Fact::from_value(item));
    }
    facts
}

fn facts_value(facts: &[Fact]) -> Value {
    let items = facts.iter().map(Fact::to_value);
    Value::Array(items.collect())
}

impl FactsState {
    /// Missing or mistyped keys read as empty, so an older or hand-edited file still loads.
    pub fn from_value(value: &Value) -> FactsState {
        let mut state = FactsState {
            active: facts_of(value.get("active")),
            candidates: facts_of(value.get("candidates")),
            forgotten: BTreeSet::new(),
        };
        let Some(Value::Array(forgotten)) = value.get("forgotten") else {
            return state;
        };
        for pair in forgotten {
            let failing = pair.get("failing").and_then(Value::as_str);
            let working = pair.get("working").and_then(Value::as_str);
            if let (Some(failing), Some(working)) = (failing, working) {
                state.forgotten.insert((failing.to_string(), working.to_string()));
            }
        }
        state
    }

    pub fn to_value(&self) -> Value {
        let mut forgotten = Vec::new();
        for (failing, working) in &self.forgotten {
            forgotten.push(json!({"failing": failing, "working": working}));
        }
        json!({
            "active": facts_value(&self.active),
            "candidates": facts_value(&self.candidates),
            "forgotten": forgotten,
        })
    }

    fn find_mut(&mut self, failing: &str, working: &str) -> Option<&mut Fact> {
        let mut all = self.active.iter_mut().chain(self.candidates.iter_mut());
        all.find(|fact| fact.is_key(failing, working))
    }
}

/// `facts.enabled` of the config, true when the key is missing.
pub fn enabled(config: &Value) -> bool {
    let Some(setting) = config.pointer("/facts/enabled") else {
        return true;
    };
    json_value::truthy(Some(setting))
}

pub fn state_path(main: &Path) -> PathBuf {
    repository::state_dir(main).join(STATE_FILE)
}

/// The facts of the repository whose main checkout is `main`, empty when it has none yet. A file
/// that is not JSON is an error, so a write never replaces what claude-shield could not read.
pub fn load(main: &Path) -> Result<FactsState> {
    let path = state_path(main);
    let value = read_json(&path, json!({}))?;
    Ok(FactsState::from_value(&value))
}

/// Written under the state folder, which keeps itself out of git.
pub fn save(main: &Path, state: &FactsState) -> Result<()> {
    project::ensure_project_dir(main)?;
    let path = state_path(main);
    let value = state.to_value();
    write_json_atomic(&path, &value)
}

fn remember(ids: &mut Vec<String>, id: &str) {
    let known = ids.iter().any(|known| known == id);
    if known {
        return;
    }
    ids.push(id.to_string());
    let extra = ids.len().saturating_sub(KEPT_SESSION_IDS);
    ids.drain(..extra);
}

fn confirm(state: &mut FactsState, id: &str, repair: &Repair) {
    let key = (repair.failing.clone(), repair.working.clone());
    if state.forgotten.contains(&key) {
        return;
    }
    let known = state.find_mut(&repair.failing, &repair.working).is_some();
    if !known {
        state.candidates.push(Fact {
            target: repair.target.clone(),
            failing: repair.failing.clone(),
            working: repair.working.clone(),
            failure: repair.failure,
            confirmed: Vec::new(),
            contradicted: Vec::new(),
        });
    }
    let Some(fact) = state.find_mut(&repair.failing, &repair.working) else {
        return;
    };
    fact.failure = repair.failure;
    remember(&mut fact.confirmed, id);
    fact.contradicted.clear();
}

/// A session where a fact's failing form worked as typed, without showing the repair, counts
/// against the fact.
fn contradict(facts: &mut [Fact], id: &str, found: &Findings) {
    for fact in facts {
        let confirmed_here = found.repairs.contains_key(&fact.key());
        let worked = found.worked.contains(&fact.failing);
        if worked && !confirmed_here {
            remember(&mut fact.contradicted, id);
        }
    }
}

fn is_retired(fact: &Fact) -> bool {
    fact.contradicted.len() >= RETIRED_AFTER_SESSIONS
}

fn is_confirmed_enough(fact: &Fact) -> bool {
    fact.confirmed.len() >= ACTIVE_AFTER_SESSIONS
}

/// Candidates seen in 3 sessions join the active facts, after the ones already there; facts
/// contradicted twice since their last confirmation go, and may be learned again later.
fn settle(state: &mut FactsState) {
    let candidates = std::mem::take(&mut state.candidates);
    for fact in candidates {
        if is_confirmed_enough(&fact) {
            state.active.push(fact);
            continue;
        }
        state.candidates.push(fact);
    }
    state.active.retain(|fact| !is_retired(fact));
    state.candidates.retain(|fact| !is_retired(fact));
    let extra = state.candidates.len().saturating_sub(KEPT_CANDIDATES);
    state.candidates.drain(..extra);
}

/// Adds what the session `id` showed in one reading.
fn learn_session(state: &mut FactsState, id: &str, calls: &[BashCall]) {
    let found = findings(calls);
    for repair in found.repairs.values() {
        confirm(state, id, repair);
    }
    contradict(&mut state.active, id, &found);
    contradict(&mut state.candidates, id, &found);
    settle(state);
}

/// Adds the Bash calls of each session read in a pass.
pub fn learn(state: &mut FactsState, reads: &[SessionRead]) {
    for read in reads {
        learn_session(state, &read.id, &read.reading.bash_calls);
    }
}

/// Under the repository's lock, which the caller holds: adds the sessions read in a pass and saves
/// the facts when they changed.
pub fn learn_and_save(main: &Path, reads: &[SessionRead]) -> Result<()> {
    if reads.is_empty() {
        return Ok(());
    }
    let mut state = load(main)?;
    let before = state.clone();
    learn(&mut state, reads);
    if state == before {
        return Ok(());
    }
    save(main, &state)
}

/// The SessionStart block: the header, then the first active facts that fit, 4 at most and 600
/// characters with the header. None when no fact fits.
pub fn block(state: &FactsState) -> Option<String> {
    let mut text = HEADER.to_string();
    let mut shown = 0;
    for fact in &state.active {
        if shown == BLOCK_FACTS {
            break;
        }
        let line = format!("\n- {}", fact.text());
        let length = text.chars().count() + line.chars().count();
        if length > BLOCK_CHARS {
            continue;
        }
        text.push_str(&line);
        shown += 1;
    }
    if shown == 0 {
        return None;
    }
    Some(text)
}

/// The block from the saved facts of the repository whose main checkout is `main`.
pub fn session_block(main: &Path) -> Result<Option<String>> {
    let state = load(main)?;
    Ok(block(&state))
}

/// Drops the active fact numbered `number` (from 1) for good; None when there is no such fact.
pub fn forget(state: &mut FactsState, number: usize) -> Option<Fact> {
    let place = number.checked_sub(1)?;
    if place >= state.active.len() {
        return None;
    }
    let fact = state.active.remove(place);
    state.forgotten.insert(fact.key());
    Some(fact)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;
    use crate::transcript::SessionReading;

    const FACT_TEXT: &str = "`pytest …` fails here with command not found; `uv run pytest …` works.";

    fn call(command: &str, exit_code: Option<i64>, error: &str) -> BashCall {
        BashCall { command: command.to_string(), exit_code, error: error.to_string() }
    }

    fn passed(command: &str) -> BashCall {
        call(command, Some(0), "")
    }

    fn not_found(command: &str, program: &str) -> BashCall {
        let error = format!("Exit code 127\n(eval):1: command not found: {program}");
        call(command, Some(127), &error)
    }

    fn repair_calls() -> Vec<BashCall> {
        vec![not_found("pytest -q", "pytest"), passed("uv run pytest -q"), passed("uv run pytest -q")]
    }

    fn read(id: &str, calls: Vec<BashCall>) -> SessionRead {
        let reading = SessionReading { bash_calls: calls, ..SessionReading::default() };
        SessionRead { id: id.to_string(), reading }
    }

    /// The state after `sessions` sessions that each made `calls`.
    fn learned(calls: &[BashCall], sessions: usize) -> FactsState {
        let mut state = FactsState::default();
        for number in 0..sessions {
            let id = format!("session-{number}");
            let reads = [read(&id, calls.to_vec())];
            learn(&mut state, &reads);
        }
        state
    }

    fn texts(state: &FactsState) -> Vec<String> {
        state.active.iter().map(Fact::text).collect()
    }

    fn learn_one(state: &mut FactsState, id: &str, calls: Vec<BashCall>) {
        let reads = [read(id, calls)];
        learn(state, &reads);
    }

    #[test]
    fn a_repair_becomes_a_fact_after_three_sessions() {
        let calls = repair_calls();
        let after_two = learned(&calls, 2);
        assert!(after_two.active.is_empty(), "{after_two:?}");
        assert_eq!(block(&after_two), None);
        let after_three = learned(&calls, 3);
        assert_eq!(texts(&after_three), [FACT_TEXT]);
        let shown = block(&after_three).unwrap();
        assert_eq!(shown, format!("{HEADER}\n- {FACT_TEXT}"));

        let windows = call("pytest -q", Some(1), "'pytest' is not recognized as an internal or external command,");
        let other_spellings = [
            (vec![windows, passed("uv run pytest -q")], FACT_TEXT),
            (vec![not_found("cd api && pytest -q", "pytest"), passed("cd api && uv run pytest")], FACT_TEXT),
            (
                vec![call("python -m pytest", Some(1), "/usr/bin/python: No module named pytest"), passed("python3 -m pytest -x")],
                "`python -m pytest …` fails here with a missing module; `python3 -m pytest …` works.",
            ),
            (
                vec![call(".venv/bin/pytest -q", Some(126), "Exit code 126\nzsh: permission denied: .venv/bin/pytest"), passed("uv run pytest")],
                "`.venv/bin/pytest …` fails here with permission denied; `uv run pytest …` works.",
            ),
            (
                vec![call("npx jest", Some(1), "Error: Cannot find module 'jest'"), passed("pnpm exec jest --ci")],
                "`npx jest …` fails here with a missing module; `pnpm exec jest …` works.",
            ),
        ];
        for (calls, expected) in other_spellings {
            let state = learned(&calls, 3);
            assert_eq!(texts(&state), [expected], "{calls:?}");
        }

        let long_path = format!("/{}/pytest", "deep".repeat(20));
        let never = [
            ("a test failure", vec![call("pytest -q", Some(1), "Exit code 1\n1 failed, 3 passed in 0.20s"), passed("uv run pytest -q")]),
            ("a chained command", vec![call("pytest -q; true", Some(127), "command not found: pytest"), passed("uv run pytest -q")]),
            ("an rtk error", vec![call("pytest -q", Some(127), "Exit code 127\nrtk: pytest: command not found"), passed("uv run pytest -q")]),
            ("a success with a variable in front", vec![not_found("pytest -q", "pytest"), passed("TOKEN=x pytest -q")]),
            ("a refused call", vec![call("pytest -q", None, "Permission to use Bash has been denied."), passed("uv run pytest -q")]),
            (
                "a compile error",
                vec![call("npx tsc", Some(2), "src/a.ts(1,20): error TS2307: Cannot find module 'zod'"), passed("pnpm exec tsc")],
            ),
            (
                "a permission error inside a test",
                vec![call("pytest -q", Some(1), "E   PermissionError: [Errno 13] Permission denied: '/etc/shadow'"), passed("uv run pytest -q")],
            ),
            (
                "a permission error on a path holding the program's name",
                vec![
                    call("pytest -q", Some(1), "E   PermissionError: [Errno 13] Permission denied: '/repo/.pytest_cache/v'"),
                    passed("uv run pytest -q"),
                ],
            ),
            ("a quoted form", vec![not_found("\"$HOME/bin/pytest\" -q", "pytest"), passed("uv run pytest -q")]),
            ("a form over 80 characters", vec![not_found(&long_path, "pytest"), passed("uv run pytest -q")]),
            ("the same form working", vec![not_found("pytest -q", "pytest"), passed("pytest -x")]),
            ("another target working", vec![not_found("pytest -q", "pytest"), passed("uv run ruff check")]),
            ("a success before the failure", vec![passed("uv run pytest -q"), not_found("pytest -q", "pytest")]),
        ];
        for (why, calls) in never {
            let state = learned(&calls, 3);
            assert!(state.active.is_empty(), "{why} made a fact: {state:?}");
        }
    }

    #[test]
    fn a_session_read_twice_counts_once() {
        let mut state = FactsState::default();
        for _ in 0..3 {
            learn_one(&mut state, "resumed", repair_calls());
        }
        assert!(state.active.is_empty(), "{state:?}");
    }

    #[test]
    fn a_fact_retires_after_its_failing_form_works_twice() {
        let mut state = learned(&repair_calls(), 3);
        assert_eq!(texts(&state), [FACT_TEXT]);
        learn_one(&mut state, "works-1", vec![passed("pytest -q")]);
        assert_eq!(texts(&state), [FACT_TEXT]);
        learn_one(&mut state, "works-1", vec![passed("pytest")]);
        assert_eq!(texts(&state), [FACT_TEXT], "one session counted twice");
        learn_one(&mut state, "confirms", repair_calls());
        learn_one(&mut state, "works-2", vec![passed("pytest -q")]);
        assert_eq!(texts(&state), [FACT_TEXT], "a contradiction before the last confirmation counted");
        let fixed_mid_session = vec![not_found("pytest -q", "pytest"), passed("pytest -q"), passed("uv run pytest -q")];
        learn_one(&mut state, "works-3", fixed_mid_session);
        assert!(state.active.is_empty(), "{state:?}");
        assert_eq!(block(&state), None);
        let relearned = {
            let mut state = state.clone();
            for number in 0..3 {
                learn_one(&mut state, &format!("again-{number}"), repair_calls());
            }
            state
        };
        assert_eq!(texts(&relearned), [FACT_TEXT], "a retired fact cannot be learned again");
    }

    /// Six facts whose working form is a folder of `padding` characters, then `<tool>`.
    fn six_facts(padding: usize) -> FactsState {
        let mut state = FactsState::default();
        for tool in ["alpha", "beta", "gamma", "delta", "epsilon", "zeta"] {
            let folder = "x".repeat(padding);
            let failing = format!("{tool} run");
            let working = format!(".tools/{folder}/bin/{tool} run");
            let calls = vec![not_found(&failing, tool), passed(&working)];
            for number in 0..3 {
                learn_one(&mut state, &format!("{tool}-{number}"), calls.clone());
            }
        }
        state
    }

    /// The fact lines of a block, each checked against the active facts in order.
    fn block_lines(state: &FactsState) -> usize {
        let shown = block(state).unwrap();
        let count = shown.chars().count();
        assert!(shown.starts_with(HEADER), "{shown}");
        assert!(count <= BLOCK_CHARS, "{count} characters:\n{shown}");
        let lines: Vec<&str> = shown.lines().skip(1).collect();
        for (line, fact) in lines.iter().zip(&state.active) {
            assert_eq!(*line, format!("- {}", fact.text()));
        }
        lines.len()
    }

    #[test]
    fn the_block_keeps_four_facts_within_six_hundred_characters() {
        let short = six_facts(2);
        assert_eq!(short.active.len(), 6);
        assert_eq!(block_lines(&short), BLOCK_FACTS);
        let long = six_facts(60);
        assert_eq!(long.active.len(), 6);
        assert_eq!(block_lines(&long), 3, "the 600 characters keep three of these");
        let few = FactsState { active: short.active[..2].to_vec(), ..FactsState::default() };
        assert_eq!(block_lines(&few), 2);
    }

    #[test]
    fn a_forgotten_fact_never_comes_back() {
        let mut state = learned(&repair_calls(), 3);
        assert_eq!(forget(&mut state, 0), None);
        assert_eq!(forget(&mut state, 2), None);
        let gone = forget(&mut state, 1).unwrap();
        assert_eq!(gone.text(), FACT_TEXT);
        for number in 0..3 {
            learn_one(&mut state, &format!("later-{number}"), repair_calls());
        }
        assert!(state.active.is_empty(), "{state:?}");
        assert!(state.candidates.is_empty(), "{state:?}");
    }

    #[test]
    fn the_state_survives_a_save_and_a_load() {
        let dir = TempDir::new();
        let main = dir.path();
        assert_eq!(load(main).unwrap(), FactsState::default());
        let mut state = learned(&repair_calls(), 3);
        learn_one(&mut state, "candidate", vec![not_found("ruff check", "ruff"), passed("uv run ruff check")]);
        learn_one(&mut state, "works", vec![passed("pytest -q")]);
        state.forgotten.insert(("make".to_string(), "gmake".to_string()));
        save(main, &state).unwrap();
        assert_eq!(load(main).unwrap(), state);
        std::fs::write(state_path(main), "not json").unwrap();
        assert!(load(main).is_err());
    }

    #[test]
    fn facts_are_on_unless_the_config_turns_them_off() {
        assert!(enabled(&json!({})));
        assert!(enabled(&json!({"facts": {"enabled": true}})));
        assert!(!enabled(&json!({"facts": {"enabled": false}})));
    }
}
