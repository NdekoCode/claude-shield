//! Tool pruning and command facts: a repository with one worktree, Claude Code transcripts copied
//! from tests/fixtures/prune, and the SessionStart calls that register them.
//!
//! The fixtures are written by hand in the shape of Claude Code 2.1.337 transcript lines, with
//! invented tool and server names. With them, every session leaves the same rules idle:
//! IDLE_RULES, or IDLE_RULES_GAMMA_PROTECTED when a test protects PROTECTED_PATTERN.

use std::cell::Cell;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{SecondsFormat, Utc};
use serde_json::{json, Value};

use super::{read, read_json, write, write_json, Output, Sandbox};

pub const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/prune");
pub const SESSION_FIXTURE: &str = "session.jsonl";
pub const SUBAGENT_FIXTURE: &str = "subagent.jsonl";
pub const NO_TOOL_LIST_FIXTURE: &str = "session-no-tool-list.jsonl";

pub const TWO_HOURS: u64 = 2 * 3600;
pub const FIVE_MINUTES: u64 = 5 * 60;

pub const APPLY_COMMAND: &str = "claude-shield prune apply";
pub const RESTORE_COMMAND: &str = "claude-shield prune restore";
pub const FACTS_HEADER: &str = "Command facts (learned by claude-shield from earlier sessions here):";
pub const FACT_TEXT: &str = "`pytest …` fails here with command not found; `uv run pytest …` works.";
pub const NO_FACTS: &str = "No command facts";
/// The SessionStart line once claude-shield gave its rules back to TokenEconomizer.
pub const GIVEN_BACK: &str = "TokenEconomizer now handles tool pruning";
/// The one line `prune` and `facts` print while TokenEconomizer is on.
pub const STEPPED_ASIDE: &str = "claude-shield's tool pruning and command facts step aside";
/// Doctor's row while TokenEconomizer is on.
pub const DOCTOR_STEPPED_ASIDE: &str = "TokenEconomizer handles tool pruning";

pub const PROTECTED_PATTERN: &str = "mcp__gamma__*";

/// A whole idle server, the idle tool of a server whose other tool a subagent used, a deferred
/// server, and a server a test may protect.
pub const IDLE_RULES: [&str; 4] = ["mcp__alpha", "mcp__beta__archive", "mcp__delta", "mcp__gamma"];
pub const IDLE_RULES_GAMMA_PROTECTED: [&str; 3] = ["mcp__alpha", "mcp__beta__archive", "mcp__delta"];

/// Never in a proposal: a tool a subagent used, the desktop app's own tool, a deferred name removed
/// again, the placeholder, and the tool names of the servers proposed whole.
pub const NEVER_PROPOSED: [&str; 6] = [
    "mcp__beta__query",
    "mcp__ccd_turn__wrap_up",
    "mcp__zeta",
    "DeferredToolPlaceholder",
    "mcp__alpha__",
    "mcp__delta__",
];

/// A git repository with a main checkout and one worktree made by `git worktree add`, whose
/// sessions get ids `<name>-session-<n>`.
pub struct PruneRepo<'a> {
    pub sandbox: &'a Sandbox,
    pub name: String,
    pub main: PathBuf,
    pub worktree: PathBuf,
    sessions: Cell<usize>,
}

impl<'a> PruneRepo<'a> {
    pub fn new(sandbox: &'a Sandbox, name: &str) -> PruneRepo<'a> {
        let main = sandbox.make_repo(name, &[]);
        let branch = format!("{name}-side");
        let worktree = sandbox.tmp.join(&branch);
        let worktree_text = worktree.display().to_string();
        sandbox.git(&main, &["worktree", "add", "-q", "-b", &branch, &worktree_text]);
        PruneRepo {
            sandbox,
            name: name.to_string(),
            main,
            worktree,
            sessions: Cell::new(0),
        }
    }

    pub fn next_id(&self) -> String {
        let number = self.sessions.get() + 1;
        self.sessions.set(number);
        format!("{}-session-{number}", self.name)
    }

    /// Where Claude Code keeps the transcript of session `id` started in `checkout`.
    pub fn transcript(&self, checkout: &Path, id: &str) -> PathBuf {
        let folder = projects_folder(self.sandbox, checkout);
        folder.join(format!("{id}.jsonl"))
    }

    /// The SessionStart event of session `id` in `checkout`, as Claude Code sends it. The transcript
    /// file is created empty first when it is missing.
    pub fn start_session(&self, checkout: &Path, id: &str, extra_env: &[(&str, &str)]) -> Output {
        let transcript = self.transcript(checkout, id);
        if !transcript.exists() {
            write(&transcript, "");
        }
        let payload = json!({
            "session_id": id,
            "transcript_path": transcript.display().to_string(),
            "cwd": checkout.display().to_string(),
            "hook_event_name": "SessionStart",
            "source": "startup",
        });
        let result = self.sandbox.hook(&payload, &[], extra_env);
        assert_eq!(result.code, 0, "SessionStart failed: {}", result.stderr);
        result
    }

    /// A new session starts in `checkout`; the context it was given.
    pub fn start(&self, checkout: &Path) -> String {
        let id = self.next_id();
        let result = self.start_session(checkout, &id, &[]);
        session_context(&result)
    }

    /// A session that starts, then works as `fixture` shows. It is registered while its transcript
    /// is fresh, so no SessionStart reads it before the test ages it.
    pub fn add_session(&self, checkout: &Path, fixture: &str, extra_env: &[(&str, &str)]) -> PathBuf {
        let id = self.next_id();
        self.start_session(checkout, &id, extra_env);
        let transcript = self.transcript(checkout, &id);
        let text = fixture_text(fixture, &id, checkout);
        write(&transcript, &text);
        transcript
    }

    /// `count` sessions of session.jsonl, the first in the main checkout, then one in two in the
    /// worktree. The first one also ran a subagent that used mcp__beta__query.
    pub fn add_sessions(&self, count: usize, extra_env: &[(&str, &str)]) -> Vec<PathBuf> {
        let mut transcripts = Vec::new();
        for index in 0..count {
            let checkout = self.checkout_for(index);
            let transcript = self.add_session(checkout, SESSION_FIXTURE, extra_env);
            if index == 0 {
                add_subagent(&transcript, checkout);
            }
            transcripts.push(transcript);
        }
        transcripts
    }

    fn checkout_for(&self, index: usize) -> &Path {
        let in_main = index.is_multiple_of(2);
        if in_main {
            return &self.main;
        }
        &self.worktree
    }
}

/// The subagent transcript Claude Code writes next to a session's own: `<stem>/subagents/`.
pub fn add_subagent(transcript: &Path, checkout: &Path) -> PathBuf {
    let stem = transcript.with_extension("");
    let name = stem.file_name().unwrap();
    let id = name.to_string_lossy().to_string();
    let target = stem.join("subagents").join("agent-a5c81e0f2b9d4736e.jsonl");
    let text = fixture_text(SUBAGENT_FIXTURE, &id, checkout);
    write(&target, &text);
    target
}

/// A fixture with its session id, folder and time filled in. The time is two hours ago, so a
/// fixture never gets too old to count.
pub fn fixture_text(fixture: &str, id: &str, checkout: &Path) -> String {
    let source = Path::new(FIXTURES).join(fixture);
    let template = read(&source);
    let moment = Utc::now() - chrono::Duration::hours(2);
    let time = moment.to_rfc3339_opts(SecondsFormat::Millis, true);
    let cwd = checkout.display().to_string();
    let with_id = template.replace("@SESSION@", id);
    let with_cwd = with_id.replace("@CWD@", &cwd);
    with_cwd.replace("@TIME@", &time)
}

/// Claude Code's folder for the sessions of `checkout`: every character that is not an ASCII
/// letter or digit becomes "-".
pub fn projects_folder(sandbox: &Sandbox, checkout: &Path) -> PathBuf {
    let mut slug = String::new();
    let shown = checkout.display().to_string();
    for letter in shown.chars() {
        if letter.is_ascii_alphanumeric() {
            slug.push(letter);
            continue;
        }
        slug.push('-');
    }
    sandbox.home.join(".claude").join("projects").join(slug)
}

/// Sets the modification time of `path` to `seconds` ago.
pub fn age(path: &Path, seconds: u64) {
    let older = SystemTime::now() - Duration::from_secs(seconds);
    let file = File::options().write(true).open(path).unwrap();
    file.set_modified(older).unwrap();
}

/// Every transcript of every project, subagents included, last changed `seconds` ago.
pub fn age_all(sandbox: &Sandbox, seconds: u64) {
    let projects = sandbox.home.join(".claude").join("projects");
    for path in files_below(&projects) {
        let is_transcript = path.extension().is_some_and(|extension| extension == "jsonl");
        if is_transcript {
            age(&path, seconds);
        }
    }
}

fn files_below(folder: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir(folder) else {
        return found;
    };
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files_below(&path));
            continue;
        }
        found.push(path);
    }
    found
}

/// The additionalContext of a SessionStart output, "" when there is none.
pub fn session_context(result: &Output) -> String {
    if result.stdout.trim().is_empty() {
        return String::new();
    }
    let parsed: Value = serde_json::from_str(&result.stdout).unwrap_or_else(|error| panic!("{error}: {}", result.stdout));
    let context = parsed.pointer("/hookSpecificOutput/additionalContext");
    let text = context.and_then(Value::as_str).unwrap_or("");
    text.to_string()
}

/// The first line of `text` that holds `needle`.
pub fn line_with<'t>(text: &'t str, needle: &str) -> Option<&'t str> {
    text.lines().find(|line| line.contains(needle))
}

/// The line of `text` that holds `needle`; the test fails when there is none.
#[track_caller]
pub fn expect_line<'t>(text: &'t str, needle: &str) -> &'t str {
    let Some(found) = line_with(text, needle) else {
        panic!("no line with {needle:?} in:\n{text}");
    };
    found
}

/// Turns TokenEconomizer on or off in the sandbox's ~/.claude/settings.json, as Claude Code's
/// `/plugin` does, keeping the other settings.
pub fn set_tokeneconomizer(sandbox: &Sandbox, on: bool) {
    let path = sandbox.settings_path();
    let mut settings = json!({});
    if path.exists() {
        settings = read_json(&path);
    }
    settings["enabledPlugins"]["tokeneconomizer@tokeneconomizer"] = Value::Bool(on);
    write_json(&path, &settings);
}

pub fn local_settings(checkout: &Path) -> PathBuf {
    checkout.join(".claude").join("settings.local.json")
}

/// The `permissions.<key>` list of a settings file, sorted; empty when the key is missing.
pub fn permission_list(settings_file: &Path, key: &str) -> Vec<String> {
    let settings = read_json(settings_file);
    let pointer = format!("/permissions/{key}");
    let entries = settings.pointer(&pointer);
    let items = entries.and_then(Value::as_array);
    let mut names = Vec::new();
    for item in items.into_iter().flatten() {
        let name = item.as_str().unwrap();
        names.push(name.to_string());
    }
    names.sort();
    names
}

pub fn deny_list(settings_file: &Path) -> Vec<String> {
    permission_list(settings_file, "deny")
}

pub fn allow_list(settings_file: &Path) -> Vec<String> {
    permission_list(settings_file, "allow")
}

/// `names` as sorted owned strings, to compare with deny_list.
pub fn sorted(names: &[&str]) -> Vec<String> {
    let mut owned: Vec<String> = names.iter().map(|name| name.to_string()).collect();
    owned.sort();
    owned
}

/// Checks the proposal line: the apply command, every rule in `rules`, the word "tokens", and no
/// name that must never be proposed.
#[track_caller]
pub fn assert_proposal(context: &str, rules: &[&str]) {
    let line = expect_line(context, APPLY_COMMAND);
    for rule in rules {
        assert!(line.contains(rule), "{rule} missing from the proposal: {line}");
    }
    assert!(line.contains("tokens"), "no token count in the proposal: {line}");
    for name in NEVER_PROPOSED {
        assert!(!line.contains(name), "{name} must not be proposed: {line}");
    }
}

/// Checks the line that says which rules are in force and how to get the tools back.
#[track_caller]
pub fn assert_in_force(context: &str, rules: &[&str]) {
    let line = expect_line(context, RESTORE_COMMAND);
    for rule in rules {
        assert!(line.contains(rule), "{rule} missing from the in-force line: {line}");
    }
}
