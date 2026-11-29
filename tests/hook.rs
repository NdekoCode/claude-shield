//! The hook, run as Claude Code runs it: JSON on stdin, a fresh process per event.

mod common;

use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use chrono::{SecondsFormat, Utc};
use common::*;
use serde_json::{json, Value};

const SESSION: &str = "sess-test";
const HEADLESS: (&str, &str) = ("CLAUDE_SHIELD_ORCHESTRATED", "1");

fn iso(seconds_from_now: f64) -> String {
    let milliseconds = (seconds_from_now * 1000.0) as i64;
    let moment = Utc::now() + chrono::Duration::milliseconds(milliseconds);
    moment.to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn text_of(path: &Path) -> String {
    path.display().to_string()
}

struct Hooks {
    sandbox: Sandbox,
    transcript: PathBuf,
}

impl Hooks {
    fn new() -> Hooks {
        let sandbox = Sandbox::new();
        let transcript = sandbox.tmp.join("transcript.jsonl");
        write(&transcript, "");
        Hooks { sandbox, transcript }
    }

    /// The event's input as Claude Code sends it; `fields` add keys or replace them, cwd too.
    fn payload(&self, event: &str, fields: Value) -> Value {
        let mut data = json!({
            "session_id": SESSION,
            "transcript_path": text_of(&self.transcript),
            "cwd": text_of(&self.sandbox.tmp),
            "permission_mode": "default",
            "hook_event_name": event,
        });
        let Value::Object(extra) = fields else {
            panic!("fields must be a JSON object");
        };
        for (key, value) in extra {
            data[key.as_str()] = value;
        }
        data
    }

    fn hook(&self, event: &str, fields: Value) -> Output {
        self.hook_with(event, fields, &[], &[])
    }

    fn hook_with(&self, event: &str, fields: Value, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let payload = self.payload(event, fields);
        let result = self.sandbox.hook(&payload, args, extra_env);
        let known_code = result.code == 0 || result.code == 2;
        assert!(known_code, "exit {}: {}", result.code, result.stderr);
        result
    }

    fn read_file(&self, target: &Path, cwd: &Path) -> Output {
        let fields = json!({
            "tool_name": "Read",
            "tool_input": {"file_path": text_of(target)},
            "tool_response": {},
            "cwd": text_of(cwd),
        });
        self.hook("PostToolUse", fields)
    }

    fn fail_tool(&self, command: &str, error: &str, extra: Value) -> Output {
        let mut fields = json!({"tool_name": "Bash", "tool_input": {"command": command}, "error": error});
        let Value::Object(extra) = extra else {
            panic!("extra must be a JSON object");
        };
        for (key, value) in extra {
            fields[key.as_str()] = value;
        }
        self.hook("PostToolUseFailure", fields)
    }

    fn succeed_tool(&self, command: &str) -> Output {
        let fields = json!({"tool_name": "Bash", "tool_input": {"command": command}, "tool_response": {}});
        self.hook("PostToolUse", fields)
    }

    fn add_usage(&self, tokens: i64, seconds_from_now: f64, sidechain: bool) {
        let usage = json!({"input_tokens": 100, "cache_read_input_tokens": tokens - 150, "output_tokens": 50});
        self.add_raw_usage(usage, seconds_from_now, sidechain);
    }

    fn add_raw_usage(&self, usage: Value, seconds_from_now: f64, sidechain: bool) {
        let entry = json!({
            "type": "assistant",
            "isSidechain": sidechain,
            "timestamp": iso(seconds_from_now),
            "message": {"model": "claude-opus-5-5", "usage": usage},
        });
        let mut text = read(&self.transcript);
        text.push_str(&format!("{entry}\n"));
        write(&self.transcript, &text);
    }
}

fn output(result: &Output) -> Value {
    if result.stdout.trim().is_empty() {
        return json!({});
    }
    serde_json::from_str(&result.stdout).unwrap_or_else(|error| panic!("{error}: {}", result.stdout))
}

fn context_of(result: &Output) -> String {
    let parsed = output(result);
    let context = parsed.pointer("/hookSpecificOutput/additionalContext");
    let text = context.and_then(Value::as_str).unwrap_or("");
    text.to_string()
}

fn wait_while_exists(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while path.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(100));
    }
}

fn age_file(path: &Path, seconds: u64) {
    let older = SystemTime::now() - Duration::from_secs(seconds);
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_modified(older).unwrap();
}

mod session_start {
    use super::*;

    #[test]
    fn rules_and_project_profile_in_a_git_repo() {
        let case = Hooks::new();
        let repo = case.sandbox.make_repo("repo", &[("go.mod", "module x\n")]);
        let result = case.hook("SessionStart", json!({"source": "startup", "cwd": text_of(&repo)}));
        let context = context_of(&result);
        assert!(context.contains("claude-shield rules"));
        assert!(context.contains("- Go: test `go test ./... 2>&1 | tail -n 40`"), "{context}");
        assert!(repo.join(".claude-shield").join("project.json").exists());
        let status = case.sandbox.git(&repo, &["status", "--porcelain", "--untracked-files=all"]);
        assert_eq!(status, "");
    }

    /// The orchestrator counts a session's requests in the transcript the hook names here.
    #[test]
    fn the_session_state_names_the_transcript() {
        let case = Hooks::new();
        case.hook("SessionStart", json!({"source": "startup", "cwd": text_of(&case.sandbox.tmp)}));
        let state_dir = case.sandbox.home.join(".claude-shield").join("state").join("sessions");
        let state = read_json(&state_dir.join(format!("{SESSION}.json")));
        assert_eq!(state["transcript"], json!(text_of(&case.transcript)));
    }

    #[test]
    fn outside_git_only_rules_and_no_folder() {
        let case = Hooks::new();
        let plain = case.sandbox.tmp.join("notes");
        std::fs::create_dir(&plain).unwrap();
        let result = case.hook("SessionStart", json!({"source": "startup", "cwd": text_of(&plain)}));
        let context = context_of(&result);
        assert!(context.contains("claude-shield rules"));
        assert!(!context.contains("Project (detected"));
        assert!(!context.contains("Workspace (detected"));
        assert!(!plain.join(".claude-shield").exists());
    }

    #[test]
    fn a_workspace_lists_its_repos_and_leaves_them_untouched() {
        let case = Hooks::new();
        let work = case.sandbox.tmp.join("work");
        let api = case.sandbox.make_repo("work/api", &[("go.mod", "module api\n")]);
        let web = case.sandbox.make_repo("work/web", &[]);
        std::fs::create_dir(work.join("notes")).unwrap();
        case.sandbox.recording_stub("graphify");
        let result = case.hook("SessionStart", json!({"source": "startup", "cwd": text_of(&work)}));
        let context = context_of(&result);
        assert!(context.contains("claude-shield rules"));
        assert!(context.contains("Workspace (detected by claude-shield): 2 git repos below this folder."));
        assert!(context.contains("- api/: Go: test `go test ./... 2>&1 | tail -n 40`"));
        assert!(context.contains("- web/: no known build manifest"));
        assert!(work.join(".claude-shield").join("project.json").exists());
        assert!(case.sandbox.stub_calls("graphify").is_empty());
        for repo in [&api, &web] {
            assert!(!repo.join(".claude-shield").exists());
            assert!(!repo.join("graphify-out").exists());
            let exclude = read(&repo.join(".git").join("info").join("exclude"));
            assert!(!exclude.contains("graphify-out"));
            let status = case.sandbox.git(repo, &["status", "--porcelain", "--untracked-files=all"]);
            assert_eq!(status, "");
        }
    }

    #[test]
    fn an_old_map_being_updated_can_still_be_queried() {
        let case = Hooks::new();
        let repo = case.sandbox.make_repo("repo", &[]);
        write(&repo.join("graphify-out").join("graph.json"), "{}\n");
        case.sandbox.write_config(&json!({"project": {"graphify_refresh_hours": 0}}));
        case.sandbox.stub("graphify", "sleep 1\n");
        let result = case.hook("SessionStart", json!({"source": "startup", "cwd": text_of(&repo)}));
        let line = "- Code map: graphify-out/graph.json, being updated in the background. \
                    Run `graphify query \"<question>\" --budget 1500` before reading many files.";
        assert!(context_of(&result).contains(line), "{}", context_of(&result));
    }

    #[test]
    fn first_touch_of_a_workspace_repo_maps_that_repo_only() {
        let case = Hooks::new();
        let work = case.sandbox.tmp.join("work");
        let api = case.sandbox.make_repo("work/api", &[("main.go", "package main\n")]);
        let web = case.sandbox.make_repo("work/web", &[]);
        write(&work.join("notes.md"), "plain\n");
        case.sandbox.recording_stub("graphify");
        case.hook("SessionStart", json!({"source": "startup", "cwd": text_of(&work)}));
        let outside = case.read_file(&work.join("notes.md"), &work);
        assert_eq!(context_of(&outside), "");
        let first = case.read_file(&api.join("main.go"), &work);
        let notice = context_of(&first);
        assert!(notice.contains("the code map of api/ is being built"), "{notice}");
        assert!(notice.contains("--graph api/graphify-out/graph.json"));
        let lock = work.join(".claude-shield").join("locks").join("api.graphify.lock");
        wait_while_exists(&lock, Duration::from_secs(15));
        let second = case.read_file(&api.join("README.md"), &work);
        assert_eq!(context_of(&second), "");
        let expected = vec![vec!["update".to_string(), text_of(&api), "--no-cluster".to_string()]];
        assert_eq!(case.sandbox.stub_calls("graphify"), expected);
        assert!(!api.join(".claude-shield").exists());
        let web_exclude = read(&web.join(".git").join("info").join("exclude"));
        assert!(!web_exclude.contains("graphify-out"));
    }

    #[test]
    fn a_single_repo_session_gets_no_first_touch_notice() {
        let case = Hooks::new();
        let repo = case.sandbox.make_repo("repo", &[("main.go", "package main\n")]);
        case.hook("SessionStart", json!({"source": "startup", "cwd": text_of(&repo)}));
        let result = case.read_file(&repo.join("main.go"), &repo);
        assert_eq!(context_of(&result), "");
    }

    #[test]
    fn headless_sessions_get_the_headless_note() {
        let case = Hooks::new();
        let result = case.hook_with("SessionStart", json!({"source": "startup"}), &[], &[HEADLESS]);
        assert!(context_of(&result).contains("list it under \"## Needs you\""));
    }

    #[test]
    fn headless_sessions_never_consult_the_advisor() {
        let case = Hooks::new();
        let headless_result = case.hook_with("SessionStart", json!({"source": "startup"}), &[], &[HEADLESS]);
        let headless = context_of(&headless_result);
        let interactive = context_of(&case.hook("SessionStart", json!({"source": "startup"})));
        assert!(!headless.contains("advisor"));
        assert!(headless.contains("8. When claude-shield reports a loop"));
        assert!(interactive.contains("6. Consult the advisor"));
    }

    #[test]
    fn clear_stamps_the_handoff_with_disk_facts() {
        let case = Hooks::new();
        let repo = case.sandbox.make_repo("repo", &[]);
        write(&repo.join("new_file.py"), "x = 1\n");
        let memory_dir = repo.join(".claude-shield");
        let claimed = "# Handoff\nGoal: demo\n\n## Checked by claude-shield (from disk, not from the model)\n- git status: clean.\n";
        write(&memory_dir.join("HANDOFF.md"), claimed);
        let result = case.hook("SessionStart", json!({"source": "clear", "cwd": text_of(&repo)}));
        assert!(context_of(&result).contains("just before this /clear"));
        let handoff = read(&memory_dir.join("HANDOFF.md"));
        assert_eq!(handoff.matches("## Checked by claude-shield").count(), 1);
        assert!(handoff.contains("?? new_file.py"));
        assert!(!handoff.contains("git status: clean."));
        let copies = std::fs::read_dir(memory_dir.join("history")).unwrap().count();
        assert_eq!(copies, 1);
    }

    #[test]
    fn an_old_handoff_does_not_take_over_a_clear() {
        let case = Hooks::new();
        let repo = case.sandbox.make_repo("repo", &[]);
        let memory_dir = repo.join(".claude-shield");
        let handoff = memory_dir.join("HANDOFF.md");
        write(&handoff, "# Handoff\nGoal: old work\n");
        age_file(&handoff, 2 * 3600);
        let result = case.hook("SessionStart", json!({"source": "clear", "cwd": text_of(&repo)}));
        let context = context_of(&result);
        assert!(context.contains("If the user's request continues that work"));
        assert!(!context.contains("just before this /clear"));
        assert_eq!(read(&handoff), "# Handoff\nGoal: old work\n");
        assert!(!memory_dir.join("history").exists());
    }

    #[test]
    fn resume_does_not_push_the_handoff() {
        let case = Hooks::new();
        let repo = case.sandbox.make_repo("repo", &[]);
        write(&repo.join(".claude-shield").join("HANDOFF.md"), "# Handoff\n");
        let result = case.hook("SessionStart", json!({"source": "resume", "cwd": text_of(&repo)}));
        assert!(!context_of(&result).contains("Handoff:"));
    }

    #[test]
    fn open_epic_is_announced() {
        let case = Hooks::new();
        let repo = case.sandbox.make_repo("repo", &[]);
        write(&repo.join(".claude-shield").join("EPIC.md"), "# Epic PROJ-1: Checkout\n");
        let result = case.hook("SessionStart", json!({"source": "startup", "cwd": text_of(&repo)}));
        assert!(context_of(&result).contains("Epic open: Epic PROJ-1: Checkout"));
    }

    #[test]
    fn the_session_of_an_epic_task_knows_which_one_it_is() {
        let case = Hooks::new();
        let repo = case.sandbox.make_repo("repo", &[]);
        let memory = repo.join(".claude-shield");
        let epic = "# Epic PROJ-1: Checkout\n\n## Tasks\n- [x] cart\n- [ ] payment form\n- [ ] receipt email\n";
        write(&memory.join("EPIC.md"), epic);
        write(&memory.join("EPIC_TASK.md"), "payment form\n");
        let result = case.hook("SessionStart", json!({"source": "startup", "cwd": text_of(&repo)}));
        let anchor = "This session works on task 2 of 3 of the epic: payment form. \
                      The other tasks get their own sessions: do not start them.";
        assert!(context_of(&result).contains(anchor), "{}", context_of(&result));
        write(&memory.join("EPIC.md"), &epic.replace("- [ ] payment form", "- [x] payment form"));
        let result = case.hook("SessionStart", json!({"source": "startup", "cwd": text_of(&repo)}));
        assert!(!context_of(&result).contains("This session works on task"), "{}", context_of(&result));
    }
}

mod loop_breaker_test {
    use super::*;

    const EXACT_UNSTUCK_TEXT: &str = concat!(
        "Stop. You've tried this three times and it's not working. Don't write any more code. ",
        "Tell me what you think the problem is, in two lines. List what you've tried, and why each one failed. ",
        "Give me three different ideas, not variations of the last one. I'll pick one. Then go."
    );

    fn started() -> Hooks {
        let case = Hooks::new();
        case.hook("SessionStart", json!({"source": "startup"}));
        case
    }

    #[test]
    fn three_identical_failures_trip_with_the_exact_text() {
        let case = started();
        let error = "Exit code 1\nFAILED tests/test_login.py::test_ok (0.31s)";
        let first = case.fail_tool("npm test", error, json!({}));
        let changed_time = error.replace("0.31s", "0.44s");
        let second = case.fail_tool("npm test -- --watch=false", &changed_time, json!({}));
        assert_eq!(first.code, 0);
        assert_eq!(second.code, 0);
        let third = case.fail_tool("npm test", error, json!({}));
        assert_eq!(third.code, 2);
        let stderr = third.stderr.trim().to_string();
        let lines: Vec<&str> = stderr.lines().collect();
        assert!(lines[0].contains("`npm test` failed 3 times with the same error."), "{stderr}");
        assert_eq!(lines[1..7].join(" "), EXACT_UNSTUCK_TEXT);
    }

    #[test]
    fn a_changing_error_is_progress_not_a_loop() {
        let case = started();
        for failing in [5, 4, 3, 2] {
            let error = format!("Exit code 1\n{failing} failed");
            let result = case.fail_tool("pytest", &error, json!({}));
            assert_eq!(result.code, 0);
            case.succeed_tool("ls");
        }
    }

    #[test]
    fn a_success_resets_the_count() {
        let case = started();
        let error = "Exit code 1\nboom";
        case.fail_tool("make test", error, json!({}));
        case.fail_tool("make test", error, json!({}));
        case.succeed_tool("make test");
        let result = case.fail_tool("make test", error, json!({}));
        assert_eq!(result.code, 0);
    }

    #[test]
    fn five_failures_in_a_row_trip_too() {
        let case = started();
        let mut codes = Vec::new();
        let mut last = None;
        for number in 0..5 {
            let command = format!("tool{number} run");
            let error = format!("Exit code 1\nerror {number}");
            let result = case.fail_tool(&command, &error, json!({}));
            codes.push(result.code);
            last = Some(result);
        }
        assert_eq!(codes, vec![0, 0, 0, 0, 2]);
        let result = last.unwrap();
        assert!(result.stderr.contains("5 tool calls failed in a row"), "{}", result.stderr);
        assert!(result.stderr.contains("You've tried this five times"));
    }

    #[test]
    fn user_denials_and_interrupts_never_count() {
        let case = started();
        for _ in 0..6 {
            let denied = case.fail_tool("rm -rf build", "The user doesn't want to proceed with this tool use.", json!({}));
            assert_eq!(denied.code, 0);
        }
        let interrupted = case.fail_tool("npm test", "Exit code 130", json!({"is_interrupt": true}));
        assert_eq!(interrupted.code, 0);
    }

    #[test]
    fn headless_loop_asks_for_a_blocked_section() {
        let case = started();
        let error = "Exit code 1\nsame";
        for _ in 0..2 {
            case.fail_tool("cargo test", error, json!({}));
        }
        let fields = json!({"tool_name": "Bash", "tool_input": {"command": "cargo test"}, "error": error});
        let result = case.hook_with("PostToolUseFailure", fields, &[], &[HEADLESS]);
        assert_eq!(result.code, 2);
        assert!(result.stderr.contains("\"## Blocked\""), "{}", result.stderr);
    }

    #[test]
    fn repeated_failing_edit_of_one_file() {
        let case = started();
        let fields = json!({"tool_name": "Edit", "tool_input": {"file_path": "/x/a.py"}, "error": "old_string not found"});
        for _ in 0..2 {
            case.hook("PostToolUseFailure", fields.clone());
        }
        let result = case.hook("PostToolUseFailure", fields);
        assert_eq!(result.code, 2);
        assert!(result.stderr.contains("the edit of /x/a.py failed 3 times"), "{}", result.stderr);
    }
}

mod context_meter_test {
    use super::*;

    fn prompt(case: &Hooks, extra_env: &[(&str, &str)]) -> Output {
        case.hook_with("UserPromptSubmit", json!({"prompt": "next"}), &[], extra_env)
    }

    fn start(case: &Hooks) {
        case.hook("SessionStart", json!({"source": "startup"}));
    }

    #[test]
    fn growth_warns_once_per_level() {
        let case = Hooks::new();
        start(&case);
        case.add_usage(20_000, 1.0, false);
        assert_eq!(context_of(&prompt(&case, &[])), "");
        case.add_usage(115_000, 1.0, false);
        let first = context_of(&prompt(&case, &[]));
        assert!(first.contains("At the next clean break"), "{first}");
        assert!(first.contains("95k were added in this session"), "{first}");
        assert_eq!(context_of(&prompt(&case, &[])), "");
        case.add_usage(205_000, 1.0, false);
        let second = context_of(&prompt(&case, &[]));
        assert!(second.contains("Do not start a new step"), "{second}");
        assert_eq!(context_of(&prompt(&case, &[])), "");
    }

    #[test]
    fn ratio_of_the_configured_window() {
        let case = Hooks::new();
        let settings = case.sandbox.home.join(".claude").join("settings.json");
        write(&settings, &json!({"autoCompactWindow": 400_000}).to_string());
        start(&case);
        case.add_usage(250_000, 1.0, false);
        assert_eq!(context_of(&prompt(&case, &[])), "");
        case.add_usage(330_000, 1.0, false);
        let message = context_of(&prompt(&case, &[]));
        assert!(message.contains("(90% of the 367k at which Claude Code compacts)"), "{message}");
    }

    #[test]
    fn the_second_warning_comes_before_claude_code_compacts() {
        let case = Hooks::new();
        write_settings(&user_settings(&case), json!(400_000));
        start(&case);
        case.add_usage(250_000, 1.0, false);
        assert_eq!(context_of(&prompt(&case, &[])), "");
        case.add_usage(350_000, 1.0, false);
        let message = context_of(&prompt(&case, &[]));
        assert!(message.contains("(95% of the 367k at which Claude Code compacts)"), "{message}");
        assert!(message.contains("Do not start a new step"), "{message}");
    }

    #[test]
    fn a_context_past_the_point_says_so() {
        let case = Hooks::new();
        let window = ("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "100000");
        start(&case);
        case.add_usage(20_000, 1.0, false);
        assert_eq!(context_of(&prompt(&case, &[window])), "");
        case.add_usage(88_000, 1.0, false);
        let message = context_of(&prompt(&case, &[window]));
        let facts = "claude-shield: the context holds 88k tokens (past the 67k at which Claude Code compacts);";
        assert!(message.starts_with(facts), "{message}");
    }

    fn prompt_in(case: &Hooks, cwd: &Path, extra_env: &[(&str, &str)]) -> Output {
        let fields = json!({"prompt": "next", "cwd": text_of(cwd)});
        case.hook_with("UserPromptSubmit", fields, &[], extra_env)
    }

    fn write_settings(path: &Path, window: Value) {
        let settings = json!({"autoCompactWindow": window});
        write(path, &settings.to_string());
    }

    fn user_settings(case: &Hooks) -> PathBuf {
        case.sandbox.home.join(".claude").join("settings.json")
    }

    /// A project folder with a .git folder, as find_git_root sees one.
    fn project(case: &Hooks) -> PathBuf {
        let root = case.sandbox.tmp.join("project");
        write(&root.join(".git").join("HEAD"), "ref: refs/heads/main\n");
        root
    }

    /// The first warning of a session that grows from 20k to 115k tokens: growth alone warns.
    fn growth_warning(case: &Hooks, extra_env: &[(&str, &str)]) -> String {
        start(case);
        case.add_usage(20_000, 1.0, false);
        prompt(case, extra_env);
        case.add_usage(115_000, 1.0, false);
        context_of(&prompt(case, extra_env))
    }

    const FACTS_WITHOUT_SHARE: &str =
        "claude-shield: the context holds 115k tokens; 95k were added in this session. Every turn re-reads all of it.";

    #[test]
    fn a_1m_model_with_no_window_set_is_not_warned_by_share() {
        let case = Hooks::new();
        start(&case);
        case.add_usage(850_000, 1.0, false);
        assert_eq!(context_of(&prompt(&case, &[])), "");
        case.add_usage(900_000, 1.0, false);
        assert_eq!(context_of(&prompt(&case, &[])), "");
    }

    #[test]
    fn a_warning_with_no_window_set_gives_no_share() {
        let case = Hooks::new();
        let message = growth_warning(&case, &[]);
        assert!(message.starts_with(FACTS_WITHOUT_SHARE), "{message}");
    }

    #[test]
    fn an_auto_window_gives_no_share() {
        let case = Hooks::new();
        write_settings(&user_settings(&case), json!("auto"));
        let message = growth_warning(&case, &[]);
        assert!(message.starts_with(FACTS_WITHOUT_SHARE), "{message}");
    }

    #[test]
    fn without_the_1m_context_the_window_is_200k() {
        let case = Hooks::new();
        let disable = ("CLAUDE_CODE_DISABLE_1M_CONTEXT", "1");
        start(&case);
        case.add_usage(120_000, 1.0, false);
        assert_eq!(context_of(&prompt(&case, &[disable])), "");
        case.add_usage(150_000, 1.0, false);
        let message = context_of(&prompt(&case, &[disable]));
        assert!(message.contains("(90% of the 167k at which Claude Code compacts)"), "{message}");
    }

    #[test]
    fn the_environment_window_takes_a_suffix_and_beats_the_settings() {
        let case = Hooks::new();
        write_settings(&user_settings(&case), json!(400_000));
        let window = ("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "300k");
        start(&case);
        case.add_usage(200_000, 1.0, false);
        assert_eq!(context_of(&prompt(&case, &[window])), "");
        case.add_usage(250_000, 1.0, false);
        let message = context_of(&prompt(&case, &[window]));
        assert!(message.contains("(94% of the 267k at which Claude Code compacts)"), "{message}");
    }

    #[test]
    fn a_session_in_a_subfolder_reads_the_project_settings_first() {
        let case = Hooks::new();
        let root = project(&case);
        let claude_folder = root.join(".claude");
        write_settings(&claude_folder.join("settings.local.json"), json!(300_000));
        write_settings(&claude_folder.join("settings.json"), json!(400_000));
        write_settings(&user_settings(&case), json!(600_000));
        let subfolder = root.join("src");
        write(&subfolder.join("main.rs"), "");
        start(&case);
        case.add_usage(200_000, 1.0, false);
        assert_eq!(context_of(&prompt_in(&case, &subfolder, &[])), "");
        case.add_usage(250_000, 1.0, false);
        let message = context_of(&prompt_in(&case, &subfolder, &[]));
        assert!(message.contains("(94% of the 267k at which Claude Code compacts)"), "{message}");
    }

    #[test]
    fn claude_project_dir_names_the_project() {
        let case = Hooks::new();
        let root = case.sandbox.tmp.join("elsewhere");
        write_settings(&root.join(".claude").join("settings.json"), json!(300_000));
        write_settings(&user_settings(&case), json!(400_000));
        let root_text = text_of(&root);
        let project_dir = ("CLAUDE_PROJECT_DIR", root_text.as_str());
        start(&case);
        case.add_usage(200_000, 1.0, false);
        assert_eq!(context_of(&prompt(&case, &[project_dir])), "");
        case.add_usage(250_000, 1.0, false);
        let message = context_of(&prompt(&case, &[project_dir]));
        assert!(message.contains("(94% of the 267k at which Claude Code compacts)"), "{message}");
    }

    #[test]
    fn a_fresh_session_is_not_warned_for_its_starting_load() {
        let case = Hooks::new();
        start(&case);
        case.add_usage(88_000, 1.0, false);
        assert_eq!(context_of(&prompt(&case, &[])), "");
        case.add_usage(122_000, 1.0, false);
        assert_eq!(context_of(&prompt(&case, &[])), "");
    }

    #[test]
    fn the_warning_offers_compact_and_clear() {
        let case = Hooks::new();
        start(&case);
        case.add_usage(20_000, 1.0, false);
        prompt(&case, &[]);
        case.add_usage(115_000, 1.0, false);
        let first = context_of(&prompt(&case, &[]));
        assert!(first.contains("type /compact"), "{first}");
        assert!(first.contains("type /clear"), "{first}");
        assert!(!first.contains("shield-handoff"), "{first}");
        case.add_usage(205_000, 1.0, false);
        let second = context_of(&prompt(&case, &[]));
        assert!(second.contains("type /compact"), "{second}");
        assert!(!second.contains("shield-handoff"), "{second}");
    }

    #[test]
    fn headless_uses_the_session_budget_and_asks_to_end_the_turn() {
        let case = Hooks::new();
        case.hook_with("SessionStart", json!({"source": "startup"}), &[], &[HEADLESS]);
        case.add_usage(20_000, 1.0, false);
        prompt(&case, &[HEADLESS]);
        case.add_usage(85_000, 1.0, false);
        let message = context_of(&prompt(&case, &[HEADLESS]));
        assert!(message.contains("then end your turn"), "{message}");
    }

    #[test]
    fn usage_from_before_a_clear_or_compact_is_ignored() {
        let case = Hooks::new();
        case.add_usage(190_000, -30.0, false);
        case.hook("SessionStart", json!({"source": "compact"}));
        assert_eq!(output(&prompt(&case, &[])), json!({}));
    }

    #[test]
    fn sidechain_usage_is_not_the_main_context() {
        let case = Hooks::new();
        start(&case);
        case.add_usage(20_000, 1.0, false);
        prompt(&case, &[]);
        case.add_usage(180_000, 2.0, true);
        assert_eq!(output(&prompt(&case, &[])), json!({}));
    }

    #[test]
    fn a_turn_with_an_advisor_call_counts_its_last_inference_only() {
        let case = Hooks::new();
        start(&case);
        case.add_usage(20_000, 1.0, false);
        prompt(&case, &[]);
        let first = json!({"type": "message", "input_tokens": 2, "cache_read_input_tokens": 59_000, "output_tokens": 100});
        let advisor = json!({"type": "advisor_message", "input_tokens": 60_000, "output_tokens": 9_000});
        let last = json!({"type": "message", "input_tokens": 2, "cache_read_input_tokens": 60_000, "output_tokens": 500});
        let summed = json!({
            "input_tokens": 4,
            "cache_read_input_tokens": 119_000,
            "output_tokens": 600,
            "iterations": [first, advisor, last],
        });
        case.add_raw_usage(summed, 2.0, false);
        assert_eq!(output(&prompt(&case, &[])), json!({}));
    }

    #[test]
    fn post_tool_also_reports_growth() {
        let case = Hooks::new();
        start(&case);
        case.add_usage(10_000, 1.0, false);
        case.succeed_tool("ls");
        case.add_usage(130_000, 2.0, false);
        let result = case.succeed_tool("ls");
        assert!(context_of(&result).contains("At the next clean break"));
    }

    #[test]
    fn cold_cache_on_a_resumed_conversation() {
        let case = Hooks::new();
        case.add_usage(80_000, -2.0 * 3600.0, false);
        case.hook("SessionStart", json!({"source": "resume"}));
        let first = output(&prompt(&case, &[]));
        let message = first.get("systemMessage").and_then(Value::as_str).unwrap_or("");
        assert!(message.contains("prompt cache expired"), "{first}");
        let second = output(&prompt(&case, &[]));
        assert!(second.get("systemMessage").is_none(), "{second}");
    }
}

mod noise_guard_test {
    use super::*;

    fn pre_tool(case: &Hooks, tool_input: Value) -> Output {
        case.hook("PreToolUse", json!({"tool_name": "Bash", "tool_input": tool_input}))
    }

    #[test]
    fn noisy_command_is_denied_with_a_quieter_one() {
        let case = Hooks::new();
        let result = pre_tool(&case, json!({"command": "npm test"}));
        let parsed = output(&result);
        let specific = &parsed["hookSpecificOutput"];
        assert_eq!(specific["permissionDecision"], "deny");
        let reason = specific["permissionDecisionReason"].as_str().unwrap();
        assert!(reason.contains("npm test 2>&1 | tail -n 40"), "{reason}");
    }

    #[test]
    fn quiet_background_and_turned_off_pass() {
        let case = Hooks::new();
        let quiet = pre_tool(&case, json!({"command": "npm test 2>&1 | tail -n 40"}));
        assert_eq!(output(&quiet), json!({}));
        let background = pre_tool(&case, json!({"command": "npm test", "run_in_background": true}));
        assert_eq!(output(&background), json!({}));
        case.sandbox.write_config(&json!({"guards": {"noise_guard": "off"}}));
        let off = pre_tool(&case, json!({"command": "npm test"}));
        assert_eq!(output(&off), json!({}));
    }

    #[test]
    fn never_allows_on_its_own() {
        let case = Hooks::new();
        let result = pre_tool(&case, json!({"command": "ls"}));
        assert!(!result.stdout.contains("allow"), "{}", result.stdout);
    }
}

mod budget_test {
    use super::*;

    fn started() -> Hooks {
        let case = Hooks::new();
        case.sandbox.write_config(&json!({"run": {"max_tool_calls_per_session": 3, "tool_call_grace": 1}}));
        case
    }

    fn tool(case: &Hooks, name: &str, tool_input: Value, headless: bool) -> Output {
        let mut env: Vec<(&str, &str)> = Vec::new();
        if headless {
            env.push(HEADLESS);
        }
        let fields = json!({"tool_name": name, "tool_input": tool_input});
        case.hook_with("PreToolUse", fields, &["budget"], &env)
    }

    #[test]
    fn budget_warns_then_only_allows_the_handoff() {
        let case = started();
        let bash = json!({"command": "ls"});
        assert_eq!(output(&tool(&case, "Bash", bash.clone(), true)), json!({}));
        assert_eq!(output(&tool(&case, "Bash", bash.clone(), true)), json!({}));
        let warning = context_of(&tool(&case, "Bash", bash.clone(), true));
        assert!(warning.contains("used its budget of 3 tool calls"), "{warning}");
        assert_eq!(output(&tool(&case, "Bash", bash.clone(), true)), json!({}));
        let denied = output(&tool(&case, "Bash", bash, true));
        assert_eq!(denied["hookSpecificOutput"]["permissionDecision"], "deny");
        let read_call = tool(&case, "Read", json!({"file_path": "/repo/a.py"}), true);
        assert_eq!(output(&read_call), json!({}));
        let skill_call = tool(&case, "Skill", json!({"skill": "shield-handoff"}), true);
        assert_eq!(output(&skill_call), json!({}));
        let handoff = json!({"file_path": "/repo/.claude-shield/HANDOFF.md"});
        assert_eq!(output(&tool(&case, "Write", handoff, true)), json!({}));
        let code_edit = output(&tool(&case, "Edit", json!({"file_path": "/repo/src/a.py"}), true));
        assert_eq!(code_edit["hookSpecificOutput"]["permissionDecision"], "deny");
    }

    #[test]
    fn budget_mode_does_nothing_in_interactive_sessions() {
        let case = started();
        for _ in 0..8 {
            let result = tool(&case, "Bash", json!({"command": "ls"}), false);
            assert_eq!(output(&result), json!({}));
        }
    }

    #[test]
    fn budget_mode_ignores_other_events() {
        let case = started();
        let fields = json!({"tool_name": "Bash", "tool_input": {"command": "x"}, "error": "e"});
        let result = case.hook_with("PostToolUseFailure", fields, &["budget"], &[HEADLESS]);
        assert_eq!(result.code, 0);
        assert_eq!(result.stderr, "");
    }
}

mod misc_hook_test {
    use super::*;

    #[test]
    fn pre_compact_prints_handoff_style_instructions() {
        let case = Hooks::new();
        let fields = json!({"trigger": "manual", "custom_instructions": "keep the API notes"});
        let result = case.hook("PreCompact", fields);
        assert!(result.stdout.contains("Write the summary as a handoff"), "{}", result.stdout);
        assert!(result.stdout.contains("User focus for this summary: keep the API notes"));
    }

    #[test]
    fn garbage_input_never_blocks() {
        let case = Hooks::new();
        for raw in ["not json", "[]", ""] {
            let completed = case.sandbox.hook_raw(raw, &[], &[]);
            assert_eq!(completed.code, 0, "{raw:?}");
            assert_eq!(completed.stdout, "", "{raw:?}");
            assert_eq!(completed.stderr, "", "{raw:?}");
        }
    }

    #[test]
    fn unknown_event_is_ignored() {
        let case = Hooks::new();
        let result = case.hook("Notification", json!({"message": "hi"}));
        assert_eq!(result.stdout, "");
    }
}

mod prune_and_facts_test {
    use super::*;
    use crate::common::prune::*;

    /// Five sessions that never touched the idle tools, registered while fresh, then idle for two
    /// hours.
    fn idle_repo<'a>(sandbox: &'a Sandbox, extra_env: &[(&str, &str)]) -> PruneRepo<'a> {
        let repo = PruneRepo::new(sandbox, "repo");
        repo.add_sessions(5, extra_env);
        age_all(sandbox, TWO_HOURS);
        repo
    }

    fn assert_no_proposal(context: &str, why: &str) {
        let line = line_with(context, APPLY_COMMAND);
        assert!(line.is_none(), "{why}:\n{context}");
    }

    #[test]
    fn session_start_proposes_then_auto_mode_writes_after_the_quiet_hour() {
        let expected = sorted(&IDLE_RULES_GAMMA_PROTECTED);

        // Propose, the default mode: one line, once, and nothing written.
        let proposing = Sandbox::new();
        proposing.write_config(&json!({"prune": {"protect": [PROTECTED_PATTERN]}}));
        let repo = idle_repo(&proposing, &[]);
        let context = repo.start(&repo.main);
        assert_proposal(&context, &IDLE_RULES_GAMMA_PROTECTED);
        let line = expect_line(&context, APPLY_COMMAND);
        assert!(!line.contains("mcp__gamma"), "a protected server was proposed: {line}");
        for checkout in [&repo.main, &repo.worktree] {
            let file = local_settings(checkout);
            assert!(!file.exists(), "propose mode wrote {}", file.display());
        }
        let state = repo.main.join(".claude-shield").join("prune.json");
        assert!(state.exists(), "no {}", state.display());
        let worktree_state = repo.worktree.join(".claude-shield").join("prune.json");
        assert!(!worktree_state.exists(), "the worktree has its own {}", worktree_state.display());
        let again = repo.start(&repo.worktree);
        assert_no_proposal(&again, "the same proposal came twice");

        // Auto mode in a quiet repository: the rules go into both checkouts when the session runs in
        // the worktree, and git does not see the file.
        let quiet = Sandbox::new();
        quiet.write_config(&json!({"prune": {"mode": "auto", "protect": [PROTECTED_PATTERN]}}));
        let repo = idle_repo(&quiet, &[]);
        let context = repo.start(&repo.worktree);
        for checkout in [&repo.main, &repo.worktree] {
            let file = local_settings(checkout);
            assert!(file.exists(), "auto mode did not write {}:\n{context}", file.display());
            assert_eq!(deny_list(&file), expected, "{}", file.display());
            let status = quiet.git(checkout, &["status", "--porcelain", "--untracked-files=all"]);
            assert_eq!(status, "", "{}", checkout.display());
        }
        assert_in_force(&context, &IDLE_RULES_GAMMA_PROTECTED);
        let later = repo.start(&repo.main);
        assert_in_force(&later, &IDLE_RULES_GAMMA_PROTECTED);

        // Auto mode while another session was active 5 minutes ago: it holds until that one is idle.
        let busy = Sandbox::new();
        busy.write_config(&json!({"prune": {"mode": "auto", "protect": [PROTECTED_PATTERN]}}));
        let repo = PruneRepo::new(&busy, "repo");
        repo.add_sessions(5, &[]);
        let recent = repo.add_session(&repo.main, SESSION_FIXTURE, &[]);
        age_all(&busy, TWO_HOURS);
        age(&recent, FIVE_MINUTES);
        repo.start(&repo.main);
        let file = local_settings(&repo.main);
        assert!(!file.exists(), "auto mode wrote while a session was active");
        age_all(&busy, TWO_HOURS);
        let context = repo.start(&repo.main);
        assert!(file.exists(), "auto mode still holds once every session is idle:\n{context}");
        assert_eq!(deny_list(&file), expected);
    }

    /// Sessions of `claude-shield run` stay out of the evidence, as they stay out of
    /// TokenEconomizer's (TE_DISABLE=1).
    #[test]
    fn an_orchestrated_session_is_not_registered() {
        let normal = Sandbox::new();
        let repo = idle_repo(&normal, &[]);
        let context = repo.start(&repo.main);
        assert_proposal(&context, &IDLE_RULES);
        let orchestrated = Sandbox::new();
        let repo = idle_repo(&orchestrated, &[HEADLESS]);
        let context = repo.start(&repo.main);
        assert_no_proposal(&context, "orchestrated sessions counted");
        assert!(!context.contains(FACTS_HEADER), "orchestrated sessions taught a fact:\n{context}");
    }

    /// `project.auto_init: false` means claude-shield creates no file in a repository by itself, so
    /// its sessions count only once the state folder exists.
    #[test]
    fn auto_init_off_keeps_the_state_out_of_a_new_repository() {
        let sandbox = Sandbox::new();
        sandbox.write_config(&json!({"project": {"auto_init": false}}));
        let repo = idle_repo(&sandbox, &[]);
        let context = repo.start(&repo.main);
        assert_no_proposal(&context, "auto_init false counted the sessions");
        assert!(!context.contains(FACTS_HEADER), "auto_init false taught a fact:\n{context}");
        repo.start(&repo.worktree);
        let state_dir = repo.main.join(".claude-shield");
        assert!(!state_dir.exists(), "auto_init false created {}", state_dir.display());

        std::fs::create_dir_all(&state_dir).unwrap();
        repo.add_sessions(5, &[]);
        age_all(&sandbox, TWO_HOURS);
        let context = repo.start(&repo.main);
        assert_proposal(&context, &IDLE_RULES);
    }

    #[test]
    fn session_start_injects_facts() {
        let sandbox = Sandbox::new();
        let repo = PruneRepo::new(&sandbox, "repo");
        repo.add_sessions(2, &[]);
        age_all(&sandbox, TWO_HOURS);
        let after_two = repo.start(&repo.main);
        assert!(!after_two.contains(FACT_TEXT), "a fact after two sessions:\n{after_two}");
        repo.add_session(&repo.worktree, SESSION_FIXTURE, &[]);
        age_all(&sandbox, TWO_HOURS);
        let after_three = repo.start(&repo.worktree);
        let header_at = after_three.find(FACTS_HEADER);
        let header_at = header_at.unwrap_or_else(|| panic!("no facts block after three sessions:\n{after_three}"));
        let fact_at = after_three.find(FACT_TEXT);
        let fact_at = fact_at.unwrap_or_else(|| panic!("no fact after three sessions:\n{after_three}"));
        assert!(header_at < fact_at, "the fact is not under its header:\n{after_three}");
        let state = repo.main.join(".claude-shield").join("facts.json");
        assert!(state.exists(), "no {}", state.display());
        let worktree_state = repo.worktree.join(".claude-shield").join("facts.json");
        assert!(!worktree_state.exists(), "the worktree has its own {}", worktree_state.display());

        let listed = sandbox.cli_in(&repo.main, &["facts"]);
        assert_eq!(listed.code, 0, "{}", listed.both());
        let numbered = format!("1. {FACT_TEXT}");
        assert!(listed.stdout.contains(&numbered), "{}", listed.stdout);
        let forgotten = sandbox.cli_in(&repo.worktree, &["facts", "forget", "1"]);
        assert_eq!(forgotten.code, 0, "{}", forgotten.both());
        assert!(forgotten.stdout.contains("`pytest …`"), "{}", forgotten.stdout);
        let empty = sandbox.cli_in(&repo.main, &["facts"]);
        assert_eq!(empty.code, 0, "{}", empty.both());
        assert!(empty.stdout.contains(NO_FACTS), "{}", empty.stdout);

        // Forgotten for good: three more sessions with the same repair do not bring it back.
        repo.add_sessions(3, &[]);
        age_all(&sandbox, TWO_HOURS);
        let after_forget = repo.start(&repo.main);
        assert!(!after_forget.contains(FACT_TEXT), "a forgotten fact came back:\n{after_forget}");
        assert!(!after_forget.contains(FACTS_HEADER), "{after_forget}");
    }

    #[test]
    fn config_switches_turn_each_mechanism_off() {
        // The pruning checks come first, so they can pass before command facts exist.
        // facts.enabled false: no facts block, while pruning still counts.
        let facts_off = Sandbox::new();
        facts_off.write_config(&json!({"facts": {"enabled": false}}));
        let repo = PruneRepo::new(&facts_off, "repo");
        repo.add_sessions(3, &[]);
        age_all(&facts_off, TWO_HOURS);
        let context = repo.start(&repo.main);
        assert_proposal(&context, &IDLE_RULES);
        assert!(!context.contains(FACTS_HEADER), "facts.enabled false still injects facts:\n{context}");

        // Both off: sessions are not even registered, so they never count once a mechanism is back.
        let both_off = Sandbox::new();
        both_off.write_config(&json!({"prune": {"mode": "off"}, "facts": {"enabled": false}}));
        let repo = PruneRepo::new(&both_off, "repo");
        repo.add_sessions(5, &[]);
        age_all(&both_off, TWO_HOURS);
        both_off.write_config(&json!({}));
        let context = repo.start(&repo.main);
        assert_no_proposal(&context, "sessions started with both mechanisms off were counted");
        assert!(!context.contains(FACTS_HEADER), "sessions started with both mechanisms off taught a fact:\n{context}");

        // prune.mode off: no proposal and no rule file, while facts still learn.
        let prune_off = Sandbox::new();
        prune_off.write_config(&json!({"prune": {"mode": "off"}}));
        let repo = PruneRepo::new(&prune_off, "repo");
        repo.add_sessions(3, &[]);
        age_all(&prune_off, TWO_HOURS);
        let context = repo.start(&repo.main);
        assert_no_proposal(&context, "prune.mode off still proposes");
        let file = local_settings(&repo.main);
        assert!(!file.exists(), "prune.mode off wrote {}", file.display());
        assert!(context.contains(FACT_TEXT), "prune.mode off stopped the facts:\n{context}");
    }

    #[track_caller]
    fn assert_deny_lists(repo: &PruneRepo, expected: &[String]) {
        for checkout in [&repo.main, &repo.worktree] {
            let file = local_settings(checkout);
            assert_eq!(deny_list(&file), expected, "{}", file.display());
        }
    }

    /// TokenEconomizer prunes tools by itself. While it is on, SessionStart registers, reads,
    /// proposes, writes and injects nothing, and the rules claude-shield wrote earlier go back once
    /// the other sessions are idle, without being kept from later proposals.
    #[test]
    fn mechanisms_step_aside_when_tokeneconomizer_is_present() {
        const TAKEN_BACK: &str = "mcp__delta";
        let all_rules = sorted(&IDLE_RULES);

        // Installed but turned off: tool pruning and facts run as usual.
        let sandbox = Sandbox::new();
        set_tokeneconomizer(&sandbox, false);
        let repo = idle_repo(&sandbox, &[]);
        let context = repo.start(&repo.main);
        assert_proposal(&context, &IDLE_RULES);
        assert!(context.contains(FACT_TEXT), "{context}");
        let applied = sandbox.cli_in(&repo.worktree, &["prune", "apply"]);
        assert_eq!(applied.code, 0, "{}", applied.both());
        assert_deny_lists(&repo, &all_rules);

        // Turned on while the session started above still looks active: its rules wait, and
        // nothing new comes in.
        set_tokeneconomizer(&sandbox, true);
        let waiting = repo.start(&repo.main);
        assert_in_force(&waiting, &IDLE_RULES);
        assert!(line_with(&waiting, GIVEN_BACK).is_none(), "given back while a session was active:\n{waiting}");
        assert_no_proposal(&waiting, "proposed while TokenEconomizer is on");
        assert!(!waiting.contains(FACTS_HEADER), "facts injected while TokenEconomizer is on:\n{waiting}");
        assert_deny_lists(&repo, &all_rules);

        // The commands step aside too, while `prune restore` still gives a tool back for good.
        let commands: [&[&str]; 3] = [&["prune"], &["prune", "apply"], &["facts"]];
        for args in commands {
            let result = sandbox.cli_in(&repo.main, args);
            assert_eq!(result.code, 0, "{args:?}: {}", result.both());
            assert!(result.stdout.contains(STEPPED_ASIDE), "{args:?}: {}", result.stdout);
            assert_eq!(result.stdout.lines().count(), 1, "{args:?}: {}", result.stdout);
        }
        let doctor = sandbox.cli_in(&repo.main, &["doctor"]);
        let row = expect_line(&doctor.stdout, DOCTOR_STEPPED_ASIDE);
        assert!(row.starts_with("[OK]"), "{row}");
        assert!(!doctor.stdout.contains("hidden,"), "doctor still counts rules:\n{}", doctor.stdout);
        let restored = sandbox.cli_in(&repo.worktree, &["prune", "restore", TAKEN_BACK]);
        assert_eq!(restored.code, 0, "{}", restored.both());
        assert!(restored.stdout.contains(TAKEN_BACK), "{}", restored.stdout);

        // Once every registered session is idle, the next SessionStart gives the rest back, once.
        age_all(&sandbox, TWO_HOURS);
        let given_back = repo.start(&repo.main);
        expect_line(&given_back, GIVEN_BACK);
        assert!(line_with(&given_back, RESTORE_COMMAND).is_none(), "{given_back}");
        assert_deny_lists(&repo, &[]);
        let after = repo.start(&repo.worktree);
        assert!(line_with(&after, GIVEN_BACK).is_none(), "given back twice:\n{after}");
        assert!(line_with(&after, RESTORE_COMMAND).is_none(), "{after}");

        // Turned off again: the given-back tools are proposed again, unlike the one taken back.
        set_tokeneconomizer(&sandbox, false);
        let again = repo.start(&repo.main);
        let rest: Vec<&str> = IDLE_RULES.into_iter().filter(|rule| *rule != TAKEN_BACK).collect();
        assert_proposal(&again, &rest);
        let proposal = expect_line(&again, APPLY_COMMAND);
        assert!(!proposal.contains(TAKEN_BACK), "{proposal}");
        assert!(again.contains(FACT_TEXT), "the facts did not come back:\n{again}");

        // On from the start: its sessions are never registered, so they do not count once it is off.
        let fresh = Sandbox::new();
        set_tokeneconomizer(&fresh, true);
        let repo = idle_repo(&fresh, &[]);
        let context = repo.start(&repo.main);
        assert_no_proposal(&context, "sessions counted while TokenEconomizer is on");
        assert!(!context.contains(FACTS_HEADER), "{context}");
        for name in ["prune.json", "facts.json"] {
            let state = repo.main.join(".claude-shield").join(name);
            assert!(!state.exists(), "{} written while TokenEconomizer is on", state.display());
        }
        set_tokeneconomizer(&fresh, false);
        let context = repo.start(&repo.main);
        assert_no_proposal(&context, "sessions started while TokenEconomizer was on were counted");
        assert!(!context.contains(FACTS_HEADER), "{context}");
    }
}
