//! Companion tools (rtk, graphify, caveman, TokenEconomizer): finding them, installing them, wiring
//! them into Claude Code.
//!
//! Detection first. Installation goes through package managers (cargo, uv, pipx, npm), or git and
//! `claude plugin` for TokenEconomizer, never through a downloaded shell script.
//!
//! This module also holds the process runner install.rs uses: it runs a program with stdout and
//! stderr captured as text.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use crate::error::{Error, Result};
use crate::progress::{Item, Line, State};
use crate::tokeneconomizer::{self, Setup};
use crate::{fail, json_value, paths, settings_file, strings, system};

pub const INSTALL_TIMEOUT_SECONDS: u64 = 900;
pub const SETUP_TIMEOUT_SECONDS: u64 = 120;

const POLL: Duration = Duration::from_millis(10);

pub struct Tool {
    pub name: &'static str,
    /// Its mark on the rail, after its own logo: one column wide, in Menlo, never an emoji.
    pub icon: &'static str,
    pub found_by: FoundBy,
    pub purpose: &'static str,
    pub installers: &'static [&'static [&'static str]],
    pub manual: &'static str,
    pub changes: &'static str,
    pub connect: &'static str,
    pub removal: &'static str,
}

/// How claude-shield tells that a tool is installed.
pub enum FoundBy {
    /// Its program, on PATH.
    Program(&'static str),
    /// TokenEconomizer's plugin, in ~/.claude/settings.json (tokeneconomizer::setup).
    Plugin,
}

/// Where an installed tool was found.
pub enum Found {
    Program(PathBuf),
    /// Its plugin, under this `enabledPlugins` key, turned on or off.
    Plugin { key: String, on: bool },
}

/// How the install's questions about tools are answered.
pub enum Answers<'a> {
    /// `--with-tools`: yes to every tool, except one that only a typed yes adds.
    AllYes,
    /// Each question asked on the terminal.
    Typed(&'a mut dyn FnMut(&str) -> bool),
}

impl Answers<'_> {
    fn consent(&mut self, question: &str) -> bool {
        match self {
            Answers::AllYes => true,
            Answers::Typed(ask) => ask(question),
        }
    }
}

/// One outcome of a tool: its state for the rail, and its words for both views.
pub struct ToolLine {
    pub tool: &'static Tool,
    pub state: State,
    pub text: String,
    /// What to do about it, printed after the text.
    pub hint: Option<String>,
}

impl ToolLine {
    pub fn new(tool: &'static Tool, state: State, text: &str) -> ToolLine {
        ToolLine { tool, state, text: text.to_string(), hint: None }
    }

    pub fn hinted(tool: &'static Tool, state: State, text: &str, hint: String) -> ToolLine {
        ToolLine { tool, state, text: text.to_string(), hint: Some(hint) }
    }

    /// The line printed outside the rail, such as "rtk: already installed.".
    pub fn plain(&self) -> String {
        let name = self.tool.name;
        let text = &self.text;
        match &self.hint {
            Some(hint) => format!("{name}: {text}. {hint}"),
            None => format!("{name}: {text}."),
        }
    }
}

/// rtk's repository and a development commit made after its v0.48.0 tag, the one claude-shield
/// was tested with, so every install gets the same rtk.
pub const RTK_GIT: &str = "https://github.com/rtk-ai/rtk";
pub const RTK_REV: &str = "5e0f92cd108fc5a985022c5eb525a401f97fa11f";

/// rtk, the first of TOOLS.
const RTK: &Tool = &TOOLS[0];
pub const TOKENECONOMIZER: &Tool = &TOOLS[3];

pub const TOOLS: [Tool; 4] = [
    Tool {
        name: "rtk",
        // A shell prompt: rtk filters what commands print.
        icon: "❯",
        found_by: FoundBy::Program("rtk"),
        purpose: "compresses command output before it reaches Claude",
        installers: &[&["cargo", "install", "--git", RTK_GIT, "--rev", RTK_REV, "rtk"]],
        manual: "cargo install --git https://github.com/rtk-ai/rtk --rev 5e0f92cd108fc5a985022c5eb525a401f97fa11f rtk  (needs Rust: https://rustup.rs)",
        changes: "adds its hook to ~/.claude/settings.json (rtk init --global)",
        connect: "rtk init --global",
        removal: "rtk init --global --uninstall, then cargo uninstall rtk",
    },
    Tool {
        name: "graphify",
        // Linked nodes: graphify draws the code as a graph.
        icon: "❖",
        found_by: FoundBy::Program("graphify"),
        purpose: "builds a local code map so Claude reads fewer files",
        installers: &[&["uv", "tool", "install", "graphifyy"], &["pipx", "install", "graphifyy"]],
        manual: "uv tool install graphifyy  (or: pipx install graphifyy)",
        changes: "adds its skill to ~/.claude/skills (graphify install --platform claude)",
        connect: "graphify install --platform claude",
        removal: "graphify uninstall, then uv tool uninstall graphifyy (or: pipx uninstall graphifyy)",
    },
    Tool {
        name: "caveman",
        // A club: caveman's own README says "Pick your club".
        icon: "♣",
        found_by: FoundBy::Program("caveman"),
        purpose: "gives shorter answers and tracks tokens",
        installers: &[&["npm", "install", "-g", "@caveman-ai/cli"]],
        manual: "npm install -g @caveman-ai/cli",
        changes: "changes nothing in Claude Code",
        connect: "",
        removal: "npm uninstall -g @caveman-ai/cli",
    },
    Tool {
        name: "tokeneconomizer",
        // A cent sign: it spends fewer tokens.
        icon: "¢",
        found_by: FoundBy::Plugin,
        purpose: "hides the tools a repository never uses and redirects a session that loops",
        // Its own steps: tokeneconomizer::install.
        installers: &[],
        manual: "run `claude-shield install` in a terminal and answer y (it needs git, claude and Python 3.10)",
        changes: "from then on writes deny rules into each repository's .claude/settings.local.json and asks Haiku, a billed model call, when a session seems to loop",
        connect: "",
        // Built from the key it was found under: tokeneconomizer::removal.
        removal: "",
    },
];

pub struct Captured {
    /// Minus the signal number when a signal ended the child.
    pub returncode: i32,
    pub stdout: String,
    pub stderr: String,
}

pub type Attempt = std::result::Result<Captured, Error>;

#[derive(Clone, Copy)]
pub enum Stdin {
    Null,
    Inherit,
}

type Reader = JoinHandle<io::Result<Vec<u8>>>;

fn drain<R: Read + Send + 'static>(mut pipe: R) -> Reader {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        pipe.read_to_end(&mut bytes)?;
        Ok(bytes)
    })
}

/// Decodes captured output as text: invalid UTF-8 is an error, and "\r\n" and "\r" become "\n".
fn decoded(reader: Reader) -> Result<String> {
    let Ok(read) = reader.join() else {
        fail!("the output reader of a child process panicked");
    };
    let text = String::from_utf8(read?)?;
    Ok(strings::universal_newlines(&text))
}

/// The exit code, or minus the signal number that ended the child.
fn returncode(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    let signal = status.signal().unwrap_or(0);
    -signal
}

/// The system's message for an OS error, without the " (os error 2)" Rust adds to it.
fn os_message(error: &io::Error) -> String {
    let full = error.to_string();
    let Some(code) = error.raw_os_error() else {
        return full;
    };
    let suffix = format!(" (os error {code})");
    let message = full.strip_suffix(&suffix).unwrap_or(&full);
    message.to_string()
}

pub fn os_error(error: &io::Error, name: &str) -> Error {
    let message = os_message(error);
    let text = format!("{name}: {message}");
    Error { text, from_os: true }
}

/// Names the program itself, so callers do not report it as a refused file operation.
pub fn start_error(error: &io::Error, program: &str) -> Error {
    let message = os_message(error);
    let text = format!("cannot start {program}: {message}");
    Error { text, from_os: false }
}

fn timeout_error(argv: &[&OsStr], seconds: u64) -> Error {
    let words: Vec<String> = argv.iter().map(|word| word.to_string_lossy().into_owned()).collect();
    let command = words.join(" ");
    let text = format!("`{command}` did not finish within {seconds} seconds");
    Error { text, from_os: false }
}

fn stdin_of(stdin: Stdin) -> Stdio {
    match stdin {
        Stdin::Null => Stdio::null(),
        Stdin::Inherit => Stdio::inherit(),
    }
}

/// Kills a child that ran out of time and waits for it. The readers are left behind: a grandchild
/// may still hold the pipes open.
fn stop(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Runs `argv` with stdout and stderr captured as text, drained on threads while the child runs so
/// a big output never blocks it. Ok(Err(..)) when the program cannot start or runs out of time; Err
/// when the output is not UTF-8.
pub fn run_captured(argv: &[&OsStr], stdin: Stdin, timeout_seconds: Option<u64>) -> Result<Attempt> {
    run_captured_with(argv, stdin, timeout_seconds, &[])
}

/// The same, with `variables` added to the child's environment.
pub fn run_captured_with(argv: &[&OsStr], stdin: Stdin, timeout_seconds: Option<u64>, variables: &[(&str, String)]) -> Result<Attempt> {
    let Some((program, arguments)) = argv.split_first() else {
        fail!("there is no program to run.");
    };
    let mut command = Command::new(program);
    for (name, value) in variables {
        command.env(name, value);
    }
    command.args(arguments);
    command.stdin(stdin_of(stdin)).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let program_text = program.to_string_lossy();
            return Ok(Err(start_error(&error, &program_text)));
        }
    };
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        stop(&mut child);
        fail!("the pipes of a child process could not be opened");
    };
    let stdout = drain(stdout);
    let stderr = drain(stderr);
    let started = Instant::now();
    let status = loop {
        let exit = child.try_wait()?;
        let drained = stdout.is_finished() && stderr.is_finished();
        if let Some(status) = exit.filter(|_| drained) {
            break status;
        }
        if let Some(seconds) = timeout_seconds {
            let out_of_time = started.elapsed() >= Duration::from_secs(seconds);
            if out_of_time {
                stop(&mut child);
                return Ok(Err(timeout_error(argv, seconds)));
            }
        }
        thread::sleep(POLL);
    };
    let stdout = decoded(stdout)?;
    let stderr = decoded(stderr)?;
    let returncode = returncode(status);
    Ok(Ok(Captured { returncode, stdout, stderr }))
}

pub fn run_words(words: &[&str], timeout_seconds: u64) -> Result<Attempt> {
    let argv: Vec<&OsStr> = words.iter().map(OsStr::new).collect();
    run_captured(&argv, Stdin::Null, Some(timeout_seconds))
}

pub fn find(binary: &str) -> Option<PathBuf> {
    system::which(binary)
}

/// Where `tool` is installed. Install, doctor and uninstall all ask here, so they agree.
fn locate(tool: &Tool, settings: &Map<String, Value>) -> Option<Found> {
    match tool.found_by {
        FoundBy::Program(binary) => find(binary).map(Found::Program),
        FoundBy::Plugin => plugin_found(settings),
    }
}

/// Only its marketplace known, the plugin is not installed.
fn plugin_found(settings: &Map<String, Value>) -> Option<Found> {
    match tokeneconomizer::setup(settings) {
        Setup::On(key) => Some(Found::Plugin { key, on: true }),
        Setup::Off(key) => Some(Found::Plugin { key, on: false }),
        Setup::MarketplaceOnly => None,
        Setup::Absent => None,
    }
}

fn available_installer(tool: &Tool) -> Option<&'static [&'static str]> {
    tool.installers.iter().copied().find(|installer| find(installer[0]).is_some())
}

pub fn question_for(tool: &Tool, installer: Option<&[&str]>) -> String {
    let name = tool.name;
    let changes = tool.changes;
    let Some(installer) = installer else {
        return format!("Connect {name} to Claude Code? It {changes}. [y/N] ");
    };
    let command = installer.join(" ");
    let purpose = tool.purpose;
    format!("Install {name}, which {purpose}? It runs `{command}` and {changes}. [y/N] ")
}

/// One summary item per tool: its first line names it, the next ones go under it, and the
/// item takes the worst state of its lines.
pub fn summary_items(tool_lines: &[ToolLine]) -> Vec<Item> {
    let mut items: Vec<Item> = Vec::new();
    for line in tool_lines {
        let name = line.tool.name;
        let same_tool = items.last().is_some_and(|item| item.name == name);
        if let (true, Some(item)) = (same_tool, items.last_mut()) {
            item.state = item.state.max(line.state);
            item.lines.push(Line::note(&line.text));
            push_hint(item, line);
            continue;
        }
        let mut item = Item { icon: Some(line.tool.icon), state: line.state, name: name.to_string(), detail: line.text.clone(), lines: Vec::new() };
        push_hint(&mut item, line);
        items.push(item);
    }
    items
}

fn push_hint(item: &mut Item, line: &ToolLine) {
    if let Some(hint) = &line.hint {
        item.lines.push(Line::note(hint));
    }
}

pub fn declined_line(tool: &'static Tool, installed: bool) -> ToolLine {
    if installed {
        let hint = format!("To connect it later: {}", tool.connect);
        return ToolLine::hinted(tool, State::Off, "not connected, as you answered", hint);
    }
    let hint = format!("To add it later: {}", tool.manual);
    ToolLine::hinted(tool, State::Off, "left out, as you answered", hint)
}

fn missing_line(tool: &'static Tool, state: State) -> ToolLine {
    let hint = format!("To add it ({}): {}", tool.purpose, tool.manual);
    ToolLine::hinted(tool, state, "not installed", hint)
}

fn needs_wiring(name: &str, rtk_hook_present: bool) -> bool {
    if name == "rtk" {
        return !rtk_hook_present;
    }
    if name == "graphify" {
        let graphify_skill = paths::claude_skills_dir().join("graphify");
        return !system::exists(&graphify_skill);
    }
    false
}

/// Installs `tool` with the first installer found on PATH after which the tool is found. The
/// installer's exit code does not count, only whether the tool is there afterwards.
fn try_install(tool: &Tool, settings: &Map<String, Value>) -> Result<Option<&'static [&'static str]>> {
    for installer in tool.installers {
        let program = installer[0];
        if find(program).is_none() {
            continue;
        }
        let attempt = run_words(installer, INSTALL_TIMEOUT_SECONDS)?;
        if attempt.is_err() {
            continue;
        }
        if locate(tool, settings).is_some() {
            return Ok(Some(installer));
        }
    }
    Ok(None)
}

fn run_quietly(words: &[&str]) -> Result<bool> {
    let attempt = run_words(words, SETUP_TIMEOUT_SECONDS)?;
    let succeeded = attempt.is_ok_and(|captured| captured.returncode == 0);
    Ok(succeeded)
}

fn wanted_tools(config: &Value) -> Result<Value> {
    let wanted = json_value::get(config, "tools")?;
    let wanted = wanted.cloned().unwrap_or_else(|| Value::Object(Map::new()));
    Ok(wanted)
}

/// Whether the tool `name` is turned on: true when it is missing, else the truthiness of its value.
/// An error when `wanted` is not a dict.
fn is_wanted(wanted: &Value, name: &str) -> Result<bool> {
    let setting = json_value::get(wanted, name)?;
    let turned_on = setting.is_none_or(|value| json_value::truthy(Some(value)));
    Ok(turned_on)
}

/// Each tool's outcome, in TOOLS order; a tool that gets wired has a second line for that.
pub fn ensure_tools(config: &Value, settings: &Map<String, Value>, mut answers: Answers) -> Result<Vec<ToolLine>> {
    let mut report = Vec::new();
    let wanted = wanted_tools(config)?;
    let rtk_hook_present = settings_file::has_rtk_hook(settings);
    for tool in &TOOLS {
        let name = tool.name;
        if !is_wanted(&wanted, name)? {
            report.push(ToolLine::new(tool, State::Off, "skipped (turned off in config)"));
            continue;
        }
        if let FoundBy::Plugin = tool.found_by {
            let line = tokeneconomizer::ensure(tool, settings, &mut answers)?;
            report.push(line);
            continue;
        }
        let installed = locate(tool, settings).is_some();
        let wiring = needs_wiring(name, rtk_hook_present);
        if installed && !wiring {
            report.push(ToolLine::new(tool, State::Done, "already installed"));
            continue;
        }
        let mut installer = None;
        if !installed {
            installer = available_installer(tool);
            if installer.is_none() {
                report.push(missing_line(tool, State::Off));
                continue;
            }
        }
        let question = question_for(tool, installer);
        if !answers.consent(&question) {
            let declined = declined_line(tool, installed);
            report.push(declined);
            continue;
        }
        if installed {
            report.push(ToolLine::new(tool, State::Done, "already installed"));
        } else {
            let Some(used) = try_install(tool, settings)? else {
                report.push(missing_line(tool, State::Failed));
                continue;
            };
            let command = used.join(" ");
            let text = format!("installed with `{command}`");
            report.push(ToolLine::new(tool, State::Done, &text));
        }
        let wired = wire(tool, rtk_hook_present)?;
        report.extend(wired);
    }
    Ok(report)
}

fn wire(tool: &'static Tool, rtk_hook_present: bool) -> Result<Vec<ToolLine>> {
    let name = tool.name;
    let wires_rtk = name == "rtk" && !rtk_hook_present;
    if wires_rtk {
        let done = run_quietly(&["rtk", "init", "--global", "--auto-patch"])?;
        if done {
            return Ok(vec![ToolLine::new(tool, State::Done, "hook added to Claude Code (rtk init --global)")]);
        }
        let text = "run `rtk init --global` once to connect it to Claude Code";
        return Ok(vec![ToolLine::new(tool, State::Attention, text)]);
    }
    let graphify_skill = paths::claude_skills_dir().join("graphify");
    let wires_graphify = name == "graphify" && !system::exists(&graphify_skill);
    if wires_graphify {
        let done = run_quietly(&["graphify", "install", "--platform", "claude"])?;
        if done {
            return Ok(vec![ToolLine::new(tool, State::Done, "skill added to Claude Code")]);
        }
        let text = "run `graphify install --platform claude` once to add its skill";
        return Ok(vec![ToolLine::new(tool, State::Attention, text)]);
    }
    Ok(Vec::new())
}

/// Each installed tool, with how to remove it.
pub fn removals(settings: &Map<String, Value>) -> Result<Vec<(&'static Tool, String)>> {
    let mut found_tools = Vec::new();
    for tool in &TOOLS {
        let Some(found) = locate(tool, settings) else {
            continue;
        };
        let removal = removal_of(tool, &found, settings)?;
        found_tools.push((tool, removal));
    }
    Ok(found_tools)
}

pub fn removal_line(tool: &Tool, removal: &str) -> String {
    format!("{} stays installed. To remove it: {removal}.", tool.name)
}

/// How to remove `tool`, found at `found`. Its `removal` fits the way claude-shield installs it;
/// an rtk from Homebrew or elsewhere is removed another way once its hook is gone.
fn removal_of(tool: &Tool, found: &Found, settings: &Map<String, Value>) -> Result<String> {
    let found = match found {
        Found::Plugin { key, .. } => return Ok(tokeneconomizer::removal(key, settings)),
        Found::Program(path) => path,
    };
    if tool.name != "rtk" {
        return Ok(tool.removal.to_string());
    }
    let origin = rtk_origin(found)?;
    let removal = match origin {
        RtkOrigin::Cargo => tool.removal.to_string(),
        RtkOrigin::Homebrew => "rtk init --global --uninstall, then brew uninstall rtk".to_string(),
        RtkOrigin::Other => other_rtk_removal(found)?,
    };
    Ok(removal)
}

/// How to remove an rtk that came neither from cargo nor from Homebrew. When `found` is a link,
/// deleting it alone would leave the program, so the program it points to is named too.
fn other_rtk_removal(found: &Path) -> Result<String> {
    let is_link = fs::symlink_metadata(found).is_ok_and(|metadata| metadata.file_type().is_symlink());
    if !is_link {
        return Ok(format!("rtk init --global --uninstall, then delete {}", found.display()));
    }
    let program = system::realpath(found)?;
    Ok(format!("rtk init --global --uninstall, then delete {} and the link {} to it", program.display(), found.display()))
}

const CARGO_LIST_TIMEOUT_SECONDS: u64 = 60;

/// The commit, shortened as `cargo install --list` prints it, of an rtk that cargo installed
/// from RTK_GIT; None when cargo installed no rtk from there.
fn cargo_rtk_commit(list: &str) -> Option<&str> {
    let marker = format!("({RTK_GIT}#");
    let line = list.lines().find(|line| line.starts_with("rtk v"))?;
    let start = line.find(&marker)? + marker.len();
    let rest = &line[start..];
    let end = rest.find(')')?;
    Some(&rest[..end])
}

#[derive(Debug, PartialEq)]
enum RtkOrigin {
    Cargo,
    Homebrew,
    Other,
}

/// The folder where `cargo install` puts programs: CARGO_INSTALL_ROOT/bin, else CARGO_HOME/bin,
/// else ~/.cargo/bin. An install.root set in cargo's config files is not read.
fn cargo_bin_dir() -> PathBuf {
    let install_root = std::env::var_os("CARGO_INSTALL_ROOT").filter(|value| !value.is_empty());
    let cargo_home = std::env::var_os("CARGO_HOME").filter(|value| !value.is_empty());
    let chosen = install_root.or(cargo_home);
    let root = match chosen {
        Some(root) => PathBuf::from(root),
        None => paths::home().join(".cargo"),
    };
    root.join("bin")
}

/// The folders are compared after following links, so a CARGO_HOME or a PATH entry that is a link
/// to cargo's folder still counts; the program itself is not followed, as cargo writes a file.
fn rtk_origin(found: &Path) -> Result<RtkOrigin> {
    let cargo_bin = system::realpath(&cargo_bin_dir())?;
    let found_folder = found.parent().unwrap_or(found);
    let found_folder = system::realpath(found_folder)?;
    let in_cargo_bin = found_folder == cargo_bin;
    if in_cargo_bin {
        return Ok(RtkOrigin::Cargo);
    }
    let resolved = system::realpath(found)?;
    let in_cellar = resolved.components().any(|part| part.as_os_str() == "Cellar");
    if in_cellar {
        return Ok(RtkOrigin::Homebrew);
    }
    Ok(RtkOrigin::Other)
}

/// The `claude-shield update --tools` line for an rtk cargo installed, from `cargo install --list`
/// (None when cargo is missing or fails). rtk is never rebuilt there: at the pinned commit it is up
/// to date, and claude-shield cannot tell whether another commit is older or newer, so it leaves it.
fn rtk_update_line_for(list: Option<&str>) -> ToolLine {
    let short_pin = &RTK_REV[..7];
    let Some(list) = list else {
        return ToolLine::new(RTK, State::Off, "`cargo install --list` gave no answer, so its commit is unknown; left as is");
    };
    let commit = cargo_rtk_commit(list);
    let Some(commit) = commit else {
        return ToolLine::new(RTK, State::Off, "installed another way than cargo from its repository, left as is");
    };
    if RTK_REV.starts_with(commit) {
        let text = format!("up to date (commit {short_pin}, the one claude-shield pins)");
        return ToolLine::new(RTK, State::Done, &text);
    }
    let text = format!("at commit {commit}, left as is");
    let hint = format!("To move to the commit claude-shield pins: cargo install --git {RTK_GIT} --rev {RTK_REV} rtk --force");
    ToolLine::hinted(RTK, State::Attention, &text, hint)
}

/// The `claude-shield update --tools` line for the rtk at `found`, the one PATH finds. rtk is never
/// updated there: one from Homebrew or elsewhere is left to the way it was installed, and one cargo
/// installed is compared with the pinned commit (rtk_update_line_for).
pub fn rtk_update_line(found: &Path) -> Result<ToolLine> {
    let origin = rtk_origin(found)?;
    if origin == RtkOrigin::Homebrew {
        let hint = "To update it: brew upgrade rtk".to_string();
        return Ok(ToolLine::hinted(RTK, State::Off, "installed with Homebrew, left as is", hint));
    }
    if origin == RtkOrigin::Other {
        let text = format!("{} was installed another way than cargo, left as is", found.display());
        return Ok(ToolLine::new(RTK, State::Off, &text));
    }
    let Some(cargo) = system::which("cargo") else {
        return Ok(rtk_update_line_for(None));
    };
    let argv = [cargo.as_os_str(), OsStr::new("install"), OsStr::new("--list")];
    let attempt = run_captured(&argv, Stdin::Null, Some(CARGO_LIST_TIMEOUT_SECONDS))?;
    let listed = match &attempt {
        Ok(captured) if captured.returncode == 0 => Some(captured.stdout.as_str()),
        _ => None,
    };
    Ok(rtk_update_line_for(listed))
}

pub fn status(settings: &Map<String, Value>) -> Vec<(&'static Tool, Option<Found>)> {
    let mut rows = Vec::new();
    for tool in &TOOLS {
        rows.push((tool, locate(tool, settings)));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    const LISTED_AT_PIN: &str = "graphify v0.1.0:\n    graphify\nrtk v0.48.0 (https://github.com/rtk-ai/rtk#5e0f92cd):\n    rtk\n";

    #[test]
    fn a_program_that_cannot_start_or_finish_is_named() {
        let missing = [OsStr::new("/nonexistent/claude-shield-test")];
        let attempt = run_captured(&missing, Stdin::Null, Some(5)).unwrap();
        let Err(error) = attempt else {
            panic!("the missing program ran");
        };
        assert_eq!(error.to_string(), "cannot start /nonexistent/claude-shield-test: No such file or directory");
        assert!(!error.from_os, "a program that cannot start is no refused file operation");
        let slow = [OsStr::new("sleep"), OsStr::new("5")];
        let attempt = run_captured(&slow, Stdin::Null, Some(0)).unwrap();
        let Err(error) = attempt else {
            panic!("sleep finished within no time");
        };
        assert_eq!(error.to_string(), "`sleep 5` did not finish within 0 seconds");
    }

    #[test]
    fn an_rtk_at_the_pin_is_up_to_date() {
        assert_eq!(cargo_rtk_commit(LISTED_AT_PIN), Some("5e0f92cd"));
        let line = rtk_update_line_for(Some(LISTED_AT_PIN)).plain();
        assert_eq!(line, "rtk: up to date (commit 5e0f92c, the one claude-shield pins).");
    }

    #[test]
    fn an_rtk_at_another_commit_is_left_with_the_command() {
        let listed = "rtk v1.2.1 (https://github.com/rtk-ai/rtk#d0f0399a):\n    rtk\n";
        let line = rtk_update_line_for(Some(listed)).plain();
        let expected = format!(
            "rtk: at commit d0f0399a, left as is. To move to the commit claude-shield pins: \
             cargo install --git {RTK_GIT} --rev {RTK_REV} rtk --force"
        );
        assert_eq!(line, expected);
    }

    #[test]
    fn an_rtk_cargo_did_not_build_from_its_repository_is_left() {
        let left = "rtk: installed another way than cargo from its repository, left as is.";
        assert_eq!(rtk_update_line_for(Some("rtk v0.9.0:\n    rtk\n")).plain(), left);
        assert_eq!(rtk_update_line_for(Some("")).plain(), left);
    }

    #[test]
    fn an_rtk_whose_commit_cargo_cannot_list_is_left() {
        let unknown = "rtk: `cargo install --list` gave no answer, so its commit is unknown; left as is.";
        assert_eq!(rtk_update_line_for(None).plain(), unknown);
    }

    #[test]
    fn each_question_says_what_runs_and_what_changes() {
        let rtk = &TOOLS[0];
        let install = question_for(rtk, Some(rtk.installers[0]));
        let expected = format!(
            "Install rtk, which compresses command output before it reaches Claude? It runs \
             `cargo install --git {RTK_GIT} --rev {RTK_REV} rtk` and adds its hook to \
             ~/.claude/settings.json (rtk init --global). [y/N] "
        );
        assert_eq!(install, expected);
        let connect = question_for(&TOOLS[1], None);
        let expected = "Connect graphify to Claude Code? It adds its skill to ~/.claude/skills (graphify install --platform claude). [y/N] ";
        assert_eq!(connect, expected);
        assert_eq!(declined_line(&TOOLS[0], true).plain(), "rtk: not connected, as you answered. To connect it later: rtk init --global");
        assert!(declined_line(&TOOLS[2], false).plain().starts_with("caveman: left out, as you answered. To add it later: npm install -g"));
    }

    #[test]
    fn a_wired_tool_is_one_item_with_its_worst_state() {
        let installed = ToolLine::new(&TOOLS[0], State::Done, "installed with `cargo install rtk`");
        let unwired = ToolLine::new(&TOOLS[0], State::Attention, "run `rtk init --global` once to connect it to Claude Code");
        let missing = missing_line(&TOOLS[2], State::Off);
        let items = summary_items(&[installed, unwired, missing]);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].icon, Some("❯"));
        assert_eq!(items[0].state, State::Attention);
        assert_eq!(items[0].detail, "installed with `cargo install rtk`");
        assert_eq!(items[0].lines[0].text, "run `rtk init --global` once to connect it to Claude Code");
        assert_eq!(items[1].name, "caveman");
        assert_eq!(items[1].detail, "not installed");
        assert!(items[1].lines[0].text.starts_with("To add it (gives shorter answers"));
    }

    #[test]
    fn plain_lines_keep_their_words_and_periods() {
        let done = ToolLine::new(&TOOLS[2], State::Done, "already installed");
        assert_eq!(done.plain(), "caveman: already installed.");
        let missing = missing_line(&TOOLS[2], State::Off);
        let expected = "caveman: not installed. To add it (gives shorter answers and tracks tokens): npm install -g @caveman-ai/cli";
        assert_eq!(missing.plain(), expected);
        let skipped = ToolLine::new(&TOOLS[0], State::Off, "skipped (turned off in config)");
        assert_eq!(skipped.plain(), "rtk: skipped (turned off in config).");
    }
}
