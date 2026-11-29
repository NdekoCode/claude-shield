use std::collections::HashMap;
use std::io::{self, BufRead, IsTerminal, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};

use crate::cli_help;
use crate::error::Result;
use crate::orchestrator::{run_epic, Orchestrator, EXIT_ERROR};
use crate::{config, cowork, doctor, facts_command, install, paths, progress, project, prune_command, savings, tasks};

pub const COMMANDS: [&str; 18] = [
    "install", "uninstall", "update", "init", "run", "quick", "go", "resume", "ship", "done", "epic", "profile", "doctor",
    "prune", "facts", "savings", "shell-init", "cowork-plugin",
];

/// Minus the process group of the running child (the claude session or a test command), so Ctrl-C
/// can stop it and everything it started. 0 when no child runs.
pub static CHILD_PID: AtomicI32 = AtomicI32::new(0);

/// Set while spawn_tracked starts a child and CHILD_PID is not set yet.
static SPAWNING: AtomicBool = AtomicBool::new(false);
/// One bit per stop signal that arrived while SPAWNING was set, for spawn_tracked to replay.
static PENDING: AtomicU64 = AtomicU64::new(0);
/// The deferred signals in replay order: the ones that stop the run before Ctrl-Z.
const REPLAYED: [libc::c_int; 5] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT, libc::SIGTSTP];

const INTERRUPTED: &str = "\nStopped by you. Nothing was deleted: the task memory stays in .claude-shield/.\nNext: continue with `claude-shield resume`.\n";
const SIGNALLED: &str = "\nStopped by a signal. Nothing was deleted: the task memory stays in .claude-shield/.\nNext: continue with `claude-shield resume`.\n";

#[derive(Debug, Default)]
pub struct Parsed {
    pub command: String,
    pub flags: Vec<String>,
    pub values: HashMap<String, String>,
    pub positionals: Vec<String>,
}

impl Parsed {
    fn flag(&self, name: &str) -> bool {
        self.flags.iter().any(|flag| flag == name)
    }

    fn value(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }
}

#[derive(Debug)]
pub enum Outcome {
    Run(Parsed),
    Exit { stdout: String, stderr: String, code: i32 },
}

/// (flags, options taking a value) of a command, without --help.
fn command_options(command: &str) -> (&'static [&'static str], &'static [&'static str]) {
    match command {
        "install" => (&["--no-tools", "--with-tools"], &["--profile", "--source"]),
        "uninstall" => (&["--purge"], &[]),
        "update" => (&["--tools"], &[]),
        "run" => (&["--yes", "--plan"], &[]),
        "done" => (&["--force"], &[]),
        "epic" => (&["--close", "--run", "--yes"], &[]),
        "prune" => (&["--all"], &[]),
        "savings" => (&["--explain"], &["--days"]),
        "cowork-plugin" => (&[], &["--out"]),
        _ => (&[], &[]),
    }
}

fn usage_error(usage: &str, prog: &str, message: &str) -> Outcome {
    let stderr = format!("{usage}{prog}: error: {message}\n");
    Outcome::Exit { stdout: String::new(), stderr, code: 2 }
}

fn top_error(message: &str) -> Outcome {
    usage_error(cli_help::TOP_USAGE, "claude-shield", message)
}

fn printed(stdout: String) -> Outcome {
    Outcome::Exit { stdout, stderr: String::new(), code: 0 }
}

/// argparse's long-option lookup: an exact name, else the only option that starts with it.
fn resolve_long(name: &str, known: &[&str]) -> std::result::Result<Option<String>, String> {
    if known.contains(&name) {
        return Ok(Some(name.to_string()));
    }
    let matches: Vec<&str> = known.iter().copied().filter(|option| option.starts_with(name)).collect();
    if matches.len() > 1 {
        let joined = matches.join(", ");
        return Err(format!("ambiguous option: {name} could match {joined}"));
    }
    let found = matches.first().map(|option| option.to_string());
    Ok(found)
}

/// A top-level option before the command: -h, --help, --version or their prefixes.
fn top_option(token: &str) -> Option<Outcome> {
    if token == "-h" {
        return Some(printed(cli_help::TOP_HELP.to_string()));
    }
    let is_long = token.starts_with("--") && token != "--";
    if !is_long {
        return None;
    }
    let outcome = match resolve_long(token, &["--help", "--version"]) {
        Ok(Some(option)) if option == "--help" => printed(cli_help::TOP_HELP.to_string()),
        Ok(Some(_)) => printed(format!("claude-shield {}\n", paths::version())),
        Ok(None) => top_error(&format!("unrecognized arguments: {token}")),
        Err(message) => top_error(&message),
    };
    Some(outcome)
}

pub fn parse(argv: &[String]) -> Outcome {
    let mut index = 0;
    if let Some(token) = argv.first() {
        if let Some(outcome) = top_option(token) {
            return outcome;
        }
        if token == "--" {
            index = 1;
        }
    }
    let Some(command) = argv.get(index) else {
        return printed(cli_help::TOP_HELP.to_string());
    };
    let Some((help, usage)) = cli_help::command_texts(command) else {
        let choices: Vec<String> = COMMANDS.iter().map(|name| format!("'{name}'")).collect();
        let joined = choices.join(", ");
        let message = format!("argument <command>: invalid choice: '{command}' (choose from {joined})");
        return top_error(&message);
    };
    parse_command(command, &argv[index + 1..], help, usage)
}

fn parse_command(command: &str, rest: &[String], help: &str, usage: &str) -> Outcome {
    let prog = format!("claude-shield {command}");
    let (flags, valued) = command_options(command);
    let mut known: Vec<&str> = vec!["--help"];
    known.extend_from_slice(flags);
    known.extend_from_slice(valued);
    let mut parsed = Parsed { command: command.to_string(), ..Parsed::default() };
    let mut unrecognized: Vec<String> = Vec::new();
    let mut index = 0;
    let mut options_ended = false;
    while index < rest.len() {
        let token = rest[index].clone();
        index += 1;
        if options_ended {
            parsed.positionals.push(token);
            continue;
        }
        if token == "--" {
            options_ended = true;
            continue;
        }
        if token == "-h" {
            return printed(help.to_string());
        }
        let is_long = token.starts_with("--");
        let is_short = token.starts_with('-') && token.len() > 1 && !is_long;
        if is_short {
            unrecognized.push(token);
            continue;
        }
        if !is_long {
            parsed.positionals.push(token);
            continue;
        }
        let (name, inline) = match token.split_once('=') {
            Some((name, value)) => (name.to_string(), Some(value.to_string())),
            None => (token.clone(), None),
        };
        let option = match resolve_long(&name, &known) {
            Ok(Some(option)) => option,
            Ok(None) => {
                unrecognized.push(token);
                continue;
            }
            Err(message) => return usage_error(usage, &prog, &message),
        };
        if option == "--help" {
            return printed(help.to_string());
        }
        let takes_value = valued.contains(&option.as_str());
        if !takes_value {
            if let Some(value) = inline {
                let message = format!("argument {option}: ignored explicit argument '{value}'");
                return usage_error(usage, &prog, &message);
            }
            parsed.flags.push(option);
            continue;
        }
        let value = match inline {
            Some(value) => value,
            None => {
                let next = rest.get(index);
                let missing = next.is_none_or(|next| next.starts_with('-') && next.len() > 1);
                if missing {
                    let message = format!("argument {option}: expected one argument");
                    return usage_error(usage, &prog, &message);
                }
                index += 1;
                next.cloned().unwrap_or_default()
            }
        };
        parsed.values.insert(option, value);
    }
    place_positionals(parsed, unrecognized, usage, &prog)
}

/// How many positionals a command takes: (required, at most), None for no limit.
fn positional_counts(command: &str) -> (usize, Option<usize>) {
    match command {
        "run" | "quick" => (1, None),
        "epic" | "prune" | "facts" => (0, None),
        "init" | "profile" => (0, Some(1)),
        _ => (0, Some(0)),
    }
}

fn place_positionals(parsed: Parsed, mut unrecognized: Vec<String>, usage: &str, prog: &str) -> Outcome {
    let (required, at_most) = positional_counts(&parsed.command);
    let mut parsed = parsed;
    if let Some(limit) = at_most {
        if parsed.positionals.len() > limit {
            let extra = parsed.positionals.split_off(limit);
            unrecognized.splice(0..0, extra);
        }
    }
    if parsed.positionals.len() < required {
        return usage_error(usage, prog, "the following arguments are required: task");
    }
    if !unrecognized.is_empty() {
        let joined = unrecognized.join(" ");
        return top_error(&format!("unrecognized arguments: {joined}"));
    }
    Outcome::Run(parsed)
}

fn epic_refusal(parsed: &Parsed) -> Option<&'static str> {
    let runs = parsed.flag("--run");
    let has_words = !parsed.positionals.is_empty();
    let closes = parsed.flag("--close");
    let yes = parsed.flag("--yes");
    let run_with_words = runs && has_words;
    if run_with_words {
        return Some("Result: `--run` takes no key or title.");
    }
    let run_with_close = runs && closes;
    if run_with_close {
        return Some("Result: `--run` and `--close` do not go together.");
    }
    let yes_alone = yes && !runs;
    if yes_alone {
        return Some("Result: `--yes` only goes with `--run`.");
    }
    None
}

/// None at the end of the input.
pub fn ask(question: &str) -> Option<String> {
    let prompt = progress::question(question);
    answer(&prompt)
}

/// One of the run's questions, with its title on the rail. None at the end of the input.
pub fn ask_run(question: &progress::RunQuestion) -> Option<String> {
    let prompt = progress::run_question(question);
    answer(&prompt)
}

/// Prints the prompt as it is and reads one line, with the typing line set aside. None at the
/// end of the input.
pub fn answer(prompt: &str) -> Option<String> {
    let _keys = crate::typing::paused();
    print!("{prompt}");
    let _ = io::stdout().flush();
    let mut line = String::new();
    let read = io::stdin().lock().read_line(&mut line);
    match read {
        Ok(0) | Err(_) => None,
        Ok(_) => {
            let trimmed = line.strip_suffix('\n').unwrap_or(&line);
            let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);
            Some(trimmed.to_string())
        }
    }
}

fn work_root(cwd: &std::path::Path) -> Result<Option<PathBuf>> {
    if let Some(root) = project::find_git_root(cwd)? {
        return Ok(Some(root));
    }
    let repos = project::workspace_repos(cwd)?;
    if repos.is_empty() {
        return Ok(None);
    }
    Ok(Some(cwd.to_path_buf()))
}

pub fn project_root() -> Result<PathBuf> {
    let cwd = std::env::current_dir()?;
    let root = project::find_git_root(&cwd)?;
    Ok(root.unwrap_or(cwd))
}

fn joined_task(parsed: &Parsed) -> String {
    parsed.positionals.join(" ")
}

fn tool_choice(no_tools: bool, with_tools: bool) -> install::ToolChoice {
    if no_tools {
        return install::ToolChoice::Skip;
    }
    if with_tools {
        return install::ToolChoice::All;
    }
    let terminal = io::stdin().is_terminal();
    if terminal {
        return install::ToolChoice::Ask;
    }
    install::ToolChoice::NoTerminal
}

pub fn ask_yes(question: &str) -> bool {
    let answer = ask(question).unwrap_or_default();
    let answer = answer.trim().to_lowercase();
    answer == "y" || answer == "yes"
}

fn cmd_savings(parsed: &Parsed) -> Result<i32> {
    let mut days: i64 = 7;
    if let Some(text) = parsed.value("--days") {
        let parsed_days = text.trim().parse::<i64>().ok();
        let Some(given) = parsed_days.filter(|given| *given > 0) else {
            eprintln!("claude-shield savings: --days takes a whole number of days above 0, not {text:?}.");
            return Ok(2);
        };
        days = given;
    }
    let text = savings::summary(days, parsed.flag("--explain"))?;
    println!("{text}");
    Ok(0)
}

fn dispatch(parsed: &Parsed) -> Result<i32> {
    let result = run_command(parsed);
    // An error closes the rail where it is reported.
    if let Ok(code) = &result {
        progress::outro(*code);
    }
    result
}

/// The commands drawn like the skills CLI's add and init open the rail with its logo, after
/// their own refusals; the others print plain lines.
fn run_command(parsed: &Parsed) -> Result<i32> {
    let command = parsed.command.as_str();
    match command {
        "install" => {
            let given = parsed.value("--source").filter(|source| !source.is_empty());
            let source = given.map(PathBuf::from);
            let no_tools = parsed.flag("--no-tools");
            let with_tools = parsed.flag("--with-tools");
            let both = no_tools && with_tools;
            if both {
                eprintln!("claude-shield install: use --with-tools or --no-tools, not both.");
                return Ok(2);
            }
            let tools = tool_choice(no_tools, with_tools);
            let terminal = io::stdin().is_terminal();
            progress::intro();
            return install::install(source.as_deref(), tools, parsed.value("--profile"), terminal);
        }
        "uninstall" => {
            progress::intro();
            return install::uninstall(parsed.flag("--purge"));
        }
        "update" => {
            progress::intro();
            return install::update(parsed.flag("--tools"));
        }
        "init" => {
            let path = parsed.positionals.first().map(String::as_str).unwrap_or(".");
            return tasks::cmd_init(path);
        }
        "doctor" => {
            let cwd = std::env::current_dir()?;
            let (text, code) = doctor::run(&cwd)?;
            progress::checklist(&text);
            return Ok(code);
        }
        "profile" => {
            let name = parsed.positionals.first().map(String::as_str);
            return tasks::cmd_profile(name);
        }
        "prune" => {
            let cwd = std::env::current_dir()?;
            return prune_command::run(&cwd, &parsed.positionals, parsed.flag("--all"));
        }
        "facts" => {
            let cwd = std::env::current_dir()?;
            return facts_command::run(&cwd, &parsed.positionals);
        }
        "savings" => return cmd_savings(parsed),
        "shell-init" => {
            print!("{}", install::shell_init());
            return Ok(0);
        }
        "cowork-plugin" => {
            let given = parsed.value("--out").filter(|out| !out.is_empty());
            let out = given.map(PathBuf::from);
            return cowork::cmd_cowork_plugin(out.as_deref());
        }
        "done" => return tasks::cmd_done(parsed.flag("--force")),
        "epic" => {
            if let Some(refusal) = epic_refusal(parsed) {
                progress::result(refusal, false);
                return Ok(EXIT_ERROR);
            }
            let runs = parsed.flag("--run");
            if !runs {
                let key = parsed.positionals.first().map(String::as_str);
                let title_words = parsed.positionals.get(1..).unwrap_or_default();
                return tasks::cmd_epic(key, title_words, parsed.flag("--close"));
            }
        }
        _ => {}
    }
    let task_given = !joined_task(parsed).trim().is_empty();
    let needs_task = command == "run" || command == "quick";
    if needs_task && !task_given {
        eprintln!("claude-shield {command}: give the task in words, such as claude-shield {command} \"add a search page\".");
        return Ok(2);
    }
    let cwd = std::env::current_dir()?;
    let Some(root) = work_root(&cwd)? else {
        let shown = crate::system::realpath(&cwd)?;
        println!(
            "Result: stopped. {} is not in a git repository. claude-shield builds and reviews inside one: \
             cd into a repository, or run `git init` first.",
            shown.display()
        );
        return Ok(EXIT_ERROR);
    };
    progress::intro();
    run_in_project(command, parsed, root)
}

/// Every command here may run live sessions, so the typing line holds the keys from here to the
/// end of the run: what the owner types never reaches the shell after it.
fn run_in_project(command: &str, parsed: &Parsed, root: PathBuf) -> Result<i32> {
    let _typing = crate::typing::Typing::start();
    let config = config::load_config()?;
    if project::is_initializable(&root)? {
        project::ensure_project_dir(&root)?;
    }
    if command == "epic" {
        return run_epic(root, config, parsed.flag("--yes"));
    }
    let mut orchestrator = Orchestrator::new(root, config);
    match command {
        "run" => orchestrator.run(&joined_task(parsed), parsed.flag("--yes"), parsed.flag("--plan")),
        "quick" => orchestrator.quick(&joined_task(parsed)),
        "go" => orchestrator.go(),
        "resume" => orchestrator.resume(),
        "ship" => orchestrator.ship(),
        _ => Ok(EXIT_ERROR),
    }
}

/// Ctrl-C. CHILD_PID is minus the child's process group, so kill() stops the whole group. The
/// terminal leaves the raw mode of the typing line first. Only async-signal-safe calls: kill,
/// tcsetattr, write and _exit.
extern "C" fn on_interrupt(signal: libc::c_int) {
    let child = CHILD_PID.load(Ordering::SeqCst);
    if deferred(signal, child) {
        return;
    }
    if child != 0 {
        // SAFETY: kill and write are async-signal-safe; the pid or group is ours.
        unsafe {
            libc::kill(child, libc::SIGKILL);
        }
    }
    crate::keyboard::restore_for_signal();
    let bytes = INTERRUPTED.as_bytes();
    // SAFETY: write and _exit are async-signal-safe.
    unsafe {
        libc::write(2, bytes.as_ptr().cast(), bytes.len());
        libc::_exit(130);
    }
}

/// SIGTERM, SIGHUP or SIGQUIT (`kill`, a closed terminal, Ctrl-\): while a child runs, stop it as
/// Ctrl-C does, so no claude session keeps spending, and exit 128 + the signal. With no child, die
/// of the signal as before, so hooks and short commands are unchanged. The terminal leaves the
/// typing line's raw mode first. Only async-signal-safe calls.
extern "C" fn on_stop_signal(signal: libc::c_int) {
    let child = CHILD_PID.load(Ordering::SeqCst);
    if deferred(signal, child) {
        return;
    }
    crate::keyboard::restore_for_signal();
    if child == 0 {
        // SAFETY: signal and raise are async-signal-safe.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
        return;
    }
    // SAFETY: kill is async-signal-safe; the pid or group is ours.
    unsafe {
        libc::kill(child, libc::SIGKILL);
    }
    let bytes = SIGNALLED.as_bytes();
    let code = 128 + signal;
    // SAFETY: write and _exit are async-signal-safe.
    unsafe {
        libc::write(2, bytes.as_ptr().cast(), bytes.len());
        libc::_exit(code);
    }
}

/// Ctrl-Z: pause the child's process group too, so a paused run stops spending, then pause
/// claude-shield. The child leads its own group, so the terminal's stop does not reach it. SIGSTOP
/// on itself, since this handler replaces the default stop. The shell gets the terminal back
/// out of the typing line's raw mode. Only async-signal-safe calls: kill, tcsetattr and raise.
extern "C" fn on_suspend(signal: libc::c_int) {
    let child = CHILD_PID.load(Ordering::SeqCst);
    if deferred(signal, child) {
        return;
    }
    if child != 0 {
        // SAFETY: kill is async-signal-safe; the group is ours.
        unsafe {
            libc::kill(child, libc::SIGSTOP);
        }
    }
    crate::keyboard::restore_for_signal();
    // SAFETY: raise is async-signal-safe.
    unsafe {
        libc::raise(libc::SIGSTOP);
    }
}

/// fg or bg after Ctrl-Z: the child's process group goes on too, and after fg the typing line
/// gets its raw mode back. Only async-signal-safe calls: kill and tcsetattr.
extern "C" fn on_continue(_signal: libc::c_int) {
    crate::keyboard::raw_again_for_signal();
    let child = CHILD_PID.load(Ordering::SeqCst);
    if child == 0 {
        return;
    }
    // SAFETY: kill is async-signal-safe; the group is ours.
    unsafe {
        libc::kill(child, libc::SIGCONT);
    }
}

fn signal_bit(signal: libc::c_int) -> u64 {
    1 << signal
}

/// Whether the handler of `signal` must wait: a child is being started and CHILD_PID is not set
/// yet. The signal is then recorded for spawn_tracked to replay. Only atomics: async-signal-safe.
fn deferred(signal: libc::c_int, child: i32) -> bool {
    let starting = SPAWNING.load(Ordering::SeqCst);
    let waiting = child == 0 && starting;
    if waiting {
        PENDING.fetch_or(signal_bit(signal), Ordering::SeqCst);
    }
    waiting
}

/// Raises the stop signals that arrived while a child was being started, now that CHILD_PID says
/// whether one runs.
fn replay_deferred() {
    let pending = PENDING.swap(0, Ordering::SeqCst);
    for signal in REPLAYED {
        let bit = pending & signal_bit(signal);
        let arrived = bit != 0;
        if arrived {
            // SAFETY: raise only runs this process's own handler for the signal.
            unsafe {
                libc::raise(signal);
            }
        }
    }
}

/// Starts `command` (the claude session or a test command) in a session of its own, so it leads its
/// own process group and has no controlling terminal, with minus its pid in CHILD_PID: the stop
/// handlers reach everything it starts. A prompt on the terminal (a password, a yes/no) fails at
/// once instead of stopping the child in the background, unseen, for good. A stop
/// signal that lands during the start, before CHILD_PID is set, is handled right after it: a
/// Ctrl-C there kills the new group instead of leaving it to run alone. The child's signal mask and
/// handlers stay as std sets them. The caller sets CHILD_PID back to 0 once the child is reaped.
pub fn spawn_tracked(command: &mut Command) -> io::Result<Child> {
    // SAFETY: new_session only calls setsid, which is async-signal-safe, between fork and exec.
    unsafe {
        command.pre_exec(new_session);
    }
    SPAWNING.store(true, Ordering::SeqCst);
    let spawned = command.spawn();
    if let Ok(child) = &spawned {
        let group = i32::try_from(child.id()).unwrap_or(0);
        CHILD_PID.store(-group, Ordering::SeqCst);
    }
    // Cleared before the replay, or the raised signals would wait again.
    SPAWNING.store(false, Ordering::SeqCst);
    replay_deferred();
    spawned
}

/// In the new child: a new session, which also makes it a process group leader. Not combined with
/// process_group(0), since setsid fails for a process that already leads a group.
fn new_session() -> io::Result<()> {
    // SAFETY: setsid only changes the calling process.
    let session = unsafe { libc::setsid() };
    if session == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Whether `signal` was ignored when claude-shield started, as nohup does for SIGHUP and a shell
/// does for SIGINT in a background job.
fn ignored_at_start(signal: libc::c_int) -> bool {
    // SAFETY: an all-zero sigaction is a valid value to be filled in.
    let mut current: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: a null new action only reads the current one.
    let queried = unsafe { libc::sigaction(signal, std::ptr::null(), &mut current) };
    let readable = queried == 0;
    readable && current.sa_sigaction == libc::SIG_IGN
}

/// A signal ignored at start stays ignored.
fn catch(signal: libc::c_int, handler: extern "C" fn(libc::c_int)) {
    if ignored_at_start(signal) {
        return;
    }
    // SAFETY: the handlers only make async-signal-safe calls.
    unsafe {
        libc::signal(signal, handler as libc::sighandler_t);
    }
}

fn catch_interrupt() {
    catch(libc::SIGINT, on_interrupt);
    catch(libc::SIGTERM, on_stop_signal);
    catch(libc::SIGHUP, on_stop_signal);
    // The session leads its own group, so the terminal's Ctrl-\ reaches only claude-shield.
    catch(libc::SIGQUIT, on_stop_signal);
    catch(libc::SIGTSTP, on_suspend);
    catch(libc::SIGCONT, on_continue);
}

fn report_error(error: &crate::error::Error) {
    if progress::is_open() {
        report_error_on_rail(error);
        // The rail draws on stdout: a stderr sent to a file still gets the error there. On a
        // parent's rail the parent shows both, and the error would show twice.
        let stderr_elsewhere = !io::stderr().is_terminal();
        let own_rail = !progress::is_embedded();
        if stderr_elsewhere && own_rail {
            report_plain_error(error);
        }
        return;
    }
    report_plain_error(error);
}

fn report_plain_error(error: &crate::error::Error) {
    if error.from_os {
        eprintln!("Result: stopped. The system refused a file operation: {error}");
        eprintln!("Next: fix the permission or path above, then run the same command again.");
        return;
    }
    eprintln!("Result: stopped. {error}");
}

/// The same words as report_error, inside the rail of the run, which they close.
fn report_error_on_rail(error: &crate::error::Error) {
    if error.from_os {
        progress::refusal(&format!("Result: stopped. The system refused a file operation: {error}"));
        progress::next("Next: fix the permission or path above, then run the same command again.");
    } else {
        progress::refusal(&format!("Result: stopped. {error}"));
    }
    progress::outro(EXIT_ERROR);
}

pub fn main(argv: &[String]) -> i32 {
    let parsed = match parse(argv) {
        Outcome::Run(parsed) => parsed,
        Outcome::Exit { stdout, stderr, code } => {
            print!("{stdout}");
            eprint!("{stderr}");
            return code;
        }
    };
    catch_interrupt();
    let result = dispatch(&parsed);
    let _ = io::stdout().flush();
    match result {
        Ok(code) => code,
        Err(error) => {
            report_error(&error);
            EXIT_ERROR
        }
    }
}
