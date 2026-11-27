//! Task memory in .claude-shield/ and its life cycle.
//!
//! Hot (never removed automatically): PLAN.md, DECISIONS.md, HANDOFF.md, EPIC.md.
//! Warm (kept while the task is open): history/ (every handoff), runs/ (run logs), scripts/.
//! Archived on `claude-shield done`: moved, never deleted, into archive/<stamp>-<slug>/.
//! Purged by age only: tmp/ files after `tmp_days`, archives after `archive_days`.
//! Files outside .claude-shield/ are only ever reported, never touched.
//! tests/fixtures/memory.json holds the expected results for the text parts.

use std::fs::{self, File, FileTimes};
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{ChildStderr, ChildStdout, Command, Stdio};
use std::sync::LazyLock;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::Result;
use crate::jsonio::{read_json_or, write_json_atomic};
use crate::paths;
use crate::project;
use crate::numeric::Num;
use crate::{strings, system};

pub const PLAN: &str = "PLAN.md";
pub const DECISIONS: &str = "DECISIONS.md";
pub const HANDOFF: &str = "HANDOFF.md";
pub const EPIC: &str = "EPIC.md";
pub const EPIC_TASK: &str = "EPIC_TASK.md";
const EVIDENCE_HEADER: &str = "## Checked by claude-shield (from disk, not from the model)";
const ATTENTION_HEADERS: [&str; 2] = ["## Blocked", "## Needs you"];
const CONTRACT_HEADER: &str = "## Contract";
const CONTRACT_STATE: &str = "contract.json";
const FINISHED_TASKS_HEADER: &str = "## Finished tasks";
const TASKS_HEADER: &str = "## Tasks";
const TASKS_HINT: &str = "(one `- [ ] task` line per task, in order; `claude-shield epic --run` runs the open ones one after another)";
const CLEANUP_INTERVAL_SECONDS: f64 = 24.0 * 3600.0;
const SECONDS_PER_DAY: Num = Num::Int(86400);
const STATUS_LINE_LIMIT: usize = 40;
const GIT_TIMEOUT: Duration = Duration::from_secs(30);
const GIT_POLL: Duration = Duration::from_millis(2);
const NANOSECONDS_PER_SECOND: i128 = 1_000_000_000;
const SLUG_WORDS: usize = 6;
const SLUG_LIMIT: usize = 48;
/// The columns before the file name in a `git status --short` line ("?? ", " M ").
const STATUS_CODE_WIDTH: usize = 3;

static BACKTICKED: LazyLock<Regex> = LazyLock::new(|| strings::regex(r"`([^`\n]+)`"));
static CHECKED_STEP: LazyLock<Regex> = LazyLock::new(|| strings::regex(r"(?m)^\s*[-*]\s+\[[xX]\]"));
static OPEN_STEP: LazyLock<Regex> = LazyLock::new(|| strings::regex(r"(?m)^\s*[-*]\s+\[ \]"));
static STEP_LINE: LazyLock<Regex> =
    LazyLock::new(|| strings::regex(r"(?m)^\s*[-*]\s+\[([ xX])\][ \t]*(?:(\d+)\.)?[ \t]*(?:\[([A-Za-z]+)\])?"));
static DEBRIS: LazyLock<Regex> =
    LazyLock::new(|| strings::regex(r"(\.bak|\.tmp|\.orig|\.rej|\.swp|~|\.DS_Store|\.log)$|(^|/)(debug|scratch|tmp)[-_.]"));
static SLUG_WORD: LazyLock<Regex> = LazyLock::new(|| strings::regex(r"[A-Za-z0-9]+"));

pub fn file(root: &Path, name: &str) -> PathBuf {
    paths::project_dir(root).join(name)
}

pub fn read(root: &Path, name: &str) -> Result<String> {
    let target = file(root, name);
    if !system::exists(&target) {
        return Ok(String::new());
    }
    system::read_text_lossy(&target)
}

pub fn mtime(path: &Path) -> Option<i128> {
    let metadata = fs::metadata(path).ok()?;
    let seconds = i128::from(metadata.mtime());
    let nanoseconds = i128::from(metadata.mtime_nsec());
    Some(seconds * NANOSECONDS_PER_SECOND + nanoseconds)
}

fn skip_chars(text: &str, count: usize) -> &str {
    let skipped = strings::take_chars(text, count);
    &text[skipped.len()..]
}

fn step_counts(text: &str) -> (usize, usize) {
    let ticked = CHECKED_STEP.find_iter(text).count();
    let still_open = OPEN_STEP.find_iter(text).count();
    (ticked, still_open)
}

pub fn plan_steps(root: &Path) -> Result<(usize, usize)> {
    let text = read(root, PLAN)?;
    Ok(step_counts(&text))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepLevel {
    Simple,
    Normal,
    Hard,
}

impl StepLevel {
    pub fn up(self) -> StepLevel {
        match self {
            StepLevel::Simple => StepLevel::Normal,
            StepLevel::Normal => StepLevel::Hard,
            StepLevel::Hard => StepLevel::Hard,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            StepLevel::Simple => "simple",
            StepLevel::Normal => "normal",
            StepLevel::Hard => "hard",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanStep {
    /// The number written before the dot ("3" in `- [ ] 3. ...`), else the 1-based position
    /// among the plan's checkbox lines, as text.
    pub number: String,
    pub done: bool,
    pub level: StepLevel,
    /// True when the line carries a known level mark.
    pub marked: bool,
}

fn level_of_mark(word: &str) -> Option<StepLevel> {
    match word.to_lowercase().as_str() {
        "simple" => Some(StepLevel::Simple),
        "normal" => Some(StepLevel::Normal),
        "hard" => Some(StepLevel::Hard),
        _ => None,
    }
}

/// Counts the same lines as `step_counts`.
fn steps_in(text: &str) -> Vec<PlanStep> {
    let mut steps = Vec::new();
    for found in STEP_LINE.captures_iter(text) {
        let position = steps.len() + 1;
        let done = &found[1] != " ";
        let number = match found.get(2) {
            Some(written) => written.as_str().to_string(),
            None => position.to_string(),
        };
        let mark = found.get(3).and_then(|word| level_of_mark(word.as_str()));
        let marked = mark.is_some();
        let level = mark.unwrap_or(StepLevel::Normal);
        steps.push(PlanStep { number, done, level, marked });
    }
    steps
}

/// Empty when there is no PLAN.md.
pub fn plan_step_list(root: &Path) -> Result<Vec<PlanStep>> {
    let text = read(root, PLAN)?;
    Ok(steps_in(&text))
}

/// Header included; None when neither section exists.
pub fn attention_section(text: &str) -> Option<String> {
    for header in ATTENTION_HEADERS {
        let Some(body) = section_body(text, header) else {
            continue;
        };
        return Some(format!("{header}\n{body}"));
    }
    None
}

/// Stripped; None when the header is absent.
fn section_body<'a>(text: &'a str, header: &str) -> Option<&'a str> {
    let start = text.find(header)?;
    let rest = &text[start + header.len()..];
    let body = match rest.find("\n## ") {
        Some(next_header) => &rest[..next_header],
        None => rest,
    };
    Some(strings::strip(body))
}

fn heading_text(stripped: &str) -> Option<&str> {
    let rest = stripped.strip_prefix('#')?;
    let title = strings::strip(rest.trim_start_matches('#'));
    Some(title)
}

pub fn epic_title(root: &Path) -> Result<Option<String>> {
    let text = read(root, EPIC)?;
    for line in strings::splitlines(&text) {
        let stripped = strings::strip(line);
        if let Some(title) = heading_text(stripped) {
            return Ok(Some(title.to_string()));
        }
    }
    Ok(None)
}

fn drain<R: Read + Send + 'static>(mut pipe: R) -> JoinHandle<io::Result<Vec<u8>>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        pipe.read_to_end(&mut bytes)?;
        Ok(bytes)
    })
}

/// Invalid UTF-8 is an error; newlines become "\n".
fn decoded(reader: JoinHandle<io::Result<Vec<u8>>>) -> Result<String> {
    let Ok(read) = reader.join() else {
        crate::fail!("the git output reader panicked");
    };
    let text = String::from_utf8(read?)?;
    Ok(strings::universal_newlines(&text))
}

struct Readers {
    stdout: JoinHandle<io::Result<Vec<u8>>>,
    stderr: JoinHandle<io::Result<Vec<u8>>>,
}

fn readers(stdout: Option<ChildStdout>, stderr: Option<ChildStderr>) -> Option<Readers> {
    let stdout = drain(stdout?);
    let stderr = drain(stderr?);
    Some(Readers { stdout, stderr })
}

/// 30 s timeout; None when git cannot start, exits nonzero or times out.
/// Both pipes are drained while git runs so a big status never blocks.
pub fn run_git(root: &Path, args: &[&str]) -> Result<Option<String>> {
    let mut command = Command::new("git");
    command.arg("-C").arg(root).args(args);
    command.stdin(Stdio::inherit()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let Ok(mut child) = command.spawn() else {
        return Ok(None);
    };
    let Some(readers) = readers(child.stdout.take(), child.stderr.take()) else {
        return Ok(None);
    };
    let deadline = Instant::now() + GIT_TIMEOUT;
    let status = loop {
        let Ok(exit) = child.try_wait() else {
            return Ok(None);
        };
        let drained = readers.stdout.is_finished() && readers.stderr.is_finished();
        if let Some(status) = exit.filter(|_| drained) {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        thread::sleep(GIT_POLL);
    };
    let stdout = decoded(readers.stdout)?;
    decoded(readers.stderr)?;
    if !status.success() {
        return Ok(None);
    }
    Ok(Some(stdout))
}

/// None outside a git repo.
fn status_lines(repo: &Path) -> Result<Option<Vec<String>>> {
    let Some(status) = run_git(repo, &["status", "--short", "--untracked-files=all"])? else {
        return Ok(None);
    };
    let lines = strings::splitlines(&status);
    let kept = lines.into_iter().filter(|line| !strings::strip(line).is_empty());
    Ok(Some(kept.map(str::to_string).collect()))
}

fn status_facts(status_lines: &[String], prefix: &str, limit: usize) -> Vec<String> {
    let mut lines = vec![format!("- {prefix}git status --short:")];
    for line in status_lines.iter().take(limit) {
        lines.push(format!("    {line}"));
    }
    let hidden = status_lines.len().saturating_sub(limit);
    if hidden > 0 {
        lines.push(format!("    ... {hidden} more"));
    }
    lines
}

fn diff_facts(repo: &Path, prefix: &str) -> Result<Vec<String>> {
    let stat = run_git(repo, &["diff", "--shortstat", "HEAD"])?.unwrap_or_default();
    let stat = strings::strip(&stat);
    if stat.is_empty() {
        return Ok(Vec::new());
    }
    Ok(vec![format!("- {prefix}git diff --shortstat HEAD: {stat}")])
}

fn workspace_facts(root: &Path) -> Result<Vec<String>> {
    let workspace = system::realpath(root)?;
    let repos = project::workspace_repos(&workspace)?;
    if repos.is_empty() {
        return Ok(vec!["- Not a git repository: no git facts.".to_string()]);
    }
    let mut lines = Vec::new();
    let mut clean = Vec::new();
    // One line budget for the whole workspace: once it is spent, a repo shows its counts only.
    let mut lines_left = STATUS_LINE_LIMIT;
    for repo in &repos {
        let name = format!("{}/", system::relative_posix(repo, &workspace)?);
        let Some(repo_lines) = status_lines(repo)? else {
            continue;
        };
        if repo_lines.is_empty() {
            clean.push(name);
            continue;
        }
        let prefix = format!("{name} ");
        lines.extend(status_facts(&repo_lines, &prefix, lines_left));
        lines.extend(diff_facts(repo, &prefix)?);
        lines_left -= lines_left.min(repo_lines.len());
    }
    if !clean.is_empty() {
        lines.push(format!("- Clean repos: {}", clean.join(", ")));
    }
    if let Some(cap_note) = project::workspace_cap_note(repos.len()) {
        lines.push(format!("- {cap_note}"));
    }
    Ok(lines)
}

fn disk_evidence(root: &Path) -> Result<String> {
    let (ticked, still_open) = plan_steps(root)?;
    let total = ticked + still_open;
    let mut lines = vec![EVIDENCE_HEADER.to_string()];
    let time = chrono::Local::now().format("%Y-%m-%d %H:%M");
    lines.push(format!("- Time: {time}"));
    if total > 0 {
        lines.push(format!("- Plan steps ticked: {ticked} of {total}."));
    }
    let Some(root_lines) = status_lines(root)? else {
        lines.extend(workspace_facts(root)?);
        return Ok(lines.join("\n"));
    };
    if root_lines.is_empty() {
        lines.push("- git status: clean.".to_string());
    } else {
        lines.extend(status_facts(&root_lines, "", STATUS_LINE_LIMIT));
    }
    lines.extend(diff_facts(root, "")?);
    Ok(lines.join("\n"))
}

/// As (name as written, resolved path). Other backticked text, like an endpoint, is skipped.
fn contract_file(root: &Path) -> Result<Option<(String, PathBuf)>> {
    let plan = read(root, PLAN)?;
    let Some(body) = section_body(&plan, CONTRACT_HEADER) else {
        return Ok(None);
    };
    let base = system::realpath(root)?;
    for captures in BACKTICKED.captures_iter(body) {
        let name = strings::strip(&captures[1]);
        let target = system::realpath(&base.join(name))?;
        let is_file_inside = target.starts_with(&base) && system::is_file(&target);
        if is_file_inside {
            return Ok(Some((name.to_string(), target)));
        }
    }
    Ok(None)
}

/// Compares the plan's contract file with its content at the previous handoff, then records it.
/// Silent when the plan names no contract, or when the file is missing or outside `root`.
fn contract_fact(root: &Path) -> Result<Option<String>> {
    let Some((name, target)) = contract_file(root)? else {
        return Ok(None);
    };
    let content = fs::read(&target)?;
    let digest = format!("{:x}", Sha256::digest(&content));
    let state_file = paths::project_dir(root).join(CONTRACT_STATE);
    let previous = read_json_or(&state_file, Value::Object(Map::new()));
    write_json_atomic(&state_file, &json!({"path": name, "sha256": digest}))?;
    let same_file = previous.is_object() && previous.get("path") == Some(&Value::from(name.as_str()));
    if !same_file {
        return Ok(Some(format!("- Contract {name}: first check, compared from the next handoff on.")));
    }
    if previous.get("sha256") == Some(&Value::from(digest)) {
        return Ok(Some(format!("- Contract {name}: unchanged since the last session.")));
    }
    Ok(Some(format!("- Contract {name}: CHANGED in the last session. Clients must follow it.")))
}

pub fn stamp_handoff(root: &Path, extra: &[String]) -> Result<Option<PathBuf>> {
    let directory = paths::project_dir(root);
    let handoff = directory.join(HANDOFF);
    if !system::exists(&handoff) {
        return Ok(None);
    }
    let mut text = system::read_text_lossy(&handoff)?;
    if let Some(cut) = text.find(EVIDENCE_HEADER) {
        text.truncate(cut);
    }
    let mut evidence = disk_evidence(root)?;
    if let Some(contract) = contract_fact(root)? {
        evidence = format!("{evidence}\n{contract}");
    }
    for line in extra {
        evidence = format!("{evidence}\n{line}");
    }
    let kept = strings::rstrip(&text);
    fs::write(&handoff, format!("{kept}\n\n{evidence}\n"))?;
    let history = directory.join("history");
    fs::create_dir_all(&history)?;
    let entries: io::Result<Vec<fs::DirEntry>> = fs::read_dir(&history)?.collect();
    let number = entries?.len() + 1;
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let copy = history.join(format!("handoff-{stamp}-{number}.md"));
    system::copy_with_times(&handoff, &copy)?;
    Ok(Some(copy))
}

/// The first six ASCII words, cut to 48 characters; "task" when there are none.
pub fn slugify(text: &str) -> String {
    let lowered = text.to_lowercase();
    let first_words = SLUG_WORD.find_iter(&lowered).take(SLUG_WORDS);
    let words: Vec<&str> = first_words.map(|word| word.as_str()).collect();
    let slug = words.join("-");
    if slug.is_empty() {
        return "task".to_string();
    }
    strings::take_chars(&slug, SLUG_LIMIT).to_string()
}

fn goal_text(stripped: &str) -> Option<&str> {
    let prefix = "goal:";
    let lowered = stripped.to_lowercase();
    if !lowered.starts_with(prefix) {
        return None;
    }
    let rest = skip_chars(stripped, prefix.len());
    Some(strings::strip(rest))
}

/// The first heading or `Goal:` line of PLAN.md, whichever comes first; "task" when neither.
pub fn plan_title(root: &Path) -> Result<String> {
    let text = read(root, PLAN)?;
    for line in strings::splitlines(&text) {
        let stripped = strings::strip(line);
        if let Some(title) = heading_text(stripped) {
            return Ok(title.to_string());
        }
        if let Some(goal) = goal_text(stripped) {
            return Ok(goal.to_string());
        }
    }
    Ok("task".to_string())
}

pub fn epic_open(root: &Path) -> bool {
    system::exists(&file(root, EPIC))
}

pub fn start_epic(root: &Path, key: &str, title: &str) -> Result<PathBuf> {
    let epic = file(root, EPIC);
    if let Some(parent) = epic.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut heading = format!("# Epic {key}");
    if !title.is_empty() {
        heading = format!("{heading}: {title}");
    }
    let opened = chrono::Local::now().format("%Y-%m-%d");
    let lines = [
        heading,
        String::new(),
        format!("Opened: {opened}"),
        String::new(),
        TASKS_HEADER.to_string(),
        TASKS_HINT.to_string(),
        String::new(),
        FINISHED_TASKS_HEADER.to_string(),
        "(claude-shield adds one line per task closed with `claude-shield done`)".to_string(),
        String::new(),
        "## Notes that every session must know".to_string(),
        String::new(),
    ];
    fs::write(&epic, lines.join("\n"))?;
    Ok(epic)
}

fn with_finished_task(text: &str, entry: &str) -> String {
    let Some(at) = text.find(FINISHED_TASKS_HEADER) else {
        let kept = strings::rstrip(text);
        return format!("{kept}\n\n{FINISHED_TASKS_HEADER}\n{entry}\n");
    };
    let line_end = match text[at..].find('\n') {
        Some(offset) => at + offset,
        None => text.len(),
    };
    let (before, after) = text.split_at(line_end);
    format!("{before}\n{entry}{after}")
}

pub fn record_epic_task(root: &Path, label: &str, archive_dir: &Path) -> Result<()> {
    let epic = file(root, EPIC);
    if !system::exists(&epic) {
        return Ok(());
    }
    let text = system::read_text_strict(&epic)?;
    let relative = system::relative_posix(archive_dir, &paths::project_dir(root))?;
    let entry = format!("- [x] {label} ({relative})");
    let updated = with_finished_task(&text, &entry);
    fs::write(&epic, updated)?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpicTask {
    pub done: bool,
    pub text: String,
}

fn task_line(line: &str) -> Option<EpicTask> {
    let open_rest = line.strip_prefix("- [ ] ");
    let lower_rest = line.strip_prefix("- [x] ");
    let upper_rest = line.strip_prefix("- [X] ");
    let done = open_rest.is_none();
    let rest = open_rest.or(lower_rest).or(upper_rest)?;
    let text = rest.trim();
    if text.is_empty() {
        return None;
    }
    Some(EpicTask { done, text: text.to_string() })
}

fn tasks_in(text: &str) -> Vec<EpicTask> {
    let mut tasks = Vec::new();
    let mut in_section = false;
    for line in text.lines() {
        if !in_section {
            in_section = line.trim_end() == TASKS_HEADER;
            continue;
        }
        if line.starts_with("## ") {
            break;
        }
        if let Some(task) = task_line(line) {
            tasks.push(task);
        }
    }
    tasks
}

pub fn epic_tasks(root: &Path) -> Result<Vec<EpicTask>> {
    let text = read(root, EPIC)?;
    Ok(tasks_in(&text))
}

/// Every other byte stays unchanged; None when there is no such line.
fn with_ticked_task(text: &str, task: &str) -> Option<String> {
    let mut in_section = false;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let content = line.trim_end_matches(['\n', '\r']);
        if !in_section {
            in_section = content.trim_end() == TASKS_HEADER;
            continue;
        }
        if content.starts_with("## ") {
            return None;
        }
        let Some(found) = task_line(content) else {
            continue;
        };
        if found.done || found.text != task {
            continue;
        }
        let marker_at = start + "- [".len();
        let mut ticked = text.to_string();
        ticked.replace_range(marker_at..marker_at + 1, "x");
        return Some(ticked);
    }
    None
}

/// False when nothing was ticked or there is no EPIC.md.
pub fn tick_epic_task(root: &Path, task: &str) -> Result<bool> {
    let epic = file(root, EPIC);
    if !system::exists(&epic) {
        return Ok(false);
    }
    let text = system::read_text_strict(&epic)?;
    let Some(updated) = with_ticked_task(&text, task) else {
        return Ok(false);
    };
    fs::write(&epic, updated)?;
    Ok(true)
}

pub fn write_epic_task(root: &Path, task: &str) -> Result<()> {
    let marker = file(root, EPIC_TASK);
    if let Some(parent) = marker.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&marker, format!("{task}\n"))?;
    Ok(())
}

/// None when it is missing or blank.
pub fn epic_task_marker(root: &Path) -> Result<Option<String>> {
    let text = read(root, EPIC_TASK)?;
    let task = strings::strip(&text);
    if task.is_empty() {
        return Ok(None);
    }
    Ok(Some(task.to_string()))
}

/// Its number and the number of tasks, done ones included. None without a marker, or when that task is done or not listed.
pub fn epic_task_place(root: &Path) -> Result<Option<(usize, usize, String)>> {
    let Some(marker) = epic_task_marker(root)? else {
        return Ok(None);
    };
    let tasks = epic_tasks(root)?;
    let total = tasks.len();
    for (index, task) in tasks.into_iter().enumerate() {
        let is_marked_open_task = !task.done && task.text == marker;
        if is_marked_open_task {
            return Ok(Some((index + 1, total, task.text)));
        }
    }
    Ok(None)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskMemory {
    Unfinished,
    Finished,
    Empty,
}

/// Unfinished when a handoff exists or the plan has open steps, Finished when the plan has only
/// ticked steps, Empty otherwise.
pub fn task_memory(root: &Path) -> Result<TaskMemory> {
    let has_handoff = system::exists(&file(root, HANDOFF));
    let (ticked, still_open) = plan_steps(root)?;
    if has_handoff || still_open > 0 {
        return Ok(TaskMemory::Unfinished);
    }
    let has_plan = system::exists(&file(root, PLAN));
    if has_plan && ticked > 0 {
        return Ok(TaskMemory::Finished);
    }
    Ok(TaskMemory::Empty)
}

/// -2, -3... when the name is taken. A folder that appears between the check and the creation is an error.
fn new_archive_dir(directory: &Path, label: &str) -> Result<PathBuf> {
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let slug = slugify(label);
    let name = format!("{stamp}-{slug}");
    let archive = directory.join("archive");
    let mut target = archive.join(&name);
    let mut suffix = 2;
    while system::exists(&target) {
        target = archive.join(format!("{name}-{suffix}"));
        suffix += 1;
    }
    fs::create_dir_all(&archive)?;
    fs::create_dir(&target)?;
    Ok(target)
}

fn present_names<'a>(directory: &Path, names: &[&'a str]) -> Vec<&'a str> {
    let mut present = Vec::new();
    for name in names {
        if system::exists(&directory.join(name)) {
            present.push(*name);
        }
    }
    present
}

/// The target is new and inside the same .claude-shield folder, so a rename is enough.
fn move_names(directory: &Path, target: &Path, names: &[&str]) -> Result<()> {
    for name in names {
        fs::rename(directory.join(name), target.join(name))?;
    }
    Ok(())
}

/// While an epic is open, DECISIONS.md stays, a copy goes along and EPIC.md records the task.
pub fn archive_task(root: &Path, label: &str) -> Result<Option<PathBuf>> {
    let directory = paths::project_dir(root);
    let mut movable = vec![PLAN, HANDOFF, EPIC_TASK, "history", "runs"];
    let keep_decisions = epic_open(root);
    if !keep_decisions {
        movable.push(DECISIONS);
    }
    let present = present_names(&directory, &movable);
    if present.is_empty() {
        return Ok(None);
    }
    let mut label = label.to_string();
    if label.is_empty() {
        label = plan_title(root)?;
    }
    let target = new_archive_dir(&directory, &label)?;
    move_names(&directory, &target, &present)?;
    let decisions = directory.join(DECISIONS);
    let copies_decisions = keep_decisions && system::exists(&decisions);
    if copies_decisions {
        system::copy_with_times(&decisions, &target.join(DECISIONS))?;
    }
    if keep_decisions {
        record_epic_task(root, &label, &target)?;
    }
    Ok(Some(target))
}

/// Also restarts the clock of every archive.
pub fn archive_epic(root: &Path, title: &str) -> Result<Option<PathBuf>> {
    let directory = paths::project_dir(root);
    let present = present_names(&directory, &[EPIC, DECISIONS]);
    if present.is_empty() {
        return Ok(None);
    }
    let target = new_archive_dir(&directory, title)?;
    move_names(&directory, &target, &present)?;
    restart_archive_clock(&directory.join("archive"))?;
    Ok(Some(target))
}

/// Every archive folder (links followed) gets now as its times, so it keeps a full retention period from the epic's close.
fn restart_archive_clock(archive: &Path) -> Result<()> {
    let now = SystemTime::now();
    let times = FileTimes::new().set_accessed(now).set_modified(now);
    for entry in fs::read_dir(archive)? {
        let path = entry?.path();
        if system::is_dir(&path) {
            File::open(&path)?.set_times(times)?;
        }
    }
    Ok(())
}

/// A link to a folder is counted but stays, since the folder removal does not follow links.
pub fn clear_tmp(root: &Path) -> Result<usize> {
    let tmp = paths::project_dir(root).join("tmp");
    if !system::exists(&tmp) {
        return Ok(0);
    }
    let mut removed = 0;
    for entry in fs::read_dir(&tmp)? {
        let path = entry?.path();
        remove_entry(&path)?;
        removed += 1;
    }
    Ok(removed)
}

/// Never deleted. Empty outside git.
pub fn debris_report(root: &Path) -> Result<Vec<String>> {
    let Some(status) = run_git(root, &["status", "--short", "--untracked-files=all"])? else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    for line in strings::splitlines(&status) {
        let after_code = skip_chars(line, STATUS_CODE_WIDTH);
        let name = strings::strip(after_code);
        if DEBRIS.is_match(name) {
            found.push(strings::strip(line).to_string());
        }
    }
    Ok(found)
}

/// False when the stat fails.
fn older_than(path: &Path, seconds: Num) -> bool {
    let Ok(age) = system::age_seconds(path) else {
        return false;
    };
    Num::Float(age) > seconds
}

fn days_in_seconds(days: &Value, what: &str) -> Result<Num> {
    let days = Num::require(Some(days), what)?;
    Ok(days * SECONDS_PER_DAY)
}

/// A folder goes without errors; a file raises its removal error.
fn remove_entry(path: &Path) -> Result<()> {
    if system::is_dir(path) {
        system::remove_tree_ignoring_errors(path);
        return Ok(());
    }
    fs::remove_file(path)?;
    Ok(())
}

/// At most once a day per project.
pub fn purge_by_age(root: &Path, tmp_days: &Value, archive_days: &Value) -> Result<()> {
    let directory = paths::project_dir(root);
    let marker = directory.join(".last-cleanup");
    let interval = Num::Float(CLEANUP_INTERVAL_SECONDS);
    let recently_done = system::exists(&marker) && !older_than(&marker, interval);
    if recently_done {
        return Ok(());
    }
    let tmp = directory.join("tmp");
    if system::exists(&tmp) {
        for entry in fs::read_dir(&tmp)? {
            let path = entry?.path();
            if !older_than(&path, days_in_seconds(tmp_days, "tmp_days")?) {
                continue;
            }
            remove_entry(&path)?;
        }
    }
    let archive = directory.join("archive");
    // While an epic is open, its finished tasks stay: their clock restarts when it closes.
    let epic_is_open = epic_open(root);
    if system::exists(&archive) && !epic_is_open {
        for entry in fs::read_dir(&archive)? {
            let path = entry?.path();
            if !system::is_dir(&path) {
                continue;
            }
            if older_than(&path, days_in_seconds(archive_days, "archive_days")?) {
                system::remove_tree_ignoring_errors(&path);
            }
        }
    }
    fs::create_dir_all(&directory)?;
    fs::write(&marker, system::unix_seconds().to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;
    use std::fs::{File, FileTimes};
    use std::os::unix::fs::symlink;
    use std::time::SystemTime;

    fn table() -> Value {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/memory.json");
        let text = fs::read_to_string(path).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    fn write(root: &Path, name: &str, text: &str) -> PathBuf {
        let target = paths::project_dir(root).join(name);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, text).unwrap();
        target
    }

    fn age(path: &Path, days: u64) {
        let past = SystemTime::now() - Duration::from_secs(days * 86400);
        let times = FileTimes::new().set_accessed(past).set_modified(past);
        File::open(path).unwrap().set_times(times).unwrap();
    }

    #[test]
    fn steps_in_reads_number_state_and_mark() {
        let text = "- [ ] 3. [simple] Rename x\n- [x] 1. [HARD] y\n- [ ] [simple] no number\n  - [ ] 2. nested\n- [ ] 4. [foo] z\n";
        let steps = steps_in(text);
        let step = |number: &str, done: bool, level: StepLevel, marked: bool| PlanStep {
            number: number.to_string(),
            done,
            level,
            marked,
        };
        let expected = vec![
            step("3", false, StepLevel::Simple, true),
            step("1", true, StepLevel::Hard, true),
            step("3", false, StepLevel::Simple, true),
            step("2", false, StepLevel::Normal, false),
            step("4", false, StepLevel::Normal, false),
        ];
        assert_eq!(steps, expected);
    }

    #[test]
    fn steps_in_matches_the_step_counts() {
        let text = "# Plan\n- [ ] 1. a\n* [x] 2. [hard] b\n  - [X] c\n- [ ]no space\n- [] none\ntext [ ] x\n\n  * [ ] [normal] d\n";
        let (ticked, still_open) = step_counts(text);
        assert_eq!(steps_in(text).len(), ticked + still_open);
        assert_eq!(steps_in("no steps").len(), 0);
    }

    #[test]
    fn step_level_goes_up_and_has_a_name() {
        assert_eq!(StepLevel::Simple.up(), StepLevel::Normal);
        assert_eq!(StepLevel::Normal.up(), StepLevel::Hard);
        assert_eq!(StepLevel::Hard.up(), StepLevel::Hard);
        assert_eq!(StepLevel::Simple.name(), "simple");
        assert_eq!(StepLevel::Normal.name(), "normal");
        assert_eq!(StepLevel::Hard.name(), "hard");
    }

    #[test]
    fn tasks_in_reads_only_the_task_section() {
        let text = "# Epic X\n\n## Tasks\n(hint)\n- [ ] first\n- [x] second\n- [X] third\n- [ ] \n- [ ]no space\n\n## Finished tasks\n- [x] old (archive/a)\n\n## Notes\n- [ ] not a task\n";
        let tasks = tasks_in(text);
        let expected = vec![
            EpicTask { done: false, text: "first".to_string() },
            EpicTask { done: true, text: "second".to_string() },
            EpicTask { done: true, text: "third".to_string() },
        ];
        assert_eq!(tasks, expected);
        assert!(tasks_in("# Epic\n\n## Finished tasks\n- [ ] x\n").is_empty());
    }

    #[test]
    fn with_ticked_task_ticks_the_first_open_match_only() {
        let text = "## Tasks\n- [x] same\n- [ ] same\n- [ ] same\n\n## Notes\n- [ ] same\n";
        let ticked = with_ticked_task(text, "same").unwrap();
        let expected = "## Tasks\n- [x] same\n- [x] same\n- [ ] same\n\n## Notes\n- [ ] same\n";
        assert_eq!(ticked, expected);
        assert!(with_ticked_task(text, "other").is_none());
        assert!(with_ticked_task("## Tasks\n- [x] done\n", "done").is_none());
        let without_newline = with_ticked_task("## Tasks\r\n- [ ] a", "a").unwrap();
        assert_eq!(without_newline, "## Tasks\r\n- [x] a");
    }

    #[test]
    fn a_new_epic_has_an_empty_task_list_before_the_finished_tasks() {
        let dir = TempDir::new();
        let epic = start_epic(dir.path(), "KEY-1", "Title").unwrap();
        let text = fs::read_to_string(epic).unwrap();
        let tasks_at = text.find("## Tasks\n(").unwrap();
        let finished_at = text.find("## Finished tasks").unwrap();
        assert!(tasks_at < finished_at);
        assert!(tasks_in(&text).is_empty());
    }

    #[test]
    fn text_parts_match_the_fixtures() {
        let table = table();
        for case in table["plan_steps"].as_array().unwrap() {
            let (ticked, still_open) = step_counts(case["text"].as_str().unwrap());
            assert_eq!(json!([ticked, still_open]), json!([case["ticked"], case["open"]]), "{case}");
        }
        for case in table["section_body"].as_array().unwrap() {
            let body = section_body(case["text"].as_str().unwrap(), case["header"].as_str().unwrap());
            assert_eq!(json!(body), case["body"], "{case}");
        }
        for case in table["epic_title"].as_array().unwrap() {
            let dir = TempDir::new();
            write(dir.path(), EPIC, case["text"].as_str().unwrap());
            assert_eq!(json!(epic_title(dir.path()).unwrap()), case["title"], "{case}");
        }
        for case in table["status_facts"].as_array().unwrap() {
            let lines: Vec<String> = serde_json::from_value(case["lines"].clone()).unwrap();
            let limit = case["limit"].as_u64().unwrap() as usize;
            let facts = status_facts(&lines, case["prefix"].as_str().unwrap(), limit);
            assert_eq!(json!(facts), case["facts"], "{case}");
        }
    }

    #[test]
    fn purge_removes_old_throwaway_files_once_a_day_and_leaves_links() {
        let dir = TempDir::new();
        let outside = dir.path().join("outside");
        fs::create_dir_all(outside.join("kept")).unwrap();
        let old_file = write(dir.path(), "tmp/old.log", "x");
        let new_file = write(dir.path(), "tmp/new.log", "x");
        let old_folder_file = write(dir.path(), "tmp/old-folder/inner.txt", "x");
        let old_folder = old_folder_file.parent().unwrap().to_path_buf();
        let link = paths::project_dir(dir.path()).join("tmp/link");
        symlink(&outside, &link).unwrap();
        let old_archive_file = write(dir.path(), "archive/old-task/HANDOFF.md", "x");
        let old_archive = old_archive_file.parent().unwrap().to_path_buf();
        for path in [&old_file, &old_folder, &outside, &old_archive] {
            age(path, 10);
        }
        purge_by_age(dir.path(), &json!(1), &json!(5.5)).unwrap();
        assert!(!old_file.exists());
        assert!(!old_folder.exists());
        assert!(new_file.exists());
        assert!(fs::symlink_metadata(&link).is_ok());
        assert!(outside.join("kept").exists());
        assert!(!old_archive.exists());
        let later_file = write(dir.path(), "tmp/later.log", "x");
        age(&later_file, 10);
        purge_by_age(dir.path(), &json!(1), &json!(5)).unwrap();
        assert!(later_file.exists());
    }

    #[test]
    fn purge_reads_the_days_only_when_an_entry_needs_them() {
        let dir = TempDir::new();
        fs::create_dir_all(paths::project_dir(dir.path()).join("tmp")).unwrap();
        purge_by_age(dir.path(), &json!("x"), &json!(null)).unwrap();
        let other = TempDir::new();
        write(other.path(), "tmp/a.log", "x");
        assert!(purge_by_age(other.path(), &json!("x"), &json!(1)).is_err());
        assert!(purge_by_age(other.path(), &json!(true), &json!(null)).is_ok());
    }

    #[test]
    fn an_open_epic_keeps_its_archives() {
        let dir = TempDir::new();
        write(dir.path(), EPIC, "# Epic\n");
        let archived = write(dir.path(), "archive/old-task/HANDOFF.md", "x");
        age(archived.parent().unwrap(), 30);
        purge_by_age(dir.path(), &json!(1), &json!(1)).unwrap();
        assert!(archived.exists());
    }

    #[test]
    fn the_contract_fact_flips_when_the_file_changes() {
        let dir = TempDir::new();
        write(dir.path(), PLAN, "# Plan\n## Contract\n`GET /items` is defined in ` api.ts `.\n## Steps\n");
        fs::write(dir.path().join("api.ts"), "v1").unwrap();
        let first = contract_fact(dir.path()).unwrap().unwrap();
        assert_eq!(first, "- Contract api.ts: first check, compared from the next handoff on.");
        let second = contract_fact(dir.path()).unwrap().unwrap();
        assert_eq!(second, "- Contract api.ts: unchanged since the last session.");
        fs::write(dir.path().join("api.ts"), "v2").unwrap();
        let third = contract_fact(dir.path()).unwrap().unwrap();
        assert_eq!(third, "- Contract api.ts: CHANGED in the last session. Clients must follow it.");
        write(dir.path(), PLAN, "## Contract\n`../outside.ts` and `missing.ts`\n");
        assert_eq!(contract_fact(dir.path()).unwrap(), None);
    }

    #[test]
    fn the_stamp_replaces_old_evidence_and_keeps_a_dated_copy() {
        let dir = TempDir::new();
        let handoff = write(dir.path(), HANDOFF, "# Handoff\r\nNext: go.\r\n\n## Checked by claude-shield (from disk, not from the model)\n- old\n");
        write(dir.path(), PLAN, "- [x] one\n- [ ] two\n");
        let copy = stamp_handoff(dir.path(), &[]).unwrap().unwrap();
        let text = fs::read_to_string(&handoff).unwrap();
        assert!(text.starts_with("# Handoff\nNext: go.\n\n## Checked by claude-shield"), "{text}");
        assert!(text.contains("\n- Plan steps ticked: 1 of 2.\n- Not a git repository: no git facts.\n"), "{text}");
        assert!(!text.contains("- old"));
        assert_eq!(fs::read_to_string(&copy).unwrap(), text);
        let copy_name = copy.file_name().unwrap().to_string_lossy().to_string();
        assert!(copy_name.starts_with("handoff-") && copy_name.ends_with("-1.md"), "{copy_name}");
        let source_mtime = fs::metadata(&handoff).unwrap().modified().unwrap();
        assert_eq!(fs::metadata(&copy).unwrap().modified().unwrap(), source_mtime);
    }

    #[test]
    fn the_stamp_lists_git_status_inside_a_repo() {
        let dir = TempDir::new();
        let init = Command::new("git").arg("-C").arg(dir.path()).args(["init", "-q"]).status().unwrap();
        assert!(init.success());
        write(dir.path(), ".gitignore", "*\n");
        write(dir.path(), HANDOFF, "# Handoff\n");
        fs::write(dir.path().join("a.txt"), "x").unwrap();
        stamp_handoff(dir.path(), &[]).unwrap();
        let text = fs::read_to_string(paths::project_dir(dir.path()).join(HANDOFF)).unwrap();
        assert!(text.ends_with("- git status --short:\n    ?? a.txt\n"), "{text}");
    }

    #[test]
    fn the_stamp_ends_with_the_extra_lines() {
        let dir = TempDir::new();
        write(dir.path(), HANDOFF, "# Handoff\n");
        let extra = ["- Tests (`make -s test`): exit 0.".to_string()];
        stamp_handoff(dir.path(), &extra).unwrap();
        let text = fs::read_to_string(paths::project_dir(dir.path()).join(HANDOFF)).unwrap();
        let expected_end = "- Not a git repository: no git facts.\n- Tests (`make -s test`): exit 0.\n";
        assert!(text.ends_with(expected_end), "{text}");
    }

    fn git_in(directory: &Path, args: &[&str]) {
        let output = Command::new("git").arg("-C").arg(directory).args(args).output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "git {args:?}: {stderr}");
    }

    fn make_repo(parent: &Path, name: &str, files: &[(&str, &str)]) -> PathBuf {
        let repo = parent.join(name);
        fs::create_dir_all(&repo).unwrap();
        git_in(&repo, &["init", "-q"]);
        git_in(&repo, &["config", "user.email", "test@example.com"]);
        git_in(&repo, &["config", "user.name", "Test"]);
        git_in(&repo, &["config", "commit.gpgsign", "false"]);
        let default_files = [("README.md", "demo\n")];
        let mut content = &default_files[..];
        if !files.is_empty() {
            content = files;
        }
        for (relative, text) in content {
            let target = repo.join(relative);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(target, text).unwrap();
        }
        git_in(&repo, &["add", "-A"]);
        git_in(&repo, &["commit", "-q", "-m", "init"]);
        repo
    }

    fn make_folder(root: &Path, relative: &str) -> PathBuf {
        let folder = root.join(relative);
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    fn handoff_text(root: &Path) -> String {
        read(root, HANDOFF).unwrap()
    }

    #[test]
    fn purge_removes_only_old_throwaway_files_and_old_archives() {
        let dir = TempDir::new();
        let root = dir.path();
        for folder in ["tmp", "archive/20260101-old-task", "archive/20261101-recent-task"] {
            make_folder(&paths::project_dir(root), folder);
        }
        let old_tmp = write(root, "tmp/old.log", "x");
        age(&old_tmp, 8);
        let new_tmp = write(root, "tmp/new.log", "x");
        let old_archive_file = write(root, "archive/20260101-old-task/PLAN.md", "# old");
        let old_archive = old_archive_file.parent().unwrap().to_path_buf();
        age(&old_archive, 31);
        let recent_archive = paths::project_dir(root).join("archive/20261101-recent-task");
        age(&recent_archive, 10);
        let mut hot = Vec::new();
        for name in [PLAN, DECISIONS, HANDOFF] {
            let target = write(root, name, name);
            age(&target, 90);
            hot.push(target);
        }
        let outside = root.join("old_notes.txt");
        fs::write(&outside, "mine").unwrap();
        age(&outside, 365);

        purge_by_age(root, &json!(7), &json!(30)).unwrap();

        assert!(!old_tmp.exists());
        assert!(new_tmp.exists());
        assert!(!old_archive.exists());
        assert!(recent_archive.exists());
        for target in &hot {
            assert!(target.exists(), "{}", target.display());
        }
        assert!(outside.exists());
    }

    #[test]
    fn closing_the_epic_restarts_the_clock_of_its_archives() {
        let dir = TempDir::new();
        let root = dir.path();
        let task_archive = make_folder(&paths::project_dir(root), "archive/20260101-old-task");
        write(root, EPIC, "# Epic PAY-1: Checkout\n");
        age(&task_archive, 45);
        purge_by_age(root, &json!(7), &json!(30)).unwrap();
        assert!(task_archive.exists(), "an open epic keeps its finished tasks");
        archive_epic(root, "Checkout").unwrap();
        fs::remove_file(paths::project_dir(root).join(".last-cleanup")).unwrap();
        purge_by_age(root, &json!(7), &json!(30)).unwrap();
        assert!(task_archive.exists(), "closing the epic restarts the 30 days");
    }

    #[test]
    fn purge_runs_at_most_once_a_day() {
        let dir = TempDir::new();
        let root = dir.path();
        make_folder(&paths::project_dir(root), "tmp");
        purge_by_age(root, &json!(7), &json!(30)).unwrap();
        let late = write(root, "tmp/late.log", "x");
        age(&late, 30);
        purge_by_age(root, &json!(7), &json!(30)).unwrap();
        assert!(late.exists());
    }

    #[test]
    fn stamping_twice_keeps_one_evidence_section() {
        let dir = TempDir::new();
        let repo = make_repo(dir.path(), "repo", &[]);
        project::ensure_project_dir(&repo).unwrap();
        write(&repo, HANDOFF, "# Handoff\nNext: x\n");
        stamp_handoff(&repo, &[]).unwrap();
        stamp_handoff(&repo, &[]).unwrap();
        let text = handoff_text(&repo);
        assert_eq!(text.matches(EVIDENCE_HEADER).count(), 1);
        assert!(text.contains("- git status: clean."), "{text}");
        assert!(text.starts_with("# Handoff\nNext: x\n"));
        let copies = fs::read_dir(paths::project_dir(&repo).join("history")).unwrap().count();
        assert_eq!(copies, 2);
    }

    #[test]
    fn a_workspace_handoff_has_facts_per_repo() {
        let dir = TempDir::new();
        let work = dir.path().join("work");
        let api = make_repo(&work, "api", &[]);
        make_repo(&work, "web", &[]);
        make_repo(&work, "docs", &[]);
        fs::write(api.join("README.md"), "changed\n").unwrap();
        fs::write(api.join("new.py"), "x = 1\n").unwrap();
        project::ensure_project_dir(&work).unwrap();
        write(&work, HANDOFF, "# Handoff\nNext: x\n");
        stamp_handoff(&work, &[]).unwrap();
        let text = handoff_text(&work);
        assert!(text.contains("- api/ git status --short:\n"), "{text}");
        assert!(text.contains("     M README.md\n"), "{text}");
        assert!(text.contains("    ?? new.py\n"), "{text}");
        let stat = "- api/ git diff --shortstat HEAD: 1 file changed, 1 insertion(+), 1 deletion(-)";
        assert!(text.contains(stat), "{text}");
        assert!(text.contains("- Clean repos: docs/, web/"), "{text}");
        assert!(!text.contains("Not a git repository"), "{text}");
    }

    #[test]
    fn workspace_repos_share_one_status_line_limit() {
        let dir = TempDir::new();
        let work = dir.path().join("work");
        let api = make_repo(&work, "api", &[]);
        let web = make_repo(&work, "web", &[]);
        for index in 0..(STATUS_LINE_LIMIT - 5) {
            fs::write(api.join(format!("a{index:02}.py")), "x\n").unwrap();
        }
        for index in 0..8 {
            fs::write(web.join(format!("w{index}.ts")), "x\n").unwrap();
        }
        let evidence = disk_evidence(&work).unwrap();
        assert!(evidence.contains("    ?? a34.py\n"), "{evidence}");
        assert!(evidence.contains("- web/ git status --short:\n    ?? w0.ts"), "{evidence}");
        assert!(evidence.contains("    ?? w4.ts\n"), "{evidence}");
        assert!(!evidence.contains("?? w5.ts"), "{evidence}");
        assert!(evidence.contains("    ... 3 more"), "{evidence}");
    }

    #[test]
    fn workspace_facts_say_when_the_scan_hit_its_cap() {
        let dir = TempDir::new();
        let work = dir.path().join("work");
        for index in 0..21 {
            make_folder(&work, &format!("r{index:02}/.git"));
        }
        let evidence = disk_evidence(&work).unwrap();
        let note = "- Only the first 20 git repos below this folder were checked.";
        assert!(evidence.contains(note), "{evidence}");
    }

    #[test]
    fn a_workspace_handoff_follows_its_contract_file_through_each_stamp() {
        let dir = TempDir::new();
        let work = dir.path().join("work");
        let api = make_repo(&work, "api", &[("openapi.yaml", "paths: {}\n")]);
        project::ensure_project_dir(&work).unwrap();
        let contract = "`POST /orders` is defined in `api/openapi.yaml`.";
        write(&work, PLAN, &format!("# Sync\n\n## Contract\n{contract}\n\n## Steps\n- [ ] 1. api\n"));
        write(&work, HANDOFF, "# Handoff\n");
        stamp_handoff(&work, &[]).unwrap();
        assert!(handoff_text(&work).contains("- Contract api/openapi.yaml: first check"));
        stamp_handoff(&work, &[]).unwrap();
        let unchanged = "- Contract api/openapi.yaml: unchanged since the last session.";
        assert!(handoff_text(&work).contains(unchanged));
        fs::write(api.join("openapi.yaml"), "paths: {/users: {}}\n").unwrap();
        stamp_handoff(&work, &[]).unwrap();
        let changed = "- Contract api/openapi.yaml: CHANGED in the last session.";
        assert!(handoff_text(&work).contains(changed));
        fs::remove_file(api.join("openapi.yaml")).unwrap();
        stamp_handoff(&work, &[]).unwrap();
        assert!(!handoff_text(&work).contains("- Contract"));
    }

    #[test]
    fn a_contract_outside_the_folder_is_ignored() {
        let dir = TempDir::new();
        fs::write(dir.path().join("outside.txt"), "secret\n").unwrap();
        let work = dir.path().join("work");
        project::ensure_project_dir(&work).unwrap();
        write(&work, PLAN, "# Sync\n\n## Contract\n`../outside.txt`\n");
        assert_eq!(contract_fact(&work).unwrap(), None);
        assert!(!paths::project_dir(&work).join(CONTRACT_STATE).exists());
    }

    #[test]
    fn the_attention_section_stops_at_the_next_header() {
        let text = "# H\n\n## Blocked\nProblem: X\n1. a\n\n## Files\n- a.py\n";
        assert_eq!(attention_section(text), Some("## Blocked\nProblem: X\n1. a".to_string()));
        assert_eq!(attention_section("# H\n## Files\n"), None);
    }

    #[test]
    fn plan_steps_and_title_of_a_plan_file() {
        let dir = TempDir::new();
        write(dir.path(), PLAN, "# Ship it\n- [x] 1. a\n* [X] 2. b\n- [ ] 3. c\n");
        assert_eq!(plan_steps(dir.path()).unwrap(), (2, 1));
        assert_eq!(plan_title(dir.path()).unwrap(), "Ship it");
    }

    #[test]
    fn archive_names_never_collide() {
        let dir = TempDir::new();
        let mut targets = Vec::new();
        for _ in 0..3 {
            write(dir.path(), PLAN, "# Same title\n");
            let target = archive_task(dir.path(), "").unwrap().unwrap();
            targets.push(target);
        }
        targets.sort();
        targets.dedup();
        assert_eq!(targets.len(), 3);
    }
}
