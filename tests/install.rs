//! Install, reinstall, profiles, update and uninstall leave the user's settings exactly as they were.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use common::*;
use serde_json::{json, Value};
use shield::settings_file;

const SHIELD_EVENTS: [&str; 5] = ["PostToolUse", "PostToolUseFailure", "PreCompact", "SessionStart", "UserPromptSubmit"];

fn user_settings() -> Value {
    json!({
        "model": "opus",
        "permissions": {"allow": ["Bash(ls:*)"]},
        "hooks": {
            "PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "rtk hook claude"}]}],
            "Stop": [{"hooks": [{"type": "command", "command": "say done"}]}]
        },
        "enabledPlugins": {"a@b": true}
    })
}

fn templates() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("templates")
}

fn hook_entries(settings: &Value) -> Vec<(String, Value)> {
    let mut entries = Vec::new();
    let Some(events) = settings["hooks"].as_object() else {
        return entries;
    };
    for (event, groups) in events {
        for group in groups.as_array().unwrap() {
            for hook in group["hooks"].as_array().unwrap() {
                entries.push((event.clone(), hook.clone()));
            }
        }
    }
    entries
}

/// The hook entries of `after` that `before` did not have: the ones the install added.
fn added_hooks(before: &Value, after: &Value) -> Vec<(String, Value)> {
    let existing = hook_entries(before);
    let mut added = Vec::new();
    for entry in hook_entries(after) {
        if !existing.contains(&entry) {
            added.push(entry);
        }
    }
    added
}

fn added_events(before: &Value, after: &Value) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for (event, _) in added_hooks(before, after) {
        *counts.entry(event).or_insert(0) += 1;
    }
    counts
}

fn added_command(before: &Value, after: &Value, event: &str) -> String {
    for (name, hook) in added_hooks(before, after) {
        if name == event {
            return hook["command"].as_str().unwrap().to_string();
        }
    }
    panic!("no claude-shield hook for {event}");
}

fn once_each(events: &[&str]) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for event in events {
        counts.insert(event.to_string(), 1);
    }
    counts
}

/// True when nothing is at `path`, not even a dangling link.
fn is_gone(path: &Path) -> bool {
    fs::symlink_metadata(path).is_err()
}

fn strings(words: &[&str]) -> Vec<String> {
    let mut owned = Vec::new();
    for word in words {
        owned.push(word.to_string());
    }
    owned
}

/// The command of every hook entry that runs `binary`.
fn hook_command_on(binary: &Path) -> String {
    let shown = binary.display();
    format!("test -x \"{shown}\" || exit 0; exec \"{shown}\" hook")
}

struct Case {
    sandbox: Sandbox,
    claude_dir: PathBuf,
    shield_home: PathBuf,
}

impl Case {
    fn new() -> Case {
        let sandbox = Sandbox::new();
        let claude_dir = sandbox.home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        let shield_home = sandbox.home.join(".claude-shield");
        sandbox.install_fake_claude(&[json!({"result": "ok"})]);
        let case = Case { sandbox, claude_dir, shield_home };
        // A Python 3.10 on the machine running the tests would make every install offer
        // TokenEconomizer; a test that wants one says so.
        te_pythons(&case, 1);
        case
    }

    fn with_user_settings() -> Case {
        let case = Case::new();
        case.write_settings(&user_settings());
        case
    }

    fn write_settings(&self, settings: &Value) {
        let text = serde_json::to_string_pretty(settings).unwrap();
        write(&self.sandbox.settings_path(), &text);
    }

    fn settings(&self) -> Value {
        read_json(&self.sandbox.settings_path())
    }

    fn config(&self) -> Value {
        read_json(&self.shield_home.join("config.json"))
    }

    fn cli_ok(&self, args: &[&str]) -> Output {
        let result = self.sandbox.cli(args);
        assert_eq!(result.code, 0, "{}", result.both());
        result
    }

    fn install(&self) -> Output {
        self.cli_ok(&["install", "--no-tools"])
    }

    fn run_hook_command(&self, command: &str, payload: &Value) -> Output {
        self.sandbox.shell(command, &payload.to_string())
    }

    fn program(&self) -> PathBuf {
        self.shield_home.join("bin/claude-shield")
    }

    fn bin_link(&self) -> PathBuf {
        self.sandbox.home.join(".local/bin/claude-shield")
    }

    fn manifest(&self) -> Value {
        read_json(&self.shield_home.join("installed.json"))
    }

    /// The installed skills and agents hold the text of templates/.
    fn assert_assets_match_templates(&self) {
        for name in ["shield-plan", "shield-handoff", "shield-unstuck"] {
            let installed = read(&self.claude_dir.join("skills").join(name).join("SKILL.md"));
            let template = read(&templates().join("skills").join(name).join("SKILL.md"));
            assert_eq!(installed, template, "{name}");
        }
        for name in ["shield-scout", "shield-builder"] {
            let file_name = format!("{name}.md");
            let installed = read(&self.claude_dir.join("agents").join(&file_name));
            let template = read(&templates().join("agents").join(&file_name));
            assert_eq!(installed, template, "{name}");
        }
    }
}

/// The TokenEconomizer commit claude-shield pins.
const TE_REV: &str = "7993da53b42288263e2837c96707a2fc30f90066";

/// The folder claude-shield clones TokenEconomizer into.
fn te_clone(case: &Case) -> PathBuf {
    case.shield_home.join("tools/TokenEconomizer")
}

/// A git that records each call naming TokenEconomizer under `te-git` and runs no real git for
/// it, a clone only making its target folder; every other call goes to the real git.
fn te_git(case: &Case) {
    let recording = case.sandbox.recording_lines("te-git");
    let real_git = case.sandbox.tmp.join("system-bin/git");
    let clone_folder = "if [ \"$1\" = clone ]; then\n  for last; do :; done\n  mkdir -p \"$last/.git\"\nfi\n";
    let fake = format!("case \"$*\" in\n*TokenEconomizer*)\n{recording}{clone_folder}exit 0\n;;\nesac\n");
    let body = format!("{fake}exec \"{}\" \"$@\"\n", real_git.display());
    case.sandbox.stub("git", &body);
}

/// Every Python TokenEconomizer's hook tries, each exiting with `code`: 0 says Python 3.10 or
/// later, 1 an older one.
fn te_pythons(case: &Case, code: i32) {
    let body = format!("exit {code}\n");
    let mut names = strings(&["python3", "python"]);
    for minor in 10..=15 {
        names.push(format!("python3.{minor}"));
    }
    for name in names {
        case.sandbox.stub(&name, &body);
    }
}

/// settings.json with TokenEconomizer turned on in enabledPlugins, every other key kept.
fn enable_tokeneconomizer(case: &Case) {
    let path = case.sandbox.settings_path();
    let mut settings = json!({});
    if path.exists() {
        settings = case.settings();
    }
    let root = settings.as_object_mut().unwrap();
    let plugins = root.entry("enabledPlugins").or_insert_with(|| json!({}));
    let plugins = plugins.as_object_mut().unwrap();
    plugins.insert("tokeneconomizer@tokeneconomizer".to_string(), json!(true));
    case.write_settings(&settings);
}

/// The entry `claude plugin marketplace add <folder>` writes into settings.json.
fn add_tokeneconomizer_marketplace(case: &Case, folder: &Path) {
    let mut settings = case.settings();
    let source = json!({"source": "directory", "path": folder.display().to_string()});
    settings["extraKnownMarketplaces"]["tokeneconomizer"] = json!({"source": source});
    case.write_settings(&settings);
}

mod round_trip_test {
    use super::*;

    #[test]
    fn install_adds_only_tagged_hooks_and_missing_keys() {
        let case = Case::with_user_settings();
        let result = case.install();
        assert!(result.stdout.starts_with("Result: claude-shield"), "{}", result.stdout);
        let settings = case.settings();
        assert_eq!(added_events(&user_settings(), &settings), once_each(&SHIELD_EVENTS));
        assert_eq!(settings["model"], json!("opus"), "the user's model is kept");
        assert_eq!(settings["advisorModel"], json!("opus"));
        assert_eq!(settings["effortLevel"], json!("medium"));
        assert_eq!(settings["promptSuggestionEnabled"], json!(false));
        assert_eq!(settings["awaySummaryEnabled"], json!(false));
        assert_eq!(settings["hooks"]["Stop"], user_settings()["hooks"]["Stop"]);
        assert!(result.stdout.contains("off, rtk already filters"), "{}", result.stdout);
        // No terminal to ask on: the install says it turned the advisor on, and how to turn it off.
        let notice = "Warning: The advisor is on (opus): each call sends the whole conversation";
        assert!(result.stdout.contains(notice), "{}", result.stdout);
        assert!(result.stdout.contains("`/advisor off`"), "{}", result.stdout);
        case.assert_assets_match_templates();
        assert!(case.bin_link().is_symlink());
        assert!(!case.claude_dir.join("CLAUDE.md").exists());
        assert_eq!(count_entries(&case.shield_home.join("backups")), 1);
    }

    #[test]
    fn reinstall_is_idempotent() {
        let case = Case::with_user_settings();
        case.install();
        let first = case.settings();
        let again = case.install();
        assert_eq!(case.settings(), first);
        assert!(!again.stdout.contains("The advisor is on"), "{}", again.stdout);
    }

    #[test]
    fn uninstall_restores_the_exact_settings() {
        let case = Case::with_user_settings();
        case.install();
        let result = case.cli_ok(&["uninstall"]);
        assert_eq!(case.settings(), user_settings());
        assert!(result.stdout.contains("put back to your values"), "{}", result.stdout);
        assert!(is_gone(&case.claude_dir.join("skills/shield-plan")));
        assert!(is_gone(&case.claude_dir.join("agents/shield-scout.md")));
        assert!(is_gone(&case.sandbox.home.join(".local/bin/claude-shield")));
        assert!(is_gone(&case.shield_home.join("app")));
        assert!(is_gone(&case.shield_home.join("bin")));
        assert!(case.shield_home.join("config.json").exists());
        case.cli_ok(&["uninstall", "--purge"]);
        assert!(is_gone(&case.shield_home));
    }

    #[test]
    fn no_settings_file_and_no_rtk() {
        let case = Case::new();
        let result = case.install();
        let settings = case.settings();
        assert_eq!(settings["hooks"]["PreToolUse"][0]["matcher"], json!("Bash"));
        assert!(result.stdout.contains("Noisy-command guard: on"), "{}", result.stdout);
        case.cli_ok(&["uninstall"]);
        assert_eq!(case.settings(), json!({}));
    }

    #[test]
    fn value_changed_by_the_user_after_install_is_kept() {
        let case = Case::with_user_settings();
        case.install();
        let mut settings = case.settings();
        settings["advisorModel"] = json!("haiku");
        case.write_settings(&settings);
        case.cli_ok(&["uninstall"]);
        assert_eq!(case.settings()["advisorModel"], json!("haiku"));
    }

    #[test]
    fn settings_with_hooks_of_the_wrong_kind_are_left_alone() {
        let case = Case::new();
        write(&case.sandbox.settings_path(), "{\"hooks\": []}");
        let result = case.sandbox.cli(&["install", "--no-tools"]);
        assert_eq!(result.code, 1, "{}", result.both());
        let message = "Result: stopped. \"hooks\" in settings.json should be an object, found an array.";
        assert!(result.stderr.contains(message), "{}", result.stderr);
        assert_eq!(read(&case.sandbox.settings_path()), "{\"hooks\": []}");
        assert!(!case.shield_home.exists(), "the install wrote into {}", case.shield_home.display());
        assert!(!case.claude_dir.join("skills").exists());
    }

    /// The noisy-command guard is on by default without rtk, so its PreToolUse event has to fit.
    #[test]
    fn a_pre_tool_use_of_the_wrong_kind_stops_the_install_before_any_change() {
        let case = Case::new();
        write(&case.sandbox.settings_path(), "{\"hooks\": {\"PreToolUse\": {}}}");
        let result = case.sandbox.cli(&["install", "--no-tools"]);
        assert_eq!(result.code, 1, "{}", result.both());
        let message = "Result: stopped. \"hooks\".\"PreToolUse\" in settings.json should be an array, found an object.";
        assert!(result.stderr.contains(message), "{}", result.stderr);
        assert_eq!(read(&case.sandbox.settings_path()), "{\"hooks\": {\"PreToolUse\": {}}}");
        assert!(!case.shield_home.exists(), "the install wrote into {}", case.shield_home.display());
    }

    /// The values the settings change reads from config.json and installed.json are checked before
    /// the first write, like settings.json itself.
    #[test]
    fn values_of_the_wrong_kind_stop_the_install_before_any_change() {
        let profile_settings = json!({"profiles": {"pro20": {"settings": []}}});
        let quiet_settings = json!({"quiet_settings": []});
        let cases = [
            (Some(profile_settings), None, "\"settings\" of the active profile in config.json should be an object, found an array."),
            (Some(quiet_settings), None, "\"quiet_settings\" in config.json should be an object, found an array."),
            (None, Some(json!({"keys": []})), "\"keys\" in installed.json should be an object, found an array."),
        ];
        for (config, manifest, message) in cases {
            let case = Case::new();
            if let Some(config) = &config {
                case.sandbox.write_config(config);
            }
            if let Some(manifest) = &manifest {
                write_json(&case.shield_home.join("installed.json"), manifest);
            }
            write(&case.sandbox.settings_path(), "{\"theme\": \"dark\"}");
            let result = case.sandbox.cli(&["install", "--no-tools"]);
            assert_eq!(result.code, 1, "{}", result.both());
            let expected = format!("Result: stopped. {message}");
            assert!(result.stderr.contains(&expected), "{}", result.stderr);
            assert_eq!(read(&case.sandbox.settings_path()), "{\"theme\": \"dark\"}");
            assert!(!case.claude_dir.join("skills").exists(), "{message}");
            assert!(!case.shield_home.join("bin").exists(), "{message}");
        }
    }

    /// With the guard off, claude-shield adds nothing to PreToolUse, so its kind does not matter.
    #[test]
    fn a_pre_tool_use_of_the_wrong_kind_is_left_alone_with_the_guard_off() {
        let case = Case::new();
        case.sandbox.write_config(&json!({"guards": {"noise_guard": "off"}}));
        write(&case.sandbox.settings_path(), "{\"hooks\": {\"PreToolUse\": {}}}");
        let result = case.cli_ok(&["install", "--no-tools"]);
        let guard_line = "- Noisy-command guard: off, as guards.noise_guard in config.json says.";
        assert!(result.stdout.contains(guard_line), "{}", result.stdout);
        assert_eq!(case.settings()["hooks"]["PreToolUse"], json!({}));
    }

    #[test]
    fn uninstall_with_keys_of_the_wrong_kind_stops_before_writing() {
        let case = Case::new();
        case.install();
        let manifest_path = case.shield_home.join("installed.json");
        let mut manifest = read_json(&manifest_path);
        manifest["keys"] = json!(["effortLevel"]);
        write_json(&manifest_path, &manifest);
        let settings_before = read(&case.sandbox.settings_path());
        let result = case.sandbox.cli(&["uninstall"]);
        assert_eq!(result.code, 1, "{}", result.both());
        let message = "Result: stopped. \"keys\" in installed.json should be an object, found an array.";
        assert!(result.stderr.contains(message), "{}", result.stderr);
        assert_eq!(read(&case.sandbox.settings_path()), settings_before);
    }

    #[test]
    fn invalid_settings_are_left_alone() {
        let case = Case::new();
        write(&case.sandbox.settings_path(), "{ not json");
        let result = case.sandbox.cli(&["install", "--no-tools"]);
        assert_eq!(result.code, 1);
        assert!(result.stderr.contains("is not valid JSON"), "{}", result.stderr);
        let named = case.sandbox.settings_path().display().to_string();
        assert!(result.stderr.contains(&named), "{}", result.stderr);
        assert!(result.stderr.contains("line 1 column 3"), "{}", result.stderr);
        assert_eq!(read(&case.sandbox.settings_path()), "{ not json");
        assert!(!case.shield_home.exists(), "the install wrote into {}", case.shield_home.display());
        assert!(!case.claude_dir.join("skills").exists());
        assert!(!case.bin_link().exists());
    }

    #[test]
    fn a_linked_settings_file_stays_a_link_and_keeps_its_mode() {
        let case = Case::with_user_settings();
        let dotfiles = case.sandbox.home.join("dotfiles");
        fs::create_dir_all(&dotfiles).unwrap();
        let target = dotfiles.join("claude-settings.json");
        fs::rename(case.sandbox.settings_path(), &target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink("../dotfiles/claude-settings.json", case.sandbox.settings_path()).unwrap();
        case.install();
        let link = fs::symlink_metadata(case.sandbox.settings_path()).unwrap();
        assert!(link.file_type().is_symlink());
        assert!(read_json(&target)["hooks"]["SessionStart"].is_array());
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        case.cli_ok(&["uninstall"]);
        assert!(fs::symlink_metadata(case.sandbox.settings_path()).unwrap().file_type().is_symlink());
    }

    #[test]
    fn round_trip_on_a_copy_of_the_real_settings() {
        let home = std::env::var("HOME").unwrap();
        let real = Path::new(&home).join(".claude/settings.json");
        if !real.is_file() {
            println!("skipped: no ~/.claude/settings.json on this machine");
            return;
        }
        let Value::Object(mut original) = read_json(&real) else {
            panic!("{} does not hold an object", real.display());
        };
        // This machine may run claude-shield already: start from the settings without it.
        settings_file::remove_shield_hooks(&mut original);
        let mut expected = SHIELD_EVENTS.to_vec();
        if !settings_file::has_rtk_hook(&original) {
            expected.push("PreToolUse");
        }
        let original = Value::Object(original);
        let case = Case::new();
        case.write_settings(&original);
        case.install();
        let installed = case.settings();
        assert_eq!(added_events(&original, &installed), once_each(&expected));
        for (key, value) in original.as_object().unwrap() {
            if key == "hooks" {
                continue;
            }
            assert_eq!(&installed[key], value, "{key} must be kept");
        }
        case.cli_ok(&["uninstall"]);
        assert_eq!(case.settings(), original);
    }

    #[test]
    fn installed_hook_command_runs() {
        let case = Case::with_user_settings();
        case.install();
        let command = added_command(&user_settings(), &case.settings(), "SessionStart");
        let cwd = case.sandbox.tmp.display().to_string();
        let payload = json!({"session_id": "s1", "hook_event_name": "SessionStart", "source": "startup", "cwd": cwd});
        let result = case.run_hook_command(&command, &payload);
        assert_eq!(result.code, 0, "{}", result.stderr);
        let output: Value = serde_json::from_str(&result.stdout).unwrap();
        let context = output["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
        assert!(context.contains("claude-shield rules"), "{context}");
    }

    #[test]
    fn hooks_of_a_deleted_install_never_block() {
        let case = Case::with_user_settings();
        case.install();
        let settings = case.settings();
        for folder in ["app", "bin"] {
            let _ = fs::remove_dir_all(case.shield_home.join(folder));
        }
        for event in ["UserPromptSubmit", "PostToolUseFailure", "SessionStart"] {
            let command = added_command(&user_settings(), &settings, event);
            let payload = json!({"session_id": "s1", "hook_event_name": event, "error": "Exit code 1"});
            let result = case.run_hook_command(&command, &payload);
            assert_eq!(result.code, 0, "{event}: {}", result.stderr);
            assert_eq!(result.stdout, "", "{event}");
        }
    }
}

/// Copies a program the test then runs with `cp` in its own process: written here, the open file
/// would pass to a child another test forks meanwhile, and running the copy then fails on Linux
/// with "Text file busy".
fn copy_with_cp(from: &Path, to: &Path) {
    let copied = std::process::Command::new("cp").arg(from).arg(to).status().unwrap();
    assert!(copied.success(), "cp could not copy {}", from.display());
}

/// A copy of the test binary in `folder`.
fn copy_binary_into(folder: &Path) -> PathBuf {
    fs::create_dir_all(folder).unwrap();
    let copy = folder.join("claude-shield");
    copy_with_cp(Path::new(BIN), &copy);
    copy
}

mod binary_test {
    use super::*;

    /// The test binary copied out of the checkout, as a downloaded release would sit.
    fn copy_elsewhere(case: &Case) -> PathBuf {
        copy_binary_into(&case.sandbox.tmp.join("elsewhere"))
    }

    /// A SKILL.md without its front matter.
    fn skill_body(skill: &str) -> String {
        let parts: Vec<&str> = skill.splitn(3, "---\n").collect();
        parts[2].to_string()
    }

    #[test]
    fn a_copy_outside_the_checkout_carries_its_skills() {
        let case = Case::new();
        let copy = copy_elsewhere(&case);
        let repo = case.sandbox.make_repo("repo", &[]);
        case.sandbox.install_fake_claude(&[
            json!({"write": {".claude-shield/PLAN.md": plan(0)}, "result": "plan"}),
            json!({"result": "review"}),
            json!({"write": {".claude-shield/PLAN.md": plan(3)}, "result": "SHIELD_DONE"}),
        ]);
        let task = "add a search page";
        let script = format!("cd \"{}\" && \"{}\" run --yes \"{task}\"", repo.display(), copy.display());
        let result = case.sandbox.shell(&script, "");
        assert_eq!(result.code, 0, "{}", result.both());
        let skill = read(&templates().join("skills/shield-plan/SKILL.md"));
        let expected = skill_body(&skill).replace("$ARGUMENTS", task);
        let plan_prompt = case.sandbox.fake_calls()[0].prompt();
        assert!(plan_prompt.starts_with(&expected), "{plan_prompt}");
        let install = format!("\"{}\" install --no-tools", copy.display());
        let installed = case.sandbox.shell(&install, "");
        assert_eq!(installed.code, 0, "{}", installed.both());
        case.assert_assets_match_templates();
    }

    #[test]
    fn install_copies_itself_and_the_hooks_run_the_copy() {
        let case = Case::with_user_settings();
        let result = case.install();
        let program = case.program();
        assert_eq!(fs::read(&program).unwrap(), fs::read(BIN).unwrap());
        let mode = fs::metadata(&program).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111, "{mode:o}");
        assert_eq!(fs::read_link(case.bin_link()).unwrap(), program);
        let expected = hook_command_on(&program);
        for (event, hook) in added_hooks(&user_settings(), &case.settings()) {
            assert_eq!(hook["command"], json!(expected), "{event}");
        }
        let program_line = format!("- Program: {}.", program.display());
        assert!(result.stdout.contains(&program_line), "{}", result.stdout);
        assert!(is_gone(&case.shield_home.join("app")));
        let manifest = case.manifest();
        assert!(manifest.get("hook_binary").is_none(), "{manifest}");
        assert!(manifest.get("source").is_none(), "no --source records no checkout: {manifest}");
    }

    #[test]
    fn a_source_given_once_is_kept() {
        let case = Case::new();
        let checkout = case.sandbox.make_repo("checkout", &[]);
        let given = checkout.display().to_string();
        case.cli_ok(&["install", "--no-tools", "--source", &given]);
        case.install();
        assert_eq!(case.manifest()["source"], json!(given));
    }

    #[test]
    fn a_reinstall_through_the_link_keeps_a_working_program() {
        let case = Case::with_user_settings();
        case.install();
        let first = case.settings();
        let reinstall = format!("\"{}\" install --no-tools", case.bin_link().display());
        let result = case.sandbox.shell(&reinstall, "");
        assert_eq!(result.code, 0, "{}", result.both());
        assert_eq!(case.settings(), first);
        let version = format!("\"{}\" --version", case.program().display());
        let shown = case.sandbox.shell(&version, "");
        assert_eq!(shown.code, 0, "{}", shown.both());
    }

    #[test]
    fn a_copy_outside_the_checkout_knows_its_version() {
        let case = Case::new();
        let copy = copy_elsewhere(&case);
        let result = case.sandbox.shell(&format!("\"{}\" --version", copy.display()), "");
        assert_eq!(result.code, 0, "{}", result.both());
        let expected = format!("claude-shield {}\n", env!("CARGO_PKG_VERSION"));
        assert_eq!(result.stdout, expected);
    }
}

mod profile_test {
    use super::*;

    #[test]
    fn switching_profile_forces_its_keys_and_uninstall_puts_them_back() {
        let case = Case::with_user_settings();
        case.sandbox.write_config(&json!({"profile": "max100"}));
        case.install();
        let listing = case.cli_ok(&["profile"]);
        assert!(listing.stdout.contains("* max100"), "{}", listing.stdout);
        let switched = case.cli_ok(&["profile", "pro20"]);
        assert!(switched.stdout.contains("Warning: The advisor is on (opus): "), "{}", switched.stdout);
        let settings = case.settings();
        assert_eq!(settings["model"], json!("sonnet"));
        assert_eq!(settings["advisorModel"], json!("opus"));
        assert_eq!(settings["effortLevel"], json!("medium"));
        let back = case.cli_ok(&["profile", "max100"]);
        assert!(back.stdout.contains("Warning: The advisor is on (fable): "), "{}", back.stdout);
        assert_eq!(case.settings()["model"], json!("opusplan"));
        case.cli_ok(&["uninstall"]);
        assert_eq!(case.settings(), user_settings());
    }

    #[test]
    fn profiles_of_the_wrong_kind_name_the_key() {
        let case = Case::new();
        case.install();
        let mut config = case.config();
        config["profiles"] = json!([]);
        case.sandbox.write_config(&config);
        let result = case.sandbox.cli(&["profile"]);
        assert_eq!(result.code, 1, "{}", result.both());
        let message = "Result: stopped. \"profiles\" in config.json should be an object, found an array.";
        assert!(result.stderr.contains(message), "{}", result.stderr);
    }

    #[test]
    fn unknown_profile() {
        let case = Case::new();
        let result = case.sandbox.cli(&["profile", "team"]);
        assert_eq!(result.code, 1);
        assert!(result.stdout.contains("unknown profile 'team'"), "{}", result.stdout);
    }

    #[test]
    fn install_with_profile_forces_it() {
        let case = Case::with_user_settings();
        case.cli_ok(&["install", "--no-tools", "--profile", "pro20"]);
        assert_eq!(case.settings()["model"], json!("sonnet"));
        assert_eq!(case.config()["profile"], json!("pro20"));
    }

    #[test]
    fn the_settings_line_shows_values_as_settings_json_holds_them() {
        let case = Case::new();
        let result = case.cli_ok(&["install", "--no-tools", "--profile", "pro20"]);
        let line = "- Settings set by claude-shield: model=sonnet, advisorModel=opus, effortLevel=medium, \
                    promptSuggestionEnabled=false, awaySummaryEnabled=false.";
        assert!(result.stdout.contains(line), "{}", result.stdout);
    }
}

mod config_upgrade_test {
    use super::*;

    fn installed_with(config: Value) -> Case {
        let case = Case::new();
        case.sandbox.write_config(&config);
        case.install();
        case
    }

    #[test]
    fn the_old_default_window_ratio_is_raised() {
        let case = installed_with(json!({"guards": {"handoff_window_ratio": 0.6}}));
        assert_eq!(case.config()["guards"]["handoff_window_ratio"], json!(0.8));
    }

    #[test]
    fn a_window_ratio_chosen_by_the_user_is_kept() {
        let case = installed_with(json!({"guards": {"handoff_window_ratio": 0.7}}));
        assert_eq!(case.config()["guards"]["handoff_window_ratio"], json!(0.7));
    }

    #[test]
    fn the_old_fable_review_of_max100_becomes_opus() {
        let description = "Claude Max ($100): Opus plans, Sonnet builds, Fable advises and reviews.";
        let max100 = json!({"description": description, "run": {"review_model": "fable"}});
        let case = installed_with(json!({"profiles": {"max100": max100}}));
        let config = case.config();
        let saved = &config["profiles"]["max100"];
        assert_eq!(saved["run"]["review_model"], json!("opus"));
        let new_description = "made for Claude Max ($100). Opus plans and reviews, Sonnet builds, Fable advises.";
        assert_eq!(saved["description"], json!(new_description));
        assert_eq!(saved["settings"]["advisorModel"], json!("fable"));
    }

    #[test]
    fn a_review_model_chosen_by_the_user_is_kept() {
        let case = installed_with(json!({"profiles": {"max100": {"run": {"review_model": "sonnet"}}}}));
        assert_eq!(case.config()["profiles"]["max100"]["run"]["review_model"], json!("sonnet"));
    }
}

mod companion_tools_test {
    use super::*;

    /// A package manager stub that records its call, then puts `creates` (a recording stub) on PATH.
    fn package_manager(case: &Case, name: &str, creates: &str) {
        let shelf = case.sandbox.tmp.join("shelf");
        fs::create_dir_all(&shelf).unwrap();
        let packaged = case.sandbox.recording_stub_in(&shelf, creates);
        let target = case.sandbox.stubs.join(creates);
        let recording = case.sandbox.recording_lines(name);
        let body = format!("{recording}cp \"{}\" \"{}\"\n", packaged.display(), target.display());
        case.sandbox.stub(name, &body);
    }

    #[test]
    fn tools_install_through_package_managers_only() {
        let case = Case::new();
        package_manager(&case, "cargo", "rtk");
        package_manager(&case, "uv", "graphify");
        package_manager(&case, "npm", "caveman");
        case.sandbox.recording_stub("curl");
        let result = case.cli_ok(&["install", "--with-tools"]);
        let rtk_line = "rtk: installed with `cargo install --git https://github.com/rtk-ai/rtk --rev 5e0f92cd108fc5a985022c5eb525a401f97fa11f rtk`";
        assert!(result.stdout.contains(rtk_line), "{}", result.stdout);
        assert!(result.stdout.contains("graphify: installed with `uv tool install graphifyy`"), "{}", result.stdout);
        assert!(result.stdout.contains("caveman: installed with `npm install -g @caveman-ai/cli`"), "{}", result.stdout);
        assert!(case.sandbox.stub_calls("curl").is_empty());
        let rtk_calls = case.sandbox.stub_calls("rtk");
        assert!(rtk_calls.contains(&strings(&["init", "--global", "--auto-patch"])), "{rtk_calls:?}");
        let graphify_calls = case.sandbox.stub_calls("graphify");
        assert!(graphify_calls.contains(&strings(&["install", "--platform", "claude"])), "{graphify_calls:?}");
    }

    #[test]
    fn missing_package_managers_give_manual_steps() {
        let case = Case::new();
        let result = case.cli_ok(&["install", "--with-tools"]);
        assert!(result.stdout.contains("rtk: not installed."), "{}", result.stdout);
        assert!(result.stdout.contains("uv tool install graphifyy"), "{}", result.stdout);
    }

    #[test]
    fn tools_turned_off_in_config() {
        let case = Case::new();
        case.sandbox.write_config(&json!({"tools": {"rtk": false, "graphify": false, "caveman": false}}));
        package_manager(&case, "cargo", "rtk");
        let result = case.cli_ok(&["install", "--with-tools"]);
        assert!(result.stdout.contains("rtk: skipped (turned off in config)."), "{}", result.stdout);
        for call in case.sandbox.stub_calls("cargo") {
            assert_ne!(call[0], "install", "nothing is installed with cargo: {call:?}");
        }
    }

    /// `rtk init --global` writes its hook into settings.json in the middle of the install, as
    /// the real rtk does; the settings claude-shield then saves keep it.
    #[test]
    fn the_hook_rtk_writes_during_the_install_is_kept() {
        let case = Case::new();
        let rtk_settings = json!({"hooks": {
            "PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "rtk hook claude"}]}],
        }});
        let rtk_settings_file = case.sandbox.tmp.join("rtk-settings.json");
        write_json(&rtk_settings_file, &rtk_settings);
        let settings_path = case.sandbox.settings_path();
        let recording = case.sandbox.recording_lines("rtk");
        let copy = format!("cp \"{}\" \"{}\"", rtk_settings_file.display(), settings_path.display());
        let body = format!("{recording}if [ \"$1\" = init ]; then {copy}; fi\n");
        case.sandbox.stub("rtk", &body);
        let result = case.cli_ok(&["install", "--with-tools"]);
        assert!(result.stdout.contains("rtk: hook added to Claude Code"), "{}", result.stdout);
        assert!(result.stdout.contains("- Noisy-command guard: off"), "{}", result.stdout);
        let settings = case.settings();
        let rtk_hook_kept = settings.to_string().contains("rtk hook claude");
        assert!(rtk_hook_kept, "{settings}");
        let manifest = read_json(&case.shield_home.join("installed.json"));
        assert_eq!(manifest["hooks_key_existed"], json!(false), "rtk created \"hooks\", not the user");
    }
}

mod profile_choice_test {
    use super::*;

    #[test]
    fn a_first_install_with_no_terminal_takes_pro20() {
        let case = Case::new();
        let result = case.install();
        assert_eq!(case.config()["profile"], json!("pro20"));
        assert_eq!(case.settings()["advisorModel"], json!("opus"));
        assert!(result.stdout.contains("- Profile: pro20."), "{}", result.stdout);
    }

    #[test]
    fn a_saved_profile_is_kept() {
        let case = Case::new();
        case.sandbox.write_config(&json!({"profile": "max100"}));
        case.install();
        assert_eq!(case.config()["profile"], json!("max100"));
    }

    #[test]
    fn doctor_names_the_profile_without_claiming_the_plan() {
        let case = Case::new();
        case.install();
        let result = case.sandbox.cli(&["doctor"]);
        let row = "[OK] Profile pro20, made for Claude Pro ($20). Sonnet does the work, Opus advises, Haiku explores.";
        assert!(result.stdout.contains(row), "{}", result.stdout);
    }
}

mod path_hint_test {
    use super::*;

    fn install_with(case: &Case, extra_env: &[(&str, &str)]) -> Output {
        let sandbox = &case.sandbox;
        let result = sandbox.cli_with(&sandbox.tmp, &["install", "--no-tools"], "", extra_env);
        assert_eq!(result.code, 0, "{}", result.both());
        result
    }

    #[test]
    fn a_folder_missing_from_path_gets_the_line_for_the_shell() {
        let case = Case::new();
        let result = install_with(&case, &[("SHELL", "/bin/zsh")]);
        let folder = case.sandbox.home.join(".local/bin");
        let warning = format!("Warning: {} is not in your PATH, so your terminal will not find `claude-shield`.", folder.display());
        assert!(result.stdout.contains(&warning), "{}", result.stdout);
        let command = "\n  echo 'export PATH=\"$HOME/.local/bin:$PATH\"' >> ~/.zshrc\n";
        assert!(result.stdout.contains(command), "{}", result.stdout);
    }

    #[test]
    fn an_install_without_claude_gives_the_install_page() {
        let case = Case::new();
        fs::remove_file(case.sandbox.stubs.join("claude")).unwrap();
        let result = install_with(&case, &[]);
        let warning = "Warning: The `claude` command is not in PATH. Install Claude Code from https://code.claude.com/docs/en/setup, then open a new terminal.";
        assert!(result.stdout.contains(warning), "{}", result.stdout);
    }

    #[test]
    fn a_launcher_in_the_folder_gets_only_the_path_warning() {
        let case = Case::new();
        fs::remove_file(case.sandbox.stubs.join("claude")).unwrap();
        let folder = case.sandbox.home.join(".local/bin");
        case.sandbox.stub_in(&folder, "claude", "exit 0");
        let result = install_with(&case, &[]);
        assert!(result.stdout.contains("is not in your PATH"), "{}", result.stdout);
        assert!(!result.stdout.contains("Install Claude Code"), "{}", result.stdout);
    }

    #[test]
    fn a_folder_in_path_gets_no_warning() {
        let case = Case::new();
        let folder = case.sandbox.home.join(".local/bin");
        let path = format!("{}:{}", folder.display(), case.sandbox.path_value);
        let result = install_with(&case, &[("SHELL", "/bin/zsh"), ("PATH", &path)]);
        assert!(!result.stdout.contains("not in your PATH"), "{}", result.stdout);
    }
}

mod companion_consent_test {
    use super::*;

    #[test]
    fn without_a_terminal_no_tool_is_added() {
        let case = Case::new();
        case.sandbox.recording_stub("cargo");
        case.sandbox.recording_stub("uv");
        case.sandbox.recording_stub("npm");
        let result = case.cli_ok(&["install"]);
        let line = "- Companion tools: not added, there is no terminal to ask. To add them, run the install again with --with-tools.";
        assert!(result.stdout.contains(line), "{}", result.stdout);
        for manager in ["cargo", "uv", "npm"] {
            assert!(case.sandbox.stub_calls(manager).is_empty(), "{manager} ran");
        }
    }

    #[test]
    fn with_tools_and_no_tools_are_one_choice() {
        let case = Case::new();
        let result = case.sandbox.cli(&["install", "--with-tools", "--no-tools"]);
        assert_eq!(result.code, 2, "{}", result.both());
        assert!(result.stderr.contains("use --with-tools or --no-tools, not both"), "{}", result.stderr);
    }

    #[test]
    fn uninstall_says_which_tools_stay_and_how_to_remove_them() {
        let case = Case::new();
        let cargo_bin = case.sandbox.home.join(".cargo/bin");
        case.sandbox.recording_stub_in(&cargo_bin, "rtk");
        case.install();
        let result = case.cli_ok(&["uninstall"]);
        let line = "- rtk stays installed. To remove it: rtk init --global --uninstall, then cargo uninstall rtk.";
        assert!(result.stdout.contains(line), "{}", result.stdout);
        assert!(!result.stdout.contains("caveman stays"), "{}", result.stdout);
    }

    /// An rtk cargo did not install is removed the way it came: Homebrew for a link into the
    /// Cellar, deleting the file for any other.
    #[test]
    fn uninstall_gives_the_removal_of_an_rtk_cargo_did_not_install() {
        let case = Case::new();
        let cellar_rtk = case.sandbox.tmp.join("homebrew/Cellar/rtk/1.2.1/bin");
        let program = case.sandbox.recording_stub_in(&cellar_rtk, "rtk");
        let link = case.sandbox.stubs.join("rtk");
        std::os::unix::fs::symlink(&program, &link).unwrap();
        case.install();
        let result = case.cli_ok(&["uninstall"]);
        let homebrew = "- rtk stays installed. To remove it: rtk init --global --uninstall, then brew uninstall rtk.";
        assert!(result.stdout.contains(homebrew), "{}", result.stdout);
        fs::remove_file(&link).unwrap();
        let other = case.sandbox.recording_stub("rtk");
        case.install();
        let result = case.cli_ok(&["uninstall"]);
        let elsewhere = format!("- rtk stays installed. To remove it: rtk init --global --uninstall, then delete {}.", other.display());
        assert!(result.stdout.contains(&elsewhere), "{}", result.stdout);
        fs::remove_file(&other).unwrap();
        let shelf = case.sandbox.tmp.join("opt/rtk/bin");
        let target = case.sandbox.recording_stub_in(&shelf, "rtk");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        case.install();
        let result = case.cli_ok(&["uninstall"]);
        let real_target = fs::canonicalize(&target).unwrap();
        let linked = format!(
            "- rtk stays installed. To remove it: rtk init --global --uninstall, then delete {} and the link {} to it.",
            real_target.display(),
            link.display()
        );
        assert!(result.stdout.contains(&linked), "{}", result.stdout);
    }

    #[test]
    fn uninstall_names_the_savings_history_it_keeps_or_deletes() {
        let case = Case::new();
        case.install();
        let kept = case.cli_ok(&["uninstall"]);
        assert!(kept.stdout.contains("Config, settings backups and the savings history kept in"), "{}", kept.stdout);
        case.install();
        let purged = case.cli_ok(&["uninstall", "--purge"]);
        assert!(purged.stdout.contains("deleted (config, backups, state, savings history)."), "{}", purged.stdout);
    }
}

mod tokeneconomizer_test {
    use super::*;
    use std::io::{Read, Write};
    use std::thread;
    use std::time::Duration;

    /// git, claude and a Python 3.10 all found, and the other companion tools turned off, so
    /// TokenEconomizer is the only tool the install asks about.
    fn ready(case: &Case) {
        te_git(case);
        case.sandbox.recording_stub("claude");
        te_pythons(case, 0);
        case.sandbox.write_config(&json!({"tools": {"rtk": false, "graphify": false, "caveman": false}}));
    }

    /// The calls that went to `claude plugin`.
    fn plugin_calls(case: &Case) -> Vec<Vec<String>> {
        let mut calls = Vec::new();
        for call in case.sandbox.stub_calls("claude") {
            let is_plugin = call.first().map(String::as_str) == Some("plugin");
            if is_plugin {
                calls.push(call);
            }
        }
        calls
    }

    fn assert_nothing_ran(case: &Case) {
        let git_calls = case.sandbox.stub_calls("te-git");
        assert!(git_calls.is_empty(), "{git_calls:?}");
        let plugin_calls = plugin_calls(case);
        assert!(plugin_calls.is_empty(), "{plugin_calls:?}");
    }

    /// The report line about TokenEconomizer, empty when there is none.
    fn te_line(stdout: &str) -> String {
        for line in stdout.lines() {
            if line.contains("tokeneconomizer: ") {
                return line.to_string();
            }
        }
        String::new()
    }

    /// `install --profile pro20` on a terminal where the person types y, None without one. The
    /// screen is read throughout: the terminal echoes the y, and an echo nobody reads keeps the
    /// install from exiting.
    fn install_answering_yes(case: &Case) -> Option<Output> {
        let started = case.sandbox.start_cli_on_terminal(&case.sandbox.tmp, &["install", "--profile", "pro20"]);
        let Some((process, mut terminal)) = started else {
            eprintln!("skipped: no pseudo-terminal here (a sandbox)");
            return None;
        };
        terminal.write_all(b"y\n").unwrap();
        let mut screen = terminal.try_clone().unwrap();
        thread::spawn(move || {
            let mut shown = Vec::new();
            let _ = screen.read_to_end(&mut shown);
        });
        let result = finish(process, "", Duration::from_secs(60));
        drop(terminal);
        Some(result)
    }

    /// `install --with-tools` over `settings`, with everything TokenEconomizer needs found.
    fn install_over(settings: &Value) -> (Case, Output) {
        let case = Case::new();
        ready(&case);
        case.write_settings(settings);
        let result = case.cli_ok(&["install", "--with-tools"]);
        (case, result)
    }

    /// Any trace of TokenEconomizer in Claude Code's settings means the user has it their own way:
    /// on, turned off, or only its marketplace added.
    #[test]
    fn install_leaves_a_tokeneconomizer_the_user_added_alone() {
        let enabled = json!({"enabledPlugins": {"tokeneconomizer@my-fork": true}});
        let (case, result) = install_over(&enabled);
        assert!(te_line(&result.stdout).contains("tokeneconomizer: already installed."), "{}", result.stdout);
        assert_nothing_ran(&case);
        let turned_off = json!({"enabledPlugins": {"tokeneconomizer@tokeneconomizer": false}});
        let (case, result) = install_over(&turned_off);
        let off_line = "tokeneconomizer: installed but turned off in Claude Code.";
        assert!(te_line(&result.stdout).contains(off_line), "{}", result.stdout);
        assert!(result.stdout.contains("claude plugin enable tokeneconomizer@tokeneconomizer"), "{}", result.stdout);
        assert_nothing_ran(&case);
        let source = json!({"source": "directory", "path": "/elsewhere/TokenEconomizer"});
        let marketplace_only = json!({"extraKnownMarketplaces": {"tokeneconomizer": {"source": source}}});
        let (case, result) = install_over(&marketplace_only);
        assert!(te_line(&result.stdout).contains("left as is"), "{}", result.stdout);
        assert_nothing_ran(&case);
    }

    /// Asked on a terminal, a typed yes clones TokenEconomizer at the pinned commit and adds that
    /// folder to Claude Code as a plugin marketplace.
    #[test]
    fn install_adds_tokeneconomizer_at_its_pinned_commit() {
        let case = Case::new();
        ready(&case);
        let Some(result) = install_answering_yes(&case) else {
            return;
        };
        assert_eq!(result.code, 0, "{}", result.both());
        let clone = te_clone(&case).display().to_string();
        let cloned = strings(&["clone", "--quiet", "https://github.com/microsoft/TokenEconomizer", &clone]);
        let pinned = strings(&["-C", &clone, "checkout", "--quiet", "--detach", TE_REV]);
        assert_eq!(case.sandbox.stub_calls("te-git"), vec![cloned, pinned]);
        let marketplace = strings(&["plugin", "marketplace", "add", &clone]);
        let plugin = strings(&["plugin", "install", "tokeneconomizer@tokeneconomizer"]);
        assert_eq!(plugin_calls(&case), vec![marketplace, plugin]);
        assert!(result.stdout.contains("tokeneconomizer: installed at commit 7993da5"), "{}", result.stdout);
    }

    /// Without Python 3.10 its hooks do nothing, so it is not offered.
    #[test]
    fn install_skips_tokeneconomizer_without_python_3_10() {
        let case = Case::new();
        ready(&case);
        te_pythons(&case, 1);
        let Some(result) = install_answering_yes(&case) else {
            return;
        };
        assert_eq!(result.code, 0, "{}", result.both());
        assert!(te_line(&result.stdout).contains("tokeneconomizer: not installed"), "{}", result.stdout);
        assert!(result.stdout.contains("Python 3.10"), "{}", result.stdout);
        assert_nothing_ran(&case);
    }

    /// Its loop judge is a billed model call, so only a typed yes adds it, never --with-tools.
    #[test]
    fn install_with_tools_does_not_add_tokeneconomizer() {
        let case = Case::new();
        ready(&case);
        let result = case.cli_ok(&["install", "--with-tools"]);
        let line = "tokeneconomizer: not added, it needs your typed yes.";
        assert!(te_line(&result.stdout).contains(line), "{}", result.stdout);
        assert_nothing_ran(&case);
        // Refused before anything is probed, whatever it would need.
        te_pythons(&case, 1);
        let without_python = case.cli_ok(&["install", "--with-tools"]);
        assert!(te_line(&without_python.stdout).contains(line), "{}", without_python.stdout);
    }

    /// Once its marketplace is added, a second install leaves it alone, so a plugin install that
    /// fails gets the one command that finishes the job.
    #[test]
    fn a_failed_plugin_install_names_the_command_that_finishes_it() {
        let case = Case::new();
        ready(&case);
        let recording = case.sandbox.recording_lines("claude");
        let body = format!("{recording}if [ \"$1 $2\" = \"plugin install\" ]; then exit 1; fi\nexit 0\n");
        case.sandbox.stub("claude", &body);
        let Some(result) = install_answering_yes(&case) else {
            return;
        };
        let stopped = "install stopped at `claude plugin install tokeneconomizer@tokeneconomizer`";
        assert!(te_line(&result.stdout).contains(stopped), "{}", result.stdout);
        let hint = "To finish it: claude plugin install tokeneconomizer@tokeneconomizer";
        assert!(result.stdout.contains(hint), "{}", result.stdout);
        assert!(!result.stdout.contains("To try again"), "{}", result.stdout);
    }

    /// An install stopped after the clone, or a plugin the user removed, leaves the folder: a
    /// second clone into it would fail every time.
    #[test]
    fn install_reuses_the_folder_an_earlier_install_left() {
        let case = Case::new();
        ready(&case);
        let clone = te_clone(&case);
        fs::create_dir_all(clone.join(".git")).unwrap();
        let Some(result) = install_answering_yes(&case) else {
            return;
        };
        assert_eq!(result.code, 0, "{}", result.both());
        let clone = clone.display().to_string();
        let fetched = strings(&["-C", &clone, "fetch", "--quiet", "origin", TE_REV]);
        let pinned = strings(&["-C", &clone, "checkout", "--quiet", "--detach", TE_REV]);
        assert_eq!(case.sandbox.stub_calls("te-git"), vec![fetched, pinned]);
        let marketplace = strings(&["plugin", "marketplace", "add", &clone]);
        let plugin = strings(&["plugin", "install", "tokeneconomizer@tokeneconomizer"]);
        assert_eq!(plugin_calls(&case), vec![marketplace, plugin]);
    }

    #[test]
    fn doctor_says_where_tokeneconomizer_stands() {
        let case = Case::new();
        case.install();
        let missing = case.sandbox.cli(&["doctor"]);
        assert!(missing.stdout.contains("tokeneconomizer is not installed"), "{}", missing.stdout);
        assert!(!missing.stdout.contains("does nothing without Python"), "{}", missing.stdout);
        enable_tokeneconomizer(&case);
        te_pythons(&case, 0);
        let without_catalog = case.sandbox.cli(&["doctor"]);
        assert!(without_catalog.stdout.contains("/tokeneconomizer:toolprune refresh-catalog"), "{}", without_catalog.stdout);
        let catalog = case.sandbox.home.join(".tokeneconomizer/hosts/claude/catalog.json");
        write(&catalog, "{}");
        let enabled = case.sandbox.cli(&["doctor"]);
        assert!(enabled.stdout.contains("tokeneconomizer: enabled in Claude Code."), "{}", enabled.stdout);
        assert!(!enabled.stdout.contains("refresh-catalog"), "{}", enabled.stdout);
        assert!(!enabled.stdout.contains("does nothing without Python"), "{}", enabled.stdout);
        te_pythons(&case, 1);
        let old_python = case.sandbox.cli(&["doctor"]);
        assert!(old_python.stdout.contains("tokeneconomizer does nothing without Python 3.10"), "{}", old_python.stdout);
        let mut settings = case.settings();
        settings["enabledPlugins"]["tokeneconomizer@tokeneconomizer"] = json!(false);
        case.write_settings(&settings);
        let turned_off = case.sandbox.cli(&["doctor"]);
        let line = "tokeneconomizer is turned off in Claude Code. To turn it on: claude plugin enable tokeneconomizer@tokeneconomizer";
        assert!(turned_off.stdout.contains(line), "{}", turned_off.stdout);
        assert!(!turned_off.stdout.contains("does nothing without Python"), "{}", turned_off.stdout);
    }

    /// A Python whose output cannot be read counts as none, and the rest of the report still prints.
    #[test]
    fn doctor_reads_past_a_python_it_cannot_probe() {
        let case = Case::new();
        case.install();
        enable_tokeneconomizer(&case);
        case.sandbox.stub("python3", "printf '\\377'\nexit 0\n");
        let result = case.sandbox.cli(&["doctor"]);
        assert!(result.stdout.contains("tokeneconomizer does nothing without Python 3.10"), "{}", result.both());
        assert!(result.stdout.contains("refresh-catalog"), "{}", result.both());
    }

    /// Claude Code sets the env block of settings.json in its sessions, where the plugin reads it.
    #[test]
    fn doctor_finds_the_catalog_where_settings_json_puts_it() {
        let case = Case::new();
        case.install();
        enable_tokeneconomizer(&case);
        te_pythons(&case, 0);
        let state = case.sandbox.tmp.join("te-state");
        write(&state.join("hosts/claude/catalog.json"), "{}");
        let mut settings = case.settings();
        settings["env"]["TOKENECONOMIZER_HOME"] = json!(state.display().to_string());
        case.write_settings(&settings);
        let result = case.sandbox.cli(&["doctor"]);
        assert!(result.stdout.contains("tokeneconomizer: enabled in Claude Code."), "{}", result.stdout);
        assert!(!result.stdout.contains("refresh-catalog"), "{}", result.stdout);
    }

    /// Its tool pruning writes deny rules into each repository's .claude/settings.local.json,
    /// which removing the plugin leaves behind.
    #[test]
    fn uninstall_says_how_to_remove_tokeneconomizer() {
        let case = Case::new();
        enable_tokeneconomizer(&case);
        case.install();
        let result = case.cli_ok(&["uninstall"]);
        let line = "- tokeneconomizer stays installed. To remove it: /tokeneconomizer:toolprune restore in each repository where it left tools out, then claude plugin uninstall tokeneconomizer@tokeneconomizer.";
        assert!(result.stdout.contains(line), "{}", result.stdout);
    }

    /// Claude Code reads the plugin from claude-shield's clone, so deleting it would break a
    /// plugin the uninstall says stays installed.
    #[test]
    fn purge_keeps_the_clone_claude_code_reads_tokeneconomizer_from() {
        let case = Case::new();
        let clone = te_clone(&case);
        fs::create_dir_all(clone.join("plugin")).unwrap();
        enable_tokeneconomizer(&case);
        add_tokeneconomizer_marketplace(&case, &clone);
        case.install();
        let result = case.cli_ok(&["uninstall", "--purge"]);
        assert!(clone.join("plugin").is_dir());
        assert!(is_gone(&case.shield_home.join("config.json")));
        let line = format!("except {}, which Claude Code reads TokenEconomizer from.", clone.display());
        assert!(result.stdout.contains(&line), "{}", result.stdout);
        let removal = format!("then claude plugin uninstall tokeneconomizer@tokeneconomizer, then claude plugin marketplace remove tokeneconomizer and delete {}.", clone.display());
        assert!(result.stdout.contains(&removal), "{}", result.stdout);
    }

    /// Only the marketplace is left after a plugin install that failed, so no removal line names
    /// it: the purge line gives the command that lets the clone go.
    #[test]
    fn purge_names_the_marketplace_that_keeps_the_clone() {
        let case = Case::new();
        let clone = te_clone(&case);
        fs::create_dir_all(clone.join("plugin")).unwrap();
        case.write_settings(&json!({}));
        add_tokeneconomizer_marketplace(&case, &clone);
        case.install();
        let result = case.cli_ok(&["uninstall", "--purge"]);
        assert!(clone.join("plugin").is_dir());
        let line = format!(
            "except {}, which Claude Code reads TokenEconomizer from. Delete it after `claude plugin marketplace remove tokeneconomizer`.",
            clone.display()
        );
        assert!(result.stdout.contains(&line), "{}", result.stdout);
    }

    /// A marketplace that still names a clone deleted by hand keeps nothing.
    #[test]
    fn purge_keeps_nothing_for_a_clone_that_is_gone() {
        let case = Case::new();
        case.write_settings(&json!({}));
        add_tokeneconomizer_marketplace(&case, &te_clone(&case));
        case.install();
        let result = case.cli_ok(&["uninstall", "--purge"]);
        assert!(is_gone(&case.shield_home), "{}", result.stdout);
        assert!(!result.stdout.contains("except"), "{}", result.stdout);
    }

    #[test]
    fn purge_deletes_a_clone_claude_code_does_not_read() {
        let case = Case::new();
        fs::create_dir_all(te_clone(&case).join(".git")).unwrap();
        case.install();
        let result = case.cli_ok(&["uninstall", "--purge"]);
        assert!(is_gone(&case.shield_home), "{}", result.stdout);
        assert!(!result.stdout.contains("except"), "{}", result.stdout);
    }

}

mod upgrade_test {
    use super::*;

    /// Every claude-shield hook entry of `settings` set to `command`, PreCompact's to `pre_compact`.
    fn point_hooks(settings: &mut Value, command: &str, pre_compact: &str) {
        let events = settings["hooks"].as_object_mut().unwrap();
        for (event, groups) in events.iter_mut() {
            let mut replacement = command;
            if event == "PreCompact" {
                replacement = pre_compact;
            }
            for group in groups.as_array_mut().unwrap() {
                for hook in group["hooks"].as_array_mut().unwrap() {
                    if settings_file::is_shield_hook(hook) {
                        hook["command"] = json!(replacement);
                    }
                }
            }
        }
    }

    /// What claude-shield 0.1.0 left on this machine: app/ with its hook program, hook entries on
    /// it (PreCompact still on the Python hook of earlier installs), the link into app/bin,
    /// hook_binary in installed.json, and no bin/ folder. Returns app/.
    fn make_old_layout(case: &Case) -> PathBuf {
        let app = case.shield_home.join("app");
        for folder in ["hooks", "bin", "lib/shield"] {
            fs::create_dir_all(app.join(folder)).unwrap();
        }
        let rust_hook = app.join("hooks/shield-hook");
        let python_hook = app.join("hooks/shield_hook.py");
        let launcher = app.join("bin/claude-shield");
        write(&rust_hook, "#!/bin/sh\n");
        write(&python_hook, "");
        write(&launcher, "#!/bin/sh\n");
        write(&app.join("VERSION"), "0.1.0\n");
        let mut settings = case.settings();
        let python = python_hook.display();
        let python_command = format!("test -f \"{python}\" || exit 0; exec \"/usr/bin/python3\" \"{python}\"");
        point_hooks(&mut settings, &hook_command_on(&rust_hook), &python_command);
        case.write_settings(&settings);
        fs::remove_file(case.bin_link()).unwrap();
        std::os::unix::fs::symlink(&launcher, case.bin_link()).unwrap();
        let mut manifest = case.manifest();
        manifest["hook_binary"] = json!(rust_hook.display().to_string());
        // A reinstall from ~/.local/bin recorded the app itself as the source.
        manifest["source"] = json!(app.display().to_string());
        manifest["version"] = json!("0.1.0");
        write(&case.shield_home.join("installed.json"), &manifest.to_string());
        fs::remove_dir_all(case.shield_home.join("bin")).unwrap();
        app
    }

    #[test]
    fn an_install_over_the_old_layout_replaces_it() {
        let case = Case::with_user_settings();
        case.install();
        let app = make_old_layout(&case);
        let result = case.install();
        let settings = case.settings();
        assert_eq!(added_events(&user_settings(), &settings), once_each(&SHIELD_EVENTS));
        let expected = hook_command_on(&case.program());
        for (event, hook) in added_hooks(&user_settings(), &settings) {
            assert_eq!(hook["command"], json!(expected), "{event}");
        }
        assert!(is_gone(&app));
        let removed_line = format!("- Old install removed: {}.", app.display());
        assert!(result.stdout.contains(&removed_line), "{}", result.stdout);
        assert_eq!(fs::read_link(case.bin_link()).unwrap(), case.program());
        let manifest = case.manifest();
        assert!(manifest.get("hook_binary").is_none(), "{manifest}");
        assert!(manifest.get("source").is_none(), "app/ is no checkout: {manifest}");
        case.cli_ok(&["uninstall"]);
        assert_eq!(case.settings(), user_settings());
    }
}

mod update_test {
    use super::*;

    /// A checkout cloned from a bare repository that is one commit ahead, with a crate manifest.
    struct Checkout {
        bare: PathBuf,
        path: PathBuf,
    }

    impl Checkout {
        fn new(case: &Case) -> Checkout {
            let sandbox = &case.sandbox;
            let work = sandbox.make_repo("work", &[("Cargo.toml", "[package]\nname = \"claude-shield\"\n")]);
            let bare = sandbox.tmp.join("bare.git");
            let path = sandbox.tmp.join("checkout");
            let work_text = work.display().to_string();
            let bare_text = bare.display().to_string();
            let path_text = path.display().to_string();
            sandbox.git(&sandbox.tmp, &["clone", "-q", "--bare", &work_text, &bare_text]);
            sandbox.git(&sandbox.tmp, &["clone", "-q", &bare_text, &path_text]);
            write(&work.join("NEWS.md"), "new\n");
            sandbox.git(&work, &["add", "-A"]);
            sandbox.git(&work, &["commit", "-q", "-m", "news"]);
            sandbox.git(&work, &["push", "-q", &bare_text, "HEAD"]);
            Checkout { bare, path }
        }

        fn head(&self, case: &Case) -> String {
            case.sandbox.git(&self.path, &["rev-parse", "HEAD"])
        }

        fn upstream_head(&self, case: &Case) -> String {
            case.sandbox.git(&self.bare, &["rev-parse", "HEAD"])
        }

    }

    /// An install whose recorded checkout is a fresh Checkout.
    fn installed_with_checkout() -> (Case, Checkout) {
        let case = Case::with_user_settings();
        let checkout = Checkout::new(&case);
        let source = checkout.path.display().to_string();
        case.cli_ok(&["install", "--no-tools", "--source", &source]);
        (case, checkout)
    }

    /// A cargo stub that records its call, then leaves at <target>/release/claude-shield a
    /// program that records its own call and runs the test binary.
    fn building_cargo(case: &Case, checkout: &Checkout) {
        building_cargo_with(case, checkout, "");
    }

    /// building_cargo, with `extra` run after the call is recorded and before the build.
    fn building_cargo_with(case: &Case, checkout: &Checkout, extra: &str) {
        let sandbox = &case.sandbox;
        let shelf = sandbox.tmp.join("shelf");
        fs::create_dir_all(&shelf).unwrap();
        let stdin_kind = sandbox.tmp.join("built.stdin");
        let record_stdin = format!("if [ -c /dev/stdin ]; then echo device; else echo other; fi > \"{}\"\n", stdin_kind.display());
        let wrapper_body = format!("{}{record_stdin}exec \"{BIN}\" \"$@\"\n", sandbox.recording_lines("built"));
        let wrapper = sandbox.stub_in(&shelf, "claude-shield", &wrapper_body);
        let release = checkout.path.join("target/release");
        let built = release.join("claude-shield");
        let recording = sandbox.recording_lines("cargo");
        let copy = format!("mkdir -p \"{}\"\ncp \"{}\" \"{}\"\n", release.display(), wrapper.display(), built.display());
        sandbox.stub("cargo", &format!("{recording}{extra}{copy}"));
    }

    fn failing_cargo(case: &Case) {
        let recording = case.sandbox.recording_lines("cargo");
        let failure = "echo 'error: could not compile `claude-shield`' >&2\nexit 101\n";
        case.sandbox.stub("cargo", &format!("{recording}{failure}"));
    }

    impl Case {
        /// `claude-shield update`, run only when the recorded checkout sits in the sandbox, since
        /// an update pulls and builds that folder.
        fn update(&self) -> Output {
            self.update_with(&[])
        }

        fn update_with(&self, options: &[&str]) -> Output {
            let manifest_path = self.shield_home.join("installed.json");
            if manifest_path.exists() {
                let manifest = read_json(&manifest_path);
                if let Some(source) = manifest.get("source").and_then(Value::as_str) {
                    let inside = Path::new(source).starts_with(&self.sandbox.tmp);
                    assert!(inside, "the recorded checkout {source} is outside the sandbox");
                }
            }
            let mut args = vec!["update"];
            args.extend_from_slice(options);
            self.sandbox.cli(&args)
        }
    }

    #[test]
    fn update_without_install() {
        let case = Case::new();
        let result = case.update();
        assert_eq!(result.code, 1);
        let expected = "Result: no install found. Run `claude-shield install` first.\n";
        assert_eq!(result.stdout, expected);
    }

    #[test]
    fn update_without_a_recorded_checkout() {
        let case = Case::with_user_settings();
        case.install();
        let result = case.update();
        assert_eq!(result.code, 1);
        let expected = "Result: this install has no checkout to update from. Download the latest release from https://github.com/NdekoCode/claude-shield/releases/latest and run its `claude-shield install`, or run ./install.sh from a new checkout.\n";
        assert_eq!(result.stdout, expected);
    }

    #[test]
    fn update_from_a_folder_without_the_crate() {
        let case = Case::with_user_settings();
        let folder = case.sandbox.make_repo("not-shield", &[]);
        let source = folder.display().to_string();
        case.cli_ok(&["install", "--no-tools", "--source", &source]);
        let result = case.update();
        assert_eq!(result.code, 1);
        assert!(result.stdout.contains("this install has no checkout to update from"), "{}", result.stdout);
    }

    #[test]
    fn update_without_cargo_changes_nothing() {
        let (case, checkout) = installed_with_checkout();
        let before = checkout.head(&case);
        let result = case.update();
        assert_eq!(result.code, 1);
        let expected = "Result: cargo is not installed, so the update cannot be built. Install Rust from https://rustup.rs, then run `claude-shield update` again.\n";
        assert_eq!(result.stdout, expected);
        assert_eq!(checkout.head(&case), before, "nothing is pulled before the checks pass");
    }

    #[test]
    fn update_pulls_builds_and_installs_the_new_program() {
        let (case, checkout) = installed_with_checkout();
        building_cargo(&case, &checkout);
        let result = case.update();
        assert_eq!(result.code, 0, "{}", result.both());
        assert_eq!(checkout.head(&case), checkout.upstream_head(&case));
        let cargo_manifest = checkout.path.join("Cargo.toml").display().to_string();
        let target_dir = checkout.path.join("target").display().to_string();
        let build = strings(&["build", "--release", "--quiet", "--manifest-path", &cargo_manifest, "--target-dir", &target_dir]);
        assert_eq!(case.sandbox.stub_calls("cargo"), vec![build]);
        let source = checkout.path.display().to_string();
        let install = strings(&["install", "--no-tools", "--source", &source]);
        assert_eq!(case.sandbox.stub_calls("built"), vec![install]);
        assert!(result.stdout.starts_with("Source updated with git pull.\n"), "{}", result.stdout);
        assert!(result.stdout.contains("Result: claude-shield"), "{}", result.stdout);
    }

    #[test]
    fn update_with_tools_leaves_rtk_at_its_commit() {
        let (case, checkout) = installed_with_checkout();
        let cargo_bin = case.sandbox.home.join(".cargo/bin");
        case.sandbox.recording_stub_in(&cargo_bin, "rtk");
        let listed = "rtk v0.48.0 (https://github.com/rtk-ai/rtk#5e0f92cd):\n    rtk\n";
        let list_branch = format!("if [ \"$1 $2\" = \"install --list\" ]; then\n  printf '%s' '{listed}'\n  exit 0\nfi\n");
        building_cargo_with(&case, &checkout, &list_branch);
        let result = case.update_with(&["--tools"]);
        assert_eq!(result.code, 0, "{}", result.both());
        let line = "- rtk: up to date (commit 5e0f92c, the one claude-shield pins).";
        assert!(result.stdout.contains(line), "{}", result.stdout);
        let calls = case.sandbox.stub_calls("cargo");
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert_eq!(calls[1], strings(&["install", "--list"]));
        assert!(case.sandbox.stub_calls("rtk").is_empty());
    }

    /// cargo's folder is recognized through a link: here CARGO_HOME is a link to ~/.cargo.
    #[test]
    fn update_with_tools_finds_cargo_s_folder_through_a_link() {
        let (case, checkout) = installed_with_checkout();
        let cargo_bin = case.sandbox.home.join(".cargo/bin");
        case.sandbox.recording_stub_in(&cargo_bin, "rtk");
        let cargo_link = case.sandbox.tmp.join("cargo-link");
        std::os::unix::fs::symlink(case.sandbox.home.join(".cargo"), &cargo_link).unwrap();
        let listed = "rtk v0.48.0 (https://github.com/rtk-ai/rtk#5e0f92cd):\n    rtk\n";
        let list_branch = format!("if [ \"$1 $2\" = \"install --list\" ]; then\n  printf '%s' '{listed}'\n  exit 0\nfi\n");
        building_cargo_with(&case, &checkout, &list_branch);
        let cargo_home = cargo_link.display().to_string();
        let env = [("CARGO_HOME", cargo_home.as_str())];
        let result = case.sandbox.cli_with(&case.sandbox.tmp, &["update", "--tools"], "", &env);
        assert_eq!(result.code, 0, "{}", result.both());
        let line = "- rtk: up to date (commit 5e0f92c, the one claude-shield pins).";
        assert!(result.stdout.contains(line), "{}", result.stdout);
    }

    /// An rtk PATH finds outside cargo's folder came another way: update --tools never asks cargo
    /// about it, and names the Homebrew command when it is a link into the Cellar.
    #[test]
    fn update_with_tools_leaves_an_rtk_cargo_did_not_install() {
        let (case, checkout) = installed_with_checkout();
        let cellar_rtk = case.sandbox.tmp.join("homebrew/Cellar/rtk/1.2.1/bin");
        let program = case.sandbox.recording_stub_in(&cellar_rtk, "rtk");
        std::os::unix::fs::symlink(&program, case.sandbox.stubs.join("rtk")).unwrap();
        building_cargo(&case, &checkout);
        let result = case.update_with(&["--tools"]);
        assert_eq!(result.code, 0, "{}", result.both());
        let homebrew = "- rtk: installed with Homebrew, left as is. To update it: brew upgrade rtk";
        assert!(result.stdout.contains(homebrew), "{}", result.stdout);
        fs::remove_file(case.sandbox.stubs.join("rtk")).unwrap();
        let other = case.sandbox.recording_stub("rtk");
        let result = case.update_with(&["--tools"]);
        let elsewhere = format!("- rtk: {} was installed another way than cargo, left as is.", other.display());
        assert!(result.stdout.contains(&elsewhere), "{}", result.stdout);
        let calls = case.sandbox.stub_calls("cargo");
        let is_install = |call: &&Vec<String>| call.first().map(String::as_str) == Some("install");
        let installs = calls.iter().filter(is_install).count();
        assert_eq!(installs, 0, "{calls:?}");
        assert!(case.sandbox.stub_calls("rtk").is_empty());
    }

    /// The new program's install runs with its output captured, so it gets no stdin to ask on:
    /// a config without a profile takes pro20 instead of waiting on an unseen question.
    #[test]
    fn the_install_of_an_update_reads_no_stdin() {
        let (case, checkout) = installed_with_checkout();
        let mut config = case.config();
        config.as_object_mut().unwrap().remove("profile");
        case.sandbox.write_config(&config);
        building_cargo(&case, &checkout);
        let result = case.update();
        assert_eq!(result.code, 0, "{}", result.both());
        assert_eq!(read(&case.sandbox.tmp.join("built.stdin")), "device\n");
        assert_eq!(case.config()["profile"], json!("pro20"));
    }

    #[test]
    fn a_failed_build_keeps_the_installed_program() {
        let (case, _checkout) = installed_with_checkout();
        failing_cargo(&case);
        let before = fs::read(case.program()).unwrap();
        let result = case.update();
        assert_eq!(result.code, 1);
        let expected = "Result: the build failed (error: could not compile `claude-shield`). Your installed claude-shield did not change.\n";
        assert!(result.stdout.ends_with(expected), "{}", result.stdout);
        assert_eq!(fs::read(case.program()).unwrap(), before);
        assert!(case.sandbox.stub_calls("built").is_empty());
    }

    /// Claude Code reads the plugin straight from claude-shield's clone, so moving the clone to
    /// the pin is the whole update.
    #[test]
    fn update_with_tools_moves_tokeneconomizer_to_its_pin() {
        let (case, checkout) = installed_with_checkout();
        enable_tokeneconomizer(&case);
        let clone = te_clone(&case);
        fs::create_dir_all(clone.join(".git")).unwrap();
        add_tokeneconomizer_marketplace(&case, &clone);
        te_git(&case);
        building_cargo(&case, &checkout);
        let result = case.update_with(&["--tools"]);
        assert_eq!(result.code, 0, "{}", result.both());
        let clone = clone.display().to_string();
        let fetched = strings(&["-C", &clone, "fetch", "--quiet", "origin", TE_REV]);
        let pinned = strings(&["-C", &clone, "checkout", "--quiet", "--detach", TE_REV]);
        assert_eq!(case.sandbox.stub_calls("te-git"), vec![fetched, pinned]);
        let line = "- tokeneconomizer: at commit 7993da5, the one claude-shield pins.";
        assert!(result.stdout.contains(line), "{}", result.stdout);
    }

    /// One Claude Code reads from another folder is the user's, even next to a clone an earlier
    /// install left.
    #[test]
    fn update_with_tools_leaves_a_user_tokeneconomizer_alone() {
        let (case, checkout) = installed_with_checkout();
        enable_tokeneconomizer(&case);
        fs::create_dir_all(te_clone(&case).join(".git")).unwrap();
        let elsewhere = case.sandbox.home.join("TokenEconomizer");
        add_tokeneconomizer_marketplace(&case, &elsewhere);
        te_git(&case);
        building_cargo(&case, &checkout);
        let result = case.update_with(&["--tools"]);
        assert_eq!(result.code, 0, "{}", result.both());
        let line = "- tokeneconomizer: installed another way, left as is.";
        assert!(result.stdout.contains(line), "{}", result.stdout);
        let git_calls = case.sandbox.stub_calls("te-git");
        assert!(git_calls.is_empty(), "{git_calls:?}");
    }
}

mod script_test {
    use super::*;

    /// A folder holding copies of install.sh and uninstall.sh, as a fresh clone holds them.
    fn checkout_with_scripts(case: &Case) -> PathBuf {
        let checkout = case.sandbox.tmp.join("checkout");
        fs::create_dir_all(&checkout).unwrap();
        let scripts = Path::new(env!("CARGO_MANIFEST_DIR"));
        for name in ["install.sh", "uninstall.sh"] {
            copy_with_cp(&scripts.join(name), &checkout.join(name));
        }
        checkout
    }

    /// A cargo stub that records its call and leaves the test binary as the release build.
    fn building_cargo(case: &Case, checkout: &Path) {
        let release = checkout.join("target/release");
        let built = release.join("claude-shield");
        let recording = case.sandbox.recording_lines("cargo");
        let copy = format!("mkdir -p \"{}\"\ncp \"{BIN}\" \"{}\"\n", release.display(), built.display());
        case.sandbox.stub("cargo", &format!("{recording}{copy}"));
    }

    fn run_script(case: &Case, checkout: &Path, script: &str) -> Output {
        let command = format!("\"{}\"", checkout.join(script).display());
        case.sandbox.shell(&command, "")
    }

    #[test]
    fn install_sh_builds_then_installs_and_uninstall_sh_puts_everything_back() {
        let case = Case::with_user_settings();
        let checkout = checkout_with_scripts(&case);
        building_cargo(&case, &checkout);
        let install = format!("\"{}\" --no-tools", checkout.join("install.sh").display());
        let installed = case.sandbox.shell(&install, "");
        assert_eq!(installed.code, 0, "{}", installed.both());
        let cargo_manifest = checkout.join("Cargo.toml").display().to_string();
        let target_dir = checkout.join("target").display().to_string();
        let build = strings(&["build", "--release", "--quiet", "--manifest-path", &cargo_manifest, "--target-dir", &target_dir]);
        assert_eq!(case.sandbox.stub_calls("cargo"), vec![build]);
        assert_eq!(case.manifest()["source"], json!(checkout.display().to_string()));
        let expected = hook_command_on(&case.program());
        assert_eq!(added_command(&user_settings(), &case.settings(), "SessionStart"), expected);
        let removed = run_script(&case, &checkout, "uninstall.sh");
        assert_eq!(removed.code, 0, "{}", removed.both());
        assert_eq!(case.settings(), user_settings());
        assert!(is_gone(&case.program()));
    }

    #[test]
    fn install_sh_without_cargo_says_where_to_get_it() {
        let case = Case::with_user_settings();
        let checkout = checkout_with_scripts(&case);
        let result = run_script(&case, &checkout, "install.sh");
        assert_eq!(result.code, 1);
        let expected = "claude-shield needs cargo, from Rust 1.89 or newer. Install it from https://rustup.rs, then run ./install.sh again.\n";
        assert_eq!(result.stderr, expected);
        assert_eq!(case.settings(), user_settings());
    }

    #[test]
    fn uninstall_sh_without_a_program_says_how_to_build_one() {
        let case = Case::with_user_settings();
        let checkout = checkout_with_scripts(&case);
        let result = run_script(&case, &checkout, "uninstall.sh");
        assert_eq!(result.code, 1);
        assert!(result.stderr.contains("No claude-shield program found"), "{}", result.stderr);
        assert_eq!(case.settings(), user_settings());
    }
}

mod run_test {
    use super::*;

    #[test]
    fn a_run_after_an_install_adds_only_its_budget_hook() {
        let case = Case::with_user_settings();
        case.install();
        let repo = case.sandbox.make_repo("repo", &[]);
        case.sandbox.install_fake_claude(&[json!({"result": "done\nSHIELD_DONE"})]);
        case.sandbox.cli_in(&repo, &["quick", "fix the typo in README"]);
        let child_settings = case.sandbox.fake_calls()[0].settings();
        let events: Vec<&String> = child_settings["hooks"].as_object().unwrap().keys().collect();
        assert_eq!(events, ["PreToolUse"]);
    }
}

/// An install run by a binary that Homebrew or an npm package manager put on disk records where it
/// came from, so `update` and `doctor` give that channel's commands.
mod channel_test {
    use super::*;

    const NPM_PLATFORM_FOLDER: &str = "npm-cache/_npx/1a2b3c/node_modules/@ndekocode/claude-shield-darwin-arm64/bin";
    const HOMEBREW_CELLAR_FOLDER: &str = "homebrew/Cellar/claude-shield/0.1.0/bin";

    /// A copy of the test binary in `folder` under the sandbox, as a package manager leaves it.
    fn binary_in(case: &Case, folder: &str) -> PathBuf {
        copy_binary_into(&case.sandbox.tmp.join(folder))
    }

    /// Homebrew's `<prefix>/bin/claude-shield`, a link into the Cellar, as `brew install` makes it.
    fn homebrew_binary(case: &Case) -> PathBuf {
        let cellar_binary = binary_in(case, HOMEBREW_CELLAR_FOLDER);
        let bin = case.sandbox.tmp.join("homebrew/bin");
        fs::create_dir_all(&bin).unwrap();
        let link = bin.join("claude-shield");
        std::os::unix::fs::symlink(&cellar_binary, &link).unwrap();
        link
    }

    fn npm_binary(case: &Case) -> PathBuf {
        binary_in(case, NPM_PLATFORM_FOLDER)
    }

    fn link(case: &Case) -> PathBuf {
        case.sandbox.home.join(".local/bin/claude-shield")
    }

    fn installed_copy(case: &Case) -> PathBuf {
        case.shield_home.join("bin/claude-shield")
    }

    impl Case {
        /// `program install --no-tools`, with `variables` set before it in the shell.
        fn install_from(&self, program: &Path, variables: &str) -> Output {
            let script = format!("{variables} \"{}\" install --no-tools", program.display());
            let result = self.sandbox.shell(&script, "");
            assert_eq!(result.code, 0, "{}", result.both());
            result
        }

        fn settings_text(&self) -> String {
            fs::read_to_string(self.claude_dir.join("settings.json")).unwrap()
        }
    }

    #[test]
    fn install_from_homebrew_records_brew_and_makes_no_link() {
        let case = Case::with_user_settings();
        let program = homebrew_binary(&case);
        case.install_from(&program, "");
        let manifest = case.manifest();
        assert_eq!(manifest["channel"], json!("brew"));
        assert!(is_gone(&link(&case)), "Homebrew's own bin folder is on PATH, a second link would shadow it");
        let copy = installed_copy(&case);
        assert!(copy.is_file());
        let settings = case.settings_text();
        let quoted_command = json!(hook_command_on(&copy)).to_string();
        assert!(settings.contains(&quoted_command), "{settings}");
        assert!(!settings.contains("Cellar"), "the hooks never run the Cellar binary: {settings}");
    }

    #[test]
    fn install_from_homebrew_removes_our_link_and_the_old_checkout() {
        let case = Case::with_user_settings();
        let crate_manifest = ("Cargo.toml", "[package]\nname = \"claude-shield\"\n");
        let checkout = case.sandbox.make_repo("old-checkout", &[crate_manifest]);
        let source = checkout.display().to_string();
        case.cli_ok(&["install", "--no-tools", "--source", &source]);
        assert!(!is_gone(&link(&case)));
        let program = homebrew_binary(&case);
        case.install_from(&program, "");
        let manifest = case.manifest();
        assert_eq!(manifest["channel"], json!("brew"));
        assert!(manifest.get("source").is_none(), "{manifest}");
        assert!(is_gone(&link(&case)));
    }

    #[test]
    fn install_from_npm_records_the_runner() {
        let case = Case::with_user_settings();
        let program = npm_binary(&case);
        case.install_from(&program, "npm_config_user_agent='pnpm/10.20.0 npm/? node/v24.12.0 darwin arm64'");
        let manifest = case.manifest();
        assert_eq!(manifest["channel"], json!("npm"));
        assert_eq!(manifest["runner"], json!("pnpm"));
        let pointed = fs::read_link(link(&case)).unwrap();
        assert_eq!(pointed, installed_copy(&case), "npx leaves nothing on PATH, so the link stays");
        let settings = case.settings_text();
        assert!(!settings.contains("node_modules"), "the hooks never run the cached binary: {settings}");
    }

    #[test]
    fn reinstall_through_the_installed_copy_keeps_the_channel() {
        let case = Case::with_user_settings();
        let program = npm_binary(&case);
        case.install_from(&program, "npm_config_user_agent='bun/1.3.0 npm/? node/v24.3.0 darwin arm64'");
        case.install_from(&link(&case), "");
        let manifest = case.manifest();
        assert_eq!(manifest["channel"], json!("npm"));
        assert_eq!(manifest["runner"], json!("bun"));
    }

    #[test]
    fn update_after_homebrew_names_brew_upgrade() {
        let case = Case::with_user_settings();
        let program = homebrew_binary(&case);
        case.install_from(&program, "");
        let result = case.sandbox.cli(&["update"]);
        assert_eq!(result.code, 1, "{}", result.both());
        let expected = "Result: claude-shield came from Homebrew. To update, run `brew upgrade claude-shield`, then `claude-shield install`.\n";
        assert_eq!(result.stdout, expected);
    }

    #[test]
    fn update_after_npm_names_the_runner() {
        let agents = [
            ("npm_config_user_agent='npm/11.6.2 node/v24.12.0 darwin arm64 workspaces/false'", "npx"),
            ("npm_config_user_agent='pnpm/10.20.0 npm/? node/v24.12.0 darwin arm64'", "pnpm dlx"),
            ("npm_config_user_agent='bun/1.3.0 npm/? node/v24.3.0 darwin arm64'", "bunx"),
            ("", "npx"),
        ];
        for (variables, runner) in agents {
            let case = Case::with_user_settings();
            let program = npm_binary(&case);
            case.install_from(&program, variables);
            let result = case.sandbox.cli(&["update"]);
            assert_eq!(result.code, 1, "{}", result.both());
            let expected = format!("Result: claude-shield came from npm. To update, run `{runner} @ndekocode/claude-shield@latest install`.\n");
            assert_eq!(result.stdout, expected, "with {variables:?}");
        }
    }

    #[test]
    fn doctor_after_brew_upgrade_says_to_install_the_new_copy() {
        let case = Case::with_user_settings();
        let program = homebrew_binary(&case);
        case.install_from(&program, "");
        let manifest_path = case.shield_home.join("installed.json");
        let mut manifest = case.manifest();
        manifest["version"] = json!("0.0.1");
        write(&manifest_path, &format!("{manifest}\n"));
        let script = format!("\"{}\" doctor", program.display());
        let result = case.sandbox.shell(&script, "");
        assert!(result.stdout.contains("is installed. Run `claude-shield install`."), "{}", result.stdout);
    }

    #[test]
    fn doctor_after_homebrew_does_not_ask_for_the_link() {
        let case = Case::with_user_settings();
        let program = homebrew_binary(&case);
        case.install_from(&program, "");
        let result = case.sandbox.cli(&["doctor"]);
        assert!(!result.stdout.contains("claude-shield is missing"), "{}", result.stdout);
        assert!(!result.stdout.contains("may not find `claude-shield`"), "{}", result.stdout);
    }
}
