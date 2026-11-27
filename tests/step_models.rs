//! Step levels: each plan step is marked [simple], [normal] or [hard], and each build session runs
//! on the model of the steps it does, one level up for each repair session after red tests.

mod common;

use std::path::PathBuf;

use common::*;
use serde_json::{json, Value};

const BOUND_START: &str = "This session runs on";

/// A plan with one step per level; None leaves the step unmarked.
fn marked_plan(levels: &[Option<&str>], ticked: usize) -> String {
    let mut lines = vec!["# Add login".to_string(), String::new(), "## Steps".to_string()];
    for (index, level) in levels.iter().enumerate() {
        let number = index + 1;
        let mut boxed = " ";
        if number <= ticked {
            boxed = "x";
        }
        let mut mark = String::new();
        if let Some(level) = level {
            mark = format!("[{level}] ");
        }
        lines.push(format!("- [{boxed}] {number}. {mark}step {number}"));
    }
    format!("{}\n", lines.join("\n"))
}

fn session(levels: &[Option<&str>], ticked: usize, result: &str) -> Value {
    let files = json!({"calc.py": format!("x = {ticked}\n"), ".claude-shield/PLAN.md": marked_plan(levels, ticked)});
    json!({"write": files, "result": result})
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
        let makefile_text = makefile(&marker, 0, 0);
        let repo = sandbox.make_repo("repo", &[("README.md", "demo\n"), ("Makefile", &makefile_text)]);
        let memory = repo.join(".claude-shield");
        sandbox.write_config(&json!({"run": {"final_review": false}}));
        Checks {
            sandbox,
            marker,
            repo,
            memory,
        }
    }

    fn start_plan(&self, text: &str) {
        write(&self.memory.join("PLAN.md"), text);
    }

    fn set_makefile(&self, exit_code: i32) {
        write(&self.repo.join("Makefile"), &makefile(&self.marker, exit_code, 0));
        self.sandbox.git(&self.repo, &["commit", "-q", "-am", "makefile"]);
    }

    fn go(&self) -> Output {
        self.sandbox.cli_in(&self.repo, &["go"])
    }

    fn models(&self) -> Vec<String> {
        self.sandbox.fake_calls().iter().map(FakeCall::model).collect()
    }

    fn efforts(&self) -> Vec<String> {
        self.sandbox.fake_calls().iter().map(FakeCall::effort).collect()
    }

    fn prompts(&self) -> Vec<String> {
        self.sandbox.fake_calls().iter().map(FakeCall::prompt).collect()
    }
}

fn names(models: &[&str]) -> Vec<String> {
    models.iter().map(|name| name.to_string()).collect()
}

mod level_test {
    use super::*;

    #[test]
    fn each_level_runs_on_its_model() {
        let case = Checks::new();
        let levels = [Some("simple"), Some("simple"), Some("hard"), None];
        case.start_plan(&marked_plan(&levels, 0));
        case.sandbox.install_fake_claude(&[
            session(&levels, 2, "Steps 1 and 2 done."),
            session(&levels, 3, "Step 3 done."),
            session(&levels, 4, "SHIELD_DONE"),
        ]);
        let result = case.go();
        assert_eq!(result.code, 0, "{}", result.both());
        assert_eq!(case.models(), names(&["haiku", "opus", "sonnet"]));
        assert_eq!(case.efforts(), names(&["low", "high", "medium"]));
        let prompts = case.prompts();
        assert!(prompts[0].contains("do only steps 1, 2"), "{}", prompts[0]);
        assert!(prompts[1].contains("do only step 3,"), "{}", prompts[1]);
        assert!(!prompts[2].contains(BOUND_START), "{}", prompts[2]);
        assert!(result.stdout.contains("Session 1 on haiku: steps 1, 2 (simple)."), "{}", result.stdout);
        assert!(result.stdout.contains("Session 2 on opus: step 3 (hard)."), "{}", result.stdout);
        assert!(result.stdout.contains("Result: done in 3 build sessions."), "{}", result.stdout);
    }

    #[test]
    fn a_bounded_session_that_says_done_too_early_does_not_end_the_build() {
        let case = Checks::new();
        let levels = [Some("simple"), Some("simple"), Some("hard")];
        case.start_plan(&marked_plan(&levels, 0));
        case.sandbox.install_fake_claude(&[session(&levels, 2, "SHIELD_DONE"), session(&levels, 3, "SHIELD_DONE")]);
        let result = case.go();
        assert_eq!(result.code, 0, "{}", result.both());
        assert_eq!(case.models(), names(&["haiku", "opus"]));
        let first_prompt = case.prompts()[0].clone();
        let (_, bounded) = first_prompt.split_once(BOUND_START).unwrap();
        assert!(bounded.contains("SHIELD_DONE"), "{bounded}");
        assert!(result.stdout.contains("Result: done in 2 build sessions."), "{}", result.stdout);
    }

    #[test]
    fn red_tests_before_done_keep_the_step_level() {
        let case = Checks::new();
        case.set_makefile(1);
        let levels = [Some("simple"), Some("normal")];
        case.start_plan(&marked_plan(&levels, 0));
        case.sandbox.install_fake_claude(&[
            session(&levels, 1, "Step 1 done."),
            session(&levels, 2, "SHIELD_DONE"),
            json!({"result": "SHIELD_DONE"}),
        ]);
        let result = case.go();
        assert_eq!(result.code, 0, "{}", result.both());
        assert_eq!(case.models(), names(&["haiku", "sonnet", "opus", "opus"]));
    }

    #[test]
    fn an_unmarked_plan_runs_as_today() {
        let case = Checks::new();
        case.start_plan(&plan(0));
        let files = json!({"calc.py": "x = 1\n", ".claude-shield/PLAN.md": plan(3)});
        case.sandbox.install_fake_claude(&[json!({"write": files, "result": "SHIELD_DONE"})]);
        let result = case.go();
        assert_eq!(result.code, 0, "{}", result.both());
        assert_eq!(case.models(), names(&["sonnet"]));
        assert_eq!(case.efforts(), names(&["medium"]));
        assert!(!case.prompts()[0].contains(BOUND_START));
        assert!(!result.stdout.contains("Session 1 on"), "{}", result.stdout);
    }
}

mod repair_level_test {
    use super::*;

    fn red_run(level: &str) -> (Checks, Output) {
        let case = Checks::new();
        case.set_makefile(1);
        let levels = [Some(level), Some(level), Some(level)];
        case.start_plan(&marked_plan(&levels, 0));
        case.sandbox.install_fake_claude(&[session(&levels, 3, "SHIELD_DONE"), json!({"result": "SHIELD_DONE"})]);
        let result = case.go();
        assert_eq!(result.code, 0, "{}", result.both());
        assert_eq!(case.sandbox.fake_calls().len(), 3);
        (case, result)
    }

    #[test]
    fn each_repair_climbs_one_level() {
        let (case, result) = red_run("simple");
        assert_eq!(case.models(), names(&["haiku", "sonnet", "opus"]));
        assert!(result.stdout.contains("Session 2 on sonnet: repair 1 of 2."), "{}", result.stdout);
        assert!(result.stdout.contains("Session 3 on opus: repair 2 of 2."), "{}", result.stdout);
    }

    #[test]
    fn a_hard_plan_repairs_on_the_hard_model() {
        let (case, _) = red_run("hard");
        assert_eq!(case.models(), names(&["opus", "opus", "opus"]));
    }
}

mod plan_prompt_test {
    use super::*;

    #[test]
    fn the_plan_prompt_asks_for_the_marks() {
        let case = Checks::new();
        case.sandbox.install_fake_claude(&[
            json!({"write": {".claude-shield/PLAN.md": plan(0)}, "result": "plan"}),
            json!({"result": "review"}),
            json!({"write": {".claude-shield/PLAN.md": plan(3)}, "result": "SHIELD_DONE"}),
        ]);
        let result = case.sandbox.cli_in(&case.repo, &["run", "--yes", "add a search page with filters"]);
        assert_eq!(result.code, 0, "{}", result.both());
        let plan_prompt = case.prompts()[0].clone();
        for mark in ["[simple]", "[normal]", "[hard]"] {
            assert!(plan_prompt.contains(mark), "{mark} missing from the plan prompt");
        }
    }
}
