//! Command line basics, doctor, init and the opt-in `claude "task"` shell function.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::*;
use regex::Regex;
use serde_json::json;

const VERSION_PATTERN: &str = r"^claude-shield \d+\.\d+\.\d+";

fn assert_version_text(text: &str) {
    let pattern = Regex::new(VERSION_PATTERN).unwrap();
    assert!(pattern.is_match(text), "not a version line: {text:?}");
}

fn project_slug(path: &str) -> String {
    let mut slug = String::new();
    for letter in path.chars() {
        if letter.is_ascii_alphanumeric() {
            slug.push(letter);
            continue;
        }
        slug.push('-');
    }
    slug
}

mod cli_basics_test {
    use super::*;

    #[test]
    fn version_and_help() {
        let sandbox = Sandbox::new();
        let version = sandbox.cli(&["--version"]);
        assert_eq!(version.code, 0);
        assert_version_text(&version.stdout);
        let helped = sandbox.cli(&[]);
        assert_eq!(helped.code, 0);
        let commands = ["install", "run", "resume", "done", "epic", "profile", "doctor", "update", "shell-init", "cowork-plugin"];
        for command in commands {
            assert!(helped.stdout.contains(command), "{command} missing from help: {}", helped.stdout);
        }
    }

    #[test]
    fn init_in_a_repo_and_refusal_in_home() {
        let sandbox = Sandbox::new();
        let repo = sandbox.make_repo("repo", &[("Cargo.toml", "")]);
        let result = sandbox.cli_in(&repo, &["init"]);
        assert_eq!(result.code, 0, "{}", result.stderr);
        assert!(result.stdout.contains("Result: repo is ready (Rust)."), "{}", result.stdout);
        let home = sandbox.home.display().to_string();
        let refused = sandbox.cli(&["init", &home]);
        assert_eq!(refused.code, 1);
        let project_file = sandbox.home.join(".claude-shield").join("project.json");
        assert!(!project_file.exists());
    }

    #[test]
    fn init_in_a_workspace_writes_only_at_its_root() {
        let sandbox = Sandbox::new();
        let work = sandbox.tmp.join("work");
        let api = sandbox.make_repo("work/api", &[("go.mod", "module api\n")]);
        let result = sandbox.cli_in(&work, &["init"]);
        assert_eq!(result.code, 0, "{}", result.stderr);
        assert!(result.stdout.contains("Result: work is ready as a workspace of 1 git repo."), "{}", result.stdout);
        assert!(result.stdout.contains("- api/: Go: test"), "{}", result.stdout);
        assert!(work.join(".claude-shield").join("project.json").exists());
        assert!(!api.join(".claude-shield").exists());
    }

    #[test]
    fn broken_config_stops_cleanly() {
        let sandbox = Sandbox::new();
        let config_file = sandbox.home.join(".claude-shield").join("config.json");
        write(&config_file, "{ oops");
        let result = sandbox.cli(&["profile"]);
        assert_eq!(result.code, 1);
        assert!(result.stderr.contains("Result: stopped."), "{}", result.stderr);
        assert!(!result.stderr.contains("Traceback"), "{}", result.stderr);
    }

    #[test]
    fn epic_status_messages() {
        let sandbox = Sandbox::new();
        let repo = sandbox.make_repo("repo", &[]);
        let nothing = sandbox.cli_in(&repo, &["epic"]);
        assert!(nothing.stdout.contains("no epic is open"), "{}", nothing.stdout);
        sandbox.cli_in(&repo, &["epic", "ABC-1", "Search"]);
        let again = sandbox.cli_in(&repo, &["epic", "ABC-2"]);
        assert_eq!(again.code, 1);
        assert!(again.stdout.contains("already open"), "{}", again.stdout);
    }
}

mod cli_arguments_test {
    use super::*;

    #[test]
    fn unknown_command_is_a_usage_error() {
        let sandbox = Sandbox::new();
        let result = sandbox.cli(&["bogus"]);
        assert_eq!(result.code, 2);
        let expected = "claude-shield: error: argument <command>: invalid choice: 'bogus'";
        assert!(result.stderr.contains(expected), "{}", result.stderr);
        assert_eq!(result.stdout, "");
    }

    #[test]
    fn a_missing_task_is_a_usage_error() {
        let sandbox = Sandbox::new();
        let result = sandbox.cli(&["run"]);
        assert_eq!(result.code, 2);
        assert!(result.stderr.contains("usage: claude-shield run"), "{}", result.stderr);
        assert!(result.stderr.contains("the following arguments are required: task"), "{}", result.stderr);
    }

    #[test]
    fn long_options_can_be_shortened() {
        let sandbox = Sandbox::new();
        let repo = sandbox.make_repo("repo", &[]);
        let result = sandbox.cli_in(&repo, &["epic", "--cl"]);
        assert_eq!(result.code, 1, "{}", result.stderr);
        assert!(result.stdout.contains("Result: no epic is open."), "{}", result.stdout);
        let version = sandbox.cli(&["--vers"]);
        assert_version_text(&version.stdout);
    }

    #[test]
    fn unknown_option_and_extra_words() {
        let sandbox = Sandbox::new();
        let unknown = sandbox.cli(&["doctor", "--nope"]);
        assert_eq!(unknown.code, 2);
        assert!(unknown.stderr.contains("unrecognized arguments: --nope"), "{}", unknown.stderr);
        let extra = sandbox.cli(&["profile", "pro20", "max100"]);
        assert_eq!(extra.code, 2);
        assert!(extra.stderr.contains("unrecognized arguments: max100"), "{}", extra.stderr);
    }

    #[test]
    fn help_of_a_command() {
        let sandbox = Sandbox::new();
        let result = sandbox.cli(&["install", "-h"]);
        assert_eq!(result.code, 0);
        assert!(result.stdout.contains("usage: claude-shield install [-h] [--no-tools | --with-tools]"), "{}", result.stdout);
        assert!(result.stdout.contains("--source SOURCE"), "{}", result.stdout);
    }
}

mod doctor_test {
    use super::*;
    use crate::common::prune::*;

    fn installed_sandbox() -> Sandbox {
        let sandbox = Sandbox::new();
        sandbox.install_fake_claude(&[json!({"result": "ok"})]);
        let installed = sandbox.cli(&["install", "--no-tools"]);
        assert_eq!(installed.code, 0, "{}", installed.stderr);
        sandbox
    }

    #[test]
    fn doctor_before_and_after_install() {
        let sandbox = Sandbox::new();
        sandbox.install_fake_claude(&[json!({"result": "ok"})]);
        let before = sandbox.cli(&["doctor"]);
        assert_eq!(before.code, 1);
        assert!(before.stdout.contains("[FAIL] claude-shield is not installed"), "{}", before.stdout);
        let installed = sandbox.cli(&["install", "--no-tools"]);
        assert_eq!(installed.code, 0, "{}", installed.stderr);
        let after = sandbox.cli(&["doctor"]);
        assert_eq!(after.code, 0, "{}", after.stdout);
        let shield_home = sandbox.home.join(".claude-shield");
        let version = env!("CARGO_PKG_VERSION");
        let installed_line = format!("[OK] claude-shield {version} installed in {}.", shield_home.display());
        assert!(after.stdout.contains(&installed_line), "{}", after.stdout);
        assert!(after.stdout.contains("[OK] Claude Code 9.9.9 (Claude Code)."), "{}", after.stdout);
        assert!(after.stdout.contains("[OK] Hooks registered:"), "{}", after.stdout);
        assert!(after.stdout.contains("[OK] Main model sonnet, advisor opus."), "{}", after.stdout);
        assert!(after.stdout.contains("[WARN] rtk is not installed"), "{}", after.stdout);
        assert!(!after.stdout.contains("[FAIL]"), "{}", after.stdout);
    }

    #[test]
    fn doctor_fails_when_the_program_is_gone() {
        let sandbox = installed_sandbox();
        let program = sandbox.home.join(".claude-shield/bin/claude-shield");
        let before = sandbox.cli(&["doctor"]);
        let ok_line = format!("[OK] Program: {}.", program.display());
        assert!(before.stdout.contains(&ok_line), "{}", before.stdout);
        fs::remove_file(&program).unwrap();
        let after = sandbox.cli(&["doctor"]);
        assert_eq!(after.code, 1, "{}", after.stdout);
        let shown = program.display();
        let fail_line = format!(
            "[FAIL] The program {shown} is missing, so the hooks do nothing. Run `claude-shield install`."
        );
        assert!(after.stdout.contains(&fail_line), "{}", after.stdout);
    }

    #[test]
    fn doctor_flags_a_weak_advisor_and_duplicate_hooks() {
        let sandbox = installed_sandbox();
        let mut settings = read_json(&sandbox.settings_path());
        settings["model"] = json!("opus");
        settings["advisorModel"] = json!("haiku");
        let first_hook = settings["hooks"]["SessionStart"][0].clone();
        let session_start = settings["hooks"]["SessionStart"].as_array_mut().unwrap();
        session_start.push(first_hook);
        write_json(&sandbox.settings_path(), &settings);
        let result = sandbox.cli(&["doctor"]);
        assert!(result.stdout.contains("ranks below the main model"), "{}", result.stdout);
        assert!(result.stdout.contains("Hooks registered twice: SessionStart"), "{}", result.stdout);
    }

    #[test]
    fn doctor_takes_an_advisor_turned_off_as_a_choice() {
        let sandbox = installed_sandbox();
        let mut settings = read_json(&sandbox.settings_path());
        settings.as_object_mut().unwrap().remove("advisorModel");
        write_json(&sandbox.settings_path(), &settings);
        let result = sandbox.cli(&["doctor"]);
        let expected = "advisor off. Turn it on with `/advisor opus`; each call is billed.";
        assert!(result.stdout.contains(expected), "{}", result.stdout);
        // The checks after the advisor still run.
        assert!(result.stdout.contains("[OK] Main model "), "{}", result.stdout);
        assert!(!result.stdout.contains("[WARN] Advisor"), "{}", result.stdout);
    }

    #[test]
    fn doctor_warns_when_nothing_trims_command_output() {
        let sandbox = installed_sandbox();
        let warning = "[WARN] Nothing trims long command output";
        let result = sandbox.cli(&["doctor"]);
        assert!(!result.stdout.contains(warning), "{}", result.stdout);
        let mut settings = read_json(&sandbox.settings_path());
        settings["hooks"].as_object_mut().unwrap().remove("PreToolUse");
        write_json(&sandbox.settings_path(), &settings);
        let result = sandbox.cli(&["doctor"]);
        assert!(result.stdout.contains(warning), "{}", result.stdout);
        let rtk = json!([{"matcher": "Bash", "hooks": [{"type": "command", "command": "rtk hook claude"}]}]);
        settings["hooks"]["PreToolUse"] = rtk;
        write_json(&sandbox.settings_path(), &settings);
        let result = sandbox.cli(&["doctor"]);
        let dead_hook = "rtk's hook is in settings.json but rtk is not installed";
        assert!(result.stdout.contains(dead_hook), "{}", result.stdout);
        sandbox.stub("rtk", "exit 0");
        let result = sandbox.cli(&["doctor"]);
        assert!(!result.stdout.contains(warning), "{}", result.stdout);
    }

    #[test]
    fn doctor_measures_the_starting_context() {
        let sandbox = installed_sandbox();
        let slug = project_slug(&sandbox.tmp.display().to_string());
        let folder = sandbox.home.join(".claude").join("projects").join(slug);
        let usage = json!({"input_tokens": 5, "cache_creation_input_tokens": 120_000, "output_tokens": 10});
        let entry = json!({"type": "assistant", "message": {"usage": usage}});
        write(&folder.join("s.jsonl"), &format!("{entry}\n"));
        let result = sandbox.cli(&["doctor"]);
        assert!(result.stdout.contains("Sessions here start at about 120k tokens"), "{}", result.stdout);
    }

    /// Claude Code's docs target under 200 lines per CLAUDE.md: doctor names each loaded file over
    /// it, yours and the project's, and stays quiet about the others.
    #[test]
    fn doctor_names_a_claude_md_over_200_lines() {
        let sandbox = installed_sandbox();
        let long_text = "a line\n".repeat(201);
        let short_text = "a line\n".repeat(200);
        let repo = sandbox.make_repo("repo", &[("CLAUDE.md", &long_text), ("CLAUDE.local.md", &short_text)]);
        let user_file = sandbox.home.join(".claude").join("CLAUDE.md");
        write(&user_file, &long_text);
        let result = sandbox.cli_in(&repo, &["doctor"]);
        assert_eq!(result.code, 0, "{}", result.both());
        let advice = "has 201 lines; Claude Code's docs advise under 200 per CLAUDE.md, since it is loaded into every session.";
        let user_line = format!("{} {advice}", user_file.display());
        assert!(result.stdout.contains(&user_line), "{}", result.stdout);
        let project_line = format!("{} {advice}", repo.join("CLAUDE.md").display());
        assert!(result.stdout.contains(&project_line), "{}", result.stdout);
        assert!(!result.stdout.contains("CLAUDE.local.md"), "{}", result.stdout);
    }

    #[test]
    fn doctor_says_what_many_plugins_cost() {
        let sandbox = installed_sandbox();
        let repo = sandbox.make_repo("repo", &[]);
        let mut settings = read_json(&sandbox.settings_path());
        let mut plugins = serde_json::Map::new();
        for index in 0..6 {
            plugins.insert(format!("p{index}@market"), json!(true));
        }
        settings["enabledPlugins"] = serde_json::Value::Object(plugins);
        write_json(&sandbox.settings_path(), &settings);
        let result = sandbox.cli_in(&repo, &["doctor"]);
        let line = "6 plugins are on. Each one adds the descriptions of its skills and agents to every message: \
                    turn off the ones you do not use.";
        assert!(result.stdout.contains(line), "{}", result.stdout);
    }

    #[test]
    fn doctor_warns_when_tool_search_is_off() {
        let sandbox = installed_sandbox();
        let repo = sandbox.make_repo("repo", &[]);
        let quiet = sandbox.cli_in(&repo, &["doctor"]);
        assert!(!quiet.stdout.contains("Tool search is off"), "{}", quiet.stdout);
        let mut settings = read_json(&sandbox.settings_path());
        settings["env"] = json!({"ENABLE_TOOL_SEARCH": "false"});
        write_json(&sandbox.settings_path(), &settings);
        let result = sandbox.cli_in(&repo, &["doctor"]);
        assert_eq!(result.code, 0, "{}", result.both());
        let line = format!(
            "Tool search is off (ENABLE_TOOL_SEARCH=false in {}): the definition of every MCP tool \
             goes with every message. Remove it so Claude Code loads them when needed.",
            sandbox.settings_path().display()
        );
        assert!(result.stdout.contains(&line), "{}", result.stdout);
        let betas = [("CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS", "1")];
        let result = sandbox.cli_with(&repo, &["doctor"], "", &betas);
        let line = "Tool search is off (CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS is set in your environment): \
                    the definition of every MCP tool goes with every message. Remove it if nothing else needs it.";
        assert!(result.stdout.contains(line), "{}", result.stdout);
    }

    /// Pruning learns the loaded tools from `api-request-shape` lines, which Claude Code does not
    /// document: doctor says when the newest session here has none.
    #[test]
    fn doctor_reports_pruning() {
        let sandbox = installed_sandbox();
        let repo = PruneRepo::new(&sandbox, "repo");
        let without_list = repo.add_session(&repo.main, NO_TOOL_LIST_FIXTURE, &[]);
        let result = sandbox.cli_in(&repo.main, &["doctor"]);
        let warning = expect_line(&result.stdout, "no tool list");
        assert!(warning.starts_with("[WARN]"), "{warning}");

        repo.add_sessions(5, &[]);
        age_all(&sandbox, TWO_HOURS);
        age(&without_list, 3 * 3600);
        repo.start(&repo.main);
        let proposed = sandbox.cli_in(&repo.main, &["doctor"]);
        let counts = format!("Tool pruning: 0 hidden, {} proposed", IDLE_RULES.len());
        assert!(proposed.stdout.contains(&counts), "{}", proposed.stdout);
        let warning = line_with(&proposed.stdout, "no tool list");
        assert!(warning.is_none(), "{}", proposed.stdout);

        let applied = sandbox.cli_in(&repo.main, &["prune", "apply"]);
        assert_eq!(applied.code, 0, "{}", applied.both());
        let hidden = sandbox.cli_in(&repo.main, &["doctor"]);
        let counts = format!("Tool pruning: {} hidden, 0 proposed", IDLE_RULES.len());
        assert!(hidden.stdout.contains(&counts), "{}", hidden.stdout);
    }
}

mod prune_command_test {
    use super::*;
    use crate::common::prune::*;

    const PERSON_ALLOW: &str = "Bash(make test)";
    const PERSON_DENY: &str = "mcp__person__tool";

    /// A repository whose five idle sessions led to a proposal, with an allow and a deny entry the
    /// person wrote in the main checkout's file.
    fn proposed_repo<'a>(sandbox: &'a Sandbox, name: &str) -> PruneRepo<'a> {
        let repo = PruneRepo::new(sandbox, name);
        let person = json!({"permissions": {"allow": [PERSON_ALLOW], "deny": [PERSON_DENY]}});
        write_json(&local_settings(&repo.main), &person);
        repo.add_sessions(5, &[]);
        age_all(sandbox, TWO_HOURS);
        let context = repo.start(&repo.main);
        assert_proposal(&context, &IDLE_RULES);
        repo
    }

    /// The person's deny entry plus `rules`, sorted as deny_list gives them.
    fn with_person(rules: &[&str]) -> Vec<String> {
        let mut names = vec![PERSON_DENY];
        names.extend_from_slice(rules);
        sorted(&names)
    }

    fn run_ok(sandbox: &Sandbox, cwd: &Path, args: &[&str]) -> Output {
        let result = sandbox.cli_in(cwd, args);
        let command = args.join(" ");
        assert_eq!(result.code, 0, "claude-shield {command}: {}", result.both());
        result
    }

    fn assert_names(output: &Output, rules: &[&str]) {
        for rule in rules {
            assert!(output.stdout.contains(rule), "{rule} missing: {}", output.stdout);
        }
    }

    #[test]
    fn prune_apply_and_restore_in_every_checkout() {
        let sandbox = Sandbox::new();
        let first = proposed_repo(&sandbox, "first");
        let shown = run_ok(&sandbox, &first.main, &["prune"]);
        assert_names(&shown, &IDLE_RULES);
        assert!(shown.stdout.contains("tokens"), "{}", shown.stdout);
        assert!(shown.stdout.contains(APPLY_COMMAND), "{}", shown.stdout);

        let applied = run_ok(&sandbox, &first.main, &["prune", "apply"]);
        assert_names(&applied, &IDLE_RULES);
        assert!(applied.stdout.contains(RESTORE_COMMAND), "{}", applied.stdout);
        let main_file = local_settings(&first.main);
        assert_eq!(deny_list(&main_file), with_person(&IDLE_RULES));
        assert_eq!(allow_list(&main_file), sorted(&[PERSON_ALLOW]));
        let index = sandbox.home.join(".claude-shield").join("prune-repos.json");
        assert!(index.exists(), "no {}", index.display());
        // The desktop app copies the main checkout's file into each worktree it creates.
        let worktree_file = local_settings(&first.worktree);
        write(&worktree_file, &read(&main_file));

        let second = proposed_repo(&sandbox, "second");
        run_ok(&sandbox, &second.main, &["prune", "apply"]);
        let second_file = local_settings(&second.main);
        assert_eq!(deny_list(&second_file), with_person(&IDLE_RULES));

        // One rule by name, from the worktree: both checkouts of that repository, not the other one.
        let restored = run_ok(&sandbox, &first.worktree, &["prune", "restore", "mcp__beta__archive"]);
        assert_names(&restored, &["mcp__beta__archive"]);
        let still_hidden = ["mcp__alpha", "mcp__delta", "mcp__gamma"];
        for file in [&main_file, &worktree_file] {
            assert_eq!(deny_list(file), with_person(&still_hidden), "{}", file.display());
        }
        assert_eq!(deny_list(&second_file), with_person(&IDLE_RULES));

        // Every rule of the current repository.
        run_ok(&sandbox, &second.main, &["prune", "restore"]);
        assert_eq!(deny_list(&second_file), with_person(&[]));
        assert_eq!(deny_list(&main_file), with_person(&still_hidden));

        // Every repository claude-shield wrote rules in, from a folder outside any repository.
        let restored_all = run_ok(&sandbox, &sandbox.tmp, &["prune", "restore", "--all"]);
        assert_names(&restored_all, &still_hidden);
        for file in [&main_file, &worktree_file] {
            assert_eq!(deny_list(file), with_person(&[]), "{}", file.display());
            assert_eq!(allow_list(file), sorted(&[PERSON_ALLOW]), "{}", file.display());
        }

        // Restored rules are kept: never proposed again in that repository.
        first.add_sessions(5, &[]);
        age_all(&sandbox, TWO_HOURS);
        let context = first.start(&first.main);
        let proposal = line_with(&context, APPLY_COMMAND);
        assert!(proposal.is_none(), "restored rules were proposed again:\n{context}");
    }
}

mod shell_function_test {
    use super::*;

    const SHELL_NAMES: [&str; 2] = ["bash", "zsh"];

    fn shell_command(sandbox: &Sandbox, shell: &str, script: &str) -> Command {
        let mut command = Command::new(shell);
        command.args(["-c", script]).env_clear();
        command.envs(sandbox.env());
        command
    }

    fn available_shells(sandbox: &Sandbox) -> Vec<&'static str> {
        let mut found = Vec::new();
        for shell in SHELL_NAMES {
            let probe = shell_command(sandbox, shell, ":").output();
            let works = probe.map(|output| output.status.success()).unwrap_or(false);
            if works {
                found.push(shell);
            }
        }
        found
    }

    fn function_file(sandbox: &Sandbox) -> PathBuf {
        let function = sandbox.cli(&["shell-init"]);
        assert_eq!(function.code, 0);
        let file = sandbox.tmp.join("shield.sh");
        write(&file, &function.stdout);
        file
    }

    fn call(sandbox: &Sandbox, file: &Path, shell: &str, arguments: &str) {
        let script = format!(". \"{}\"\nclaude {arguments}\n", file.display());
        let output = shell_command(sandbox, shell, &script).output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{shell}: {stderr}");
    }

    fn strings(calls: &[&[&str]]) -> Vec<Vec<String>> {
        let mut rows = Vec::new();
        for row in calls {
            rows.push(row.iter().map(|word| word.to_string()).collect());
        }
        rows
    }

    #[test]
    fn routing() {
        let sandbox = Sandbox::new();
        let shells = available_shells(&sandbox);
        if shells.is_empty() {
            println!("skipped: no bash or zsh");
            return;
        }
        sandbox.recording_stub("claude");
        sandbox.recording_stub("claude-shield");
        let file = function_file(&sandbox);
        for shell in shells {
            for leftover in ["claude.calls", "claude-shield.calls"] {
                let _ = fs::remove_dir_all(sandbox.tmp.join(leftover));
            }
            call(&sandbox, &file, shell, "\"fix the login bug\"");
            call(&sandbox, &file, shell, "");
            call(&sandbox, &file, shell, "-p \"fix the login bug\"");
            call(&sandbox, &file, shell, "doctor");
            call(&sandbox, &file, shell, "--no-shield \"fix the login bug\"");
            let shield_calls = sandbox.stub_calls("claude-shield");
            assert_eq!(shield_calls, strings(&[&["run", "fix the login bug"]]), "{shell}");
            let expected_claude = strings(&[&[], &["-p", "fix the login bug"], &["doctor"], &["fix the login bug"]]);
            assert_eq!(sandbox.stub_calls("claude"), expected_claude, "{shell}");
        }
    }
}


mod savings_command_test {
    use super::*;

    #[test]
    fn an_empty_ledger_says_which_commands_count() {
        let sandbox = Sandbox::new();
        let result = sandbox.cli(&["savings"]);
        assert_eq!(result.code, 0, "{}", result.stderr);
        assert!(result.stdout.starts_with("No claude-shield run in the last 7 days."), "{}", result.stdout);
    }

    #[test]
    fn the_ledger_of_the_period_is_summed() {
        let sandbox = Sandbox::new();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let recent = serde_json::json!({"time": now, "spent": 2.0, "fresh_sessions": 1.0, "cheaper_models": 1.0});
        let old = serde_json::json!({"time": 1000, "spent": 50.0, "fresh_sessions": 50.0, "cheaper_models": 50.0});
        let ledger = format!("{old}\n{recent}\n");
        write(&sandbox.home.join(".claude-shield").join("savings.jsonl"), &ledger);
        let result = sandbox.cli(&["savings", "--days", "3"]);
        assert_eq!(result.code, 0, "{}", result.stderr);
        let first_line = result.stdout.lines().next().unwrap_or("");
        assert_eq!(first_line, "Saved about $2.00 of $4.00 (50%) in the last 3 days, over 1 run (estimate).");
    }

    /// rtk's own count comes from `rtk gain`, today included; an rtk that answers something else
    /// leaves the line out without failing the command.
    #[test]
    fn rtk_s_own_count_follows_the_ledger() {
        let sandbox = Sandbox::new();
        let gain = r#"{"summary": {}, "daily": [{"date": "2000-01-01", "saved_tokens": 5000}, {"date": "%s", "saved_tokens": 319000}]}"#;
        let body = format!(
            "if [ \"$1 $2 $3 $4\" = \"gain --daily --format json\" ]; then\n  printf '{gain}' \"$(date +%F)\"\n  exit 0\nfi\nexit 1\n"
        );
        sandbox.stub("rtk", &body);
        let result = sandbox.cli(&["savings", "--days", "3"]);
        assert_eq!(result.code, 0, "{}", result.stderr);
        assert!(result.stdout.starts_with("No claude-shield run in the last 3 days."), "{}", result.stdout);
        let line = "rtk, its own count: 319k tokens of command output kept out of the context in the last 3 days.";
        assert!(result.stdout.contains(line), "{}", result.stdout);
        sandbox.stub("rtk", "echo 'not json'\n");
        let result = sandbox.cli(&["savings"]);
        assert_eq!(result.code, 0, "{}", result.stderr);
        assert!(!result.stdout.contains("rtk, its own count"), "{}", result.stdout);
    }

    #[test]
    fn days_must_be_above_0() {
        let sandbox = Sandbox::new();
        let result = sandbox.cli(&["savings", "--days", "0"]);
        assert_eq!(result.code, 2);
        assert!(result.stderr.contains("--days takes a whole number of days above 0"), "{}", result.stderr);
    }
}

mod wrong_place_test {
    use super::*;

    #[test]
    fn an_empty_task_stops_with_an_example() {
        let sandbox = Sandbox::new();
        let repo = sandbox.make_repo("repo", &[]);
        sandbox.install_fake_claude(&[json!({"result": "ok"})]);
        for command in ["run", "quick"] {
            let result = sandbox.cli_in(&repo, &[command, "  "]);
            assert_eq!(result.code, 2, "{}", result.both());
            let line = format!("claude-shield {command}: give the task in words, such as claude-shield {command} \"add a search page\".");
            assert!(result.stderr.contains(&line), "{}", result.stderr);
        }
        assert!(sandbox.fake_calls().is_empty(), "claude ran");
    }

    #[test]
    fn run_outside_a_git_repository_stops() {
        let sandbox = Sandbox::new();
        let folder = sandbox.tmp.join("notes");
        fs::create_dir_all(&folder).unwrap();
        sandbox.install_fake_claude(&[json!({"result": "ok"})]);
        for args in [vec!["run", "add a page"], vec!["quick", "fix a typo"], vec!["ship"]] {
            let result = sandbox.cli_in(&folder, &args);
            assert_eq!(result.code, 1, "{}", result.both());
            let shown = fs::canonicalize(&folder).unwrap();
            let line = format!("Result: stopped. {} is not in a git repository.", shown.display());
            assert!(result.stdout.contains(&line), "{}", result.stdout);
        }
        assert!(sandbox.fake_calls().is_empty(), "claude ran");
        assert!(!folder.join(".claude-shield").exists());
    }

    #[test]
    fn doctor_without_claude_gives_the_install_page() {
        let sandbox = Sandbox::new();
        let result = sandbox.cli(&["doctor"]);
        assert_eq!(result.code, 1, "{}", result.both());
        let row = "[FAIL] The `claude` command is not in PATH. Install Claude Code from https://code.claude.com/docs/en/setup, then open a new terminal.";
        assert!(result.stdout.contains(row), "{}", result.stdout);
    }

    #[test]
    fn doctor_with_claude_off_path_gives_the_path_command() {
        let sandbox = Sandbox::new();
        let folder = sandbox.home.join(".local/bin");
        sandbox.stub_in(&folder, "claude", "echo '9.9.9 (Claude Code)'");
        let result = sandbox.cli_with(&sandbox.tmp, &["doctor"], "", &[("SHELL", "/bin/bash")]);
        let launcher = folder.join("claude");
        let row = format!("[FAIL] The `claude` command is not in PATH, but Claude Code is installed at {}.", launcher.display());
        assert!(result.stdout.contains(&row), "{}", result.stdout);
        assert!(result.stdout.contains("\n  Run this once, then open a new terminal:\n  echo 'export PATH="), "{}", result.stdout);
    }

    #[test]
    fn run_without_claude_gives_the_install_page() {
        let sandbox = Sandbox::new();
        let repo = sandbox.make_repo("repo", &[]);
        let result = sandbox.cli_in(&repo, &["run", "add a page"]);
        assert_eq!(result.code, 1, "{}", result.both());
        assert!(result.both().contains("Install Claude Code from https://code.claude.com/docs/en/setup"), "{}", result.both());
        assert_eq!(sandbox.git(&repo, &["status", "--porcelain"]), "");
        assert_eq!(sandbox.git(&repo, &["branch", "--format=%(refname:short)"]).lines().count(), 1);
    }

    #[test]
    fn init_on_a_missing_folder_stops() {
        let sandbox = Sandbox::new();
        let missing = sandbox.tmp.join("no-such-folder");
        let result = sandbox.cli(&["init", &missing.display().to_string()]);
        assert_eq!(result.code, 1, "{}", result.both());
        let line = format!("Result: stopped. {} does not exist.", missing.display());
        assert!(result.stdout.contains(&line), "{}", result.stdout);
    }
}
