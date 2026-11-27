use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::cli::{spawn_tracked, CHILD_PID};
use crate::error::Result;
use crate::{memory, paths, project, strings, system};

/// Changes under the project memory folder are claude-shield's own, never the code's.
const NOT_CODE: &str = ":(exclude).claude-shield";
const CODE_STATUS: [&str; 6] = ["status", "--porcelain", "--untracked-files=all", "--", ".", NOT_CODE];
pub const TEST_TIMEOUT: Duration = Duration::from_secs(600);
const WAIT_POLL: Duration = Duration::from_millis(20);
/// What `tail -n 40` would show.
const LOG_LINES: usize = 40;
const SECONDS_PER_MINUTE: u64 = 60;

/// A repo a run can change; its name is "" for the run's root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repo {
    pub path: PathBuf,
    pub name: String,
}

pub fn repos_of(root: &Path) -> Result<Vec<Repo>> {
    let git_dir = memory::run_git(root, &["rev-parse", "--git-dir"])?;
    if git_dir.is_some() {
        let repo = Repo { path: root.to_path_buf(), name: String::new() };
        return Ok(vec![repo]);
    }
    let workspace = system::realpath(root)?;
    let mut repos = Vec::new();
    for path in project::workspace_repos(&workspace)? {
        let name = system::relative_posix(&path, &workspace)?;
        repos.push(Repo { path, name });
    }
    Ok(repos)
}

/// None when git cannot read the repo.
pub fn fingerprint(repo: &Path) -> Result<Option<String>> {
    let Some(status) = memory::run_git(repo, &CODE_STATUS)? else {
        return Ok(None);
    };
    let head = memory::run_git(repo, &["rev-parse", "HEAD"])?.unwrap_or_default();
    let diff = memory::run_git(repo, &["diff", "HEAD", "--", ".", NOT_CODE])?.unwrap_or_default();
    let untracked_args = ["ls-files", "--others", "--exclude-standard", "--", ".", NOT_CODE];
    let untracked = memory::run_git(repo, &untracked_args)?.unwrap_or_default();
    let mut hasher = Sha256::new();
    for part in [&head, &status, &diff] {
        hasher.update(part.as_bytes());
        hasher.update([0]);
    }
    for name in strings::splitlines(&untracked) {
        let Ok(metadata) = fs::metadata(repo.join(name)) else {
            continue;
        };
        let entry = format!("{name}\0{}\0{}\0{}\n", metadata.len(), metadata.mtime(), metadata.mtime_nsec());
        hasher.update(entry.as_bytes());
    }
    Ok(Some(format!("{:x}", hasher.finalize())))
}

/// A detected command without its quiet tail, so its exit code is its own and not tail's.
pub fn raw_command(command: &str) -> &str {
    let stripped = command.strip_suffix(project::TAIL);
    stripped.unwrap_or(command)
}

/// Claude Code reads `tail` and `2>&1` as read-only, so they need no rule.
pub fn allowed_rules(repos: &[Repo]) -> Result<Vec<String>> {
    let mut rules = Vec::new();
    for repo in repos {
        for stack in project::detect_stacks(&repo.path)? {
            let commands = [&stack.test, &stack.build, &stack.lint];
            for command in commands.into_iter().flatten() {
                let rule = format!("Bash({})", raw_command(command));
                let is_new = !rules.contains(&rule);
                if is_new {
                    rules.push(rule);
                }
            }
        }
    }
    Ok(rules)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Exit(i32),
    Signal(i32),
    TimedOut,
    NotStarted(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckResult {
    pub line: String,
    pub passed: bool,
}

fn kill_group(group: i32) {
    if group <= 0 {
        return;
    }
    // SAFETY: kill only sends a signal; the group is the one this process started.
    unsafe {
        libc::kill(-group, libc::SIGKILL);
    }
}

fn wait_until(child: &mut Child, deadline: Instant) -> io::Result<Option<ExitStatus>> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        thread::sleep(WAIT_POLL);
    }
}

fn outcome_of(status: ExitStatus) -> Outcome {
    match status.code() {
        Some(code) => Outcome::Exit(code),
        None => Outcome::Signal(status.signal().unwrap_or(0)),
    }
}

/// Runs in its own process group, killed whole on exit or timeout so nothing it started lingers.
/// CHILD_PID holds minus the group id while it runs: Ctrl-C kills the group.
pub fn run_test(cwd: &Path, command: &str, log: &Path, timeout: Duration) -> Result<Outcome> {
    if let Some(folder) = log.parent() {
        fs::create_dir_all(folder)?;
    }
    let output = File::create(log)?;
    let errors = output.try_clone()?;
    let mut shell = Command::new("/bin/sh");
    shell.arg("-c").arg(command).current_dir(cwd).env("CI", "1");
    shell.stdin(Stdio::null()).stdout(output).stderr(errors);
    let mut child = match spawn_tracked(&mut shell) {
        Ok(child) => child,
        Err(error) => return Ok(Outcome::NotStarted(error.to_string())),
    };
    let group = i32::try_from(child.id()).unwrap_or(0);
    let deadline = Instant::now() + timeout;
    let waited = wait_until(&mut child, deadline);
    kill_group(group);
    // wait() reaps the killed shell, or returns the status try_wait already took.
    let reaped = child.wait();
    CHILD_PID.store(0, Ordering::SeqCst);
    let finished_in_time = waited?.is_some();
    let status = reaped?;
    if !finished_in_time {
        return Ok(Outcome::TimedOut);
    }
    Ok(outcome_of(status))
}

fn keep_last_lines(log: &Path) -> Result<()> {
    let bytes = fs::read(log)?;
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(LOG_LINES);
    let mut kept = lines[start..].join("\n");
    if !kept.is_empty() {
        kept.push('\n');
    }
    fs::write(log, kept)?;
    Ok(())
}

/// "api/rust/", "rust/", or "" for the root.
fn place_of(repo_name: &str, stack_dir: Option<&str>) -> String {
    let parts = [repo_name, stack_dir.unwrap_or("")];
    let named: Vec<&str> = parts.into_iter().filter(|part| !part.is_empty()).collect();
    if named.is_empty() {
        return String::new();
    }
    format!("{}/", named.join("/"))
}

/// `tests.log` for the root, `api-rust-tests.log` for api/rust/, numbered when a name repeats.
fn log_name(place: &str, taken: &[String]) -> String {
    let stem = place.trim_end_matches('/').replace('/', "-");
    let mut prefix = String::new();
    if !stem.is_empty() {
        prefix = format!("{stem}-");
    }
    let mut name = format!("{prefix}tests.log");
    let mut number = 2;
    while taken.contains(&name) {
        name = format!("{prefix}tests-{number}.log");
        number += 1;
    }
    name
}

fn duration_text(timeout: Duration) -> String {
    let seconds = timeout.as_secs();
    let whole_minutes = seconds > 0 && seconds.is_multiple_of(SECONDS_PER_MINUTE);
    if whole_minutes {
        return format!("{} minutes", seconds / SECONDS_PER_MINUTE);
    }
    format!("{seconds} seconds")
}

fn result_line(place: &str, command: &str, outcome: &Outcome, log: &str, timeout: Duration) -> String {
    let mut location = String::new();
    if !place.is_empty() {
        location = format!(" in {place}");
    }
    let ending = match outcome {
        Outcome::Exit(0) => "exit 0".to_string(),
        Outcome::Exit(code) => format!("exit {code}, last {LOG_LINES} lines in {log}"),
        Outcome::Signal(signal) => format!("stopped by signal {signal}, last {LOG_LINES} lines in {log}"),
        Outcome::TimedOut => format!("stopped after {}, last {LOG_LINES} lines in {log}", duration_text(timeout)),
        Outcome::NotStarted(error) => format!("could not start ({error})"),
    };
    format!("- Tests{location} (`{command}`): {ending}.")
}

/// Runs each test command detected in `repo`, one result line each. Logs of failing runs stay in
/// `<root>/.claude-shield/tmp/`; a passing run leaves none.
pub fn test_repo(root: &Path, repo: &Repo, timeout: Duration) -> Result<Vec<CheckResult>> {
    let tmp = paths::project_dir(root).join("tmp");
    let mut taken = Vec::new();
    let mut results = Vec::new();
    for stack in project::detect_stacks(&repo.path)? {
        let Some(command) = &stack.test else {
            continue;
        };
        let raw = raw_command(command);
        let place = place_of(&repo.name, stack.cwd.as_deref());
        let name = log_name(&place, &taken);
        taken.push(name.clone());
        let log = tmp.join(&name);
        let cwd = match &stack.cwd {
            Some(child) => repo.path.join(child),
            None => repo.path.clone(),
        };
        let outcome = run_test(&cwd, raw, &log, timeout)?;
        let passed = outcome == Outcome::Exit(0);
        if passed {
            fs::remove_file(&log)?;
        } else {
            keep_last_lines(&log)?;
        }
        let shown_log = format!(".claude-shield/tmp/{name}");
        let line = result_line(&place, raw, &outcome, &shown_log, timeout);
        results.push(CheckResult { line, passed });
    }
    Ok(results)
}

struct Tested {
    fingerprint: Option<String>,
    results: Vec<CheckResult>,
}

struct Watched {
    repo: Repo,
    start: Option<String>,
    tested: Option<Tested>,
}

impl Watched {
    fn was_tested_at(&self, now: &Option<String>) -> bool {
        match &self.tested {
            Some(tested) => tested.fingerprint == *now,
            None => false,
        }
    }
}

fn has_uncommitted_code(repo: &Path) -> Result<bool> {
    let status = memory::run_git(repo, &CODE_STATUS)?.unwrap_or_default();
    let changed = !strings::strip(&status).is_empty();
    Ok(changed)
}

/// The result lines of every repo with uncommitted code. A run never commits, so these are the
/// repos a task may have changed, even when the build that changed them is gone.
pub fn test_uncommitted_repos(root: &Path, timeout: Duration) -> Result<Vec<CheckResult>> {
    let mut lines = Vec::new();
    for repo in repos_of(root)? {
        if !has_uncommitted_code(&repo.path)? {
            continue;
        }
        let results = test_repo(root, &repo, timeout)?;
        lines.extend(results);
    }
    Ok(lines)
}

/// A repo is tested only when its code differs from the start and from the last state tested.
pub struct BuildChecks {
    root: PathBuf,
    repos: Vec<Watched>,
}

impl BuildChecks {
    pub fn start(root: &Path) -> Result<BuildChecks> {
        let mut repos = Vec::new();
        for repo in repos_of(root)? {
            let start = fingerprint(&repo.path)?;
            repos.push(Watched { repo, start, tested: None });
        }
        Ok(BuildChecks { root: root.to_path_buf(), repos })
    }

    /// A line reused from an earlier run does not go to `on_run`.
    pub fn after_session(&mut self, timeout: Duration, mut on_run: impl FnMut(&CheckResult)) -> Result<Vec<CheckResult>> {
        let mut lines = Vec::new();
        for watched in &mut self.repos {
            let now = fingerprint(&watched.repo.path)?;
            if now == watched.start {
                continue;
            }
            if !watched.was_tested_at(&now) {
                let results = test_repo(&self.root, &watched.repo, timeout)?;
                for result in &results {
                    on_run(result);
                }
                // Taken after the run: files the tests leave behind are not a new code state.
                let after = fingerprint(&watched.repo.path)?;
                watched.tested = Some(Tested { fingerprint: after, results });
            }
            if let Some(tested) = &watched.tested {
                lines.extend(tested.results.iter().cloned());
            }
        }
        Ok(lines)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    fn git(repo: &Path, args: &[&str]) {
        let status = Command::new("git").arg("-C").arg(repo).args(args).status().unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    fn make_repo(base: &Path, name: &str, files: &[(&str, &str)]) -> PathBuf {
        let repo = base.join(name);
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        git(&repo, &["config", "user.name", "Test"]);
        for (relative, text) in files {
            let target = repo.join(relative);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(target, text).unwrap();
        }
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        repo
    }

    fn print_of(repo: &Path) -> String {
        fingerprint(repo).unwrap().unwrap()
    }

    #[test]
    fn the_quiet_tail_is_cut_and_other_commands_stay() {
        assert_eq!(raw_command("cargo test -q 2>&1 | tail -n 40"), "cargo test -q");
        assert_eq!(raw_command("python3 -m ruff check -q ."), "python3 -m ruff check -q .");
    }

    #[test]
    fn rules_cover_each_command_once_across_repos() {
        let dir = TempDir::new();
        let cargo = "[package]\nname = \"demo\"\n";
        let api = make_repo(dir.path(), "api", &[("Cargo.toml", cargo), ("Makefile", "test:\n\ttrue\n")]);
        let web = make_repo(dir.path(), "web", &[("Cargo.toml", cargo)]);
        let repos = vec![Repo { path: api, name: "api".into() }, Repo { path: web, name: "web".into() }];
        let build = "Bash(cargo check -q --message-format=short)";
        let lint = "Bash(cargo clippy -q --message-format=short)";
        let expected = ["Bash(cargo test -q)", build, lint, "Bash(make -s test)"];
        assert_eq!(allowed_rules(&repos).unwrap(), expected);
    }

    #[test]
    fn a_repo_root_is_its_own_repo_and_a_workspace_lists_its_repos() {
        let dir = TempDir::new();
        let api = make_repo(dir.path(), "api", &[("README.md", "a\n")]);
        let root_repos = repos_of(&api).unwrap();
        assert_eq!(root_repos, vec![Repo { path: api.clone(), name: String::new() }]);
        make_repo(dir.path(), "web", &[("README.md", "w\n")]);
        let names: Vec<String> = repos_of(dir.path()).unwrap().into_iter().map(|repo| repo.name).collect();
        assert_eq!(names, ["api", "web"]);
    }

    #[test]
    fn the_fingerprint_follows_code_changes_only() {
        let dir = TempDir::new();
        let repo = make_repo(dir.path(), "repo", &[("calc.py", "x = 1\n")]);
        let start = print_of(&repo);
        fs::create_dir_all(repo.join(".claude-shield")).unwrap();
        fs::write(repo.join(".claude-shield/PLAN.md"), "- [x] 1. a\n").unwrap();
        assert_eq!(print_of(&repo), start, "the memory folder is not code");
        fs::write(repo.join("calc.py"), "x = 2\n").unwrap();
        let edited = print_of(&repo);
        assert_ne!(edited, start, "a tracked edit");
        fs::write(repo.join("new.py"), "y = 1\n").unwrap();
        let added = print_of(&repo);
        assert_ne!(added, edited, "a new file");
        fs::write(repo.join("new.py"), "y = 22\n").unwrap();
        let grown = print_of(&repo);
        assert_ne!(grown, added, "an untracked file edited again");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "work"]);
        assert_ne!(print_of(&repo), grown, "a commit");
    }

    #[test]
    fn no_fingerprint_outside_git() {
        let dir = TempDir::new();
        assert_eq!(fingerprint(dir.path()).unwrap(), None);
    }

    fn is_gone(pid: i32) -> bool {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            // SAFETY: signal 0 only checks that the process exists.
            let alive = unsafe { libc::kill(pid, 0) } == 0;
            if !alive {
                return true;
            }
            thread::sleep(WAIT_POLL);
        }
        false
    }

    #[test]
    fn a_timeout_kills_the_whole_group() {
        let dir = TempDir::new();
        let log = dir.path().join("tmp/tests.log");
        let started = Instant::now();
        let command = "sleep 30 & echo $! > sleeper.pid; wait";
        let outcome = run_test(dir.path(), command, &log, Duration::from_secs(1)).unwrap();
        assert_eq!(outcome, Outcome::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));
        let sleeper: i32 = fs::read_to_string(dir.path().join("sleeper.pid")).unwrap().trim().parse().unwrap();
        assert!(is_gone(sleeper), "the background sleep outlived the timeout");
    }

    #[test]
    fn the_command_gets_its_own_exit_code_ci_and_a_closed_stdin() {
        let dir = TempDir::new();
        let log = dir.path().join("tests.log");
        let command = "echo CI=$CI; read line || echo closed; exit 3";
        let outcome = run_test(dir.path(), command, &log, TEST_TIMEOUT).unwrap();
        assert_eq!(outcome, Outcome::Exit(3));
        assert_eq!(fs::read_to_string(&log).unwrap(), "CI=1\nclosed\n");
    }

    #[test]
    fn a_failing_log_keeps_its_last_40_lines() {
        let dir = TempDir::new();
        let log = dir.path().join("tests.log");
        let lines: Vec<String> = (1..=100).map(|number| format!("line {number}")).collect();
        fs::write(&log, lines.join("\n") + "\n").unwrap();
        keep_last_lines(&log).unwrap();
        let kept = fs::read_to_string(&log).unwrap();
        assert_eq!(kept.lines().count(), 40);
        assert!(kept.starts_with("line 61\n") && kept.ends_with("line 100\n"));
    }

    #[test]
    fn lines_name_the_place_the_command_and_the_log() {
        let log = ".claude-shield/tmp/api-tests.log";
        let passed = result_line("", "make -s test", &Outcome::Exit(0), log, TEST_TIMEOUT);
        assert_eq!(passed, "- Tests (`make -s test`): exit 0.");
        let failed = result_line("api/", "cargo test -q", &Outcome::Exit(101), log, TEST_TIMEOUT);
        let expected = "- Tests in api/ (`cargo test -q`): exit 101, last 40 lines in .claude-shield/tmp/api-tests.log.";
        assert_eq!(failed, expected);
        let slow = result_line("", "make -s test", &Outcome::TimedOut, log, TEST_TIMEOUT);
        assert!(slow.ends_with("): stopped after 10 minutes, last 40 lines in .claude-shield/tmp/api-tests.log."));
    }

    #[test]
    fn log_names_follow_the_place_and_never_repeat() {
        assert_eq!(place_of("", None), "");
        assert_eq!(place_of("api", Some("rust")), "api/rust/");
        assert_eq!(log_name("", &[]), "tests.log");
        assert_eq!(log_name("api/rust/", &[]), "api-rust-tests.log");
        assert_eq!(log_name("", &["tests.log".to_string()]), "tests-2.log");
    }

    #[test]
    fn a_repo_with_a_passing_suite_leaves_no_log() {
        let dir = TempDir::new();
        let repo_path = make_repo(dir.path(), "repo", &[("Makefile", "test:\n\t@echo ok\n")]);
        let repo = Repo { path: repo_path.clone(), name: String::new() };
        let results = test_repo(&repo_path, &repo, TEST_TIMEOUT).unwrap();
        let expected = CheckResult { line: "- Tests (`make -s test`): exit 0.".to_string(), passed: true };
        assert_eq!(results, vec![expected]);
        assert!(!repo_path.join(".claude-shield/tmp/tests.log").exists());
    }

    fn run_count(runs: &Path) -> usize {
        let text = fs::read_to_string(runs).unwrap_or_default();
        text.lines().count()
    }

    #[test]
    fn a_repo_is_tested_once_per_code_state() {
        let dir = TempDir::new();
        let runs = dir.path().join("runs");
        let recipe = format!("test:\n\t@echo run >> {}; touch made-by-tests\n", runs.display());
        let repo = make_repo(dir.path(), "repo", &[("Makefile", recipe.as_str())]);
        let mut checks = BuildChecks::start(&repo).unwrap();
        let mut shown = Vec::new();
        let mut show = |result: &CheckResult| shown.push(result.line.clone());
        let untouched = checks.after_session(TEST_TIMEOUT, &mut show).unwrap();
        assert!(untouched.is_empty());
        fs::write(repo.join("calc.py"), "x = 1\n").unwrap();
        let first = checks.after_session(TEST_TIMEOUT, &mut show).unwrap();
        let again = checks.after_session(TEST_TIMEOUT, &mut show).unwrap();
        assert_eq!(first, again);
        assert_eq!(run_count(&runs), 1, "the file the tests left is not a code change");
        fs::write(repo.join("calc.py"), "x = 2\n").unwrap();
        checks.after_session(TEST_TIMEOUT, &mut show).unwrap();
        assert_eq!(run_count(&runs), 2);
        assert_eq!(shown, ["- Tests (`make -s test`): exit 0.", "- Tests (`make -s test`): exit 0."]);
    }
}
