//! Checks claude-shield runs between build sessions, allowed check commands, small plans and the
//! cost summary.

mod common;

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use common::*;
use serde_json::{json, Value};

const TEST_LINE: &str = "- Tests (`make -s test`): exit 0.";
const RED_LINE: &str = "- Tests (`make -s test`): exit 2, last 40 lines in .claude-shield/tmp/tests.log.";
const REPAIR_START: &str = "claude-shield ran the tests after the last session, and they fail:";

fn done_plan() -> String {
    plan(3)
}

fn start(text: &str) -> String {
    text.chars().take(200).collect()
}

fn model_usage(new_input: u64, output: u64, cache_reads: u64, created: u64, cost: f64) -> Value {
    let usage = json!({
        "inputTokens": new_input,
        "outputTokens": output,
        "cacheReadInputTokens": cache_reads,
        "cacheCreationInputTokens": created,
        "costUSD": cost,
    });
    json!({"claude-sonnet-5-5": usage})
}

struct Checks {
    sandbox: Sandbox,
    marker: PathBuf,
    repo: PathBuf,
    memory: PathBuf,
}

impl Checks {
    fn new() -> Checks {
        let sandbox = Sandbox::new();
        let marker = sandbox.tmp.join("tests-ran");
        let files = [("README.md", "demo\n"), ("Makefile", &makefile(&marker, 0, 0))];
        let repo = sandbox.make_repo("repo", &files);
        let memory = repo.join(".claude-shield");
        sandbox.write_config(&json!({"run": {"final_review": false}}));
        Checks { sandbox, marker, repo, memory }
    }

    fn start_plan(&self, text: &str) {
        write(&self.memory.join("PLAN.md"), text);
    }

    fn set_makefile(&self, exit_code: i32, lines: usize) {
        write(&self.repo.join("Makefile"), &makefile(&self.marker, exit_code, lines));
        self.sandbox.git(&self.repo, &["commit", "-q", "-am", "makefile"]);
    }

    fn history_text(&self) -> String {
        let mut copies = Vec::new();
        for entry in fs::read_dir(self.memory.join("history")).unwrap() {
            copies.push(entry.unwrap().path());
        }
        copies.sort();
        read(copies.last().unwrap())
    }

    fn go(&self, answers: &str) -> Output {
        self.sandbox.cli_with(&self.repo, &["go"], answers, &[])
    }

    fn run_cli(&self, args: &[&str]) -> Output {
        self.sandbox.cli_in(&self.repo, args)
    }

    fn prompts(&self) -> Vec<String> {
        self.sandbox.fake_calls().iter().map(FakeCall::prompt).collect()
    }
}

fn process_ends(pid: i32, wait: Duration) -> bool {
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        if !alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

mod tests_between_sessions_test {
    use super::*;

    fn handoff_then_done() -> Vec<Value> {
        vec![
            json!({"write": {"calc.py": "x = 1\n", ".claude-shield/HANDOFF.md": "# Handoff\n", ".claude-shield/PLAN.md": plan(1)}, "result": "handed off"}),
            json!({"write": {".claude-shield/PLAN.md": done_plan()}, "delete": [".claude-shield/HANDOFF.md"], "result": "SHIELD_DONE"}),
        ]
    }

    fn one_step_then_done() -> Vec<Value> {
        vec![
            json!({"write": {"calc.py": "x = 1\n", ".claude-shield/PLAN.md": plan(1)}, "result": "one step"}),
            json!({"write": {".claude-shield/PLAN.md": done_plan()}, "result": "SHIELD_DONE"}),
        ]
    }

    fn done_in_one() -> Value {
        json!({"write": {"calc.py": "x = 1\n", ".claude-shield/PLAN.md": done_plan()}, "result": "SHIELD_DONE"})
    }

    #[test]
    fn a_handoff_gets_the_test_result_and_an_unchanged_repo_is_not_tested_again() {
        let case = Checks::new();
        case.start_plan(&plan(0));
        case.sandbox.install_fake_claude(&handoff_then_done());
        let result = case.go("");
        assert_eq!(result.code, 0, "{}", result.both());
        assert!(case.history_text().contains(TEST_LINE));
        assert_eq!(runs_of(&case.marker), 1);
        assert!(!case.memory.join("tmp").join("tests.log").exists());
    }

    #[test]
    fn a_failing_suite_keeps_its_last_40_lines_out_of_the_handoff() {
        let case = Checks::new();
        case.set_makefile(1, 100);
        case.start_plan(&plan(0));
        case.sandbox.install_fake_claude(&handoff_then_done());
        let result = case.go("");
        let handoff = case.history_text();
        assert!(handoff.contains("- Tests (`make -s test`): exit 2, last 40 lines in .claude-shield/tmp/tests.log."));
        assert!(!handoff.contains("line 99"));
        let log = read(&case.memory.join("tmp").join("tests.log"));
        let log_lines: Vec<&str> = log.lines().collect();
        assert_eq!(log_lines.len(), 40);
        assert!(log_lines.contains(&"line 100"));
        assert!(!log_lines.contains(&"line 50"));
        assert!(result.stdout.contains("but tests fail"));
    }

    #[test]
    fn a_session_that_only_ticks_the_plan_runs_no_tests() {
        let case = Checks::new();
        case.start_plan(&plan(0));
        case.sandbox.install_fake_claude(&[
            json!({"write": {".claude-shield/HANDOFF.md": "# Handoff\n", ".claude-shield/PLAN.md": plan(1)}, "result": "handed off"}),
            json!({"write": {".claude-shield/PLAN.md": done_plan()}, "delete": [".claude-shield/HANDOFF.md"], "result": "SHIELD_DONE"}),
        ]);
        case.go("");
        assert_eq!(runs_of(&case.marker), 0);
        assert!(!case.history_text().contains("- Tests"));
    }

    #[test]
    fn the_continue_prompt_carries_the_line() {
        let case = Checks::new();
        case.start_plan(&plan(0));
        case.sandbox.install_fake_claude(&one_step_then_done());
        case.go("");
        assert!(case.prompts()[1].contains(TEST_LINE));
    }

    #[test]
    fn red_tests_left_after_two_repairs_are_said_and_open_the_review_input() {
        let case = Checks::new();
        case.set_makefile(1, 0);
        case.sandbox.write_config(&json!({}));
        case.start_plan(&plan(0));
        case.sandbox.install_fake_claude(&[
            json!({"write": {"calc.py": "x = 1\n", ".claude-shield/PLAN.md": done_plan()}, "result": "SHIELD_DONE"}),
            json!({"result": "SHIELD_DONE"}),
            json!({"result": "SHIELD_DONE"}),
            json!({"result": "no bugs"}),
        ]);
        let result = case.go("");
        assert!(result.stdout.contains("but tests fail after 2 repair sessions"));
        let review = &case.sandbox.fake_calls()[3];
        assert!(review.stdin.starts_with("- Tests (`make -s test`): exit 2"), "{}", start(&review.stdin));
    }

    #[test]
    fn the_command_gets_ci_and_a_closed_stdin() {
        let case = Checks::new();
        case.start_plan(&plan(0));
        case.sandbox.install_fake_claude(&[done_in_one()]);
        case.go("data\n");
        let recorded = read(&case.marker);
        let lines: Vec<&str> = recorded.lines().collect();
        assert_eq!(lines, ["CI=1", "stdin closed"]);
    }

    #[test]
    fn switched_off_runs_nothing() {
        let case = Checks::new();
        case.sandbox.write_config(&json!({"run": {"final_review": false, "tests_between_sessions": false}}));
        case.start_plan(&plan(0));
        case.sandbox.install_fake_claude(&[done_in_one()]);
        let result = case.go("");
        assert_eq!(runs_of(&case.marker), 0);
        assert!(!result.stdout.contains("- Tests"));
    }

    #[test]
    fn ctrl_c_stops_the_test_command() {
        let case = Checks::new();
        let pid_file = case.sandbox.tmp.join("sleep.pid");
        let recipe = format!("test:\n\t@sleep 30 & echo $$! > {}; wait\n", pid_file.display());
        write(&case.repo.join("Makefile"), &recipe);
        case.sandbox.git(&case.repo, &["commit", "-q", "-am", "slow tests"]);
        case.start_plan(&plan(0));
        case.sandbox.install_fake_claude(&[done_in_one()]);
        let process = case.sandbox.start_cli(&case.repo, &["go"]);
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut written = String::new();
        while written.trim().is_empty() {
            assert!(Instant::now() < deadline, "the test command never started");
            std::thread::sleep(Duration::from_millis(50));
            written = fs::read_to_string(&pid_file).unwrap_or_default();
        }
        unsafe {
            libc::kill(process.id() as i32, libc::SIGINT);
        }
        let result = finish(process, "", Duration::from_secs(20));
        assert_eq!(result.code, 130);
        let sleeper: i32 = read(&pid_file).trim().parse().unwrap();
        assert!(process_ends(sleeper, Duration::from_secs(3)), "the test command outlived Ctrl-C");
    }
}

mod repair_test {
    use super::*;

    #[test]
    fn a_repair_session_gets_the_red_lines_and_can_turn_them_green() {
        let case = Checks::new();
        case.set_makefile(1, 0);
        case.start_plan(&plan(0));
        case.sandbox.install_fake_claude(&[
            json!({"write": {"calc.py": "x = 1\n", ".claude-shield/PLAN.md": done_plan()}, "result": "SHIELD_DONE"}),
            json!({"write": {"Makefile": makefile(&case.marker, 0, 0)}, "result": "Fixed the test target.\nSHIELD_DONE"}),
        ]);
        let result = case.go("");
        assert_eq!(result.code, 0, "{}", result.both());
        let prompts = case.prompts();
        assert_eq!(prompts.len(), 2);
        assert!(prompts[1].starts_with(REPAIR_START), "{}", start(&prompts[1]));
        assert!(prompts[1].contains(RED_LINE));
        assert!(prompts[1].contains("Never weaken"));
        assert!(result.stdout.contains("Tests fail after session 1: starting repair 1 of 2."));
        assert!(result.stdout.contains("Result: done in 2 build sessions."));
        let after_result = result.stdout.split("Result:").nth(1).unwrap();
        assert!(!after_result.contains("tests fail"));
        assert_eq!(runs_of(&case.marker), 2);
    }

    #[test]
    fn two_repairs_go_past_the_session_limit_and_then_end_red() {
        let case = Checks::new();
        case.set_makefile(1, 0);
        case.sandbox.write_config(&json!({"run": {"final_review": false, "max_rotations": 0}}));
        case.start_plan(&plan(0));
        case.sandbox.install_fake_claude(&[
            json!({"write": {"calc.py": "x = 1\n", ".claude-shield/PLAN.md": done_plan()}, "result": "SHIELD_DONE"}),
            json!({"result": "SHIELD_DONE"}),
        ]);
        let result = case.go("");
        assert_eq!(result.code, 0, "{}", result.both());
        assert_eq!(case.sandbox.fake_calls().len(), 3);
        assert_eq!(runs_of(&case.marker), 1);
        assert!(result.stdout.contains("Result: done in 3 build sessions, but tests fail after 2 repair sessions."));
        assert!(result.stdout.contains("- build session 3 (repair 2):"));
    }

    #[test]
    fn switched_off_tests_get_no_repair() {
        let case = Checks::new();
        case.set_makefile(1, 0);
        case.sandbox.write_config(&json!({"run": {"final_review": false, "tests_between_sessions": false}}));
        case.start_plan(&plan(0));
        case.sandbox.install_fake_claude(&[
            json!({"write": {"calc.py": "x = 1\n", ".claude-shield/PLAN.md": done_plan()}, "result": "SHIELD_DONE"}),
        ]);
        case.go("");
        assert_eq!(case.sandbox.fake_calls().len(), 1);
    }
}

mod workspace_checks_test {
    use super::*;

    #[test]
    fn only_the_repo_the_session_changed_is_tested() {
        let sandbox = Sandbox::new();
        let api_marker = sandbox.tmp.join("api-ran");
        let web_marker = sandbox.tmp.join("web-ran");
        sandbox.make_repo("work/api", &[("Makefile", &makefile(&api_marker, 0, 0))]);
        let web = sandbox.make_repo("work/web", &[("Makefile", &makefile(&web_marker, 0, 0))]);
        write(&web.join("notes.txt"), "left dirty before the run\n");
        let root = sandbox.tmp.join("work");
        write(&root.join(".claude-shield").join("PLAN.md"), &plan(0));
        sandbox.write_config(&json!({"run": {"final_review": false}}));
        sandbox.install_fake_claude(&[
            json!({"write": {"api/calc.py": "x = 1\n", ".claude-shield/PLAN.md": done_plan()}, "result": "SHIELD_DONE"}),
        ]);
        let result = sandbox.cli_in(&root, &["go"]);
        assert_eq!(result.code, 0, "{}", result.both());
        assert!(result.stdout.contains("- Tests in api/ (`make -s test`): exit 0."));
        assert_eq!(runs_of(&api_marker), 1);
        assert_eq!(runs_of(&web_marker), 0);
    }
}

mod allowed_checks_test {
    use super::*;

    fn run_full_cycle(case: &Checks) -> Vec<FakeCall> {
        case.sandbox.install_fake_claude(&[
            json!({"write": {".claude-shield/PLAN.md": plan(0)}, "result": "plan"}),
            json!({"result": "review"}),
            json!({"write": {".claude-shield/PLAN.md": done_plan()}, "result": "SHIELD_DONE"}),
        ]);
        let result = case.run_cli(&["run", "--yes", "add a search page with filters"]);
        assert_eq!(result.code, 0, "{}", result.both());
        case.sandbox.fake_calls()
    }

    #[test]
    fn build_sessions_get_the_detected_commands() {
        let case = Checks::new();
        case.sandbox.write_config(&json!({"run": {"final_review": false, "allowed_checks": true}}));
        let calls = run_full_cycle(&case);
        let [plan_call, review_call, build_call] = &calls[..] else {
            panic!("expected 3 calls, got {}", calls.len());
        };
        assert_eq!(build_call.arg_after("--allowedTools"), "Bash(make -s test)");
        assert!(!plan_call.has("--allowedTools"));
        assert!(!review_call.has("--allowedTools"));
    }

    #[test]
    fn off_by_default() {
        let case = Checks::new();
        for call in run_full_cycle(&case) {
            assert!(!call.has("--allowedTools"));
        }
    }
}

mod small_plan_test {
    use super::*;

    fn small_case() -> Checks {
        let case = Checks::new();
        case.sandbox.write_config(&json!({}));
        case
    }

    #[test]
    fn a_two_step_plan_skips_the_plan_review_and_the_build_model_reviews() {
        let case = small_case();
        case.sandbox.install_fake_claude(&[
            json!({"write": {".claude-shield/PLAN.md": plan_with(0, 2, "Add login")}, "result": "plan"}),
            json!({"write": {"calc.py": "x = 1\n", ".claude-shield/PLAN.md": plan_with(2, 2, "Add login")}, "result": "SHIELD_DONE"}),
            json!({"result": "no bugs"}),
        ]);
        let result = case.run_cli(&["run", "--yes", "add a search page with filters"]);
        assert_eq!(result.code, 0, "{}", result.both());
        let calls = case.sandbox.fake_calls();
        assert_eq!(calls.len(), 3);
        let reviewed_plan = calls.iter().any(|call| call.prompt().starts_with("Review .claude-shield/PLAN.md"));
        assert!(!reviewed_plan);
        assert_eq!(calls[2].model(), "sonnet");
    }

    #[test]
    fn go_with_a_one_step_plan_reviews_with_the_build_model() {
        let case = small_case();
        case.start_plan(&plan_with(0, 1, "Add login"));
        case.sandbox.install_fake_claude(&[
            json!({"write": {"calc.py": "x = 1\n", ".claude-shield/PLAN.md": plan_with(1, 1, "Add login")}, "result": "SHIELD_DONE"}),
            json!({"result": "no bugs"}),
        ]);
        case.go("");
        assert_eq!(case.sandbox.fake_calls()[1].model(), "sonnet");
    }

    #[test]
    fn a_plan_without_steps_keeps_both_reviews() {
        let case = small_case();
        case.sandbox.install_fake_claude(&[
            json!({"result": "plan"}),
            json!({"result": "review"}),
            json!({"write": {"calc.py": "x = 1\n"}, "result": "SHIELD_DONE"}),
            json!({"result": "no bugs"}),
        ]);
        case.run_cli(&["run", "--yes", "add a search page with filters"]);
        let calls = case.sandbox.fake_calls();
        assert_eq!(calls.len(), 4);
        assert_eq!(calls[1].model(), "opus");
        assert_eq!(calls[3].model(), "opus");
    }

    #[test]
    fn a_plan_with_its_tests_step_ticked_and_two_steps_left_is_small() {
        let case = small_case();
        case.sandbox.install_fake_claude(&[
            json!({"write": {".claude-shield/PLAN.md": plan_with(1, 3, "Add login")}, "result": "plan"}),
            json!({"write": {"calc.py": "x = 1\n", ".claude-shield/PLAN.md": plan_with(3, 3, "Add login")}, "result": "SHIELD_DONE"}),
            json!({"result": "no bugs"}),
        ]);
        let result = case.run_cli(&["run", "--yes", "add a search page with filters"]);
        assert_eq!(result.code, 0, "{}", result.both());
        let calls = case.sandbox.fake_calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[2].model(), "sonnet");
    }

    #[test]
    fn resume_keeps_the_strong_final_review() {
        let case = small_case();
        case.start_plan(&plan_with(1, 2, "Add login"));
        case.sandbox.install_fake_claude(&[
            json!({"write": {"calc.py": "x = 1\n", ".claude-shield/PLAN.md": plan_with(2, 2, "Add login")}, "result": "SHIELD_DONE"}),
            json!({"result": "no bugs"}),
        ]);
        let result = case.run_cli(&["resume"]);
        assert_eq!(result.code, 0, "{}", result.both());
        assert_eq!(case.sandbox.fake_calls()[1].model(), "opus");
    }
}

mod child_advisor_test {
    use super::*;

    #[test]
    fn every_child_session_gets_an_empty_advisor() {
        let case = Checks::new();
        case.sandbox.write_config(&json!({}));
        case.sandbox.install_fake_claude(&[
            json!({"write": {".claude-shield/PLAN.md": plan_with(0, 3, "Add login")}, "result": "plan"}),
            json!({"result": "review"}),
            json!({"write": {"calc.py": "x = 1\n", ".claude-shield/PLAN.md": plan_with(3, 3, "Add login")}, "result": "SHIELD_DONE"}),
            json!({"result": "no bugs"}),
        ]);
        let result = case.run_cli(&["run", "--yes", "add a search page with filters"]);
        assert_eq!(result.code, 0, "{}", result.both());
        let calls = case.sandbox.fake_calls();
        assert_eq!(calls.len(), 4);
        for call in &calls {
            assert_eq!(call.settings()["advisorModel"], "");
        }
    }
}

mod cost_summary_test {
    use super::*;

    #[test]
    fn each_session_shows_new_tokens_cache_reads_and_cost() {
        let case = Checks::new();
        let step = json!({"result": "done", "model_usage": model_usage(2000, 1000, 44000, 9000, 1.68), "cost": 1.68});
        case.sandbox.install_fake_claude(&[step]);
        let result = case.run_cli(&["quick", "fix the typo"]);
        assert!(result.stdout.contains("- quick: 12k new, 44k cache reads, $1.68"), "{}", result.stdout);
        assert!(result.stdout.contains("Total: 12k new, 44k cache reads, $1.68 at API prices."));
        let runs = case.memory.join("runs");
        let mut entries = fs::read_dir(runs).unwrap();
        let log_file = entries.next().unwrap().unwrap().path();
        let log = read_json(&log_file);
        assert_eq!(log["calls"][0]["new_tokens"], 12000);
        assert_eq!(log["calls"][0]["cache_reads"], 44000);
    }

    #[test]
    fn usage_is_the_fallback_without_model_usage() {
        let case = Checks::new();
        case.sandbox.install_fake_claude(&[json!({"result": "done"})]);
        let result = case.run_cli(&["quick", "fix the typo"]);
        assert!(result.stdout.contains("- quick: 60 new, 1k cache reads, $0.01"), "{}", result.stdout);
    }

    #[test]
    fn a_resumed_call_counts_only_its_own_spend() {
        let case = Checks::new();
        case.sandbox.write_config(&json!({"run": {"plan_review": false, "final_review": false}}));
        case.sandbox.install_fake_claude(&[
            json!({"write": {".claude-shield/PLAN.md": plan(0)}, "result": "plan", "model_usage": model_usage(1000, 1000, 10000, 0, 1.0), "cost": 1.0}),
            json!({"result": "plan v2", "model_usage": model_usage(1500, 1500, 16000, 0, 1.5), "cost": 1.5}),
            json!({"write": {".claude-shield/PLAN.md": done_plan()}, "result": "SHIELD_DONE", "model_usage": model_usage(0, 0, 0, 0, 0.25), "cost": 0.25}),
        ]);
        let result = case.sandbox.cli_with(&case.repo, &["run", "add a search page with filters"], "shorter steps\ngo\n", &[]);
        assert_eq!(result.code, 0, "{}", result.both());
        assert_eq!(case.sandbox.fake_calls()[1].arg_after("--resume"), "sess-0");
        assert!(result.stdout.contains("- plan update: 1k new, 6k cache reads, $0.50"), "{}", result.stdout);
        assert!(result.stdout.contains("Total: 3k new, 16k cache reads, $1.75 at API prices."), "{}", result.stdout);
    }
}

mod per_call_data_test {
    use super::*;

    fn only_log(case: &Checks) -> Value {
        let mut entries = fs::read_dir(case.memory.join("runs")).unwrap();
        let log_file = entries.next().unwrap().unwrap().path();
        read_json(&log_file)
    }

    fn step_with_models() -> Value {
        let usage = json!({
            "inputTokens": 2,
            "outputTokens": 4,
            "cacheReadInputTokens": 100,
            "cacheCreationInputTokens": 50,
            "cacheCreationEphemeral5mInputTokens": 10,
            "cacheCreationEphemeral1hInputTokens": 40,
            "costUSD": 0.25,
            "contextWindow": 1000000,
        });
        json!({"result": "done", "num_turns": 7, "modelUsage": {"claude-sonnet-5-5": usage}})
    }

    #[test]
    fn the_run_log_has_turns_models_and_the_hook_baseline() {
        let case = Checks::new();
        let state_dir = case.sandbox.home.join(".claude-shield").join("state").join("sessions");
        fs::create_dir_all(&state_dir).unwrap();
        fs::write(state_dir.join("sess-0.json"), r#"{"baseline": 4321}"#).unwrap();
        case.sandbox.install_fake_claude(&[step_with_models()]);
        case.run_cli(&["quick", "fix the typo"]);
        let call = &only_log(&case)["calls"][0];
        assert_eq!(call["turns"], 7);
        assert_eq!(call["start_tokens"], 4321);
        let model = &call["models"]["claude-sonnet-5-5"];
        assert_eq!(model["input"], 2);
        assert_eq!(model["output"], 4);
        assert_eq!(model["cache_write_5m"], 10);
        assert_eq!(model["cache_write_1h"], 40);
        assert_eq!(model["cache_read"], 100);
        assert_eq!(model["cost"], 0.25);
        assert_eq!(model["context_window"], 1000000);
    }

    /// Writes the transcript of the fake session sess-0 and the hook state that names it, as the
    /// SessionStart hook does.
    fn write_session_transcript(case: &Checks, lines: &[Value]) {
        let transcript = case.sandbox.home.join("sess-0.jsonl");
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        fs::write(&transcript, text).unwrap();
        let state_dir = case.sandbox.home.join(".claude-shield").join("state").join("sessions");
        fs::create_dir_all(&state_dir).unwrap();
        let state = json!({"transcript": transcript.to_string_lossy()});
        fs::write(state_dir.join("sess-0.json"), state.to_string()).unwrap();
    }

    /// num_turns counts each tool result; the run log counts the requests of the session's
    /// transcript, which the hook named at SessionStart.
    #[test]
    fn turns_are_the_requests_of_the_session_transcript() {
        let case = Checks::new();
        let lines = [
            json!({"type": "user", "message": {"role": "user"}}),
            json!({"type": "assistant", "message": {"id": "msg_1", "model": "claude-sonnet-5-5"}}),
            json!({"type": "assistant", "message": {"id": "msg_1", "model": "claude-sonnet-5-5"}}),
            json!({"type": "assistant", "message": {"id": "msg_2", "model": "claude-sonnet-5-5"}}),
        ];
        write_session_transcript(&case, &lines);
        case.sandbox.install_fake_claude(&[step_with_models()]);
        case.run_cli(&["quick", "fix the typo"]);
        let call = &only_log(&case)["calls"][0];
        assert_eq!(call["turns"], 2);
    }

    /// The result's usage adds up every request of the call (a real plan: 296,623 tokens for a
    /// last request of 43,622). The run log keeps the context of the session's last request, which
    /// the savings estimate takes as the session's size.
    #[test]
    fn tokens_are_the_last_request_of_the_session_transcript() {
        let case = Checks::new();
        let first = json!({"input_tokens": 5, "cache_read_input_tokens": 20_000, "output_tokens": 100});
        let last = json!({"input_tokens": 5, "cache_read_input_tokens": 40_000, "output_tokens": 100});
        let lines = [
            json!({"type": "assistant", "message": {"id": "msg_1", "model": "claude-sonnet-5-5", "usage": first}}),
            json!({"type": "assistant", "message": {"id": "msg_2", "model": "claude-sonnet-5-5", "usage": last}}),
        ];
        write_session_transcript(&case, &lines);
        let mut step = step_with_models();
        step["usage"] = json!({"input_tokens": 10, "cache_read_input_tokens": 60_000, "output_tokens": 200});
        case.sandbox.install_fake_claude(&[step]);
        case.run_cli(&["quick", "fix the typo"]);
        let call = &only_log(&case)["calls"][0];
        assert_eq!(call["tokens"], 40_105);
    }

    /// Without the hook's state there is no transcript, so the session's size is unknown: 0, never
    /// the result's sum over every request.
    #[test]
    fn start_tokens_is_null_without_a_state_file() {
        let case = Checks::new();
        case.sandbox.install_fake_claude(&[step_with_models()]);
        case.run_cli(&["quick", "fix the typo"]);
        let call = &only_log(&case)["calls"][0];
        assert!(call["start_tokens"].is_null());
        assert_eq!(call["turns"], 7);
        assert_eq!(call["tokens"], 0);
    }
}

mod savings_block_test {
    use super::*;

    fn haiku_step() -> Value {
        let usage = json!({"inputTokens": 1_000_000, "outputTokens": 0, "costUSD": 0.1, "contextWindow": 1_000_000});
        json!({"result": "done", "num_turns": 3, "cost": 0.1, "modelUsage": {"claude-haiku-5-5": usage}})
    }

    #[test]
    fn a_quick_step_on_haiku_saves_against_the_users_opus() {
        let case = Checks::new();
        let settings = case.sandbox.home.join(".claude").join("settings.json");
        write(&settings, &json!({"model": "opus"}).to_string());
        case.sandbox.install_fake_claude(&[haiku_step()]);
        let result = case.run_cli(&["quick", "fix the typo"]);
        let stdout = &result.stdout;
        let total_at = stdout.find("Total:").unwrap_or_else(|| panic!("{stdout}"));
        let saved_at = stdout.find("Saved about $3.90 of $4.00 (98%) on this run (estimate).").unwrap_or_else(|| panic!("{stdout}"));
        assert!(total_at < saved_at, "{stdout}");
        assert!(stdout.contains("- Cheaper models: $3.90, steps on haiku instead of opus (same tokens, at a lower price)."), "{stdout}");
        assert!(stdout.contains("How it is counted: claude-shield savings --explain"), "{stdout}");
        let ledger = read(&case.sandbox.home.join(".claude-shield").join("savings.jsonl"));
        let lines: Vec<&str> = ledger.lines().collect();
        assert_eq!(lines.len(), 1, "{ledger}");
        let line: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(line["spent"], json!(0.1));
        assert!((line["cheaper_models"].as_f64().unwrap() - 3.9).abs() < 1e-9, "{line}");
    }

    #[test]
    fn without_a_model_of_the_user_the_cheaper_models_are_not_estimated() {
        let case = Checks::new();
        case.sandbox.install_fake_claude(&[haiku_step()]);
        let result = case.run_cli(&["quick", "fix the typo"]);
        assert!(result.stdout.contains("No saving on this run (estimate)."), "{}", result.stdout);
        assert!(result.stdout.contains("- Cheaper models: not estimated: your Claude Code model is not set"), "{}", result.stdout);
    }

    #[test]
    fn a_ledger_that_cannot_be_written_does_not_fail_the_run() {
        let case = Checks::new();
        case.sandbox.write_config(&json!({"run": {"plan_review": false, "final_review": false}}));
        let ledger = case.sandbox.home.join(".claude-shield").join("savings.jsonl");
        fs::create_dir_all(&ledger).unwrap();
        case.sandbox.install_fake_claude(&[
            json!({"write": {".claude-shield/PLAN.md": plan(0)}, "result": "plan"}),
            json!({"write": {".claude-shield/PLAN.md": done_plan()}, "result": "SHIELD_DONE"}),
        ]);
        let result = case.sandbox.cli_with(&case.repo, &["run", "add a search page with filters"], "go\n", &[]);
        assert_eq!(result.code, 0, "{}", result.both());
        assert!(result.stdout.contains("Savings not added to the ledger: "), "{}", result.stdout);
        let mut entries = fs::read_dir(case.memory.join("runs")).unwrap();
        let log_file = entries.next().unwrap().unwrap().path();
        assert_eq!(read_json(&log_file)["outcome"], "done");
    }
}
