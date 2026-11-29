//! Tool pruning evidence: which MCP tools a repository never uses, from the sessions claude-shield
//! saw there. Every checkout of a repository shares one state, `<main>/.claude-shield/prune.json`.
//! Each SessionStart registers its session, then reads the other registered sessions whose
//! transcript has been quiet for an hour, each from where its last reading stopped.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::error::Result;
use crate::jsonio::{read_json, write_json_atomic};
use crate::repository::{self, StateLock};
use crate::{paths, project, settings_file, system, tokeneconomizer};
use crate::transcript::{self, SessionReading};

const STATE_FILE: &str = "prune.json";
/// A transcript unchanged for this long belongs to a session that ended or paused.
pub const QUIET_SECONDS: f64 = 60.0 * 60.0;
const KEEP_SECONDS: f64 = 30.0 * 24.0 * 60.0 * 60.0;
/// A proposal that waited this long is written in auto mode even while the repository is busy.
const AUTO_WAIT_SECONDS: f64 = 24.0 * 60.0 * 60.0;
/// Once TokenEconomizer is on, claude-shield's rules go back after this long even while the
/// repository is busy.
const GIVE_BACK_WAIT_SECONDS: f64 = 24.0 * 60.0 * 60.0;
/// What `claude-shield prune` and `claude-shield facts` print instead of their work while
/// TokenEconomizer is on.
const STEPPED_ASIDE: &str = "Result: TokenEconomizer is on in Claude Code and prunes tools itself, so claude-shield's tool \
                             pruning and command facts step aside.";
pub const MIN_PROMPTS: u64 = 10;
pub const MIN_SESSIONS_FOR_PROMPTS: u64 = 2;
pub const ENOUGH_SESSIONS: u64 = 5;
const BYTES_PER_TOKEN: u64 = 4;
const MCP_PREFIX: &str = "mcp__";
/// The desktop app's own session tools: its task list and turn wrap-up run through them.
const DESKTOP_PREFIX: &str = "mcp__ccd_";
const SERVER_SEPARATOR: &str = "__";

/// How much one SessionStart reads; the rest waits for the next one. Claude Code gives the hook 20
/// seconds in all.
#[derive(Clone, Copy, Debug)]
pub struct Budget {
    pub sessions: usize,
    pub time: Duration,
}

pub const READ_BUDGET: Budget = Budget { sessions: 10, time: Duration::from_secs(2) };

/// `prune.mode` of the config: `propose` names the rules once and waits for the person, `auto`
/// writes them by itself while the repository is quiet, `off` does neither.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    Off,
    Propose,
    Auto,
}

/// The `prune` keys of the config.
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub mode: Mode,
    /// Glob patterns of tools never proposed, such as `mcp__github__*`.
    pub protect: Vec<String>,
}

/// A mode claude-shield does not know reads as `propose`, the default, so a typo never makes it
/// write by itself.
pub fn settings(config: &Value) -> Settings {
    let mode_text = config.pointer("/prune/mode").and_then(Value::as_str);
    let mode = match mode_text {
        Some("off") => Mode::Off,
        Some("auto") => Mode::Auto,
        _ => Mode::Propose,
    };
    let protect = name_list(config.pointer("/prune/protect"));
    Settings { mode, protect }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RegisteredSession {
    pub id: String,
    pub transcript: PathBuf,
    /// Where the next reading of its transcript starts.
    pub offset: u64,
    /// Unix seconds.
    pub registered_at: i64,
    /// The candidate tools it listed so far, and its prompts so far: a later reading of a resumed
    /// session adds its new prompts without counting the session twice.
    pub listed: BTreeSet<String>,
    pub prompts: u64,
}

/// The sessions that listed a tool without using it, and their prompts.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Idle {
    pub sessions: u64,
    pub prompts: u64,
}

/// The rules of the current proposal, and since when (unix seconds) a proposal has been waiting.
#[derive(Clone, Debug, PartialEq)]
pub struct Pending {
    pub rules: Vec<String>,
    pub since: i64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PruneState {
    pub sessions: Vec<RegisteredSession>,
    /// Per candidate tool.
    pub idle: BTreeMap<String, Idle>,
    /// The definition bytes of each candidate tool seen, from its latest listing.
    pub sizes: BTreeMap<String, u64>,
    /// Candidate tools used at least once.
    pub used: BTreeSet<String>,
    /// Rules the person took back: never proposed again.
    pub kept: BTreeSet<String>,
    /// The rules claude-shield wrote, per settings file.
    pub applied: BTreeMap<String, BTreeSet<String>>,
    pub pending: Option<Pending>,
    /// The rules a SessionStart line already named.
    pub announced: BTreeSet<String>,
    /// When a SessionStart first found TokenEconomizer on while claude-shield's rules were in force
    /// (unix seconds): the rules go back a day later at the latest.
    pub tokeneconomizer_seen: Option<i64>,
}

/// One registered session read in a pass, for the command facts.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionRead {
    pub id: String,
    pub reading: SessionReading,
}

/// A deny rule ready to propose.
#[derive(Clone, Debug, PartialEq)]
pub struct ProposedRule {
    /// `mcp__<server>` for a whole server, else the tool's name.
    pub rule: String,
    pub tools: Vec<String>,
    /// What the rule saves on each request: the definition bytes of its tools divided by 4.
    pub tokens: u64,
    /// The evidence behind the rule, the weakest of its tools for a server.
    pub sessions: u64,
    pub prompts: u64,
}

fn text_of(value: Option<&Value>) -> String {
    let text = value.and_then(Value::as_str);
    text.unwrap_or("").to_string()
}

fn count_of(value: Option<&Value>) -> u64 {
    let count = value.and_then(Value::as_u64);
    count.unwrap_or(0)
}

fn seconds_of(value: Option<&Value>) -> i64 {
    let seconds = value.and_then(Value::as_i64);
    seconds.unwrap_or(0)
}

fn name_list(value: Option<&Value>) -> Vec<String> {
    let mut names = Vec::new();
    let Some(Value::Array(items)) = value else {
        return names;
    };
    for item in items {
        if let Some(name) = item.as_str() {
            names.push(name.to_string());
        }
    }
    names
}

fn name_set(value: Option<&Value>) -> BTreeSet<String> {
    let names = name_list(value);
    names.into_iter().collect()
}

fn names_value<'a>(names: impl IntoIterator<Item = &'a String>) -> Value {
    let items = names.into_iter().map(|name| Value::from(name.as_str()));
    Value::Array(items.collect())
}

fn fields_of(value: Option<&Value>) -> Map<String, Value> {
    match value {
        Some(Value::Object(fields)) => fields.clone(),
        _ => Map::new(),
    }
}

/// `names` as a bitmap over `table` in hex, four names per digit. A session lists hundreds of MCP
/// names, nearly the same in every session of a repository, so the names are written once in the
/// table and each session keeps a few hundred digits instead of a list.
fn bitmap_text(names: &BTreeSet<String>, table: &[&String]) -> String {
    let digit_count = table.len().div_ceil(4);
    let mut nibbles = vec![0u32; digit_count];
    for (position, name) in table.iter().enumerate() {
        if names.contains(*name) {
            let digit = position / 4;
            let bit = position % 4;
            nibbles[digit] |= 1 << bit;
        }
    }
    let mut text = String::new();
    for nibble in nibbles {
        let digit = char::from_digit(nibble, 16).unwrap_or('0');
        text.push(digit);
    }
    text
}

fn names_from_bitmap(text: &str, table: &[String]) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for (place, digit) in text.chars().enumerate() {
        let Some(nibble) = digit.to_digit(16) else {
            continue;
        };
        for bit in 0..4 {
            let is_set = (nibble >> bit) & 1 == 1;
            let position = place * 4 + bit;
            let name = table.get(position);
            if let (true, Some(name)) = (is_set, name) {
                names.insert(name.clone());
            }
        }
    }
    names
}

impl RegisteredSession {
    fn from_value(value: &Value, table: &[String]) -> Option<RegisteredSession> {
        let id = text_of(value.get("id"));
        let transcript = text_of(value.get("transcript"));
        let incomplete = id.is_empty() || transcript.is_empty();
        if incomplete {
            return None;
        }
        let listed_text = text_of(value.get("listed"));
        let listed = names_from_bitmap(&listed_text, table);
        Some(RegisteredSession {
            id,
            transcript: PathBuf::from(transcript),
            offset: count_of(value.get("offset")),
            registered_at: seconds_of(value.get("registered_at")),
            listed,
            prompts: count_of(value.get("prompts")),
        })
    }

    fn to_value(&self, table: &[&String]) -> Value {
        json!({
            "id": self.id,
            "transcript": self.transcript.to_string_lossy(),
            "offset": self.offset,
            "registered_at": self.registered_at,
            "listed": bitmap_text(&self.listed, table),
            "prompts": self.prompts,
        })
    }
}

impl PruneState {
    /// Missing or mistyped keys read as empty, so an older or hand-edited file still loads.
    pub fn from_value(value: &Value) -> PruneState {
        let mut state = PruneState::default();
        let table = name_list(value.get("listed_names"));
        if let Some(Value::Array(sessions)) = value.get("sessions") {
            for session in sessions {
                let registered = RegisteredSession::from_value(session, &table);
                state.sessions.extend(registered);
            }
        }
        for (name, idle) in fields_of(value.get("idle")) {
            let sessions = count_of(idle.get("sessions"));
            let prompts = count_of(idle.get("prompts"));
            state.idle.insert(name, Idle { sessions, prompts });
        }
        for (name, bytes) in fields_of(value.get("sizes")) {
            let bytes = count_of(Some(&bytes));
            state.sizes.insert(name, bytes);
        }
        state.used = name_set(value.get("used"));
        state.kept = name_set(value.get("kept"));
        for (file, rules) in fields_of(value.get("applied")) {
            let rules = name_set(Some(&rules));
            state.applied.insert(file, rules);
        }
        if let Some(Value::Object(pending)) = value.get("pending") {
            let rules = name_list(pending.get("rules"));
            let since = seconds_of(pending.get("since"));
            state.pending = Some(Pending { rules, since });
        }
        state.announced = name_set(value.get("announced"));
        let seen = value.get("tokeneconomizer_seen");
        state.tokeneconomizer_seen = seen.and_then(Value::as_i64);
        state
    }

    pub fn to_value(&self) -> Value {
        let mut table = BTreeSet::new();
        for session in &self.sessions {
            table.extend(session.listed.iter());
        }
        let table: Vec<&String> = table.into_iter().collect();
        let mut sessions = Vec::new();
        for session in &self.sessions {
            sessions.push(session.to_value(&table));
        }
        let mut idle = Map::new();
        for (name, counts) in &self.idle {
            let counts = json!({"sessions": counts.sessions, "prompts": counts.prompts});
            idle.insert(name.clone(), counts);
        }
        let mut applied = Map::new();
        for (file, rules) in &self.applied {
            applied.insert(file.clone(), names_value(rules));
        }
        let pending = match &self.pending {
            Some(pending) => json!({"rules": names_value(&pending.rules), "since": pending.since}),
            None => Value::Null,
        };
        json!({
            "listed_names": names_value(table),
            "sessions": sessions,
            "idle": idle,
            "sizes": self.sizes,
            "used": names_value(&self.used),
            "kept": names_value(&self.kept),
            "applied": applied,
            "pending": pending,
            "announced": names_value(&self.announced),
            "tokeneconomizer_seen": self.tokeneconomizer_seen,
        })
    }
}

pub fn state_path(main: &Path) -> PathBuf {
    repository::state_dir(main).join(STATE_FILE)
}

/// The state of the repository whose main checkout is `main`, empty when it has none yet. A file
/// that is not JSON is an error, so a write never replaces what claude-shield could not read.
pub fn load(main: &Path) -> Result<PruneState> {
    let path = state_path(main);
    let value = read_json(&path, json!({}))?;
    Ok(PruneState::from_value(&value))
}

/// Written under the state folder, which keeps itself out of git.
pub fn save(main: &Path, state: &PruneState) -> Result<()> {
    project::ensure_project_dir(main)?;
    let path = state_path(main);
    let value = state.to_value();
    write_json_atomic(&path, &value)
}

/// Adds a session. One already registered keeps its offset, so a resumed session is read on from
/// where its last reading stopped.
pub fn register(state: &mut PruneState, id: &str, transcript: &Path, now: f64) {
    let known = state.sessions.iter().any(|session| session.id == id);
    if known {
        return;
    }
    state.sessions.push(RegisteredSession {
        id: id.to_string(),
        transcript: transcript.to_path_buf(),
        offset: 0,
        registered_at: now as i64,
        listed: BTreeSet::new(),
        prompts: 0,
    });
}

/// The server of an MCP tool: `mcp__<server>__<tool>`. Server names hold single underscores and
/// hyphens, so the first `__` after the prefix ends the server.
fn server_of(name: &str) -> Option<&str> {
    let rest = name.strip_prefix(MCP_PREFIX)?;
    let (server, tool) = rest.split_once(SERVER_SEPARATOR)?;
    let complete = !server.is_empty() && !tool.is_empty();
    if !complete {
        return None;
    }
    Some(server)
}

fn server_rule(server: &str) -> String {
    format!("{MCP_PREFIX}{server}")
}

/// Only MCP tools can be hidden: a built-in tool may be demanded by a prompt or a skill, and a fixed
/// list of built-ins goes stale with each Claude Code release. The desktop app's tools stay too.
pub fn is_candidate(name: &str) -> bool {
    let is_desktop = name.starts_with(DESKTOP_PREFIX);
    let has_server = server_of(name).is_some();
    has_server && !is_desktop
}

fn contribution(listed: bool, prompts: u64) -> Idle {
    let counts = listed && prompts > 0;
    if !counts {
        return Idle::default();
    }
    Idle { sessions: 1, prompts }
}

/// Adds one reading of the registered session at `place` to the evidence. A tool listed anywhere in
/// a session is idle over all of that session's prompts, and a session counts once it has a
/// prompt; a later reading of the same session adds its new prompts, never a second session.
fn apply_reading(state: &mut PruneState, place: usize, reading: &SessionReading) {
    for name in &reading.used {
        if is_candidate(name) {
            state.used.insert(name.clone());
        }
    }
    for (name, bytes) in &reading.loaded {
        if !is_candidate(name) {
            continue;
        }
        let size = state.sizes.entry(name.clone()).or_insert(0);
        if *bytes > 0 {
            *size = *bytes;
        }
    }
    let session = &mut state.sessions[place];
    let prompts_before = session.prompts;
    let prompts_after = prompts_before + reading.prompts;
    let listed_before = session.listed.clone();
    for name in reading.loaded.keys() {
        if is_candidate(name) {
            session.listed.insert(name.clone());
        }
    }
    for name in &session.listed {
        let was_listed = listed_before.contains(name);
        let before = contribution(was_listed, prompts_before);
        let after = contribution(true, prompts_after);
        let idle = state.idle.entry(name.clone()).or_default();
        idle.sessions += after.sessions - before.sessions;
        idle.prompts += after.prompts - before.prompts;
    }
    session.prompts = prompts_after;
    session.offset = reading.offset;
}

/// Whether a transcript was last changed more than an hour before `now`; false when it is missing.
pub fn transcript_is_quiet(transcript: &Path, now: f64) -> bool {
    let Ok(changed) = system::mtime(transcript) else {
        return false;
    };
    now - changed > QUIET_SECONDS
}

fn has_quiet_news(session: &RegisteredSession, now: f64) -> bool {
    let Ok(metadata) = fs::metadata(&session.transcript) else {
        return false;
    };
    let grown = metadata.len() > session.offset;
    grown && transcript_is_quiet(&session.transcript, now)
}

/// Whether a registered session looks finished or paused: its transcript unchanged for an hour,
/// or, before Claude Code wrote any, an hour gone since it registered.
fn session_is_quiet(session: &RegisteredSession, now: f64) -> bool {
    let written = system::exists(&session.transcript);
    if written {
        return transcript_is_quiet(&session.transcript, now);
    }
    let age = now - session.registered_at as f64;
    age > QUIET_SECONDS
}

/// Whether a session's transcript grew past where its last reading stopped.
fn has_unread(session: &RegisteredSession) -> bool {
    let Ok(metadata) = fs::metadata(&session.transcript) else {
        return false;
    };
    metadata.len() > session.offset
}

fn waited_a_day(state: &PruneState, now: f64) -> bool {
    let Some(pending) = &state.pending else {
        return false;
    };
    let waited = now - pending.since as f64;
    waited >= AUTO_WAIT_SECONDS
}

/// Whether auto mode may write the deny rules now. A deny list changes the tools of every request,
/// so a conversation resumed after the change sends its whole history to the prompt cache again:
/// auto mode waits until every other registered session is quiet and fully read, or until the
/// proposal has waited 24 hours.
pub fn may_write(state: &PruneState, current: &str, now: f64) -> bool {
    if waited_a_day(state, now) {
        return true;
    }
    for session in &state.sessions {
        if session.id == current {
            continue;
        }
        let quiet = session_is_quiet(session, now);
        let unread = has_unread(session);
        if !quiet || unread {
            return false;
        }
    }
    true
}

/// Whether TokenEconomizer runs in Claude Code's sessions, from ~/.claude/settings.json. It prunes
/// tools by itself, so claude-shield's tool pruning and command facts step aside: one repository
/// never keeps two deny lists.
pub fn tokeneconomizer_prunes() -> Result<bool> {
    let settings = settings_file::load(&paths::settings_path())?;
    let present = tokeneconomizer::is_present(&settings);
    Ok(present)
}

/// The line a command prints instead of its work while TokenEconomizer is on; None otherwise.
pub fn stepped_aside_line() -> Result<Option<&'static str>> {
    let aside = tokeneconomizer_prunes()?;
    if !aside {
        return Ok(None);
    }
    Ok(Some(STEPPED_ASIDE))
}

/// Records the first SessionStart that found TokenEconomizer on while rules were in force.
pub fn note_tokeneconomizer(state: &mut PruneState, now: f64) {
    state.tokeneconomizer_seen.get_or_insert(now as i64);
}

fn others_are_quiet(state: &PruneState, current: &str, now: f64) -> bool {
    for session in &state.sessions {
        if session.id == current {
            continue;
        }
        if !session_is_quiet(session, now) {
            return false;
        }
    }
    true
}

/// Whether a SessionStart that found TokenEconomizer on gives claude-shield's rules back now. Like
/// auto mode's write, it waits until every other registered session is quiet, or a day after
/// TokenEconomizer was first seen. Unread transcripts do not hold it back: nothing is read any more.
pub fn may_give_back(state: &PruneState, current: &str, now: f64) -> bool {
    if let Some(seen) = state.tokeneconomizer_seen {
        let waited = now - seen as f64;
        if waited >= GIVE_BACK_WAIT_SECONDS {
            return true;
        }
    }
    others_are_quiet(state, current, now)
}

/// After every rule went back for TokenEconomizer: the clock stops, and the rules count as never
/// announced, so they are proposed again if TokenEconomizer is turned off.
pub fn gave_back(state: &mut PruneState, rules: &BTreeSet<String>) {
    state.tokeneconomizer_seen = None;
    state.announced.retain(|rule| !rules.contains(rule));
}

fn drop_old_sessions(state: &mut PruneState, now: f64) {
    state.sessions.retain(|session| {
        let age = now - session.registered_at as f64;
        age <= KEEP_SECONDS
    });
}

/// Reads the registered sessions other than `current` whose transcript grew and then stayed quiet
/// for an hour, each from its offset, until the budget is spent. Drops the sessions registered more
/// than 30 days ago. A missing transcript is skipped and stays registered: Claude Code may not have
/// written it yet. A session with nothing new takes no place in the budget.
pub fn read_quiet_sessions(state: &mut PruneState, current: &str, now: f64, budget: &Budget) -> Vec<SessionRead> {
    drop_old_sessions(state, now);
    let started = Instant::now();
    let mut reads = Vec::new();
    for place in 0..state.sessions.len() {
        let out_of_budget = reads.len() >= budget.sessions || started.elapsed() >= budget.time;
        if out_of_budget {
            break;
        }
        let session = &state.sessions[place];
        let is_current = session.id == current;
        if is_current || !has_quiet_news(session, now) {
            continue;
        }
        let Ok(reading) = transcript::read_session(&session.transcript, session.offset) else {
            continue;
        };
        let id = session.id.clone();
        apply_reading(state, place, &reading);
        reads.push(SessionRead { id, reading });
    }
    reads
}

/// One SessionStart's work on the repository's state. The lock stays held until the pass is
/// dropped, so the caller can update the state and save it again.
#[derive(Debug)]
pub struct Pass {
    pub state: PruneState,
    pub reads: Vec<SessionRead>,
    _lock: StateLock,
}

/// Under the repository's lock: registers the session, reads the quiet ones and saves the state.
/// None while another session holds the lock: this one goes on without waiting, and stays
/// unregistered.
pub fn register_and_read(main: &Path, id: &str, transcript: &Path, now: f64, budget: &Budget) -> Result<Option<Pass>> {
    let Some(lock) = repository::try_lock(main)? else {
        return Ok(None);
    };
    let mut state = load(main)?;
    register(&mut state, id, transcript, now);
    let reads = read_quiet_sessions(&mut state, id, now, budget);
    save(main, &state)?;
    Ok(Some(Pass { state, reads, _lock: lock }))
}

/// The repository's state under its lock, for a command that changes it without registering a
/// session. None while another session still holds the lock after `wait`.
pub fn open(main: &Path, wait: Duration) -> Result<Option<Pass>> {
    let Some(lock) = repository::lock_within(main, wait)? else {
        return Ok(None);
    };
    let state = load(main)?;
    Ok(Some(Pass { state, reads: Vec::new(), _lock: lock }))
}

/// The evidence rule: idle over at least 10 prompts in at least 2 sessions, or over 5 sessions.
pub fn qualifies(idle: &Idle) -> bool {
    let enough_sessions_for_prompts = idle.sessions >= MIN_SESSIONS_FOR_PROMPTS;
    let enough_prompts = idle.prompts >= MIN_PROMPTS && enough_sessions_for_prompts;
    let enough_sessions = idle.sessions >= ENOUGH_SESSIONS;
    enough_prompts || enough_sessions
}

/// `*` matches any run of characters, `?` one character, anything else itself.
fn glob_matches(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    let mut at_pattern = 0;
    let mut at_name = 0;
    let mut last_star: Option<(usize, usize)> = None;
    while at_name < name.len() {
        let wanted = pattern.get(at_pattern);
        if wanted == Some(&'*') {
            last_star = Some((at_pattern, at_name));
            at_pattern += 1;
            continue;
        }
        let matches_one = wanted == Some(&'?') || wanted == Some(&name[at_name]);
        if matches_one {
            at_pattern += 1;
            at_name += 1;
            continue;
        }
        let Some((star, star_name)) = last_star else {
            return false;
        };
        at_pattern = star + 1;
        at_name = star_name + 1;
        last_star = Some((star, star_name + 1));
    }
    while pattern.get(at_pattern) == Some(&'*') {
        at_pattern += 1;
    }
    at_pattern == pattern.len()
}

/// Every rule claude-shield wrote, in any settings file.
pub fn applied_rules(state: &PruneState) -> BTreeSet<String> {
    let mut rules = BTreeSet::new();
    for written in state.applied.values() {
        rules.extend(written.iter().cloned());
    }
    rules
}

/// Whether a choice keeps `tool` out of every proposal: a protect pattern, a rule the person took
/// back, or a rule already written. Each may name the tool or its whole server.
fn is_held_back(tool: &str, server: &str, protect: &[String], chosen: &BTreeSet<String>) -> bool {
    let whole = server_rule(server);
    for pattern in protect {
        let names_tool = glob_matches(pattern, tool);
        let names_server = glob_matches(pattern, &whole);
        if names_tool || names_server {
            return true;
        }
    }
    let chose_tool = chosen.contains(tool);
    let chose_server = chosen.contains(&whole);
    chose_tool || chose_server
}

fn is_idle(state: &PruneState, tool: &str) -> bool {
    if state.used.contains(tool) {
        return false;
    }
    let Some(idle) = state.idle.get(tool) else {
        return false;
    };
    qualifies(idle)
}

/// Every candidate tool seen in the repository, by server.
fn seen_by_server(state: &PruneState) -> BTreeMap<String, BTreeSet<String>> {
    let mut seen = BTreeSet::new();
    seen.extend(state.sizes.keys());
    seen.extend(state.idle.keys());
    seen.extend(state.used.iter());
    let mut servers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for tool in seen {
        if !is_candidate(tool) {
            continue;
        }
        let Some(server) = server_of(tool) else {
            continue;
        };
        let tools = servers.entry(server.to_string()).or_default();
        tools.insert(tool.clone());
    }
    servers
}

fn proposed_rule(state: &PruneState, rule: String, tools: Vec<String>) -> ProposedRule {
    let mut bytes = 0;
    let mut sessions = u64::MAX;
    let mut prompts = u64::MAX;
    for tool in &tools {
        let size = state.sizes.get(tool).copied();
        bytes += size.unwrap_or(0);
        let idle = state.idle.get(tool).copied();
        let idle = idle.unwrap_or_default();
        sessions = sessions.min(idle.sessions);
        prompts = prompts.min(idle.prompts);
    }
    let tokens = bytes / BYTES_PER_TOKEN;
    ProposedRule { rule, tools, tokens, sessions, prompts }
}

fn most_tokens_first(left: &ProposedRule, right: &ProposedRule) -> Ordering {
    let by_tokens = right.tokens.cmp(&left.tokens);
    by_tokens.then_with(|| left.rule.cmp(&right.rule))
}

/// The deny rules the evidence supports, most tokens first. A server whose every seen tool
/// qualifies becomes one `mcp__<server>` rule, so a tool it adds later is hidden too; otherwise each
/// qualifying tool is a rule of its own. Tools matching a `protect` glob pattern, kept by the
/// person, or covered by a rule claude-shield already wrote are left out, and keep their server
/// from being proposed whole.
pub fn proposal(state: &PruneState, protect: &[String]) -> Vec<ProposedRule> {
    let mut chosen = state.kept.clone();
    chosen.extend(applied_rules(state));
    let mut rules = Vec::new();
    for (server, tools) in seen_by_server(state) {
        let mut ready = Vec::new();
        for tool in &tools {
            let held_back = is_held_back(tool, &server, protect, &chosen);
            if !held_back && is_idle(state, tool) {
                ready.push(tool.clone());
            }
        }
        let whole = ready.len() == tools.len();
        if whole {
            rules.push(proposed_rule(state, server_rule(&server), ready));
            continue;
        }
        for tool in ready {
            let single = vec![tool.clone()];
            rules.push(proposed_rule(state, tool, single));
        }
    }
    rules.sort_by(most_tokens_first);
    rules
}

/// Whether a deny entry of `denied` already hides every tool of `rule`: the rule itself, or its
/// whole server.
fn is_denied(rule: &ProposedRule, denied: &BTreeSet<String>) -> bool {
    if denied.contains(&rule.rule) {
        return true;
    }
    let Some(server) = server_of(&rule.rule) else {
        return false;
    };
    let whole = server_rule(server);
    denied.contains(&whole)
}

/// `proposal` less the rules a deny entry already covers.
pub fn without_denied(proposal: Vec<ProposedRule>, denied: &BTreeSet<String>) -> Vec<ProposedRule> {
    let mut open = Vec::new();
    for rule in proposal {
        if !is_denied(&rule, denied) {
            open.push(rule);
        }
    }
    open
}

pub fn rule_names(proposal: &[ProposedRule]) -> Vec<String> {
    proposal.iter().map(|rule| rule.rule.clone()).collect()
}

/// Records the current proposal. It keeps the time a proposal first started waiting, which the
/// 24-hour rule of auto mode reads; an empty proposal clears it.
pub fn update_pending(state: &mut PruneState, proposal: &[ProposedRule], now: f64) {
    let rules = rule_names(proposal);
    if rules.is_empty() {
        state.pending = None;
        return;
    }
    let waiting_since = state.pending.as_ref().map(|pending| pending.since);
    let since = waiting_since.unwrap_or(now as i64);
    state.pending = Some(Pending { rules, since });
}

/// Whether `proposal` holds a rule no SessionStart line named yet.
pub fn is_new(state: &PruneState, proposal: &[ProposedRule]) -> bool {
    proposal.iter().any(|rule| !state.announced.contains(&rule.rule))
}

pub fn mark_announced(state: &mut PruneState, proposal: &[ProposedRule]) {
    for rule in proposal {
        state.announced.insert(rule.rule.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    const HOUR: f64 = 3600.0;
    const DAY: f64 = 24.0 * HOUR;
    const TOOL_BYTES: u64 = 400;
    const BUILT_INS: [&str; 6] = ["Agent", "Skill", "advisor", "Bash", "ReportFindings", "mcp__ccd_turn__wrap_up"];
    const IDLE_RULES: [&str; 4] = ["mcp__alpha", "mcp__beta__archive", "mcp__delta", "mcp__gamma"];

    fn reading(loaded: &[&str], used: &[&str], prompts: u64) -> SessionReading {
        let mut sizes = BTreeMap::new();
        for name in loaded {
            sizes.insert(name.to_string(), TOOL_BYTES);
        }
        let used = used.iter().map(|name| name.to_string()).collect();
        SessionReading { loaded: sizes, used, prompts, ..SessionReading::default() }
    }

    /// Registers `id` and adds `reading` to the evidence, as a pass would after reading it.
    fn add(state: &mut PruneState, id: &str, reading: &SessionReading) {
        let transcript = PathBuf::from(format!("/sessions/{id}.jsonl"));
        register(state, id, &transcript, 0.0);
        let place = state.sessions.iter().position(|session| session.id == id).unwrap();
        apply_reading(state, place, reading);
    }

    fn rules(proposal: &[ProposedRule]) -> Vec<&str> {
        let mut names: Vec<&str> = proposal.iter().map(|rule| rule.rule.as_str()).collect();
        names.sort();
        names
    }

    fn protect(patterns: &[&str]) -> Vec<String> {
        patterns.iter().map(|pattern| pattern.to_string()).collect()
    }

    /// A fixture of tests/fixtures/prune with its placeholders filled in.
    fn fixture(name: &str, id: &str) -> String {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/prune").join(name);
        let template = fs::read_to_string(path).unwrap();
        let with_session = template.replace("@SESSION@", id);
        let with_cwd = with_session.replace("@CWD@", "/work/repo");
        with_cwd.replace("@TIME@", "2026-12-06T10:00:00.000Z")
    }

    /// Writes session `id` of session.jsonl, with `extra` lines after it and the subagent fixture
    /// when asked, and registers it at `now`.
    fn add_fixture_session(state: &mut PruneState, folder: &Path, id: &str, extra: &[String], subagent: bool, now: f64) {
        let transcript = folder.join(format!("{id}.jsonl"));
        let mut text = fixture("session.jsonl", id);
        for line in extra {
            text.push_str(line);
            text.push('\n');
        }
        fs::write(&transcript, text).unwrap();
        if subagent {
            let path = folder.join(id).join("subagents").join("agent-a1.jsonl");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, fixture("subagent.jsonl", id)).unwrap();
        }
        register(state, id, &transcript, now);
    }

    fn call_line(name: &str) -> String {
        let call = json!({"type": "tool_use", "id": "toolu_extra", "name": name, "input": {}});
        json!({"type": "assistant", "message": {"role": "assistant", "content": [call]}}).to_string()
    }

    #[test]
    fn evidence_needs_two_sessions_and_ten_prompts_or_five_sessions() {
        let cases = [
            (1, 10, false),
            (1, 40, false),
            (2, 9, false),
            (2, 10, true),
            (3, 9, false),
            (4, 9, false),
            (4, 30, true),
            (5, 5, true),
            (6, 6, true),
        ];
        for (sessions, prompts, expected) in cases {
            let idle = Idle { sessions, prompts };
            assert_eq!(qualifies(&idle), expected, "{idle:?}");
        }
        let mut state = PruneState::default();
        add(&mut state, "s1", &reading(&["mcp__alpha__fetch"], &[], 4));
        add(&mut state, "s1", &reading(&["mcp__alpha__search"], &[], 1));
        let listed_late = Idle { sessions: 1, prompts: 5 };
        assert_eq!(state.idle["mcp__alpha__fetch"], listed_late);
        assert_eq!(state.idle["mcp__alpha__search"], listed_late);
        add(&mut state, "s2", &reading(&["mcp__alpha__fetch"], &[], 0));
        assert_eq!(state.idle["mcp__alpha__fetch"], listed_late);
        assert!(proposal(&state, &[]).is_empty());
        add(&mut state, "s2", &reading(&[], &[], 5));
        assert_eq!(state.idle["mcp__alpha__fetch"], Idle { sessions: 2, prompts: 10 });
        assert_eq!(state.idle["mcp__alpha__search"], listed_late);
        assert_eq!(rules(&proposal(&state, &[])), ["mcp__alpha__fetch"]);
    }

    #[test]
    fn only_unprotected_mcp_tools_are_candidates() {
        let mut state = PruneState::default();
        let mut loaded = BUILT_INS.to_vec();
        loaded.extend(["mcp__alpha__fetch", "mcp__alpha__search", "mcp__beta__query", "mcp__beta__archive", "mcp__gamma__deploy"]);
        for index in 0..50 {
            let id = format!("s{index}");
            add(&mut state, &id, &reading(&loaded, &["Bash"], 3));
        }
        let found = proposal(&state, &protect(&["mcp__gamma__*"]));
        assert_eq!(rules(&found), ["mcp__alpha", "mcp__beta"]);
        let alpha = found.iter().find(|rule| rule.rule == "mcp__alpha").unwrap();
        assert_eq!(alpha.tools, ["mcp__alpha__fetch", "mcp__alpha__search"]);
        assert_eq!(alpha.tokens, 2 * TOOL_BYTES / 4);
        assert_eq!((alpha.sessions, alpha.prompts), (50, 150));
        let unprotected = proposal(&state, &[]);
        assert_eq!(rules(&unprotected), ["mcp__alpha", "mcp__beta", "mcp__gamma"]);
        assert_eq!(rules(&proposal(&state, &protect(&["mcp__gamma"]))), ["mcp__alpha", "mcp__beta"]);
        for name in BUILT_INS {
            assert!(!is_candidate(name), "{name}");
            assert!(!state.idle.contains_key(name), "{name}");
        }
        state.kept.insert("mcp__alpha".to_string());
        add(&mut state, "late", &reading(&["mcp__alpha__new"], &[], 3));
        let file = "/repo/.claude/settings.local.json".to_string();
        let written = BTreeSet::from(["mcp__beta__archive".to_string()]);
        state.applied.insert(file, written);
        let rest = proposal(&state, &protect(&["mcp__gamma__*"]));
        assert_eq!(rules(&rest), ["mcp__beta__query"]);
    }

    #[test]
    fn a_tool_used_once_is_never_proposed() {
        let dir = TempDir::new();
        let now = system::unix_time();
        let later = now + 2.0 * HOUR;
        let mut state = PruneState::default();
        add_fixture_session(&mut state, dir.path(), "s1", &[], true, now);
        add_fixture_session(&mut state, dir.path(), "s2", &[call_line("mcp__alpha__fetch")], false, now);
        add_fixture_session(&mut state, dir.path(), "s3", &[], false, now);
        let reads = read_quiet_sessions(&mut state, "current", later, &READ_BUDGET);
        assert_eq!(reads.len(), 3);
        let found = proposal(&state, &[]);
        assert_eq!(rules(&found), ["mcp__alpha__search", "mcp__beta__archive", "mcp__delta", "mcp__gamma"]);
        assert!(state.used.contains("mcp__beta__query"));
        assert!(state.used.contains("mcp__alpha__fetch"));
    }

    /// The step 2 tests drive the binary with these fixtures and expect exactly these rules.
    #[test]
    fn the_fixtures_leave_the_interface_rules_idle() {
        let dir = TempDir::new();
        let now = system::unix_time();
        let mut state = PruneState::default();
        for index in 1..=3 {
            let id = format!("s{index}");
            add_fixture_session(&mut state, dir.path(), &id, &[], index == 1, now);
        }
        read_quiet_sessions(&mut state, "current", now + 2.0 * HOUR, &READ_BUDGET);
        let found = proposal(&state, &[]);
        assert_eq!(rules(&found), IDLE_RULES);
        assert_eq!(state.idle["mcp__alpha__fetch"], Idle { sessions: 3, prompts: 12 });
        let protected = proposal(&state, &protect(&["mcp__gamma__*"]));
        assert_eq!(rules(&protected), IDLE_RULES[..3]);
        assert!(!state.idle.contains_key("mcp__zeta__ping"));
    }

    fn write_session(folder: &Path, id: &str) -> PathBuf {
        let transcript = folder.join(format!("{id}.jsonl"));
        fs::write(&transcript, fixture("session-no-tool-list.jsonl", id)).unwrap();
        transcript
    }

    #[test]
    fn reading_skips_when_locked_and_keeps_its_budget() {
        let dir = TempDir::new();
        let main = dir.path().join("repo");
        let sessions = dir.path().join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let now = system::unix_time();
        let later = now + 2.0 * HOUR;
        let mut state = PruneState::default();
        for index in 0..12 {
            let id = format!("s{index}");
            let transcript = write_session(&sessions, &id);
            register(&mut state, &id, &transcript, now);
        }
        register(&mut state, "ghost", &sessions.join("ghost.jsonl"), now);
        let old = write_session(&sessions, "old");
        register(&mut state, "old", &old, now - 31.0 * DAY);
        save(&main, &state).unwrap();
        let current = write_session(&sessions, "current");

        let held = repository::try_lock(&main).unwrap().unwrap();
        let skipped = register_and_read(&main, "current", &current, later, &READ_BUDGET).unwrap();
        assert!(skipped.is_none());
        assert_eq!(load(&main).unwrap(), state);
        drop(held);

        let fresh = register_and_read(&main, "current", &current, now, &READ_BUDGET).unwrap().unwrap();
        assert!(fresh.reads.is_empty());
        drop(fresh);
        let no_time = Budget { sessions: 10, time: Duration::ZERO };
        let timed_out = register_and_read(&main, "current", &current, later, &no_time).unwrap().unwrap();
        assert!(timed_out.reads.is_empty());
        drop(timed_out);

        let first = register_and_read(&main, "current", &current, later, &READ_BUDGET).unwrap().unwrap();
        let first_ids: Vec<&str> = first.reads.iter().map(|read| read.id.as_str()).collect();
        assert_eq!(first_ids, ["s0", "s1", "s2", "s3", "s4", "s5", "s6", "s7", "s8", "s9"]);
        drop(first);
        let saved = load(&main).unwrap();
        let ids: Vec<&str> = saved.sessions.iter().map(|session| session.id.as_str()).collect();
        let mut expected: Vec<String> = (0..12).map(|index| format!("s{index}")).collect();
        expected.push("ghost".to_string());
        expected.push("current".to_string());
        assert_eq!(ids, expected);
        let size = fs::metadata(sessions.join("s0.jsonl")).unwrap().len();
        assert_eq!(saved.sessions[0].offset, size);

        let second = register_and_read(&main, "current", &current, later, &READ_BUDGET).unwrap().unwrap();
        let second_ids: Vec<&str> = second.reads.iter().map(|read| read.id.as_str()).collect();
        assert_eq!(second_ids, ["s10", "s11"]);
        drop(second);
        let third = register_and_read(&main, "current", &current, later, &READ_BUDGET).unwrap().unwrap();
        assert!(third.reads.is_empty());
        assert_eq!(third.state.idle["mcp__delta__list"], Idle { sessions: 12, prompts: 24 });
        let lock = repository::state_dir(&main).join("prune.lock");
        assert!(lock.exists());
        drop(third);
        assert!(!lock.exists());
    }

    /// A transcript of about 5 MB: tool lists of 200 definitions, prompts, long replies, Bash calls
    /// and large tool results.
    fn large_transcript(id: &str) -> String {
        let schema = json!({"type": "object", "properties": {"path": {"type": "string", "description": "x".repeat(400)}}});
        let mut tools = Vec::new();
        for index in 0..200 {
            let name = format!("mcp__server{}__tool{index}", index % 20);
            tools.push(json!({"name": name, "description": "y".repeat(200), "input_schema": schema}));
        }
        let shape = json!({"type": "api-request-shape", "sessionId": id, "shape": {"system": [], "tools": tools}}).to_string();
        let mut text = String::new();
        let mut turn = 0;
        while text.len() < 5_000_000 {
            if turn % 40 == 0 {
                text.push_str(&shape);
                text.push('\n');
            }
            let prompt = json!({"type": "user", "message": {"role": "user", "content": format!("Step {turn}: go on.")}});
            let reply = json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "z".repeat(3000)}]}});
            let call_id = format!("toolu_{turn}");
            let call = json!({"type": "tool_use", "id": call_id, "name": "Bash", "input": {"command": "cargo test -q"}});
            let call_line = json!({"type": "assistant", "message": {"role": "assistant", "content": [call]}});
            let result = json!({"tool_use_id": call_id, "type": "tool_result", "content": "ok ".repeat(3000), "is_error": false});
            let result_line = json!({"type": "user", "message": {"role": "user", "content": [result]}});
            let read = json!({"tool_use_id": "toolu_read", "type": "tool_result", "content": "r".repeat(30_000)});
            let read_line = json!({"type": "user", "message": {"role": "user", "content": [read]}});
            for line in [prompt, reply, call_line, result_line, read_line] {
                text.push_str(&line.to_string());
                text.push('\n');
            }
            turn += 1;
        }
        text
    }

    #[test]
    #[ignore = "timing, run with --release"]
    fn ten_large_transcripts_are_read_within_the_budget() {
        let dir = TempDir::new();
        let now = system::unix_time();
        let mut state = PruneState::default();
        for index in 0..10 {
            let id = format!("s{index}");
            let transcript = dir.path().join(format!("{id}.jsonl"));
            fs::write(&transcript, large_transcript(&id)).unwrap();
            register(&mut state, &id, &transcript, now);
        }
        let started = Instant::now();
        let reads = read_quiet_sessions(&mut state, "current", now + 2.0 * HOUR, &READ_BUDGET);
        let elapsed = started.elapsed();
        eprintln!("read 10 transcripts of about 5 MB in {elapsed:?}");
        assert_eq!(reads.len(), 10);
        assert!(elapsed < READ_BUDGET.time, "{elapsed:?}");
        assert!(reads[0].reading.prompts > 100);
        assert_eq!(reads[0].reading.loaded.len(), 201);
    }

    #[test]
    fn the_state_survives_a_save_and_a_load() {
        let dir = TempDir::new();
        let mut state = PruneState::default();
        add(&mut state, "s1", &reading(&["mcp__alpha__fetch", "Bash"], &["Bash"], 2));
        let many = ["mcp__a__1", "mcp__a__2", "mcp__b__1", "mcp__c__1", "mcp__d__1", "mcp__e__1"];
        add(&mut state, "s2", &reading(&many, &[], 1));
        add(&mut state, "s3", &reading(&[], &[], 1));
        state.kept.insert("mcp__beta".to_string());
        let written = BTreeSet::from(["mcp__alpha".to_string()]);
        state.applied.insert("/repo/.claude/settings.local.json".to_string(), written);
        state.announced.insert("mcp__alpha".to_string());
        let rules = vec!["mcp__beta__query".to_string(), "mcp__alpha".to_string()];
        state.pending = Some(Pending { rules, since: 1_800_000_000 });
        state.tokeneconomizer_seen = Some(1_800_000_100);
        save(dir.path(), &state).unwrap();
        assert_eq!(load(dir.path()).unwrap(), state);
        assert!(repository::state_dir(dir.path()).join(".gitignore").exists());
        assert_eq!(load(&dir.path().join("none")).unwrap(), PruneState::default());
        fs::write(state_path(dir.path()), "{not json").unwrap();
        assert!(load(dir.path()).is_err());
    }

    #[test]
    fn a_proposal_waits_from_its_first_time_and_is_announced_once() {
        let mut state = PruneState::default();
        for index in 0..5 {
            let id = format!("s{index}");
            add(&mut state, &id, &reading(&["mcp__alpha__fetch", "mcp__beta__query"], &[], 1));
        }
        let first = proposal(&state, &[]);
        update_pending(&mut state, &first, 100.0);
        assert!(is_new(&state, &first));
        mark_announced(&mut state, &first);
        assert!(!is_new(&state, &first));
        let narrower = proposal(&state, &protect(&["mcp__beta*"]));
        update_pending(&mut state, &narrower, 500.0);
        let pending = state.pending.clone().unwrap();
        assert_eq!((pending.rules, pending.since), (vec!["mcp__alpha".to_string()], 100));
        assert!(!is_new(&state, &narrower));
        update_pending(&mut state, &[], 900.0);
        assert_eq!(state.pending, None);
    }

    #[test]
    fn auto_mode_waits_for_a_quiet_and_fully_read_repository() {
        let dir = TempDir::new();
        let now = system::unix_time();
        let later = now + 2.0 * HOUR;
        let mut state = PruneState::default();
        register(&mut state, "current", &dir.path().join("current.jsonl"), now);
        assert!(may_write(&state, "current", now));
        let busy = dir.path().join("busy.jsonl");
        fs::write(&busy, "{}\n").unwrap();
        register(&mut state, "busy", &busy, now);
        assert!(!may_write(&state, "current", now), "a session wrote just now");
        assert!(!may_write(&state, "current", later), "quiet, but not read yet");
        state.sessions[1].offset = 3;
        assert!(may_write(&state, "current", later));
        register(&mut state, "ghost", &dir.path().join("ghost.jsonl"), now);
        assert!(!may_write(&state, "current", now + 0.5 * HOUR), "registered half an hour ago, no transcript yet");
        assert!(may_write(&state, "current", later));
        let since = (now - DAY) as i64;
        state.pending = Some(Pending { rules: vec!["mcp__alpha".to_string()], since });
        assert!(may_write(&state, "current", now), "the proposal waited a day");
    }

    #[test]
    fn rules_go_back_once_the_repository_is_quiet_or_after_a_day() {
        let dir = TempDir::new();
        let now = system::unix_time();
        let mut state = PruneState::default();
        register(&mut state, "current", &dir.path().join("current.jsonl"), now);
        assert!(may_give_back(&state, "current", now), "the current session holds nothing back");
        let busy = dir.path().join("busy.jsonl");
        fs::write(&busy, "{}\n").unwrap();
        register(&mut state, "busy", &busy, now);
        note_tokeneconomizer(&mut state, now);
        assert!(!may_give_back(&state, "current", now), "a session wrote just now");
        assert!(may_give_back(&state, "current", now + 2.0 * HOUR), "quiet, though never read");
        note_tokeneconomizer(&mut state, now + HOUR);
        assert_eq!(state.tokeneconomizer_seen, Some(now as i64), "the first time counts");
        state.tokeneconomizer_seen = Some((now - DAY + HOUR) as i64);
        assert!(!may_give_back(&state, "current", now), "seen 23 hours ago");
        state.tokeneconomizer_seen = Some((now - DAY) as i64);
        assert!(may_give_back(&state, "current", now), "seen a day ago");
        state.announced.insert("mcp__alpha".to_string());
        state.announced.insert("mcp__beta".to_string());
        let given_back = BTreeSet::from(["mcp__alpha".to_string()]);
        gave_back(&mut state, &given_back);
        assert_eq!(state.tokeneconomizer_seen, None);
        assert_eq!(state.announced, BTreeSet::from(["mcp__beta".to_string()]));
    }

    #[test]
    fn an_unknown_mode_reads_as_propose() {
        let cases = [
            (json!({"prune": {"mode": "off"}}), Mode::Off),
            (json!({"prune": {"mode": "auto"}}), Mode::Auto),
            (json!({"prune": {"mode": "propose"}}), Mode::Propose),
            (json!({"prune": {"mode": "Auto"}}), Mode::Propose),
            (json!({"prune": "auto"}), Mode::Propose),
            (json!({}), Mode::Propose),
        ];
        for (config, mode) in cases {
            assert_eq!(settings(&config).mode, mode, "{config}");
        }
        let config = json!({"prune": {"protect": ["mcp__gamma__*", 3]}});
        assert_eq!(settings(&config).protect, ["mcp__gamma__*"]);
    }

    #[test]
    fn a_rule_already_denied_is_not_proposed_again() {
        let mut state = PruneState::default();
        let loaded = ["mcp__alpha__fetch", "mcp__beta__query", "mcp__beta__archive"];
        for index in 0..5 {
            let id = format!("s{index}");
            let session = reading(&loaded, &["mcp__beta__query"], 1);
            add(&mut state, &id, &session);
        }
        let full = proposal(&state, &[]);
        assert_eq!(rules(&full), ["mcp__alpha", "mcp__beta__archive"]);
        let cases: [(&str, &[&str]); 3] = [
            ("mcp__alpha", &["mcp__beta__archive"]),
            ("mcp__beta", &["mcp__alpha"]),
            ("mcp__alpha__fetch", &["mcp__alpha", "mcp__beta__archive"]),
        ];
        for (entry, expected) in cases {
            let denied = BTreeSet::from([entry.to_string()]);
            let open = without_denied(full.clone(), &denied);
            assert_eq!(rules(&open), expected, "{entry}");
        }
    }

    #[test]
    fn globs_match_stars_and_question_marks() {
        let cases = [
            ("mcp__gamma__*", "mcp__gamma__deploy", true),
            ("mcp__gamma__*", "mcp__gamma", false),
            ("mcp__*__deploy", "mcp__gamma__deploy", true),
            ("mcp__gamm?", "mcp__gamma", true),
            ("*", "", true),
            ("mcp__beta", "mcp__beta__query", false),
            ("*query", "mcp__beta__query", true),
            ("a*b*c", "axxbyyc", true),
            ("a*b*c", "axxbyy", false),
        ];
        for (pattern, name, expected) in cases {
            assert_eq!(glob_matches(pattern, name), expected, "{pattern} {name}");
        }
    }

    #[test]
    fn a_server_ends_at_the_first_double_underscore() {
        assert_eq!(server_of("mcp__Claude_Browser__browser_batch"), Some("Claude_Browser"));
        assert_eq!(server_of("mcp__plugin_a-b__tool__part"), Some("plugin_a-b"));
        assert_eq!(server_of("mcp__alpha"), None);
        assert_eq!(server_of("Bash"), None);
        assert!(!is_candidate("mcp__ccd_session__mark_chapter"));
        assert!(is_candidate("mcp__ccdx__tool"));
    }
}
