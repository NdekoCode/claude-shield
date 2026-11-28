//! `claude-shield run/go/resume/quick/ship` against a fake `claude` that plays a script.

mod common;

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use common::*;
use serde_json::{json, Value};

const PLAN_THREE_STEPS: &str = "# Add login\n\n## Steps\n- [ ] 1. form\n- [ ] 2. api\n- [ ] 3. tests\n";
const ROTATE_START: &str = "Read .claude-shield/HANDOFF.md and go on.";
const CONTINUE_START: &str = "Read .claude-shield/PLAN.md and .claude-shield/DECISIONS.md, then go on";

struct Case {
    sandbox: Sandbox,
    repo: PathBuf,
    memory: PathBuf,
}

impl Case {
    fn new() -> Case {
        let sandbox = Sandbox::new();
        let repo = sandbox.make_repo("repo", &[("README.md", "demo\n")]);
        let memory = repo.join(".claude-shield");
        Case { sandbox, repo, memory }
    }

    fn run_shield(&self, args: &[&str], answers: &str) -> Output {
        self.sandbox.cli_with(&self.repo, args, answers, &[])
    }

    fn prompts(&self) -> Vec<String> {
        self.sandbox.fake_calls().iter().map(FakeCall::prompt).collect()
    }

    fn start_plan(&self, text: &str) {
        write(&self.memory.join("PLAN.md"), text);
    }
}

fn sorted_entries(folder: &std::path::Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(folder).unwrap() {
        paths.push(entry.unwrap().path());
    }
    paths.sort();
    paths
}

mod full_cycle_test {
    use super::*;

    fn script() -> Vec<Value> {
        vec![
            json!({"write": {".claude-shield/PLAN.md": PLAN_THREE_STEPS}, "result": "Result: plan ready. Recommendation: Option A."}),
            json!({"append": {".claude-shield/PLAN.md": "\n## Review\n- Option A holds.\n"}, "result": "review written"}),
            json!({
                "write": {
                    ".claude-shield/PLAN.md": plan(1),
                    "src/login_form.py": "FORM = 1\n",
                    ".claude-shield/DECISIONS.md": "- Picked a plain form: simpler than a component library.\n",
                    ".claude-shield/HANDOFF.md": "# Handoff\nGoal: add login\nNext: step 2 (verified: step 1 test passes)\n",
                },
                "result": "Step 1 done. Handing off.",
            }),
            json!({
                "write": {
                    ".claude-shield/PLAN.md": plan(2),
                    "src/login_api.py": "API = 1\n",
                    ".claude-shield/HANDOFF.md": "# Handoff\nGoal: add login\nNext: step 3 (unchecked)\n",
                },
                "append": {".claude-shield/DECISIONS.md": "- Kept the session cookie: no new dependency.\n"},
                "result": "Step 2 done. Handing off.",
            }),
            json!({
                "write": {".claude-shield/PLAN.md": plan(3), "tests/test_login.py": "def test_ok():\n    pass\n"},
                "delete": [".claude-shield/HANDOFF.md"],
                "result": "All steps done and checked.\nSHIELD_DONE",
            }),
            json!({"result": "No bugs found."}),
        ]
    }

    #[test]
    fn plan_review_approve_build_with_rotations_then_final_review() {
        let case = Case::new();
        case.sandbox.install_fake_claude(&script());
        let result = case.run_shield(&["run", "add a login page with tests"], "go\n");
        assert_eq!(result.code, 0, "{}", result.both());
        let calls = case.sandbox.fake_calls();
        assert_eq!(calls.len(), 6);
        let mut models = Vec::new();
        for call in &calls {
            models.push((call.model(), call.effort()));
        }
        let expected_pairs = [
            ("opus", "high"),
            ("opus", "high"),
            ("sonnet", "medium"),
            ("sonnet", "medium"),
            ("sonnet", "medium"),
            ("opus", "high"),
        ];
        let mut expected = Vec::new();
        for (model, effort) in expected_pairs {
            expected.push((model.to_string(), effort.to_string()));
        }
        assert_eq!(models, expected);
        let prompts = case.prompts();
        assert!(prompts[0].contains("I want: add a login page with tests"));
        assert!(prompts[1].contains("Review .claude-shield/PLAN.md"));
        assert!(prompts[2].starts_with("Read .claude-shield/PLAN.md, and .claude-shield/DECISIONS.md"));
        assert!(prompts[3].starts_with(ROTATE_START));
        assert!(prompts[4].starts_with(ROTATE_START));
        assert!(prompts[5].contains("Review the changes below"));
        let last = &calls[5];
        assert_eq!(last.arg_after("--permission-mode"), "plan");
        assert!(last.stdin.contains("src/login_api.py"));
        assert!(last.stdin.contains("tests/test_login.py"));
        for call in &calls {
            assert_eq!(call.orchestrated.as_deref(), Some("1"));
            assert_eq!(call.cwd, case.repo.display().to_string());
            assert!(call.has("--exclude-dynamic-system-prompt-sections"));
            assert_eq!(call.arg_after("--output-format"), "stream-json");
            assert!(call.has("--verbose"));
            let prompt = call.prompt();
            let opening = prompt.trim_start();
            assert!(!opening.starts_with("/ship"));
            assert!(!opening.starts_with("/steward"));
        }
        let settings = calls[2].settings();
        let budget = settings["hooks"]["PreToolUse"][0]["hooks"][0]["command"].as_str().unwrap();
        assert!(budget.ends_with("budget"), "{budget}");
        assert!(settings["hooks"].get("SessionStart").is_some());
        assert!(result.stdout.contains("Result: done in 3 build sessions."));
        assert!(result.stdout.contains("No bugs found."));
        assert!(result.stdout.contains("- Picked a plain form"));
        assert!(result.stdout.contains("- Kept the session cookie"));
        assert!(result.stdout.contains("Option A holds."));
        assert!(result.stdout.contains("/ship"));
    }

    #[test]
    fn each_rotation_gets_facts_from_disk() {
        let case = Case::new();
        case.sandbox.install_fake_claude(&script());
        case.run_shield(&["run", "--yes", "add a login page with tests"], "");
        let history = sorted_entries(&case.memory.join("history"));
        assert_eq!(history.len(), 2);
        let first = read(&history[0]);
        assert!(first.contains("(verified: step 1 test passes)"));
        assert!(first.contains("- Plan steps ticked: 1 of 3."));
        assert!(first.contains("?? src/login_form.py"));
        assert!(!first.contains("login_api"));
        let second = read(&history[1]);
        assert!(second.contains("- Plan steps ticked: 2 of 3."));
        assert!(second.contains("?? src/login_api.py"));
        assert!(!case.memory.join("HANDOFF.md").exists());
        assert_eq!(count_entries(&case.memory.join("runs")), 1);
    }

    #[test]
    fn installed_hooks_are_not_registered_twice() {
        let case = Case::new();
        let hook = json!({"type": "command", "command": "\"python3\" \"/x/shield_hook.py\""});
        let installed = json!({"hooks": {"SessionStart": [{"hooks": [hook]}]}});
        write_json(&case.sandbox.settings_path(), &installed);
        case.sandbox.install_fake_claude(&[json!({"result": "done\nSHIELD_DONE"})]);
        case.run_shield(&["quick", "fix the typo in README"], "");
        let settings = case.sandbox.fake_calls()[0].settings();
        let names: Vec<&String> = settings["hooks"].as_object().unwrap().keys().collect();
        assert_eq!(names, ["PreToolUse"]);
    }
}

mod approval_test {
    use super::*;

    #[test]
    fn feedback_updates_the_plan_in_the_same_session() {
        let case = Case::new();
        case.sandbox.install_fake_claude(&[
            json!({"write": {".claude-shield/PLAN.md": PLAN_THREE_STEPS}, "result": "plan v1"}),
            json!({"result": "review"}),
            json!({"result": "plan v2"}),
        ]);
        let result = case.run_shield(&["run", "add a login page with tests"], "drop step 3\nq\n");
        assert_eq!(result.code, 3);
        let calls = case.sandbox.fake_calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[2].arg_after("--resume"), "sess-0");
        assert!(case.prompts()[2].contains("My changes to the plan: drop step 3"));
        assert!(result.stdout.contains("plan v2"));
        assert!(case.memory.join("PLAN.md").exists());
        assert!(result.stdout.contains("claude-shield go"));
    }

    /// A run whose plan the owner changes once before saying go.
    fn changed_plan_run(case: &Case) -> Output {
        let reviewed = format!("{PLAN_THREE_STEPS}\n## Review\nStep 3 misses the empty case.\n");
        let done_plan = PLAN_THREE_STEPS.replace("- [ ]", "- [x]");
        case.sandbox.install_fake_claude(&[
            json!({"write": {".claude-shield/PLAN.md": PLAN_THREE_STEPS}, "result": "plan v1"}),
            json!({"write": {".claude-shield/PLAN.md": reviewed}, "result": "review"}),
            json!({"result": "plan v2"}),
            json!({"write": {".claude-shield/PLAN.md": done_plan, "src/a.py": "A = 1\n"}, "result": "All steps done.\nSHIELD_DONE"}),
            json!({"result": "No bugs found."}),
        ]);
        let result = case.run_shield(&["run", "add a login page with tests"], "also add thanks.txt\ngo\n");
        assert_eq!(result.code, 0, "{}", result.both());
        result
    }

    #[test]
    fn the_old_review_goes_once_the_owner_changes_the_plan() {
        let case = Case::new();
        let result = changed_plan_run(&case);
        assert_eq!(result.stdout.matches("Step 3 misses the empty case.").count(), 1, "{}", result.stdout);
    }

    #[test]
    fn the_owners_plan_changes_reach_the_final_review() {
        let case = Case::new();
        changed_plan_run(&case);
        let prompts = case.prompts();
        let review = prompts.last().unwrap();
        assert!(review.contains("Review the changes below"), "{review}");
        let changes = "The owner asked for these changes to the plan, so they are part of the task:\n- also add thanks.txt";
        assert!(review.contains(changes), "{review}");
    }

    #[test]
    fn no_answer_keeps_the_plan_and_builds_nothing() {
        let case = Case::new();
        case.sandbox.install_fake_claude(&[
            json!({"write": {".claude-shield/PLAN.md": PLAN_THREE_STEPS}, "result": "plan"}),
            json!({"result": "review"}),
        ]);
        let result = case.run_shield(&["run", "add a login page with tests"], "");
        assert_eq!(result.code, 3);
        assert_eq!(case.sandbox.fake_calls().len(), 2);
    }

    #[test]
    fn plan_review_can_be_turned_off() {
        let case = Case::new();
        case.sandbox.write_config(&json!({"run": {"plan_review": false, "final_review": false}}));
        case.sandbox.install_fake_claude(&[
            json!({"write": {".claude-shield/PLAN.md": PLAN_THREE_STEPS}, "result": "plan"}),
            json!({"write": {".claude-shield/PLAN.md": plan(3)}, "result": "SHIELD_DONE"}),
        ]);
        let result = case.run_shield(&["run", "--yes", "add a login page with tests"], "");
        assert_eq!(result.code, 0, "{}", result.stdout);
        assert_eq!(case.sandbox.fake_calls().len(), 2);
        assert!(result.stdout.contains("No final review ran."));
    }
}

mod build_edge_test {
    use super::*;

    #[test]
    fn needs_you_section_is_asked_and_answered() {
        let case = Case::new();
        case.sandbox.write_config(&json!({"run": {"final_review": false}}));
        case.start_plan(PLAN_THREE_STEPS);
        let needs = "# Handoff\nNext: deploy\n\n## Needs you\n- Push the branch to origin?\n";
        case.sandbox.install_fake_claude(&[
            json!({"write": {".claude-shield/HANDOFF.md": needs, ".claude-shield/PLAN.md": plan(2)}, "result": "need you"}),
            json!({"write": {".claude-shield/PLAN.md": plan(3)}, "delete": [".claude-shield/HANDOFF.md"], "result": "SHIELD_DONE"}),
        ]);
        let result = case.run_shield(&["go"], "do not push, I will\n");
        assert_eq!(result.code, 0, "{}", result.stdout);
        assert!(result.stdout.contains("Push the branch to origin?"));
        let second_prompt = case.prompts()[1].clone();
        assert!(second_prompt.contains("do not push, I will"));
        assert!(second_prompt.contains("'## Needs you'"));
    }

    #[test]
    fn blocked_without_an_answer_stops_with_a_resume_hint() {
        let case = Case::new();
        case.start_plan(PLAN_THREE_STEPS);
        let blocked = "# Handoff\n\n## Blocked\n1. idea one\n2. idea two\n3. idea three\n";
        case.sandbox.install_fake_claude(&[json!({"write": {".claude-shield/HANDOFF.md": blocked}, "result": "blocked"})]);
        let result = case.run_shield(&["go"], "");
        assert_eq!(result.code, 2);
        assert!(result.stdout.contains("idea three"));
        assert!(result.stdout.contains("claude-shield resume"));
        assert!(result.stdout.contains("claude --resume sess-0"));
    }

    #[test]
    fn rotation_limit() {
        let case = Case::new();
        case.sandbox.write_config(&json!({"run": {"max_rotations": 1}}));
        case.start_plan(PLAN_THREE_STEPS);
        case.sandbox.install_fake_claude(&[
            json!({"write": {".claude-shield/HANDOFF.md": "# Handoff 1\n"}, "result": "rotating"}),
            json!({"write": {".claude-shield/HANDOFF.md": "# Handoff 2\n"}, "result": "rotating"}),
        ]);
        let result = case.run_shield(&["go"], "");
        assert_eq!(result.code, 2);
        assert_eq!(case.sandbox.fake_calls().len(), 2);
        assert!(result.stdout.contains("Stopped after 2 build sessions"));
    }

    #[test]
    fn progress_without_handoff_continues_in_a_fresh_session() {
        let case = Case::new();
        case.sandbox.write_config(&json!({"run": {"final_review": false}}));
        case.start_plan(PLAN_THREE_STEPS);
        case.sandbox.install_fake_claude(&[
            json!({"write": {".claude-shield/PLAN.md": plan(1)}, "result": "one step"}),
            json!({"write": {".claude-shield/PLAN.md": plan(3)}, "result": "SHIELD_DONE"}),
        ]);
        let result = case.run_shield(&["go"], "");
        assert_eq!(result.code, 0, "{}", result.stdout);
        assert!(case.prompts()[1].starts_with(CONTINUE_START));
    }

    #[test]
    fn no_progress_no_handoff_asks_the_user() {
        let case = Case::new();
        case.start_plan(PLAN_THREE_STEPS);
        case.sandbox.install_fake_claude(&[json!({"result": "I could not find the API client."})]);
        let result = case.run_shield(&["go"], "");
        assert_eq!(result.code, 2);
        assert!(result.stdout.contains("I could not find the API client."));
    }

    #[test]
    fn error_result_stops() {
        let case = Case::new();
        case.sandbox.install_fake_claude(&[json!({"is_error": true, "result": "API overloaded"})]);
        let result = case.run_shield(&["run", "add a login page with tests"], "");
        assert_eq!(result.code, 1);
        assert!(result.stdout.contains("Stopped: the plan step failed."));
        assert!(result.stdout.contains("API overloaded"));
    }

    #[test]
    fn go_without_a_plan() {
        let case = Case::new();
        case.sandbox.install_fake_claude(&[json!({"result": "x"})]);
        let result = case.run_shield(&["go"], "");
        assert_eq!(result.code, 1);
        assert!(result.stdout.contains("No plan found"));
        assert!(case.sandbox.fake_calls().is_empty());
    }

    #[test]
    fn resume_prefers_the_handoff_then_the_open_plan() {
        let case = Case::new();
        case.sandbox.write_config(&json!({"run": {"final_review": false}}));
        case.start_plan(PLAN_THREE_STEPS);
        write(&case.memory.join("HANDOFF.md"), "# Handoff\n");
        let done = json!({"write": {".claude-shield/PLAN.md": plan(3)}, "delete": [".claude-shield/HANDOFF.md"], "result": "SHIELD_DONE"});
        case.sandbox.install_fake_claude(std::slice::from_ref(&done));
        case.run_shield(&["resume"], "");
        assert!(case.prompts()[0].starts_with(ROTATE_START));
        case.start_plan(PLAN_THREE_STEPS);
        case.sandbox.install_fake_claude(&[done]);
        case.run_shield(&["resume"], "");
        assert!(case.prompts()[0].starts_with(CONTINUE_START));
        case.start_plan(&plan(3));
        let result = case.run_shield(&["resume"], "");
        assert!(result.stdout.contains("Nothing to resume"));
    }

    #[test]
    fn unfinished_plan_is_archived_only_on_request() {
        let case = Case::new();
        case.start_plan(PLAN_THREE_STEPS);
        case.sandbox.install_fake_claude(&[json!({"result": "plan"})]);
        let stopped = case.run_shield(&["run", "add a search page with filters"], "q\n");
        assert_eq!(stopped.code, 3);
        assert_eq!(read(&case.memory.join("PLAN.md")), PLAN_THREE_STEPS);
        assert!(case.sandbox.fake_calls().is_empty());
        case.sandbox.install_fake_claude(&[
            json!({"write": {".claude-shield/PLAN.md": "# Search\n- [ ] 1. a\n"}, "result": "plan"}),
            json!({"result": "review"}),
        ]);
        case.run_shield(&["run", "add a search page with filters"], "archive\nq\n");
        let archived = sorted_entries(&case.memory.join("archive"));
        assert_eq!(archived.len(), 1);
        assert_eq!(read(&archived[0].join("PLAN.md")), PLAN_THREE_STEPS);
    }
}

mod interrupt_test {
    use super::*;

    fn process_ends(pid: i32) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if !alive(pid) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    #[test]
    fn ctrl_c_stops_the_session_and_says_what_stays() {
        let case = Case::new();
        case.sandbox.install_fake_claude(&[json!({"sleep": 60, "result": "too late"})]);
        let process = case.sandbox.start_cli(&case.repo, &["quick", "explain this repo"]);
        let started = case.sandbox.fake_pid(Duration::from_secs(30));
        let child = started.expect("the fake claude never started");
        let started_by_child = case.sandbox.fake_sleep_pid(Duration::from_secs(30));
        let grandchild = started_by_child.expect("the fake claude started no sleep");
        unsafe {
            libc::kill(process.id() as i32, libc::SIGINT);
        }
        let result = finish(process, "", Duration::from_secs(30));
        assert_eq!(result.code, 130, "{}", result.stderr);
        assert!(result.stderr.contains("Stopped by you. Nothing was deleted"));
        assert!(result.stderr.contains("Next: continue with `claude-shield resume`."));
        assert!(!result.stderr.contains("Traceback"));
        assert!(process_ends(child), "the claude session kept running");
        assert!(process_ends(grandchild), "what the claude session started kept running");
    }

    /// `kill` or a closed terminal stops the claude session too, instead of leaving it to spend.
    #[test]
    fn a_stop_signal_stops_the_session_too() {
        let case = Case::new();
        case.sandbox.install_fake_claude(&[json!({"sleep": 60, "result": "too late"})]);
        let process = case.sandbox.start_cli(&case.repo, &["quick", "explain this repo"]);
        let started = case.sandbox.fake_pid(Duration::from_secs(30));
        let child = started.expect("the fake claude never started");
        let started_by_child = case.sandbox.fake_sleep_pid(Duration::from_secs(30));
        let grandchild = started_by_child.expect("the fake claude started no sleep");
        unsafe {
            libc::kill(process.id() as i32, libc::SIGTERM);
        }
        let result = finish(process, "", Duration::from_secs(30));
        assert_eq!(result.code, 143, "{}", result.stderr);
        assert!(result.stderr.contains("Stopped by a signal. Nothing was deleted"), "{}", result.stderr);
        assert!(process_ends(child), "the claude session kept running");
        assert!(process_ends(grandchild), "what the claude session started kept running");
    }

    /// Ctrl-\ reaches only claude-shield, since the session has a group of its own: it stops the
    /// session as Ctrl-C does instead of leaving it to spend alone.
    #[test]
    fn ctrl_backslash_stops_the_session_too() {
        let case = Case::new();
        case.sandbox.install_fake_claude(&[json!({"sleep": 60, "result": "too late"})]);
        let process = case.sandbox.start_cli(&case.repo, &["quick", "explain this repo"]);
        let started = case.sandbox.fake_pid(Duration::from_secs(30));
        let child = started.expect("the fake claude never started");
        let started_by_child = case.sandbox.fake_sleep_pid(Duration::from_secs(30));
        let grandchild = started_by_child.expect("the fake claude started no sleep");
        unsafe {
            libc::kill(process.id() as i32, libc::SIGQUIT);
        }
        let result = finish(process, "", Duration::from_secs(30));
        assert_eq!(result.code, 131, "{}", result.stderr);
        assert!(result.stderr.contains("Stopped by a signal. Nothing was deleted"), "{}", result.stderr);
        assert!(process_ends(child), "the claude session kept running");
        assert!(process_ends(grandchild), "what the claude session started kept running");
    }

    /// Whether the counting fake claude moves on within `wait`. It counts ten times a second, so a
    /// running one moves on within a second; a loaded machine may take longer to schedule it.
    fn counts_on(case: &Case, wait: Duration) -> bool {
        let before = case.sandbox.fake_ticks();
        let deadline = Instant::now() + wait;
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
            let moved_on = case.sandbox.fake_ticks() > before;
            if moved_on {
                return true;
            }
        }
        false
    }

    /// Long enough for a running fake claude to count on a loaded machine (one Linux run missed a
    /// one-second window at a load average of 24).
    const LOADED_WAIT: Duration = Duration::from_secs(10);

    /// Ctrl-Z pauses the claude session with claude-shield, so a paused run stops spending; fg
    /// wakes it again.
    #[test]
    fn ctrl_z_pauses_the_session_too() {
        let case = Case::new();
        case.sandbox.install_fake_claude(&[json!({"count": 60, "result": "too late"})]);
        let process = case.sandbox.start_cli(&case.repo, &["quick", "explain this repo"]);
        let started = case.sandbox.fake_pid(Duration::from_secs(30));
        started.expect("the fake claude never started");
        assert!(counts_on(&case, LOADED_WAIT), "the fake claude never counted");
        let pid = process.id() as i32;
        unsafe {
            libc::kill(pid, libc::SIGTSTP);
        }
        std::thread::sleep(Duration::from_millis(300));
        let paused = !counts_on(&case, Duration::from_secs(1));
        unsafe {
            libc::kill(pid, libc::SIGCONT);
        }
        let woke = counts_on(&case, LOADED_WAIT);
        unsafe {
            libc::kill(pid, libc::SIGINT);
        }
        let result = finish(process, "", Duration::from_secs(30));
        assert!(paused, "the claude session kept running while claude-shield was paused");
        assert!(woke, "the claude session stayed paused after fg");
        assert_eq!(result.code, 130, "{}", result.stderr);
    }

    /// A run started with SIGHUP ignored (nohup) keeps running when the terminal closes.
    #[test]
    fn an_ignored_hangup_stays_ignored() {
        let case = Case::new();
        case.sandbox.install_fake_claude(&[json!({"sleep": 60, "result": "too late"})]);
        let process = case.sandbox.start_cli_after(&case.repo, "trap '' HUP", &["quick", "explain this repo"]);
        let started = case.sandbox.fake_pid(Duration::from_secs(30));
        let child = started.expect("the fake claude never started");
        let pid = process.id() as i32;
        unsafe {
            libc::kill(pid, libc::SIGHUP);
        }
        std::thread::sleep(Duration::from_millis(500));
        assert!(alive(pid), "claude-shield died of an ignored SIGHUP");
        assert!(alive(child), "the claude session died of an ignored SIGHUP");
        unsafe {
            libc::kill(pid, libc::SIGINT);
        }
        let result = finish(process, "", Duration::from_secs(30));
        assert_eq!(result.code, 130, "{}", result.stderr);
    }
}

mod terminal_test {
    use super::*;

    /// A session that asks on the terminal (a password, a yes/no) gets no terminal and goes on,
    /// instead of stopping in the background, unseen, until someone kills it.
    #[test]
    fn a_terminal_prompt_fails_at_once_instead_of_hanging() {
        let case = Case::new();
        case.sandbox.install_fake_claude(&[json!({"read_tty": true, "result": "went on"})]);
        let started = case.sandbox.start_cli_on_terminal(&case.repo, &["quick", "explain this repo"]);
        let Some((process, terminal)) = started else {
            eprintln!("skipped: no pseudo-terminal here (a sandbox)");
            return;
        };
        let result = finish(process, "", Duration::from_secs(20));
        drop(terminal);
        assert_eq!(result.code, 0, "{}", result.both());
        assert_eq!(case.sandbox.fake_tty(), "no terminal");
        assert!(result.stdout.contains("went on"), "{}", result.stdout);
    }
}

mod quick_and_ship_test {
    use super::*;

    #[test]
    fn small_task_goes_to_the_quick_model() {
        let case = Case::new();
        case.sandbox.install_fake_claude(&[json!({"result": "Renamed."})]);
        let result = case.run_shield(&["run", "rename getUser to fetchUser"], "");
        assert_eq!(result.code, 0, "{}", result.stdout);
        let call = &case.sandbox.fake_calls()[0];
        assert_eq!(call.model(), "haiku");
        assert_eq!(call.effort(), "low");
        assert!(result.stdout.contains("Small task: quick mode"));
    }

    #[test]
    fn pro20_profile_models() {
        let case = Case::new();
        case.sandbox.write_config(&json!({"profile": "pro20"}));
        case.sandbox.install_fake_claude(&[json!({"result": "Done."})]);
        case.run_shield(&["quick", "explain this repo"], "");
        assert_eq!(case.sandbox.fake_calls()[0].model(), "haiku");
        case.sandbox.write_config(&json!({"profile": "pro20", "run": {"plan_review": true}}));
        case.sandbox.install_fake_claude(&[
            json!({"write": {".claude-shield/PLAN.md": PLAN_THREE_STEPS}, "result": "plan"}),
            json!({"result": "review"}),
        ]);
        case.run_shield(&["run", "add a login page with tests"], "");
        let mut models = Vec::new();
        for call in case.sandbox.fake_calls() {
            models.push(call.model());
        }
        assert_eq!(models, ["opus", "opus"]);
    }

    #[test]
    fn ship_reviews_locally_and_hands_over_to_slash_ship() {
        let case = Case::new();
        write(&case.repo.join("README.md"), "changed\n");
        case.sandbox.install_fake_claude(&[json!({"result": "README.md:1 fine."})]);
        let result = case.run_shield(&["ship"], "");
        assert_eq!(result.code, 0);
        let call = &case.sandbox.fake_calls()[0];
        assert_eq!(call.arg_after("--permission-mode"), "plan");
        assert!(call.stdin.contains("-demo"));
        assert!(result.stdout.contains("type /ship in Claude"));
    }

    #[test]
    fn a_plan_mode_review_on_haiku_gets_the_full_id() {
        let case = Case::new();
        let run = json!({"review_model": "haiku"});
        case.sandbox.write_config(&json!({"profile": "pro20", "profiles": {"pro20": {"run": run}}}));
        write(&case.repo.join("README.md"), "changed\n");
        case.sandbox.install_fake_claude(&[json!({"result": "README.md:1 fine."})]);
        case.run_shield(&["ship"], "");
        let call = &case.sandbox.fake_calls()[0];
        assert_eq!(call.arg_after("--permission-mode"), "plan");
        let model = call.model();
        assert!(model.starts_with("claude-haiku-"), "{model}");
    }

    /// Runs `ship` with a haiku review in plan mode and returns the model of the review session.
    fn plan_mode_haiku_model(case: &Case, extra_env: &[(&str, &str)]) -> String {
        let run = json!({"review_model": "haiku"});
        case.sandbox.write_config(&json!({"profile": "pro20", "profiles": {"pro20": {"run": run}}}));
        write(&case.repo.join("README.md"), "changed\n");
        case.sandbox.install_fake_claude(&[json!({"result": "README.md:1 fine."})]);
        case.sandbox.cli_with(&case.repo, &["ship"], "", extra_env);
        let call = &case.sandbox.fake_calls()[0];
        assert_eq!(call.arg_after("--permission-mode"), "plan");
        call.model()
    }

    /// Bedrock's model ids are not the price table's: the alias stays, so the review still runs.
    #[test]
    fn a_plan_mode_haiku_on_bedrock_stays_an_alias() {
        let case = Case::new();
        let model = plan_mode_haiku_model(&case, &[("CLAUDE_CODE_USE_BEDROCK", "1")]);
        assert_eq!(model, "haiku");
    }

    #[test]
    fn a_plan_mode_haiku_runs_the_users_own_haiku() {
        let case = Case::new();
        let env = json!({"env": {"ANTHROPIC_DEFAULT_HAIKU_MODEL": "my-haiku"}});
        write(&case.sandbox.settings_path(), &env.to_string());
        let model = plan_mode_haiku_model(&case, &[]);
        assert_eq!(model, "my-haiku");
    }

    #[test]
    fn a_session_on_another_model_says_so() {
        let case = Case::new();
        case.sandbox.write_config(&json!({"profile": "pro20"}));
        let usage = json!({"claude-sonnet-5-5": {"inputTokens": 10, "costUSD": 0.1}});
        case.sandbox.install_fake_claude(&[json!({"result": "Done.", "modelUsage": usage})]);
        let result = case.run_shield(&["quick", "explain this repo"], "");
        let warning = "Warning: the quick step asked for haiku but Claude Code ran claude-sonnet-5-5";
        assert!(result.stdout.contains(warning), "{}", result.stdout);
    }

    #[test]
    fn ship_with_a_clean_tree() {
        let case = Case::new();
        case.sandbox.install_fake_claude(&[json!({"result": "x"})]);
        let result = case.run_shield(&["ship"], "");
        assert!(result.stdout.contains("nothing to review"));
        assert!(case.sandbox.fake_calls().is_empty());
    }
}

mod workspace_review_test {
    use super::*;

    struct Workspace {
        sandbox: Sandbox,
        work: PathBuf,
    }

    fn workspace() -> Workspace {
        let sandbox = Sandbox::new();
        let work = sandbox.tmp.join("work");
        let api = sandbox.make_repo("work/api", &[]);
        let web = sandbox.make_repo("work/web", &[]);
        sandbox.make_repo("work/docs", &[]);
        write(&api.join("README.md"), "api changed\n");
        write(&web.join("page.ts"), "export const page = 1\n");
        Workspace { sandbox, work }
    }

    /// The review input `ship` gives to the fake claude from the workspace folder.
    fn review_input(workspace: &Workspace) -> String {
        workspace.sandbox.install_fake_claude(&[json!({"result": "reviewed"})]);
        let result = workspace.sandbox.cli_in(&workspace.work, &["ship"]);
        assert_eq!(result.code, 0, "{}", result.both());
        let calls = workspace.sandbox.fake_calls();
        calls[0].stdin.clone()
    }

    #[test]
    fn review_reads_every_changed_repo_under_its_name() {
        let workspace = workspace();
        let changes = review_input(&workspace);
        assert!(changes.contains("=== repo api/ ==="), "{changes}");
        assert!(changes.contains("+api changed"), "{changes}");
        assert!(changes.contains("=== repo web/ ==="), "{changes}");
        assert!(changes.contains("--- new file: page.ts"), "{changes}");
        assert!(!changes.contains("=== repo docs/"), "{changes}");
    }

    #[test]
    fn review_says_when_the_scan_hit_its_cap() {
        let workspace = workspace();
        for index in 0..20 {
            let fake_repo = workspace.work.join(format!("z{index:02}")).join(".git");
            fs::create_dir_all(fake_repo).unwrap();
        }
        let changes = review_input(&workspace);
        assert!(changes.contains("=== repo api/ ==="), "{changes}");
        assert!(changes.contains("[Only the first 20 git repos below this folder were checked.]"), "{changes}");
    }
}

mod code_map_test {
    use super::*;

    /// A graphify stub that waits a second, then records its arguments and how many claude
    /// sessions had started by then: a session that started before the map was ready shows up.
    fn install_slow_graphify(sandbox: &Sandbox) -> PathBuf {
        let seen = sandbox.tmp.join("graphify.seen");
        let calls = sandbox.fake_dir.join("calls");
        let record = sandbox.recording_lines("graphify");
        let count = format!("ls \"{}\" | wc -l | tr -d ' ' >> \"{}\"\n", calls.display(), seen.display());
        let body = format!("sleep 1\n{record}{count}");
        sandbox.stub("graphify", &body);
        seen
    }

    fn update_call(repo: &std::path::Path) -> Vec<String> {
        let repo = repo.display().to_string();
        vec!["update".to_string(), repo, "--no-cluster".to_string()]
    }

    #[test]
    fn the_map_is_up_to_date_before_the_next_session() {
        let case = Case::new();
        case.sandbox.write_config(&json!({"run": {"final_review": false}}));
        case.start_plan(PLAN_THREE_STEPS);
        write(&case.repo.join("graphify-out").join("graph.json"), "{}\n");
        let seen = install_slow_graphify(&case.sandbox);
        case.sandbox.install_fake_claude(&[
            json!({"write": {".claude-shield/PLAN.md": plan(1), "src/a.py": "A = 1\n"}, "result": "one step"}),
            json!({"write": {".claude-shield/PLAN.md": plan(3)}, "result": "SHIELD_DONE"}),
        ]);
        let result = case.run_shield(&["go"], "");
        assert_eq!(result.code, 0, "{}", result.both());
        let update = update_call(&case.repo);
        assert_eq!(case.sandbox.stub_calls("graphify"), vec![update.clone(), update]);
        assert_eq!(read(&seen), "1\n2\n");
    }

    #[test]
    fn a_workspace_refreshes_each_repo_that_has_a_map() {
        let sandbox = Sandbox::new();
        let work = sandbox.tmp.join("work");
        let api = sandbox.make_repo("work/api", &[("README.md", "api\n")]);
        sandbox.make_repo("work/web", &[("README.md", "web\n")]);
        write(&api.join("graphify-out").join("graph.json"), "{}\n");
        write(&work.join(".claude-shield").join("PLAN.md"), PLAN_THREE_STEPS);
        sandbox.write_config(&json!({"run": {"final_review": false}}));
        let seen = install_slow_graphify(&sandbox);
        sandbox.install_fake_claude(&[json!({
            "write": {".claude-shield/PLAN.md": plan(3), "api/src/a.py": "A = 1\n"},
            "result": "SHIELD_DONE",
        })]);
        let result = sandbox.cli_with(&work, &["go"], "", &[]);
        assert_eq!(result.code, 0, "{}", result.both());
        assert_eq!(sandbox.stub_calls("graphify"), vec![update_call(&api)]);
        assert_eq!(read(&seen), "1\n");
    }
}
