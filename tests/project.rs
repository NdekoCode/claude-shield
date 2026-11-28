//! Project detection and zero-question init: nothing tracked is ever touched.

mod common;

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use common::*;
use serde_json::{json, Value};

fn wait_while_exists(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while path.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(100));
    }
}

fn project_json(root: &Path) -> Value {
    read_json(&root.join(".claude-shield").join("project.json"))
}

fn exclude_of(repo: &Path) -> String {
    read(&repo.join(".git").join("info").join("exclude"))
}

fn update_call(repo: &Path) -> Vec<Vec<String>> {
    vec![vec!["update".to_string(), repo.display().to_string(), "--no-cluster".to_string()]]
}

mod init_test {
    use super::*;

    #[test]
    fn home_and_filesystem_root_are_refused() {
        let sandbox = Sandbox::new();
        let project_in_home = sandbox.home.join("project").join(".git");
        std::fs::create_dir_all(project_in_home).unwrap();
        let in_home = sandbox.cli_in(&sandbox.home, &["init"]);
        assert_eq!(in_home.code, 1, "{}", in_home.both());
        assert!(in_home.stdout.contains("Result: skipped."), "{}", in_home.stdout);
        assert!(!sandbox.home.join(".claude-shield").join("project.json").exists());
        let at_root = sandbox.cli(&["init", "/"]);
        assert_eq!(at_root.code, 1, "{}", at_root.both());
        assert!(at_root.stdout.contains("Result: skipped."), "{}", at_root.stdout);
        let repo = sandbox.make_repo("repo", &[]);
        let in_repo = sandbox.cli_in(&repo, &["init"]);
        assert_eq!(in_repo.code, 0, "{}", in_repo.both());
    }

    #[test]
    fn init_is_idempotent_and_leaves_git_clean() {
        let sandbox = Sandbox::new();
        let repo = sandbox.make_repo("repo", &[("pyproject.toml", ""), ("README.md", "x\n")]);
        let first = sandbox.cli_in(&repo, &["init"]);
        assert_eq!(first.code, 0, "{}", first.both());
        let first_profile = project_json(&repo);
        let second = sandbox.cli_in(&repo, &["init"]);
        assert_eq!(second.code, 0, "{}", second.both());
        let second_profile = project_json(&repo);
        assert_eq!(first_profile["stacks"], second_profile["stacks"]);
        assert_eq!(first_profile["graph"], "missing-tool");
        let ignore = read(&repo.join(".claude-shield").join(".gitignore"));
        assert!(ignore.lines().any(|line| line == "*"), "{ignore}");
        let status = sandbox.git(&repo, &["status", "--porcelain", "--untracked-files=all"]);
        assert_eq!(status, "");
    }

    #[test]
    fn graphify_runs_in_the_background_without_llm_extraction() {
        let sandbox = Sandbox::new();
        let repo = sandbox.make_repo("repo", &[]);
        sandbox.recording_stub("graphify");
        let result = sandbox.cli_in(&repo, &["init"]);
        assert_eq!(result.code, 0, "{}", result.both());
        assert_eq!(project_json(&repo)["graph"], "building");
        wait_while_exists(&repo.join(".claude-shield").join("graphify.lock"));
        assert!(!repo.join(".claude-shield").join("graphify.lock").exists(), "the background job should remove its lock");
        assert_eq!(sandbox.stub_calls("graphify"), update_call(&repo));
        assert!(exclude_of(&repo).contains("graphify-out/"));
        let status_after = sandbox.git(&repo, &["status", "--porcelain"]);
        assert_eq!(status_after, "");
    }

    #[test]
    fn a_fresh_graph_is_not_rebuilt_and_off_means_off() {
        let sandbox = Sandbox::new();
        let repo = sandbox.make_repo("repo", &[]);
        sandbox.recording_stub("graphify");
        write(&repo.join("graphify-out").join("graph.json"), "{}");
        let ready = sandbox.cli_in(&repo, &["init"]);
        assert_eq!(ready.code, 0, "{}", ready.both());
        assert_eq!(project_json(&repo)["graph"], "ready");
        sandbox.write_config(&json!({"project": {"graphify": "off"}}));
        let forced = sandbox.cli_in(&repo, &["done"]);
        assert_eq!(forced.code, 0, "{}", forced.both());
        assert!(forced.stdout.contains("- Code map: off."), "{}", forced.stdout);
        assert!(sandbox.stub_calls("graphify").is_empty());
    }

    #[test]
    fn a_fresh_graph_in_a_linked_worktree_stays_out_of_git() {
        let sandbox = Sandbox::new();
        let repo = sandbox.make_repo("repo", &[]);
        let worktree = sandbox.tmp.join("wt");
        sandbox.git(&repo, &["worktree", "add", "-q", "-b", "wt", worktree.to_str().unwrap()]);
        sandbox.recording_stub("graphify");
        write(&worktree.join("graphify-out").join("graph.json"), "{}");
        let ready = sandbox.cli_in(&worktree, &["init"]);
        assert_eq!(ready.code, 0, "{}", ready.both());
        assert_eq!(project_json(&worktree)["graph"], "ready");
        assert!(sandbox.stub_calls("graphify").is_empty());
        let status = sandbox.git(&worktree, &["status", "--porcelain"]);
        assert_eq!(status, "");
    }
}

mod workspace_test {
    use super::*;

    #[test]
    fn a_repo_two_levels_down_maps_itself_under_a_lock_at_the_workspace_root() {
        let sandbox = Sandbox::new();
        let work = sandbox.tmp.join("work");
        let api = sandbox.make_repo("work/apps/api", &[("main.go", "package main\n")]);
        sandbox.make_repo("work/web", &[]);
        sandbox.recording_stub("graphify");
        let transcript = sandbox.tmp.join("transcript.jsonl");
        write(&transcript, "");
        let event = |name: &str, fields: Value| {
            let mut payload = json!({
                "session_id": "sess-lock",
                "transcript_path": transcript.display().to_string(),
                "cwd": work.display().to_string(),
                "hook_event_name": name,
            });
            for (key, value) in fields.as_object().unwrap() {
                payload[key.as_str()] = value.clone();
            }
            let result = sandbox.hook(&payload, &[], &[]);
            assert_eq!(result.code, 0, "{}", result.both());
            result
        };
        event("SessionStart", json!({"source": "startup"}));
        let read_fields = json!({
            "tool_name": "Read",
            "tool_input": {"file_path": api.join("main.go").display().to_string()},
            "tool_response": {},
        });
        let touched = event("PostToolUse", read_fields);
        assert!(touched.stdout.contains("the code map of apps/api/ is being built"), "{}", touched.stdout);
        let lock = work.join(".claude-shield").join("locks").join("apps--api.graphify.lock");
        wait_while_exists(&lock);
        assert!(!lock.exists(), "the background job should remove its lock");
        assert_eq!(sandbox.stub_calls("graphify"), update_call(&api));
        assert!(!api.join(".claude-shield").exists());
        assert!(exclude_of(&api).contains("graphify-out/"));
        let status = sandbox.git(&api, &["status", "--porcelain"]);
        assert_eq!(status, "");
    }
}
