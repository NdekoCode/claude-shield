//! Task memory across sessions, tasks and an epic: nothing lost, nothing invented, nothing
//! deleted by surprise.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::*;
use serde_json::{json, Value};

const EVIDENCE: &str = "## Checked by claude-shield (from disk, not from the model)";

fn paths_in(folder: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(folder).unwrap() {
        paths.push(entry.unwrap().path());
    }
    paths
}

fn epic_plan(ticked: usize, total: usize) -> String {
    let mut lines = vec!["# Payment form".to_string(), String::new(), "## Steps".to_string()];
    for number in 1..=total {
        let mut mark = " ";
        if number <= ticked {
            mark = "x";
        }
        lines.push(format!("- [{mark}] {number}. part {number}"));
    }
    format!("{}\n", lines.join("\n"))
}

/// Session `number` builds one part, logs one decision and hands off. From session 2 on, the
/// model copies the previous handoff forward, stale disk facts included, and claims a clean
/// tree: claude-shield must replace those claims with the real state.
fn rotation_step(number: usize) -> Value {
    let mut handoff = format!("# Handoff\nGoal: payment form\nDone: part {number} (verified: unit test ran)\nNext: part {}\n", number + 1);
    if number > 1 {
        handoff.push_str(&format!("\n{EVIDENCE}\n- git status: clean.\n"));
    }
    let mut step = json!({
        "write": {
            ".claude-shield/PLAN.md": epic_plan(number, 4),
            format!("src/part{number}.js"): format!("export const part{number} = true;\n"),
            ".claude-shield/HANDOFF.md": handoff,
        },
        "append": {".claude-shield/DECISIONS.md": format!("- D{number}: chose option {number} because it is reversible.\n")},
        "result": format!("Part {number} done. Handing off."),
    });
    if number == 4 {
        step["write"].as_object_mut().unwrap().remove(".claude-shield/HANDOFF.md");
        step["delete"] = json!([".claude-shield/HANDOFF.md"]);
        step["result"] = json!("Every part is done and checked.\nSHIELD_DONE");
    }
    step
}

struct Case {
    sandbox: Sandbox,
    repo: PathBuf,
    memory: PathBuf,
}

impl Case {
    fn new(files: &[(&str, &str)]) -> Case {
        let sandbox = Sandbox::new();
        let repo = sandbox.make_repo("repo", files);
        let memory = repo.join(".claude-shield");
        Case { sandbox, repo, memory }
    }

    fn shield(&self, args: &[&str]) -> Output {
        let result = self.sandbox.cli_in(&self.repo, args);
        assert_eq!(result.code, 0, "{}", result.both());
        result
    }

    fn status(&self) -> Vec<String> {
        let text = self.sandbox.git(&self.repo, &["status", "--short", "--untracked-files=all"]);
        text.lines().map(str::to_string).collect()
    }
}

mod epic_across_rotations_test {
    use super::*;

    #[test]
    fn epic_memory_survives_four_rotations_and_the_next_task() {
        let case = Case::new(&[("README.md", "shop\n"), ("package.json", "{}")]);
        case.shield(&["epic", "PAY-12", "Checkout revamp"]);
        let plan = json!({"write": {".claude-shield/PLAN.md": epic_plan(0, 4)}, "result": "plan"});
        let review = json!({"result": "review"});
        let mut script = vec![plan, review];
        for number in 1..=4 {
            script.push(rotation_step(number));
        }
        script.push(json!({"result": "No bugs found."}));
        case.sandbox.install_fake_claude(&script);

        let result = case.shield(&["run", "--yes", "build the payment form"]);

        let prompts: Vec<String> = case.sandbox.fake_calls().iter().map(FakeCall::prompt).collect();
        assert_eq!(prompts.len(), 7);
        for rotation_prompt in &prompts[3..6] {
            assert!(rotation_prompt.starts_with("Read .claude-shield/HANDOFF.md and go on."), "{rotation_prompt}");
        }
        let decisions = read(&case.memory.join("DECISIONS.md"));
        let tags: Vec<&str> = decisions.lines().map(|line| &line[..4]).collect();
        assert_eq!(tags, ["- D1", "- D2", "- D3", "- D4"]);
        let plan_text = read(&case.memory.join("PLAN.md"));
        assert_eq!(plan_text.matches("- [x]").count(), 4);
        assert_eq!(plan_text.matches("- [ ]").count(), 0);
        let mut history = paths_in(&case.memory.join("history"));
        history.sort_by_key(|path| fs::metadata(path).unwrap().modified().unwrap());
        assert_eq!(history.len(), 3);
        for (index, copy) in history.iter().enumerate() {
            let number = index + 1;
            let text = read(copy);
            assert_eq!(text.matches(EVIDENCE).count(), 1, "one evidence section, the real one");
            assert!(!text.contains("git status: clean."), "{text}");
            assert!(text.contains(&format!("- Plan steps ticked: {number} of 4.")), "{text}");
            for built in 1..=number {
                assert!(text.contains(&format!("?? src/part{built}.js")), "{text}");
            }
            assert!(!text.contains(&format!("src/part{}.js", number + 1)), "{text}");
        }
        let mut real_status = case.status();
        real_status.sort();
        let expected_status: Vec<String> = (1..=4).map(|number| format!("?? src/part{number}.js")).collect();
        assert_eq!(real_status, expected_status);
        assert!(result.stdout.contains("- D4: chose option 4"), "{}", result.stdout);

        let done = case.shield(&["done"]);
        assert!(done.stdout.contains("task memory archived"), "{}", done.stdout);
        let task_archives = paths_in(&case.memory.join("archive"));
        let archive = &task_archives[0];
        for name in ["PLAN.md", "DECISIONS.md", "history", "runs"] {
            assert!(archive.join(name).exists(), "{name}");
        }
        assert!(case.memory.join("DECISIONS.md").exists(), "an open epic keeps its decisions");
        assert!(!case.memory.join("PLAN.md").exists());
        let epic = read(&case.memory.join("EPIC.md"));
        assert!(epic.contains("- [x] Payment form (archive/"), "{epic}");

        let refunds_plan = "# Refunds\n- [ ] 1. refund button\n- [ ] 2. refund endpoint\n- [ ] 3. refund email\n";
        let second_plan = json!({"write": {".claude-shield/PLAN.md": refunds_plan}, "result": "plan"});
        let second_build = json!({
            "write": {".claude-shield/PLAN.md": refunds_plan.replace("- [ ]", "- [x]")},
            "append": {".claude-shield/DECISIONS.md": "- D5: reused the payment client.\n"},
            "result": "SHIELD_DONE",
        });
        case.sandbox.install_fake_claude(&[second_plan, json!({"result": "review"}), second_build, json!({"result": "ok"})]);
        case.shield(&["run", "--yes", "add a refund button to orders"]);
        let decisions = read(&case.memory.join("DECISIONS.md"));
        assert!(decisions.contains("- D1:"), "{decisions}");
        assert!(decisions.contains("- D5:"), "{decisions}");

        let closed = case.shield(&["epic", "--close"]);
        assert!(closed.stdout.contains("epic closed"), "{}", closed.stdout);
        assert!(!case.memory.join("EPIC.md").exists());
        assert!(!case.memory.join("DECISIONS.md").exists());
        let archives = paths_in(&case.memory.join("archive"));
        let epic_archives: Vec<&PathBuf> = archives.iter().filter(|folder| folder.join("EPIC.md").exists()).collect();
        assert_eq!(epic_archives.len(), 1);
        assert!(read(&epic_archives[0].join("DECISIONS.md")).contains("- D5:"));
        let status = case.sandbox.git(&case.repo, &["status", "--short", "--untracked-files=all"]);
        assert!(!status.contains(".claude-shield"), "{status}");
    }
}

mod done_command_test {
    use super::*;

    fn case() -> Case {
        let case = Case::new(&[]);
        fs::create_dir_all(&case.memory).unwrap();
        case
    }

    #[test]
    fn open_steps_block_done_unless_forced() {
        let case = case();
        write(&case.memory.join("PLAN.md"), "# T\n- [x] 1. a\n- [ ] 2. b\n");
        let refused = case.sandbox.cli_in(&case.repo, &["done"]);
        assert_eq!(refused.code, 3, "{}", refused.both());
        assert!(case.memory.join("PLAN.md").exists());
        let forced = case.sandbox.cli_in(&case.repo, &["done", "--force"]);
        assert_eq!(forced.code, 0, "{}", forced.stderr);
        assert!(!case.memory.join("PLAN.md").exists());
    }

    #[test]
    fn done_reports_leftovers_without_touching_them() {
        let case = case();
        write(&case.memory.join("PLAN.md"), "# T\n- [x] 1. a\n");
        write(&case.memory.join("DECISIONS.md"), "- picked A\n");
        write(&case.memory.join("tmp").join("dump.json"), "{}");
        write(&case.repo.join("debug_login.py"), "print(1)\n");
        write(&case.repo.join("notes.bak"), "x");
        let result = case.sandbox.cli_in(&case.repo, &["done"]);
        assert_eq!(result.code, 0, "{}", result.stderr);
        assert!(result.stdout.contains("- picked A"), "{}", result.stdout);
        assert!(result.stdout.contains("Throwaway files removed from .claude-shield/tmp/: 1."), "{}", result.stdout);
        assert!(result.stdout.contains("?? debug_login.py"), "{}", result.stdout);
        assert!(result.stdout.contains("?? notes.bak"), "{}", result.stdout);
        assert!(case.repo.join("debug_login.py").exists());
        assert!(case.repo.join("notes.bak").exists());
        assert!(!case.memory.join("DECISIONS.md").exists(), "without an epic, decisions go to the archive");
    }
}
