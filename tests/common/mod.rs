//! Shared by the integration tests: a temp HOME, stubs first on PATH and a fake `claude`.
//! Every command starts from an empty environment, so nothing reaches the real home.

#![allow(dead_code)]

pub mod prune;

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

pub const BIN: &str = env!("CARGO_BIN_EXE_claude-shield");

const CLI_TIMEOUT: Duration = Duration::from_secs(120);
const HOOK_TIMEOUT: Duration = Duration::from_secs(60);

static NEXT_SANDBOX: AtomicUsize = AtomicUsize::new(0);

/// Call N plays step N of $FAKE_CLAUDE_DIR/steps; the last step repeats. Each call is recorded
/// under $FAKE_CLAUDE_DIR/calls/N: args (NUL after each), cwd, stdin (first 4000 bytes) and
/// CLAUDE_SHIELD_ORCHESTRATED when set.
const FAKE_CLAUDE: &str = r#"#!/bin/sh
for arg in "$@"; do
  if [ "$arg" = "--version" ]; then
    echo "9.9.9 (Claude Code)"
    exit 0
  fi
done
state="$FAKE_CLAUDE_DIR"
index=0
if [ -f "$state/counter" ]; then
  index=$(cat "$state/counter")
fi
echo $((index + 1)) > "$state/counter"
call="$state/calls/$index"
mkdir -p "$call"
: > "$call/args"
for arg in "$@"; do
  printf '%s\0' "$arg" >> "$call/args"
done
pwd -P > "$call/cwd"
if [ -t 0 ]; then
  : > "$call/stdin"
else
  cat > "$call/stdin.all"
  head -c 4000 "$call/stdin.all" > "$call/stdin"
fi
if [ "${CLAUDE_SHIELD_ORCHESTRATED+set}" = set ]; then
  printf '%s' "$CLAUDE_SHIELD_ORCHESTRATED" > "$call/orchestrated"
fi
last=$(($(cat "$state/steps/count") - 1))
step_index=$index
if [ "$step_index" -gt "$last" ]; then
  step_index=$last
fi
step="$state/steps/$step_index"
if [ -d "$step/write" ]; then
  cp -R "$step/write/." .
fi
if [ -d "$step/append" ]; then
  (cd "$step/append" && find . -type f) | while IFS= read -r file; do
    mkdir -p "$(dirname "$file")"
    cat "$step/append/$file" >> "$file"
  done
fi
if [ -f "$step/delete" ]; then
  while IFS= read -r file; do
    rm -f "$file"
  done < "$step/delete"
fi
if [ -f "$step/count" ]; then
  echo $$ > "$state/pid"
  limit=$(( $(cat "$step/count") * 10 ))
  tick=0
  while [ "$tick" -lt "$limit" ]; do
    tick=$((tick + 1))
    echo "$tick" > "$state/ticks"
    sleep 0.1
  done
fi
if [ -f "$step/sleep" ]; then
  echo $$ > "$state/pid"
  sleep "$(cat "$step/sleep")" < /dev/null > /dev/null 2>&1 &
  child=$!
  echo "$child" > "$state/sleep-pid"
  trap 'kill "$child" 2>/dev/null; exit 143' TERM
  trap 'kill "$child" 2>/dev/null; exit 130' INT
  wait "$child"
fi
if [ -f "$step/read_tty" ]; then
  if read -r answer < /dev/tty; then
    echo answered > "$state/tty"
  else
    echo "no terminal" > "$state/tty"
  fi
fi
sed "s/@CALL@/$index/g" "$step/stdout"
exit "$(cat "$step/exit")"
"#;

pub struct Output {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    pub fn both(&self) -> String {
        format!("{}{}", self.stdout, self.stderr)
    }
}

pub struct FakeCall {
    pub args: Vec<String>,
    pub cwd: String,
    pub stdin: String,
    pub orchestrated: Option<String>,
}

impl FakeCall {
    pub fn arg_after(&self, flag: &str) -> String {
        arg_after(&self.args, flag)
    }

    pub fn prompt(&self) -> String {
        self.arg_after("-p")
    }

    pub fn model(&self) -> String {
        self.arg_after("--model")
    }

    pub fn effort(&self) -> String {
        self.arg_after("--effort")
    }

    pub fn settings(&self) -> Value {
        let text = self.arg_after("--settings");
        serde_json::from_str(&text).unwrap()
    }

    pub fn has(&self, flag: &str) -> bool {
        self.args.iter().any(|arg| arg == flag)
    }
}

pub fn arg_after(args: &[String], flag: &str) -> String {
    let index = args.iter().position(|arg| arg == flag);
    let index = index.unwrap_or_else(|| panic!("{flag} not in {args:?}"));
    args[index + 1].clone()
}

pub struct Sandbox {
    pub tmp: PathBuf,
    pub home: PathBuf,
    pub stubs: PathBuf,
    pub fake_dir: PathBuf,
    pub path_value: String,
}

impl Default for Sandbox {
    fn default() -> Self {
        Self::new()
    }
}

impl Sandbox {
    pub fn new() -> Sandbox {
        let number = NEXT_SANDBOX.fetch_add(1, Ordering::SeqCst);
        let name = format!("shield-test-{}-{number}", std::process::id());
        let created = std::env::temp_dir().join(name);
        fs::create_dir_all(&created).unwrap();
        let tmp = created.canonicalize().unwrap();
        let home = tmp.join("home");
        let stubs = tmp.join("stubs");
        let fake_dir = tmp.join("fake-claude");
        // Only git comes from the machine: a real rtk, graphify or npm stays out of PATH.
        let system_bin = tmp.join("system-bin");
        for folder in [&home, &stubs, &fake_dir, &system_bin] {
            fs::create_dir_all(folder).unwrap();
        }
        symlink(git_program(), system_bin.join("git")).unwrap();
        // Where `cargo install` puts programs for this HOME, for tests of an rtk built by cargo.
        let cargo_bin = home.join(".cargo").join("bin");
        let folders = [stubs.display().to_string(), cargo_bin.display().to_string(), system_bin.display().to_string()];
        let path_value = format!("{}:{}:{}:/usr/bin:/bin", folders[0], folders[1], folders[2]);
        Sandbox {
            tmp,
            home,
            stubs,
            fake_dir,
            path_value,
        }
    }

    pub fn env(&self) -> Vec<(String, String)> {
        vec![
            ("HOME".to_string(), self.home.display().to_string()),
            ("PATH".to_string(), self.path_value.clone()),
            ("TMPDIR".to_string(), self.tmp.display().to_string()),
            ("LANG".to_string(), "en_US.UTF-8".to_string()),
            ("FAKE_CLAUDE_DIR".to_string(), self.fake_dir.display().to_string()),
            ("GIT_CONFIG_NOSYSTEM".to_string(), "1".to_string()),
        ]
    }

    fn command(&self, program: &str, args: &[&str], cwd: &Path, extra_env: &[(&str, &str)]) -> Command {
        let mut command = Command::new(program);
        command.args(args).current_dir(cwd).env_clear();
        command.envs(self.env());
        for (name, value) in extra_env {
            command.env(name, value);
        }
        command
    }


    pub fn cli(&self, args: &[&str]) -> Output {
        self.cli_with(&self.tmp, args, "", &[])
    }

    pub fn cli_in(&self, cwd: &Path, args: &[&str]) -> Output {
        self.cli_with(cwd, args, "", &[])
    }

    pub fn cli_with(&self, cwd: &Path, args: &[&str], input: &str, extra_env: &[(&str, &str)]) -> Output {
        let command = self.command(BIN, args, cwd, extra_env);
        run(command, input, CLI_TIMEOUT)
    }

    /// The binary started in the background, for tests that signal it.
    pub fn start_cli(&self, cwd: &Path, args: &[&str]) -> Child {
        let mut command = self.command(BIN, args, cwd, &[]);
        command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        command.spawn().unwrap()
    }

    /// start_cli with a new pseudo-terminal as its controlling terminal, as when a person runs it
    /// in a terminal window. Keep the returned terminal side open while the binary runs. None when
    /// this machine refuses a pseudo-terminal, as Claude Code's sandbox does.
    pub fn start_cli_on_terminal(&self, cwd: &Path, args: &[&str]) -> Option<(Child, File)> {
        let mut leader = -1;
        let mut follower = -1;
        let null = std::ptr::null_mut();
        // SAFETY: openpty fills in two descriptors; the name, settings and size may be null.
        let opened = unsafe { libc::openpty(&mut leader, &mut follower, null, null.cast(), null.cast()) };
        if opened != 0 {
            let error = io::Error::last_os_error();
            let refused = error.kind() == io::ErrorKind::PermissionDenied;
            assert!(refused, "openpty: {error}");
            return None;
        }
        for descriptor in [leader, follower] {
            // SAFETY: the descriptor was just opened; close-on-exec keeps it out of other tests.
            unsafe {
                libc::fcntl(descriptor, libc::F_SETFD, libc::FD_CLOEXEC);
            }
        }
        // SAFETY: follower is open; the File owns it from here and closes it after the spawn.
        let keyboard = unsafe { File::from_raw_fd(follower) };
        let mut command = self.command(BIN, args, cwd, &[]);
        // The terminal is its stdin, as in a terminal window: macOS drops a controlling terminal
        // once the session holds no descriptor on it.
        command.stdin(keyboard).stdout(Stdio::piped()).stderr(Stdio::piped());
        // SAFETY: setsid and ioctl are async-signal-safe, so they may run between fork and exec.
        unsafe {
            command.pre_exec(move || take_terminal(follower));
        }
        let child = command.spawn().unwrap();
        // SAFETY: the leader descriptor is open and owned by nothing else.
        let terminal = unsafe { File::from_raw_fd(leader) };
        Some((child, terminal))
    }

    /// start_cli through `sh -c '<setup>; exec ...'`, so the binary inherits what `setup` sets,
    /// such as `trap '' HUP` (what nohup does). The child's pid is the binary's.
    pub fn start_cli_after(&self, cwd: &Path, setup: &str, args: &[&str]) -> Child {
        let script = format!("{setup}; exec \"$0\" \"$@\"");
        let mut all_args = vec!["-c", script.as_str(), BIN];
        all_args.extend_from_slice(args);
        let mut command = self.command("/bin/sh", &all_args, cwd, &[]);
        command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        command.spawn().unwrap()
    }

    pub fn hook(&self, payload: &Value, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let raw = payload.to_string();
        self.hook_raw(&raw, args, extra_env)
    }

    pub fn hook_raw(&self, raw: &str, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let mut all_args = vec!["hook"];
        all_args.extend_from_slice(args);
        let command = self.command(BIN, &all_args, &self.tmp, extra_env);
        run(command, raw, HOOK_TIMEOUT)
    }

    /// `/bin/sh -c script` in the scratch folder, the way Claude Code runs a hook command.
    pub fn shell(&self, script: &str, input: &str) -> Output {
        let command = self.command("/bin/sh", &["-c", script], &self.tmp, &[]);
        run(command, input, CLI_TIMEOUT)
    }


    pub fn git(&self, repo: &Path, args: &[&str]) -> String {
        let mut all_args = vec!["-C", repo.to_str().unwrap()];
        all_args.extend_from_slice(args);
        let command = self.command("git", &all_args, &self.tmp, &[]);
        let output = run(command, "", CLI_TIMEOUT);
        assert_eq!(output.code, 0, "git {args:?} failed: {}", output.stderr);
        output.stdout
    }

    /// A committed repository under the scratch folder; README.md alone when `files` is empty.
    pub fn make_repo(&self, name: &str, files: &[(&str, &str)]) -> PathBuf {
        let repo = self.tmp.join(name);
        fs::create_dir_all(&repo).unwrap();
        self.git(&repo, &["init", "-q"]);
        self.git(&repo, &["config", "user.email", "test@example.com"]);
        self.git(&repo, &["config", "user.name", "Test"]);
        let default_files = [("README.md", "demo\n")];
        let mut content = files;
        if files.is_empty() {
            content = &default_files[..];
        }
        for (relative, text) in content {
            write(&repo.join(relative), text);
        }
        self.git(&repo, &["add", "-A"]);
        self.git(&repo, &["commit", "-q", "-m", "init"]);
        repo
    }


    /// A sh script named `name` in the stubs folder, first on PATH.
    pub fn stub(&self, name: &str, body: &str) -> PathBuf {
        self.stub_in(&self.stubs, name, body)
    }

    pub fn stub_in(&self, folder: &Path, name: &str, body: &str) -> PathBuf {
        let target = folder.join(name);
        write(&target, &format!("#!/bin/sh\n{body}"));
        make_executable(&target);
        target
    }

    /// A stub that records each call's arguments under <tmp>/<name>.calls and exits 0.
    pub fn recording_stub(&self, name: &str) -> PathBuf {
        self.recording_stub_in(&self.stubs, name)
    }

    pub fn recording_stub_in(&self, folder: &Path, name: &str) -> PathBuf {
        let body = self.recording_lines(name);
        self.stub_in(folder, name, &body)
    }

    /// The sh lines that record a call's arguments for `stub_calls(name)`, to start a stub body.
    pub fn recording_lines(&self, name: &str) -> String {
        let log = self.tmp.join(format!("{name}.calls"));
        format!(
            "log=\"{}\"\nmkdir -p \"$log\"\nn=$(ls \"$log\" | wc -l | tr -d ' ')\n: > \"$log/$n\"\n\
             for arg in \"$@\"; do\n  printf '%s\\0' \"$arg\" >> \"$log/$n\"\ndone\n",
            log.display()
        )
    }

    pub fn stub_calls(&self, name: &str) -> Vec<Vec<String>> {
        let log = self.tmp.join(format!("{name}.calls"));
        let mut calls = Vec::new();
        for index in numbered_entries(&log) {
            let args = fs::read(log.join(index.to_string())).unwrap();
            calls.push(split_nul(&args));
        }
        calls
    }

    /// A fresh fake `claude` playing `script`; the call counter and the call log start at zero.
    /// Step keys: write, append (path to text), delete (paths), result, is_error, exit, sleep,
    /// count (seconds of counting ten times a second), read_tty (read a line from the terminal,
    /// then write what happened to fake_tty), usage, model_usage, cost.
    pub fn install_fake_claude(&self, script: &[Value]) {
        assert!(!script.is_empty(), "a fake claude needs at least one step");
        self.stub("claude", FAKE_CLAUDE.trim_start_matches("#!/bin/sh\n"));
        for leftover in ["counter", "calls", "steps", "pid", "sleep-pid", "ticks", "tty"] {
            remove(&self.fake_dir.join(leftover));
        }
        let steps = self.fake_dir.join("steps");
        for (index, step) in script.iter().enumerate() {
            write_step(&steps.join(index.to_string()), step);
        }
        write(&steps.join("count"), &script.len().to_string());
    }

    pub fn fake_calls(&self) -> Vec<FakeCall> {
        let calls_dir = self.fake_dir.join("calls");
        let mut calls = Vec::new();
        for index in numbered_entries(&calls_dir) {
            let folder = calls_dir.join(index.to_string());
            let args = split_nul(&fs::read(folder.join("args")).unwrap());
            let cwd = read(&folder.join("cwd")).trim_end().to_string();
            let stdin_bytes = fs::read(folder.join("stdin")).unwrap_or_default();
            let stdin = String::from_utf8_lossy(&stdin_bytes).to_string();
            let orchestrated = fs::read_to_string(folder.join("orchestrated")).ok();
            calls.push(FakeCall {
                args,
                cwd,
                stdin,
                orchestrated,
            });
        }
        calls
    }

    /// The process id a sleeping fake `claude` step wrote, once it is there.
    pub fn fake_pid(&self, timeout: Duration) -> Option<i32> {
        self.pid_in("pid", timeout)
    }

    /// The process id of the `sleep` a sleeping fake `claude` step started: what a claude session
    /// starts itself (a shell, a test run) and must not outlive it.
    pub fn fake_sleep_pid(&self, timeout: Duration) -> Option<i32> {
        self.pid_in("sleep-pid", timeout)
    }

    /// What a read_tty fake `claude` step got: "answered", "no terminal", or "" before it ends.
    pub fn fake_tty(&self) -> String {
        let text = fs::read_to_string(self.fake_dir.join("tty")).unwrap_or_default();
        text.trim().to_string()
    }

    /// How far a counting fake `claude` step got: 0 before it starts.
    pub fn fake_ticks(&self) -> u64 {
        let text = fs::read_to_string(self.fake_dir.join("ticks")).unwrap_or_default();
        text.trim().parse::<u64>().unwrap_or(0)
    }

    fn pid_in(&self, name: &str, timeout: Duration) -> Option<i32> {
        let pid_file = self.fake_dir.join(name);
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let text = fs::read_to_string(&pid_file).unwrap_or_default();
            if let Ok(pid) = text.trim().parse::<i32>() {
                return Some(pid);
            }
            thread::sleep(Duration::from_millis(20));
        }
        None
    }

    pub fn write_config(&self, overrides: &Value) {
        let target = self.home.join(".claude-shield").join("config.json");
        write(&target, &overrides.to_string());
    }

    pub fn settings_path(&self) -> PathBuf {
        self.home.join(".claude").join("settings.json")
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.tmp);
    }
}


pub fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

pub fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

pub fn read_json(path: &Path) -> Value {
    let text = read(path);
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

pub fn write_json(path: &Path, value: &Value) {
    write(path, &value.to_string());
}

pub fn make_executable(path: &Path) {
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).unwrap();
}

fn remove(path: &Path) {
    if path.is_dir() {
        fs::remove_dir_all(path).unwrap();
        return;
    }
    if path.exists() {
        fs::remove_file(path).unwrap();
    }
}

/// The entries named 0, 1, 2... of a folder, in number order.
fn numbered_entries(folder: &Path) -> Vec<usize> {
    let Ok(entries) = fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut numbers = Vec::new();
    for entry in entries {
        let name = entry.unwrap().file_name();
        if let Ok(number) = name.to_string_lossy().parse::<usize>() {
            numbers.push(number);
        }
    }
    numbers.sort();
    numbers
}

/// Arguments written as `printf '%s\0'`: each one ends with a NUL.
fn split_nul(bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes);
    let mut args: Vec<String> = text.split('\0').map(str::to_string).collect();
    args.pop();
    args
}

/// In a new child: a new session whose controlling terminal is `follower`, with the background
/// terminal signals at their default whatever the test runner set, as a terminal's shell starts a
/// program: an ignored SIGTTIN would turn the background read into an error instead of a stop.
fn take_terminal(follower: i32) -> io::Result<()> {
    for signal in [libc::SIGTTIN, libc::SIGTTOU] {
        // SAFETY: signal is async-signal-safe; the default action is what a terminal gives.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
        }
    }
    // SAFETY: setsid only changes the calling process.
    let session = unsafe { libc::setsid() };
    if session == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: follower is an open terminal descriptor, and the caller now leads a session.
    let taken = unsafe { libc::ioctl(follower, libc::TIOCSCTTY as _, 0) };
    if taken == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn write_step(folder: &Path, step: &Value) {
    fs::create_dir_all(folder).unwrap();
    for key in ["write", "append"] {
        let Some(files) = step.get(key).and_then(Value::as_object) else {
            continue;
        };
        for (relative, text) in files {
            write(&folder.join(key).join(relative), text.as_str().unwrap());
        }
    }
    if let Some(paths) = step.get("delete").and_then(Value::as_array) {
        let lines: Vec<&str> = paths.iter().map(|path| path.as_str().unwrap()).collect();
        write(&folder.join("delete"), &format!("{}\n", lines.join("\n")));
    }
    if let Some(seconds) = step.get("sleep") {
        write(&folder.join("sleep"), &seconds.to_string());
    }
    if let Some(seconds) = step.get("count") {
        write(&folder.join("count"), &seconds.to_string());
    }
    if step.get("read_tty").is_some() {
        write(&folder.join("read_tty"), "");
    }
    let exit = step.get("exit").and_then(Value::as_i64).unwrap_or(0);
    write(&folder.join("exit"), &exit.to_string());
    let result = fake_result(step);
    write(&folder.join("stdout"), &format!("{result}\n"));
}

/// The result event that ends a step's stream-json output; @CALL@ becomes the call number.
fn fake_result(step: &Value) -> Value {
    let default_usage = json!({"input_tokens": 10, "cache_read_input_tokens": 1000, "output_tokens": 50});
    let mut result = json!({
        "type": "result",
        "subtype": "success",
        "is_error": step.get("is_error").cloned().unwrap_or(json!(false)),
        "result": step.get("result").cloned().unwrap_or(json!("ok")),
        "session_id": "sess-@CALL@",
        "usage": step.get("usage").cloned().unwrap_or(default_usage),
        "total_cost_usd": step.get("cost").cloned().unwrap_or(json!(0.01)),
    });
    if let Some(model_usage) = step.get("model_usage") {
        result["modelUsage"] = model_usage.clone();
    }
    if let Some(model_usage) = step.get("modelUsage") {
        result["modelUsage"] = model_usage.clone();
    }
    if let Some(turns) = step.get("num_turns") {
        result["num_turns"] = turns.clone();
    }
    result
}

fn git_program() -> PathBuf {
    for folder in ["/usr/bin", "/opt/homebrew/bin", "/usr/local/bin"] {
        let candidate = Path::new(folder).join("git");
        if candidate.exists() {
            return candidate;
        }
    }
    panic!("git not found");
}


fn run(mut command: Command, input: &str, timeout: Duration) -> Output {
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = command.spawn().unwrap_or_else(|error| panic!("{command:?}: {error}"));
    finish(child, input, timeout)
}

/// Waits for the child, feeding `input` and reading both outputs; kills it after `timeout`.
pub fn finish(mut child: Child, input: &str, timeout: Duration) -> Output {
    if let Some(mut stdin) = child.stdin.take() {
        let data = input.as_bytes().to_vec();
        thread::spawn(move || {
            let _ = stdin.write_all(&data);
        });
    }
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdout_reader = thread::spawn(move || read_all(stdout));
    let stderr_reader = thread::spawn(move || read_all(stderr));
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("timed out after {timeout:?}");
        }
        thread::sleep(Duration::from_millis(10));
    };
    let code = match status.code() {
        Some(code) => code,
        None => -status.signal().unwrap_or(0),
    };
    Output {
        code,
        stdout: stdout_reader.join().unwrap(),
        stderr: stderr_reader.join().unwrap(),
    }
}

fn read_all<R: Read>(stream: Option<R>) -> String {
    let Some(mut stream) = stream else {
        return String::new();
    };
    let mut bytes = Vec::new();
    let _ = stream.read_to_end(&mut bytes);
    String::from_utf8_lossy(&bytes).to_string()
}

pub fn alive(pid: i32) -> bool {
    let status = Command::new("/bin/kill").args(["-0", &pid.to_string()]).stderr(Stdio::null()).status();
    status.map(|status| status.success()).unwrap_or(false)
}


/// A PLAN.md titled `title` with `total` steps, the first `ticked` of them done.
pub fn plan_with(ticked: usize, total: usize, title: &str) -> String {
    let mut lines = vec![format!("# {title}"), String::new(), "## Steps".to_string()];
    for number in 1..=total {
        let mut mark = " ";
        if number <= ticked {
            mark = "x";
        }
        lines.push(format!("- [{mark}] {number}. step {number}"));
    }
    format!("{}\n", lines.join("\n"))
}

pub fn plan(ticked: usize) -> String {
    plan_with(ticked, 3, "Add login")
}

/// A Makefile whose `make -s test` records each run's CI value and stdin state in `marker`,
/// prints `lines` lines, then exits with `exit_code`.
pub fn makefile(marker: &Path, exit_code: i32, lines: usize) -> String {
    let marker = marker.display();
    let recipe = [
        format!("@echo \"CI=$$CI\" >> {marker}"),
        format!("@if read line; then echo \"stdin open\" >> {marker}; else echo \"stdin closed\" >> {marker}; fi"),
        format!("@i=1; while [ $$i -le {lines} ]; do echo \"line $$i\"; i=$$((i+1)); done"),
        format!("@exit {exit_code}"),
    ];
    let mut text = "test:\n".to_string();
    for line in recipe {
        text.push_str(&format!("\t{line}\n"));
    }
    text
}

pub fn runs_of(marker: &Path) -> usize {
    let text = fs::read_to_string(marker).unwrap_or_default();
    text.matches("CI=").count()
}

pub fn count_entries(folder: &Path) -> usize {
    fs::read_dir(folder).map(|entries| entries.count()).unwrap_or(0)
}
