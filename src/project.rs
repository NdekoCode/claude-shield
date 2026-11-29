//! Project analysis and zero-question initialization. Init never touches tracked files: everything
//! lives in `.claude-shield/` (which ignores itself) and in `.git/info/exclude`.
//! tests/fixtures/project.json holds the expected stacks for a set of folder layouts.

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::error::Result;
use crate::fail;
use crate::jsonio::{read_json_or, write_json_atomic};
use crate::paths;
use crate::{json_value, numeric, strings, system};

pub const TAIL: &str = " 2>&1 | tail -n 40";
const CHILD_DIR_LIMIT: usize = 20;
const SKIPPED_CHILD_DIRS: [&str; 7] = ["node_modules", "vendor", "dist", "build", "target", "venv", "graphify-out"];
const WORKSPACE_DEPTH: usize = 2;
const WORKSPACE_SCAN_LIMIT: usize = 200;
pub const WORKSPACE_REPO_LIMIT: usize = 20;
const WORKSPACE_CONTEXT_REPOS: usize = 12;
const GRAPH_LOCK_MAX_AGE_SECONDS: f64 = 30.0 * 60.0;
const GRAPH_START_TIMEOUT: Duration = Duration::from_secs(10);
const GRAPH_WAIT_POLL: Duration = Duration::from_millis(100);
const FRESH_HANDOFF_SECONDS: f64 = 60.0 * 60.0;
const NPM_PLACEHOLDER_TEST: &str = "no test specified";

pub fn find_git_root(start: &Path) -> Result<Option<PathBuf>> {
    let mut current = system::realpath(start)?;
    loop {
        if system::exists(&current.join(".git")) {
            return Ok(Some(current));
        }
        let Some(parent) = current.parent() else {
            return Ok(None);
        };
        current = parent.to_path_buf();
    }
}

/// Neither HOME nor the filesystem root.
pub fn is_initializable(root: &Path) -> Result<bool> {
    let resolved = system::realpath(root)?;
    let home = system::realpath(&paths::home())?;
    let is_home = resolved == home;
    let is_filesystem_root = resolved == Path::new("/");
    Ok(!is_home && !is_filesystem_root)
}

fn git_dir(root: &Path) -> Result<Option<PathBuf>> {
    let dot_git = root.join(".git");
    if system::is_dir(&dot_git) {
        return Ok(Some(dot_git));
    }
    if !system::is_file(&dot_git) {
        return Ok(None);
    }
    // Worktrees and submodules: ".git" is a file holding "gitdir: <path>".
    let content = system::read_text_strict(&dot_git)?;
    let Some(rest) = strings::strip(&content).strip_prefix("gitdir:") else {
        return Ok(None);
    };
    let target = PathBuf::from(strings::strip(rest));
    if target.is_absolute() {
        return Ok(Some(target));
    }
    let resolved = system::realpath(&root.join(target))?;
    Ok(Some(resolved))
}

#[derive(Clone, Debug, PartialEq)]
pub struct Stack {
    pub name: String,
    pub test: Option<String>,
    pub build: Option<String>,
    pub lint: Option<String>,
    /// The child folder of a monorepo stack found one level down.
    pub cwd: Option<String>,
}

impl Stack {
    fn new(name: &str, test: Option<String>, build: Option<String>, lint: Option<String>) -> Stack {
        Stack { name: name.to_string(), test, build, lint, cwd: None }
    }

    /// The JSON written to project.json: name, test, build, lint, then cwd when there is one.
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("name".to_string(), Value::from(self.name.clone()));
        map.insert("test".to_string(), json!(self.test));
        map.insert("build".to_string(), json!(self.build));
        map.insert("lint".to_string(), json!(self.lint));
        if let Some(cwd) = &self.cwd {
            map.insert("cwd".to_string(), Value::from(cwd.clone()));
        }
        Value::Object(map)
    }
}

fn with_tail(command: &str) -> Option<String> {
    Some(format!("{command}{TAIL}"))
}

/// Dotfiles match, names are case-sensitive, unreadable folders are skipped and symlinked folders are followed.
fn glob_matches(root: &Path, prefix: &str, suffix: &str, in_child_dirs: bool) -> bool {
    let Ok(entries) = fs::read_dir(root) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if in_child_dirs {
            let path = entry.path();
            if system::is_dir(&path) && glob_matches(&path, prefix, suffix, false) {
                return true;
            }
            continue;
        }
        let name = name.to_string_lossy();
        let long_enough = name.len() >= prefix.len() + suffix.len();
        if long_enough && name.starts_with(prefix) && name.ends_with(suffix) {
            return true;
        }
    }
    false
}

fn node_runner(root: &Path) -> &'static str {
    if system::exists(&root.join("pnpm-lock.yaml")) {
        return "pnpm";
    }
    if system::exists(&root.join("yarn.lock")) {
        return "yarn";
    }
    let has_bun_lock = system::exists(&root.join("bun.lockb")) || system::exists(&root.join("bun.lock"));
    if has_bun_lock {
        return "bun";
    }
    "npm"
}

fn node_script(runner: &str, script: &str) -> String {
    match runner {
        "npm" => format!("npm run {script} --silent"),
        "pnpm" => format!("pnpm -s {script}"),
        "yarn" => format!("yarn {script}"),
        _ => format!("bun run {script}"),
    }
}

fn detect_node(root: &Path) -> Result<Option<Stack>> {
    let manifest = root.join("package.json");
    if !system::exists(&manifest) {
        return Ok(None);
    }
    let data = read_json_or(&manifest, Value::Object(Map::new()));
    let scripts = data.get("scripts").and_then(Value::as_object).cloned().unwrap_or_default();
    let runner = node_runner(root);
    let mut language = "JavaScript";
    if system::exists(&root.join("tsconfig.json")) {
        language = "TypeScript";
    }
    let mut framework = "";
    if glob_matches(root, "next.config.", "", false) {
        framework = ", Next.js";
    } else if glob_matches(root, "vite.config.", "", false) {
        framework = ", Vite";
    }
    let name = format!("{language} ({runner}{framework})");
    let empty = Value::from("");
    let test_script = scripts.get("test").unwrap_or(&empty);
    let mut has_real_test = json_value::truthy(Some(test_script));
    if has_real_test {
        has_real_test = !json_value::contains(test_script, NPM_PLACEHOLDER_TEST)?;
    }
    let mut test = None;
    if has_real_test {
        test = with_tail(&node_script(runner, "test"));
    }
    let mut build = None;
    if scripts.contains_key("build") {
        build = with_tail(&node_script(runner, "build"));
    }
    let mut lint = None;
    if scripts.contains_key("lint") {
        lint = with_tail(&node_script(runner, "lint"));
    } else if scripts.contains_key("typecheck") {
        lint = with_tail(&node_script(runner, "typecheck"));
    }
    Ok(Some(Stack::new(&name, test, build, lint)))
}

fn detect_python(root: &Path) -> Result<Option<Stack>> {
    let markers = ["pyproject.toml", "setup.py", "setup.cfg", "requirements.txt"];
    let found = markers.iter().any(|marker| system::exists(&root.join(marker)));
    if !found {
        return Ok(None);
    }
    let mut prefix = "python3 -m ";
    if system::exists(&root.join("uv.lock")) {
        prefix = "uv run ";
    } else if system::exists(&root.join("poetry.lock")) {
        prefix = "poetry run ";
    }
    let test = with_tail(&format!("{prefix}pytest -q --tb=short"));
    let pyproject = root.join("pyproject.toml");
    let mut uses_ruff = system::exists(&root.join("ruff.toml"));
    if system::exists(&pyproject) && !uses_ruff {
        uses_ruff = system::read_text_lossy(&pyproject)?.contains("ruff");
    }
    let mut lint = None;
    if uses_ruff {
        lint = Some(format!("{prefix}ruff check -q ."));
    }
    Ok(Some(Stack::new("Python", test, None, lint)))
}

fn detect_rust(root: &Path) -> Result<Option<Stack>> {
    if !system::exists(&root.join("Cargo.toml")) {
        return Ok(None);
    }
    // Short messages: one line per diagnostic, so the tail keeps 40 of them, not the last few.
    let build = with_tail("cargo check -q --message-format=short");
    let lint = with_tail("cargo clippy -q --message-format=short");
    let stack = Stack::new("Rust", with_tail("cargo test -q"), build, lint);
    Ok(Some(stack))
}

fn detect_go(root: &Path) -> Result<Option<Stack>> {
    if !system::exists(&root.join("go.mod")) {
        return Ok(None);
    }
    let stack = Stack::new("Go", with_tail("go test ./..."), with_tail("go build ./..."), with_tail("go vet ./..."));
    Ok(Some(stack))
}

fn detect_dotnet(root: &Path) -> Result<Option<Stack>> {
    let has_solution = glob_matches(root, "", ".sln", false) || glob_matches(root, "", ".slnx", false);
    let has_project = glob_matches(root, "", ".csproj", false) || glob_matches(root, "", ".csproj", true);
    if !has_solution && !has_project {
        return Ok(None);
    }
    let stack = Stack::new(".NET", with_tail("dotnet test --nologo -v q"), with_tail("dotnet build --nologo -v q"), None);
    Ok(Some(stack))
}

fn detect_java(root: &Path) -> Result<Option<Stack>> {
    if system::exists(&root.join("pom.xml")) {
        let stack = Stack::new("Java (Maven)", with_tail("mvn -q test"), with_tail("mvn -q -DskipTests package"), None);
        return Ok(Some(stack));
    }
    let has_gradle = system::exists(&root.join("build.gradle")) || system::exists(&root.join("build.gradle.kts"));
    if !has_gradle {
        return Ok(None);
    }
    let mut gradle = "gradle";
    if system::exists(&root.join("gradlew")) {
        gradle = "./gradlew";
    }
    let test = with_tail(&format!("{gradle} test -q"));
    let build = with_tail(&format!("{gradle} assemble -q"));
    Ok(Some(Stack::new("JVM (Gradle)", test, build, None)))
}

fn detect_ruby(root: &Path) -> Result<Option<Stack>> {
    if !system::exists(&root.join("Gemfile")) {
        return Ok(None);
    }
    let mut test = with_tail("bundle exec rake test");
    if system::is_dir(&root.join("spec")) {
        test = with_tail("bundle exec rspec --format progress");
    }
    Ok(Some(Stack::new("Ruby", test, None, None)))
}

fn detect_php(root: &Path) -> Result<Option<Stack>> {
    if !system::exists(&root.join("composer.json")) {
        return Ok(None);
    }
    let has_phpunit = system::exists(&root.join("phpunit.xml")) || system::exists(&root.join("phpunit.xml.dist"));
    let mut test = None;
    if has_phpunit {
        test = with_tail("vendor/bin/phpunit");
    }
    Ok(Some(Stack::new("PHP", test, None, None)))
}

fn detect_dart(root: &Path) -> Result<Option<Stack>> {
    let pubspec = root.join("pubspec.yaml");
    if !system::exists(&pubspec) {
        return Ok(None);
    }
    let content = system::read_text_lossy(&pubspec)?;
    if content.contains("flutter:") {
        return Ok(Some(Stack::new("Flutter", with_tail("flutter test"), None, with_tail("flutter analyze"))));
    }
    Ok(Some(Stack::new("Dart", with_tail("dart test"), None, with_tail("dart analyze"))))
}

fn detect_swift(root: &Path) -> Result<Option<Stack>> {
    if !system::exists(&root.join("Package.swift")) {
        return Ok(None);
    }
    Ok(Some(Stack::new("Swift", with_tail("swift test"), with_tail("swift build"), None)))
}

fn detect_make(root: &Path) -> Result<Option<Stack>> {
    let makefile = root.join("Makefile");
    if !system::exists(&makefile) {
        return Ok(None);
    }
    let content = system::read_text_lossy(&makefile)?;
    let has_test_target = strings::splitlines(&content).iter().any(|line| line.starts_with("test:"));
    if !has_test_target {
        return Ok(None);
    }
    Ok(Some(Stack::new("Make", with_tail("make -s test"), None, None)))
}

type Detector = fn(&Path) -> Result<Option<Stack>>;

const DETECTORS: [Detector; 10] = [
    detect_node,
    detect_python,
    detect_rust,
    detect_go,
    detect_dotnet,
    detect_java,
    detect_ruby,
    detect_php,
    detect_dart,
    detect_swift,
];

fn detect_in(directory: &Path) -> Result<Vec<Stack>> {
    let mut stacks = Vec::new();
    for detector in DETECTORS {
        if let Some(found) = detector(directory)? {
            stacks.push(found);
        }
    }
    Ok(stacks)
}

/// A folder that cannot be listed has none.
fn child_dirs(directory: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    let listed: std::io::Result<Vec<fs::DirEntry>> = entries.collect();
    let Ok(listed) = listed else {
        return Vec::new();
    };
    let mut children: Vec<PathBuf> = listed.iter().map(fs::DirEntry::path).collect();
    children.sort();
    children.retain(|child| {
        let name = child.file_name().unwrap_or_default().to_string_lossy();
        let is_hidden = name.starts_with('.');
        let is_skipped = SKIPPED_CHILD_DIRS.contains(&name.as_ref());
        !is_hidden && !is_skipped && system::is_dir(child)
    });
    children
}

/// Never searches inside a repo.
fn scan_for_repos(root: &Path) -> Vec<PathBuf> {
    let mut repos = Vec::new();
    let mut scanned = 0;
    let mut queue = VecDeque::from([(root.to_path_buf(), 1)]);
    while let Some((directory, depth)) = queue.pop_front() {
        for child in child_dirs(&directory) {
            if scanned >= WORKSPACE_SCAN_LIMIT {
                return repos;
            }
            scanned += 1;
            if system::exists(&child.join(".git")) {
                repos.push(child);
                if repos.len() >= WORKSPACE_REPO_LIMIT {
                    return repos;
                }
                continue;
            }
            if depth < WORKSPACE_DEPTH {
                queue.push_back((child, depth + 1));
            }
        }
    }
    repos
}

/// Git repos one, then two levels below `root`, in name order. A workspace is a folder outside
/// any git repo, other than HOME or the filesystem root, that holds at least one repo: an empty
/// list means `root` is not one.
pub fn workspace_repos(root: &Path) -> Result<Vec<PathBuf>> {
    let resolved = system::realpath(root)?;
    if !is_initializable(&resolved)? {
        return Ok(Vec::new());
    }
    if find_git_root(&resolved)?.is_some() {
        return Ok(Vec::new());
    }
    let mut repos = scan_for_repos(&resolved);
    repos.sort();
    Ok(repos)
}

pub fn detect_stacks(root: &Path) -> Result<Vec<Stack>> {
    let mut stacks = detect_in(root)?;
    let make = detect_make(root)?;
    if stacks.is_empty() {
        let first_children = child_dirs(root).into_iter().take(CHILD_DIR_LIMIT);
        for child in first_children {
            let child_name = child.file_name().unwrap_or_default().to_string_lossy().to_string();
            for mut found in detect_in(&child)? {
                found.name = format!("{child_name}/: {}", found.name);
                found.cwd = Some(child_name.clone());
                stacks.push(found);
            }
        }
    }
    stacks.extend(make);
    Ok(stacks)
}

fn stacks_value(stacks: &[Stack]) -> Value {
    Value::Array(stacks.iter().map(Stack::to_value).collect())
}

/// Git reads `info/exclude` only from the common git folder, never from a linked worktree's own
/// one, which names the common folder in its `commondir` file.
fn common_git_dir(directory: &Path) -> Result<PathBuf> {
    let pointer = directory.join("commondir");
    if !system::is_file(&pointer) {
        return Ok(directory.to_path_buf());
    }
    let content = system::read_text_strict(&pointer)?;
    let target = directory.join(strings::strip(&content));
    system::realpath(&target)
}

/// True when the file changed.
pub(crate) fn add_git_exclude(root: &Path, pattern: &str) -> Result<bool> {
    let Some(directory) = git_dir(root)? else {
        return Ok(false);
    };
    let common = common_git_dir(&directory)?;
    let exclude = common.join("info").join("exclude");
    if let Some(parent) = exclude.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut existing = String::new();
    if system::exists(&exclude) {
        existing = system::read_text_strict(&exclude)?;
    }
    if strings::splitlines(&existing).contains(&pattern) {
        return Ok(false);
    }
    let needs_newline = !existing.is_empty() && !existing.ends_with('\n');
    let separator = if needs_newline { "\n" } else { "" };
    let mut handle = OpenOptions::new().create(true).append(true).open(&exclude)?;
    writeln!(handle, "{separator}{pattern}")?;
    Ok(true)
}

pub fn ensure_project_dir(root: &Path) -> Result<PathBuf> {
    let directory = paths::project_dir(root);
    fs::create_dir_all(&directory)?;
    let ignore_file = directory.join(".gitignore");
    if !system::exists(&ignore_file) {
        fs::write(&ignore_file, "# Written by claude-shield: keep this folder out of git.\n*\n")?;
    }
    Ok(directory)
}

/// Idempotent.
pub fn ensure_initialized(root: &Path, config: &Value) -> Result<(Vec<Stack>, String)> {
    let directory = ensure_project_dir(root)?;
    let stacks = detect_stacks(root)?;
    let graph_status = refresh_graph(root, config, None)?;
    let profile = json!({
        "root": root.to_string_lossy(),
        "stacks": stacks_value(&stacks),
        "graph": graph_status,
        "updated_at": system::unix_seconds(),
    });
    write_json_atomic(&directory.join("project.json"), &profile)?;
    Ok((stacks, graph_status))
}

pub struct RepoEntry {
    pub path: String,
    pub stacks: Vec<Stack>,
}

/// Workspace init: `.claude-shield/` at the root only. Nothing is written into the repos, and no
/// code map is built here: each repo gets its own on first touch.
pub fn ensure_workspace(root: &Path, repos: &[PathBuf]) -> Result<Vec<RepoEntry>> {
    let resolved = system::realpath(root)?;
    let directory = ensure_project_dir(&resolved)?;
    let mut entries = Vec::new();
    for repo in repos {
        let path = system::relative_posix(repo, &resolved)?;
        let stacks = detect_stacks(repo)?;
        entries.push(RepoEntry { path, stacks });
    }
    let repos_value: Vec<Value> = entries.iter().map(|entry| json!({"path": entry.path, "stacks": stacks_value(&entry.stacks)})).collect();
    let profile = json!({
        "root": resolved.to_string_lossy(),
        "repos": repos_value,
        "updated_at": system::unix_seconds(),
    });
    write_json_atomic(&directory.join("project.json"), &profile)?;
    Ok(entries)
}

/// A workspace keeps its repos' graph locks at its own root: nothing is written into the repos.
pub fn workspace_graph_lock(workspace: &Path, repo_path: &str) -> PathBuf {
    let name = repo_path.replace('/', "--");
    paths::project_dir(workspace).join("locks").join(format!("{name}.graphify.lock"))
}

fn own_graph_lock(root: &Path) -> PathBuf {
    paths::project_dir(root).join("graphify.lock")
}

pub fn graph_file(root: &Path) -> PathBuf {
    root.join("graphify-out").join("graph.json")
}

pub fn refresh_graph(root: &Path, config: &Value, lock: Option<PathBuf>) -> Result<String> {
    refresh_graph_with(root, config, false, lock)
}

/// A running job's lock wins over `force`. `lock` defaults to the repo's own .claude-shield/graphify.lock.
/// Returns off, missing-tool, ready, building (no graph yet) or refreshing (the older graph stays to query meanwhile).
pub fn refresh_graph_with(root: &Path, config: &Value, force: bool, lock: Option<PathBuf>) -> Result<String> {
    let project_config = json_value::item(config, "project")?;
    if json_value::get(project_config, "graphify")? == Some(&Value::from("off")) {
        return Ok("off".to_string());
    }
    let tools = json_value::item(config, "tools")?;
    let graphify_on = match json_value::get(tools, "graphify")? {
        None => true,
        found => json_value::truthy(found),
    };
    if !graphify_on {
        return Ok("off".to_string());
    }
    let Some(executable) = system::which("graphify") else {
        return Ok("missing-tool".to_string());
    };
    // Before the early returns: a graph kept as it is may have been built without this line.
    add_git_exclude(root, "graphify-out/")?;
    let graph = graph_file(root);
    let has_graph = system::exists(&graph);
    let default_hours = Value::from(12);
    let hours = json_value::get(project_config, "graphify_refresh_hours")?.unwrap_or(&default_hours);
    let refresh_seconds = json_value::float_of(hours)? * 3600.0;
    let graph_is_fresh = has_graph && system::age_seconds(&graph)? < refresh_seconds;
    let keeps_graph = graph_is_fresh && !force;
    if keeps_graph {
        return Ok("ready".to_string());
    }
    let uses_own_folder = lock.is_none();
    let lock = lock.unwrap_or_else(|| own_graph_lock(root));
    let lock_is_active = system::exists(&lock) && system::age_seconds(&lock)? < GRAPH_LOCK_MAX_AGE_SECONDS;
    if lock_is_active {
        return Ok(job_status(has_graph));
    }
    if uses_own_folder {
        ensure_project_dir(root)?;
    }
    if let Some(parent) = lock.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&lock, system::unix_seconds().to_string())?;
    let log_file = paths::logs_dir().join("graphify.log");
    if let Some(parent) = log_file.parent() {
        fs::create_dir_all(parent)?;
    }
    start_graph_job(&executable, root, &log_file, &lock)?;
    Ok(job_status(has_graph))
}

fn job_status(has_graph: bool) -> String {
    if has_graph {
        return "refreshing".to_string();
    }
    "building".to_string()
}

/// Lets the next session and the final review query the code as it is now. graphify rereads only the files that changed.
/// Returns the locks of the jobs started.
pub fn refresh_graphs_after_session(root: &Path, config: &Value) -> Result<Vec<PathBuf>> {
    let mut locks = Vec::new();
    if find_git_root(root)?.is_some() {
        let status = refresh_graph_with(root, config, true, None)?;
        if is_job_status(&status) {
            locks.push(own_graph_lock(root));
        }
        return Ok(locks);
    }
    let workspace = system::realpath(root)?;
    for repo in workspace_repos(&workspace)? {
        if !system::exists(&graph_file(&repo)) {
            continue;
        }
        let repo_path = system::relative_posix(&repo, &workspace)?;
        let lock = workspace_graph_lock(&workspace, &repo_path);
        let status = refresh_graph_with(&repo, config, true, Some(lock.clone()))?;
        if is_job_status(&status) {
            locks.push(lock);
        }
    }
    Ok(locks)
}

fn is_job_status(status: &str) -> bool {
    status == "building" || status == "refreshing"
}

/// False when a job still runs after `limit`.
pub fn wait_for_graph_jobs(locks: &[PathBuf], limit: Duration) -> bool {
    let started = Instant::now();
    loop {
        let running = locks.iter().any(|lock| system::exists(lock));
        if !running {
            return true;
        }
        if started.elapsed() >= limit {
            return false;
        }
        thread::sleep(GRAPH_WAIT_POLL);
    }
}

/// The shell starts the job in the background and exits at once: the job outlives the hook, in
/// its own session, and nothing is left for this process to wait for.
fn start_graph_job(executable: &Path, root: &Path, log_file: &Path, lock: &Path) -> Result<()> {
    let job = r#"( nice -n 10 "$0" update "$1" --no-cluster >>"$2" 2>&1; rm -f "$3" ) </dev/null >/dev/null 2>&1 &"#;
    let mut command = Command::new("/bin/sh");
    command.arg("-c").arg(job).arg(executable).arg(root).arg(log_file).arg(lock);
    command.current_dir(root).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // SAFETY: setsid() is async-signal-safe and only touches the new child.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    let started = Instant::now();
    loop {
        if child.try_wait()?.is_some() {
            return Ok(());
        }
        if started.elapsed() > GRAPH_START_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            fail!("TimeoutExpired: the graphify start took over 10 seconds");
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn format_stack(stack: &Stack) -> String {
    let fields = [("test", &stack.test), ("build", &stack.build), ("lint", &stack.lint)];
    let mut commands = Vec::new();
    for (key, value) in fields {
        if let Some(value) = value.as_ref().filter(|text| !text.is_empty()) {
            commands.push(format!("{key} `{value}`"));
        }
    }
    if commands.is_empty() {
        return format!("- {}", stack.name);
    }
    format!("- {}: {}", stack.name, commands.join("; "))
}

pub fn context_lines(stacks: &[Stack], graph: &str) -> String {
    let mut lines = vec!["Project (detected by claude-shield):".to_string()];
    if stacks.is_empty() {
        lines.push("- No known build manifest at the root.".to_string());
    }
    for stack in stacks {
        lines.push(format_stack(stack));
    }
    if graph == "ready" {
        lines.push(r#"- Code map: graphify-out/graph.json. Run `graphify query "<question>" --budget 1500` before reading many files."#.to_string());
    } else if graph == "refreshing" {
        lines.push(r#"- Code map: graphify-out/graph.json, being updated in the background. Run `graphify query "<question>" --budget 1500` before reading many files."#.to_string());
    } else if graph == "building" {
        lines.push("- Code map: graphify-out/ is being built in the background.".to_string());
    }
    lines.join("\n")
}

fn format_stack_test(stack: &Stack) -> String {
    match stack.test.as_ref().filter(|text| !text.is_empty()) {
        Some(test) => format!("{}: test `{test}`", stack.name),
        None => stack.name.clone(),
    }
}

fn format_repo(entry: &RepoEntry) -> String {
    if entry.stacks.is_empty() {
        return format!("- {}/: no known build manifest", entry.path);
    }
    let described: Vec<String> = entry.stacks.iter().map(format_stack_test).collect();
    format!("- {}/: {}", entry.path, described.join("; "))
}

/// The repo count in words. One repo is singular, and a count at the scan cap says "or more".
pub fn repo_count_text(count: usize) -> String {
    if count == 1 {
        return "1 git repo".to_string();
    }
    if count >= WORKSPACE_REPO_LIMIT {
        return format!("{count} or more git repos");
    }
    format!("{count} git repos")
}

/// Said wherever repos are checked one by one, when the scan stopped at its cap.
pub fn workspace_cap_note(count: usize) -> Option<String> {
    if count < WORKSPACE_REPO_LIMIT {
        return None;
    }
    Some(format!("Only the first {WORKSPACE_REPO_LIMIT} git repos below this folder were checked."))
}

pub fn workspace_context_lines(repos: &[RepoEntry]) -> String {
    let count = repo_count_text(repos.len());
    let mut lines = vec![format!(
        "Workspace (detected by claude-shield): {count} below this folder. Run each command inside its repo's folder."
    )];
    let shown = &repos[..repos.len().min(WORKSPACE_CONTEXT_REPOS)];
    for entry in shown {
        lines.push(format_repo(entry));
    }
    let hidden = repos.len() - shown.len();
    if hidden > 0 {
        lines.push(format!("- {hidden} more in .claude-shield/project.json"));
    }
    lines.join("\n")
}

/// Said once per repo and session, the first time a tool touches a file of a workspace repo.
pub fn graph_notice(repo_path: &str, status: &str) -> Option<String> {
    let graph = format!("{repo_path}/graphify-out/graph.json");
    let query = format!("`graphify query \"<question>\" --graph {graph} --budget 1500`");
    if status == "ready" {
        return Some(format!("claude-shield: {repo_path}/ has a code map. Run {query} before reading many files there."));
    }
    if status == "refreshing" {
        return Some(format!(
            "claude-shield: {repo_path}/ has a code map, being updated in the background. \
             Run {query} before reading many files there."
        ));
    }
    if status == "building" {
        return Some(format!(
            "claude-shield: the code map of {repo_path}/ is being built in the background. \
             Once {graph} exists, run {query} before reading many files there."
        ));
    }
    None
}

fn human_age(seconds: f64) -> String {
    let minutes = numeric::floor_div(seconds, 60.0) as i64;
    if minutes < 60 {
        return format!("{minutes} min");
    }
    let hours = minutes / 60;
    if hours < 48 {
        return format!("{hours} h");
    }
    let days = hours / 24;
    format!("{days} days")
}

fn handoff_file(base: &Path) -> PathBuf {
    paths::project_dir(base).join("HANDOFF.md")
}

/// Written within the last hour: the /clear that follows was meant to continue it.
pub fn handoff_is_fresh(base: &Path) -> Result<bool> {
    let handoff = handoff_file(base);
    if !system::exists(&handoff) {
        return Ok(false);
    }
    Ok(system::age_seconds(&handoff)? < FRESH_HANDOFF_SECONDS)
}

pub fn handoff_notice(base: &Path, source: &str) -> Result<Option<String>> {
    let handoff = handoff_file(base);
    if !system::exists(&handoff) {
        return Ok(None);
    }
    if source == "resume" || source == "fork" {
        return Ok(None);
    }
    let age = human_age(system::age_seconds(&handoff)?);
    let continues_after_clear = source == "clear" && handoff_is_fresh(base)?;
    if continues_after_clear {
        return Ok(Some(format!(
            "Handoff: .claude-shield/HANDOFF.md was written {age} ago, just before this /clear. \
             Read it first and go on from its exact next step. Delete it once that work is finished."
        )));
    }
    Ok(Some(format!(
        "Handoff: .claude-shield/HANDOFF.md exists (written {age} ago). \
         If the user's request continues that work, read it first and go on from its next step."
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;
    use std::os::unix::fs::PermissionsExt;

    fn table() -> Value {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/project.json");
        let text = fs::read_to_string(path).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    fn materialize(root: &Path, files: &Map<String, Value>) {
        for (relative, content) in files {
            let target = root.join(relative);
            let Some(text) = content.as_str() else {
                fs::create_dir_all(&target).unwrap();
                continue;
            };
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(&target, text).unwrap();
        }
    }

    #[test]
    fn detected_stacks_match_the_fixtures() {
        let table = table();
        for case in table["detect_stacks"].as_array().unwrap() {
            let dir = TempDir::new();
            materialize(dir.path(), case["files"].as_object().unwrap());
            let stacks = detect_stacks(dir.path()).unwrap();
            let values: Vec<Value> = stacks.iter().map(Stack::to_value).collect();
            assert_eq!(Value::from(values), case["stacks"], "{}", case["files"]);
        }
    }

    #[test]
    fn a_number_as_the_test_script_is_an_error() {
        let dir = TempDir::new();
        fs::write(dir.path().join("package.json"), r#"{"scripts": {"test": 5}}"#).unwrap();
        assert!(detect_stacks(dir.path()).is_err());
    }

    #[test]
    fn workspace_scan_stops_at_the_repo_cap_breadth_first() {
        let dir = TempDir::new();
        for index in 0..25 {
            fs::create_dir_all(dir.path().join(format!("repo{index:02}/.git"))).unwrap();
        }
        fs::create_dir_all(dir.path().join("a/b/.git")).unwrap();
        let repos = workspace_repos(dir.path()).unwrap();
        assert_eq!(repos.len(), WORKSPACE_REPO_LIMIT);
        assert_eq!(repos[0], dir.path().join("repo00"));
        assert_eq!(repos[19], dir.path().join("repo19"));
    }

    #[test]
    fn workspace_repos_sort_by_path_components() {
        let dir = TempDir::new();
        fs::create_dir_all(dir.path().join("a-b/.git")).unwrap();
        fs::create_dir_all(dir.path().join("a/b/.git")).unwrap();
        let repos = workspace_repos(dir.path()).unwrap();
        assert_eq!(repos, [dir.path().join("a/b"), dir.path().join("a-b")]);
    }

    #[test]
    fn a_repo_is_never_a_workspace_and_inner_repos_are_not_searched() {
        let dir = TempDir::new();
        fs::create_dir_all(dir.path().join("outer/.git")).unwrap();
        fs::create_dir_all(dir.path().join("outer/inner/.git")).unwrap();
        assert!(workspace_repos(&dir.path().join("outer")).unwrap().is_empty());
        assert_eq!(workspace_repos(dir.path()).unwrap(), [dir.path().join("outer")]);
    }

    #[test]
    fn git_exclude_is_added_once_after_a_missing_newline() {
        let dir = TempDir::new();
        fs::create_dir_all(dir.path().join(".git/info")).unwrap();
        fs::write(dir.path().join(".git/info/exclude"), "# local\r\nold").unwrap();
        assert!(add_git_exclude(dir.path(), "graphify-out/").unwrap());
        assert!(!add_git_exclude(dir.path(), "graphify-out/").unwrap());
        let text = fs::read_to_string(dir.path().join(".git/info/exclude")).unwrap();
        assert_eq!(text, "# local\r\nold\ngraphify-out/\n");
    }

    fn git_stdout(repo: &Path, args: &[&str]) -> String {
        let output = Command::new("git").arg("-C").arg(repo).args(args).output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "git {args:?} failed: {stderr}");
        String::from_utf8(output.stdout).unwrap()
    }

    #[test]
    fn a_linked_worktree_ignores_the_graph_folder() {
        let dir = TempDir::new();
        let main = dir.path().join("main");
        fs::create_dir_all(&main).unwrap();
        git_stdout(&main, &["init", "-q"]);
        git_stdout(&main, &["config", "user.email", "test@example.com"]);
        git_stdout(&main, &["config", "user.name", "Test"]);
        git_stdout(&main, &["config", "commit.gpgsign", "false"]);
        git_stdout(&main, &["config", "core.hooksPath", "/dev/null"]);
        git_stdout(&main, &["commit", "-q", "--allow-empty", "-m", "init"]);
        let worktree = dir.path().join("w");
        let worktree_text = worktree.to_str().unwrap();
        git_stdout(&main, &["worktree", "add", "-q", "-b", "w", worktree_text]);
        fs::create_dir_all(worktree.join("graphify-out")).unwrap();
        fs::write(worktree.join("graphify-out/graph.json"), "{}").unwrap();
        assert!(add_git_exclude(&worktree, "graphify-out/").unwrap());
        let status = git_stdout(&worktree, &["status", "--porcelain"]);
        assert!(!status.contains("graphify-out"), "{status}");
    }

    fn write_files(root: &Path, files: &[(&str, &str)]) {
        for (relative, text) in files {
            let target = root.join(relative);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(target, text).unwrap();
        }
    }

    fn make_git_dirs<S: AsRef<str>>(root: &Path, names: &[S]) {
        for name in names {
            fs::create_dir_all(root.join(name.as_ref()).join(".git")).unwrap();
        }
    }

    fn repo_names(count: usize) -> Vec<String> {
        (0..count).map(|index| format!("r{index:02}")).collect()
    }

    fn only_stack(root: &Path) -> Stack {
        let mut stacks = detect_stacks(root).unwrap();
        assert!(!stacks.is_empty(), "no stack found in {}", root.display());
        stacks.remove(0)
    }

    #[test]
    fn node_with_pnpm_typescript_and_scripts() {
        let dir = TempDir::new();
        let root = dir.path().join("web");
        let scripts = r#"{"scripts": {"test": "vitest", "build": "next build", "lint": "eslint ."}}"#;
        let files = [("package.json", scripts), ("pnpm-lock.yaml", ""), ("tsconfig.json", "{}"), ("next.config.js", "")];
        write_files(&root, &files);
        let stacks = detect_stacks(&root).unwrap();
        assert_eq!(stacks.len(), 1);
        let stack = &stacks[0];
        assert_eq!(stack.name, "TypeScript (pnpm, Next.js)");
        assert_eq!(stack.test.as_deref(), Some("pnpm -s test 2>&1 | tail -n 40"));
        assert_eq!(stack.build.as_deref(), Some("pnpm -s build 2>&1 | tail -n 40"));
        assert_eq!(stack.lint.as_deref(), Some("pnpm -s lint 2>&1 | tail -n 40"));
    }

    #[test]
    fn the_npm_placeholder_test_is_not_a_test() {
        let dir = TempDir::new();
        let root = dir.path().join("lib");
        let placeholder = r#"{"scripts": {"test": "echo \"Error: no test specified\" && exit 1"}}"#;
        write_files(&root, &[("package.json", placeholder)]);
        assert_eq!(only_stack(&root).test, None);
    }

    #[test]
    fn python_with_uv_and_ruff() {
        let dir = TempDir::new();
        let root = dir.path().join("api");
        write_files(&root, &[("pyproject.toml", "[tool.ruff]\n"), ("uv.lock", "")]);
        let stack = only_stack(&root);
        assert_eq!(stack.name, "Python");
        assert_eq!(stack.test.as_deref(), Some("uv run pytest -q --tb=short 2>&1 | tail -n 40"));
        assert_eq!(stack.lint.as_deref(), Some("uv run ruff check -q ."));
    }

    #[test]
    fn monorepo_children_and_make() {
        let dir = TempDir::new();
        let root = dir.path().join("mono");
        let frontend = r#"{"scripts": {"build": "vite build"}}"#;
        let files = [
            ("backend/go.mod", "module x\n"),
            ("frontend/package.json", frontend),
            ("node_modules/pkg/package.json", "{}"),
            ("Makefile", "test:\n\techo ok\n"),
        ];
        write_files(&root, &files);
        let names: Vec<String> = detect_stacks(&root).unwrap().into_iter().map(|stack| stack.name).collect();
        assert_eq!(names, ["backend/: Go", "frontend/: JavaScript (npm)", "Make"]);
    }

    #[test]
    fn rust_dotnet_and_flutter() {
        let dir = TempDir::new();
        let rust = dir.path().join("rs");
        write_files(&rust, &[("Cargo.toml", "")]);
        assert_eq!(only_stack(&rust).test.as_deref(), Some("cargo test -q 2>&1 | tail -n 40"));
        let dotnet = dir.path().join("net");
        write_files(&dotnet, &[("App/App.csproj", "")]);
        assert_eq!(only_stack(&dotnet).name, ".NET");
        let flutter = dir.path().join("app");
        write_files(&flutter, &[("pubspec.yaml", "flutter:\n  sdk: flutter\n")]);
        assert_eq!(only_stack(&flutter).name, "Flutter");
    }

    #[test]
    fn repos_one_then_two_levels_down() {
        let dir = TempDir::new();
        let work = dir.path().join("work");
        let names = ["api", "web", "apps/admin", "api/sub", "node_modules/pkg", ".cache/clone"];
        make_git_dirs(&work, &names);
        write_files(&work, &[("docs/notes.md", "plain folder\n")]);
        let expected = [work.join("api"), work.join("apps").join("admin"), work.join("web")];
        assert_eq!(workspace_repos(&work).unwrap(), expected);
    }

    #[test]
    fn inside_a_repo_or_without_repos_is_not_a_workspace() {
        let dir = TempDir::new();
        let outer = dir.path().join("outer");
        make_git_dirs(&outer, &[""]);
        make_git_dirs(&outer, &["sub/inner"]);
        assert!(workspace_repos(&outer.join("sub")).unwrap().is_empty());
        let work = dir.path().join("work");
        write_files(&work, &[("docs/notes.md", "plain folder\n")]);
        assert!(workspace_repos(&work).unwrap().is_empty());
    }

    #[test]
    fn the_scan_stops_after_200_folders() {
        let dir = TempDir::new();
        let work = dir.path().join("work");
        for index in 0..200 {
            fs::create_dir_all(work.join(format!("p{index:03}"))).unwrap();
        }
        make_git_dirs(&work, &["q"]);
        assert!(workspace_repos(&work).unwrap().is_empty());
    }

    #[test]
    fn at_most_20_repos_are_kept_and_the_context_says_so() {
        let dir = TempDir::new();
        let work = dir.path().join("work");
        let names = repo_names(21);
        make_git_dirs(&work, &names);
        let repos = workspace_repos(&work).unwrap();
        let mut found = Vec::new();
        for repo in &repos {
            let name = repo.file_name().unwrap().to_string_lossy();
            found.push(name.to_string());
        }
        assert_eq!(found, names[..20]);
        let mut entries = Vec::new();
        for path in &found {
            entries.push(RepoEntry { path: path.clone(), stacks: Vec::new() });
        }
        let context = workspace_context_lines(&entries);
        assert!(context.contains("20 or more git repos below this folder"), "{context}");
    }

    #[test]
    fn an_unreadable_folder_is_skipped() {
        // SAFETY: geteuid has no preconditions.
        let is_root = unsafe { libc::geteuid() } == 0;
        if is_root {
            return;
        }
        let dir = TempDir::new();
        let work = dir.path().join("work");
        let locked = work.join("locked");
        fs::create_dir_all(&locked).unwrap();
        make_git_dirs(&work, &["open"]);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let found = workspace_repos(&work);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(found.unwrap(), [work.join("open")]);
    }

    #[test]
    fn the_workspace_profile_is_written_at_the_root_only() {
        let dir = TempDir::new();
        let work = dir.path().join("work");
        make_git_dirs(&work, &["api", "web"]);
        write_files(&work, &[("api/go.mod", "module api\n"), ("docs/notes.md", "plain folder\n")]);
        let repos = workspace_repos(&work).unwrap();
        let entries = ensure_workspace(&work, &repos).unwrap();
        let saved = read_json_or(&work.join(".claude-shield").join("project.json"), json!({}));
        let saved_repos = saved["repos"].as_array().unwrap();
        let paths_found: Vec<&str> = saved_repos.iter().map(|entry| entry["path"].as_str().unwrap()).collect();
        assert_eq!(paths_found, ["api", "web"]);
        assert_eq!(saved_repos[0]["stacks"][0]["name"], "Go");
        assert_eq!(saved_repos[1]["stacks"], json!([]));
        for name in ["api", "web"] {
            assert!(!work.join(name).join(".claude-shield").exists(), "{name}");
        }
        let context = workspace_context_lines(&entries);
        assert!(context.contains("2 git repos below this folder"), "{context}");
        assert!(context.contains("- api/: Go: test `go test ./... 2>&1 | tail -n 40`"), "{context}");
        assert!(context.contains("- web/: no known build manifest"), "{context}");
    }

    #[test]
    fn the_workspace_context_shows_12_repos_then_the_rest() {
        let dir = TempDir::new();
        let work = dir.path().join("work");
        make_git_dirs(&work, &repo_names(14));
        let repos = workspace_repos(&work).unwrap();
        let entries = ensure_workspace(&work, &repos).unwrap();
        assert_eq!(entries.len(), 14);
        let context = workspace_context_lines(&entries);
        let lines: Vec<&str> = context.lines().collect();
        let repo_lines = lines.iter().filter(|line| line.starts_with("- r")).count();
        assert_eq!(repo_lines, 12);
        assert_eq!(lines.last(), Some(&"- 2 more in .claude-shield/project.json"));
    }

    #[test]
    fn a_normal_folder_can_be_initialized() {
        let dir = TempDir::new();
        assert!(is_initializable(&dir.path().join("repo")).unwrap());
    }

    #[test]
    fn a_workspace_lock_is_named_after_the_repo_path() {
        let lock = workspace_graph_lock(Path::new("/w/work"), "apps/api");
        assert_eq!(lock, Path::new("/w/work/.claude-shield/locks/apps--api.graphify.lock"));
    }

    #[test]
    fn the_handoff_notice_depends_on_how_the_session_started() {
        let dir = TempDir::new();
        ensure_project_dir(dir.path()).unwrap();
        fs::write(paths::project_dir(dir.path()).join("HANDOFF.md"), "# Handoff\n").unwrap();
        let after_clear = handoff_notice(dir.path(), "clear").unwrap().unwrap();
        assert!(after_clear.contains("just before this /clear"), "{after_clear}");
        let at_startup = handoff_notice(dir.path(), "startup").unwrap().unwrap();
        assert!(at_startup.contains("If the user's request continues that work"), "{at_startup}");
        assert_eq!(handoff_notice(dir.path(), "resume").unwrap(), None);
        assert_eq!(handoff_notice(dir.path(), "fork").unwrap(), None);
    }

    #[test]
    fn no_handoff_no_notice() {
        let dir = TempDir::new();
        assert_eq!(handoff_notice(dir.path(), "clear").unwrap(), None);
    }

    #[test]
    fn a_gitdir_file_points_to_the_real_git_folder() {
        let dir = TempDir::new();
        fs::create_dir_all(dir.path().join("main/.git/worktrees/w")).unwrap();
        fs::create_dir_all(dir.path().join("w")).unwrap();
        fs::write(dir.path().join("w/.git"), "gitdir: ../main/.git/worktrees/w\n").unwrap();
        let found = git_dir(&dir.path().join("w")).unwrap();
        assert_eq!(found, Some(dir.path().join("main/.git/worktrees/w")));
    }

    fn stack_of(value: &Value) -> Stack {
        let text = |key: &str| value[key].as_str().map(str::to_string);
        let name = value["name"].as_str().unwrap().to_string();
        Stack { name, test: text("test"), build: text("build"), lint: text("lint"), cwd: text("cwd") }
    }

    fn stacks_of(value: &Value) -> Vec<Stack> {
        value.as_array().unwrap().iter().map(stack_of).collect()
    }

    #[test]
    fn session_start_texts_match_the_fixtures() {
        let table = table();
        for case in table["context_lines"].as_array().unwrap() {
            let stacks = stacks_of(&case["stacks"]);
            let graph = case["graph"].as_str().unwrap();
            assert_eq!(context_lines(&stacks, graph), case["text"], "{case}");
        }
        for case in table["workspace_context_lines"].as_array().unwrap() {
            let mut entries = Vec::new();
            for repo in case["repos"].as_array().unwrap() {
                let path = repo["path"].as_str().unwrap().to_string();
                entries.push(RepoEntry { path, stacks: stacks_of(&repo["stacks"]) });
            }
            assert_eq!(workspace_context_lines(&entries), case["text"], "{case}");
        }
        for case in table["graph_notice"].as_array().unwrap() {
            let notice = graph_notice(case["repo_path"].as_str().unwrap(), case["status"].as_str().unwrap());
            assert_eq!(json!(notice), case["text"], "{case}");
        }
        for case in table["human_age"].as_array().unwrap() {
            assert_eq!(human_age(case["seconds"].as_f64().unwrap()), case["text"], "{case}");
        }
        for case in table["repo_counts"].as_array().unwrap() {
            let count = case["count"].as_u64().unwrap() as usize;
            assert_eq!(repo_count_text(count), case["text"], "{case}");
            assert_eq!(json!(workspace_cap_note(count)), case["cap_note"], "{case}");
        }
    }
}
