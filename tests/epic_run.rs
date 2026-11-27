//! `claude-shield epic --run`: the open tasks of EPIC.md's `## Tasks` section, one after another.

mod common;

use std::path::PathBuf;

use common::*;
use serde_json::{json, Value};

const CART: &str = "add the cart page and its tests";
const BASKET: &str = "rename cart to basket";
const FOOTER: &str = "add a footer with links and a test";
const FINAL_REVIEW_START: &str = "Review the changes below";

fn plan_step(ticked: usize, title: &str) -> Value {
    json!({"write": {".claude-shield/PLAN.md": plan_with(ticked, 1, title)}, "result": "Plan ready."})
}

fn build_step(file_name: &str, title: &str) -> Value {
    json!({
        "write": {file_name: "export const done = true;\n", ".claude-shield/PLAN.md": plan_with(1, 1, title)},
        "append": {".claude-shield/DECISIONS.md": format!("- built {file_name}\n")},
        "result": "SHIELD_DONE",
    })
}

fn quick_step() -> Value {
    json!({"write": {"src/basket.js": "export const basket = [];\n"}, "result": "Renamed cart to basket."})
}

fn review_step() -> Value {
    json!({"result": "No bugs found."})
}

fn start(text: &str) -> String {
    text.chars().take(200).collect()
}

struct Epic {
    sandbox: Sandbox,
    marker: PathBuf,
    repo: PathBuf,
    memory: PathBuf,
    epic: PathBuf,
}

impl Epic {
    fn new() -> Epic {
        let sandbox = Sandbox::new();
        let marker = sandbox.tmp.join("tests-ran");
        let repo = sandbox.make_repo("repo", &[("README.md", "shop\n")]);
        let memory = repo.join(".claude-shield");
        let epic = memory.join("EPIC.md");
        Epic {
            sandbox,
            marker,
            repo,
            memory,
            epic,
        }
    }

    /// The epic with a red `make -s test`, committed.
    fn with_red_tests() -> Epic {
        let case = Epic::new();
        write(&case.repo.join("Makefile"), &makefile(&case.marker, 1, 0));
        case.sandbox.git(&case.repo, &["add", "Makefile"]);
        case.sandbox.git(&case.repo, &["commit", "-q", "-m", "red makefile"]);
        case
    }

    fn turn_tests_green(&self) {
        write(&self.repo.join("Makefile"), &makefile(&self.marker, 0, 0));
        self.sandbox.git(&self.repo, &["commit", "-q", "-am", "green makefile"]);
    }

    fn shield(&self, args: &[&str]) -> Output {
        self.sandbox.cli_in(&self.repo, args)
    }

    fn shield_answering(&self, args: &[&str], answers: &str) -> Output {
        self.sandbox.cli_with(&self.repo, args, answers, &[])
    }

    fn open_epic(&self, tasks: &[&str]) {
        let opened = self.shield(&["epic", "ABC-1", "Cart", "revamp"]);
        assert_eq!(opened.code, 0, "{}", opened.both());
        self.add_tasks(tasks);
    }

    /// The user's own lines under `## Tasks`, after its hint line; a section of their own when
    /// the epic has none.
    fn add_tasks(&self, tasks: &[&str]) {
        let text = read(&self.epic);
        let mut block = String::new();
        for task in tasks {
            block.push_str(task);
            block.push('\n');
        }
        let updated = match text.split_once("## Tasks\n") {
            Some((head, tail)) => {
                let (hint, rest) = tail.split_once('\n').unwrap();
                format!("{head}## Tasks\n{hint}\n{block}{rest}")
            }
            None => text.replacen("## Finished tasks", &format!("## Tasks\n{block}\n## Finished tasks"), 1),
        };
        write(&self.epic, &updated);
    }

    fn section(&self, heading: &str) -> String {
        let text = read(&self.epic);
        let (_, after) = text.split_once(heading).unwrap();
        let section = after.split("\n## ").next().unwrap();
        section.to_string()
    }

    fn tasks_section(&self) -> String {
        self.section("## Tasks\n")
    }

    fn finished_section(&self) -> String {
        self.section("## Finished tasks\n")
    }

    fn prompts(&self) -> Vec<String> {
        self.sandbox.fake_calls().iter().map(FakeCall::prompt).collect()
    }

    fn prompts_with(&self, text: &str) -> usize {
        self.prompts().iter().filter(|prompt| prompt.contains(text)).count()
    }

    fn marker_file(&self) -> PathBuf {
        self.memory.join("EPIC_TASK.md")
    }
}

#[test]
fn open_tasks_run_in_order_get_ticked_and_one_review_ends_the_epic() {
    let case = Epic::new();
    let cart = format!("- [ ] {CART}");
    let basket = format!("- [ ] {BASKET}");
    case.open_epic(&["- [x] write the epic notes", &cart, &basket]);
    case.sandbox.install_fake_claude(&[
        plan_step(0, "Cart page"),
        build_step("src/cart.js", "Cart page"),
        quick_step(),
        review_step(),
    ]);
    let result = case.shield(&["epic", "--run", "--yes"]);
    assert_eq!(result.code, 0, "{}", result.both());
    let prompts = case.prompts();
    assert_eq!(prompts.len(), 4);
    assert!(prompts[0].contains(CART));
    assert!(prompts[2].starts_with(BASKET), "{}", start(&prompts[2]));
    assert!(prompts[3].starts_with(FINAL_REVIEW_START), "{}", start(&prompts[3]));
    assert_eq!(case.prompts_with(CART), 1);
    assert!(result.stdout.contains(&format!("Task 1 of 2: {CART}")));
    assert!(result.stdout.contains("Task 1 of 2 done in 1 build sessions."));
    assert!(result.stdout.contains("Task 2 of 2 done (quick mode)."));
    assert!(result.stdout.contains("Result: all 2 open tasks done."));
    assert!(result.stdout.contains("Epic total:"));
    assert!(result.stdout.contains("claude-shield epic --close"));
    let tasks = case.tasks_section();
    assert!(tasks.contains(&format!("- [x] {CART}")));
    assert!(tasks.contains(&format!("- [x] {BASKET}")));
    let open_lines = tasks.lines().filter(|line| line.starts_with("- [ ] ")).count();
    assert_eq!(open_lines, 0);
    let finished = case.finished_section();
    assert!(finished.contains(&format!("- [x] {CART} (archive/")));
    assert!(finished.contains(&format!("- [x] {BASKET} (archive/")));
    assert_eq!(count_entries(&case.memory.join("archive")), 2);
    assert!(read(&case.memory.join("DECISIONS.md")).contains("- built src/cart.js"));
    assert!(!case.marker_file().exists());
    assert!(!case.memory.join("PLAN.md").exists());
}

#[test]
fn a_plan_stopped_at_approval_is_built_on_restart_without_a_new_plan() {
    let case = Epic::new();
    let cart = format!("- [ ] {CART}");
    let basket = format!("- [ ] {BASKET}");
    case.open_epic(&[&cart, &basket]);
    case.sandbox.install_fake_claude(&[
        plan_step(0, "Cart page"),
        build_step("src/cart.js", "Cart page"),
        quick_step(),
        review_step(),
    ]);
    let stopped = case.shield_answering(&["epic", "--run"], "q\n");
    assert_eq!(stopped.code, 3, "{}", stopped.both());
    assert!(stopped.stdout.contains(&format!("Epic stopped at task 1 of 2: {CART}.")));
    let (_, after_stop) = stopped.stdout.split_once("Epic stopped").unwrap();
    assert!(after_stop.contains("claude-shield epic --run"));
    assert!(read(&case.marker_file()).contains(CART));
    assert!(case.tasks_section().contains(&cart));
    assert_eq!(case.sandbox.fake_calls().len(), 1);
    let restarted = case.shield(&["epic", "--run", "--yes"]);
    assert_eq!(restarted.code, 0, "{}", restarted.both());
    let prompts = case.prompts();
    assert_eq!(prompts.len(), 4);
    assert!(!prompts[1].contains(CART));
    assert_eq!(case.prompts_with(CART), 1);
    assert!(case.tasks_section().contains(&format!("- [x] {CART}")));
    assert!(case.tasks_section().contains(&format!("- [x] {BASKET}")));
}

#[test]
fn an_unrelated_run_in_between_is_not_ticked_as_the_epic_task() {
    let case = Epic::new();
    case.sandbox.write_config(&json!({"run": {"final_review": false}}));
    let cart = format!("- [ ] {CART}");
    let basket = format!("- [ ] {BASKET}");
    case.open_epic(&[&cart, &basket]);
    case.sandbox.install_fake_claude(&[
        plan_step(0, "Cart page"),
        plan_step(0, "Footer"),
        build_step("src/footer.js", "Footer"),
        plan_step(0, "Cart page"),
        build_step("src/cart.js", "Cart page"),
        quick_step(),
    ]);
    let stopped = case.shield_answering(&["epic", "--run"], "q\n");
    assert_eq!(stopped.code, 3, "{}", stopped.both());
    let other = case.shield(&["run", "--yes", FOOTER]);
    assert_eq!(other.code, 0, "{}", other.both());
    assert!(!case.marker_file().exists());
    assert!(case.tasks_section().contains(&cart));
    let result = case.shield(&["epic", "--run", "--yes"]);
    assert_eq!(result.code, 0, "{}", result.both());
    let prompts = case.prompts();
    assert_eq!(prompts.len(), 6);
    assert!(prompts[3].contains(CART));
    assert_eq!(case.prompts_with(CART), 2);
    assert!(case.tasks_section().contains(&format!("- [x] {CART}")));
    assert!(case.tasks_section().contains(&format!("- [x] {BASKET}")));
}

#[test]
fn red_tests_after_two_repairs_stop_before_the_next_task() {
    let case = Epic::with_red_tests();
    let cart = format!("- [ ] {CART}");
    let basket = format!("- [ ] {BASKET}");
    case.open_epic(&[&cart, &basket]);
    case.sandbox.install_fake_claude(&[
        plan_step(0, "Cart page"),
        build_step("calc.py", "Cart page"),
        json!({"result": "SHIELD_DONE"}),
        json!({"result": "SHIELD_DONE"}),
        quick_step(),
        review_step(),
    ]);
    let stopped = case.shield(&["epic", "--run", "--yes"]);
    assert_eq!(stopped.code, 2, "{}", stopped.both());
    assert_eq!(case.sandbox.fake_calls().len(), 4);
    assert_eq!(case.prompts_with(BASKET), 0);
    assert!(stopped.stdout.contains("Task 1 of 2 done in 3 build sessions, but tests fail after 2 repair sessions."));
    assert!(stopped.stdout.contains(&format!("Epic stopped at task 1 of 2: {CART}.")));
    assert!(stopped.stdout.contains("fix the red tests"));
    assert!(case.tasks_section().contains(&cart));
    case.turn_tests_green();
    let restarted = case.shield(&["epic", "--run", "--yes"]);
    assert_eq!(restarted.code, 0, "{}", restarted.both());
    let prompts = case.prompts();
    assert_eq!(prompts.len(), 6);
    assert!(prompts[4].starts_with(BASKET), "{}", start(&prompts[4]));
    assert!(prompts[5].starts_with(FINAL_REVIEW_START), "{}", start(&prompts[5]));
    assert!(case.tasks_section().contains(&format!("- [x] {CART}")));
    assert!(case.tasks_section().contains(&format!("- [x] {BASKET}")));
}

#[test]
fn a_task_stopped_before_its_end_is_tested_again_before_it_closes() {
    let case = Epic::with_red_tests();
    let cart = format!("- [ ] {CART}");
    let basket = format!("- [ ] {BASKET}");
    case.open_epic(&[&cart, &basket]);
    case.sandbox.install_fake_claude(&[
        plan_step(0, "Cart page"),
        build_step("calc.py", "Cart page"),
        json!({"result": "usage limit reached", "is_error": true}),
        quick_step(),
        review_step(),
    ]);
    let stopped = case.shield(&["epic", "--run", "--yes"]);
    assert_ne!(stopped.code, 0, "{}", stopped.both());
    assert_eq!(case.sandbox.fake_calls().len(), 3);
    assert!(stopped.stdout.contains(&format!("Epic stopped at task 1 of 2: {CART}.")));
    let still_red = case.shield(&["epic", "--run", "--yes"]);
    assert_eq!(still_red.code, 2, "{}", still_red.both());
    assert_eq!(case.sandbox.fake_calls().len(), 3);
    assert!(still_red.stdout.contains("fix the red tests"));
    assert!(case.tasks_section().contains(&cart));
    case.turn_tests_green();
    let restarted = case.shield(&["epic", "--run", "--yes"]);
    assert_eq!(restarted.code, 0, "{}", restarted.both());
    let prompts = case.prompts();
    assert_eq!(prompts.len(), 5);
    assert!(prompts[3].starts_with(BASKET), "{}", start(&prompts[3]));
    assert!(case.tasks_section().contains(&format!("- [x] {CART}")));
}

#[test]
fn no_epic_no_task_and_bad_flags_run_nothing() {
    let case = Epic::new();
    case.sandbox.install_fake_claude(&[review_step()]);
    let no_epic = case.shield(&["epic", "--run"]);
    assert_eq!(no_epic.code, 1, "{}", no_epic.both());
    assert!(no_epic.stdout.contains("no epic is open"));
    case.open_epic(&[]);
    assert!(read(&case.epic).contains("## Tasks\n("));
    let no_task = case.shield(&["epic", "--run"]);
    assert_eq!(no_task.code, 1, "{}", no_task.both());
    assert!(no_task.stdout.contains("no open task"));
    assert!(no_task.stdout.contains("## Tasks"));
    let refused_calls: [&[&str]; 3] = [&["epic", "--run", "ABC-2"], &["epic", "--run", "--close"], &["epic", "--yes"]];
    for args in refused_calls {
        let refused = case.shield(args);
        assert_ne!(refused.code, 0, "{args:?}: {}", refused.both());
    }
    assert!(case.sandbox.fake_calls().is_empty());
}
