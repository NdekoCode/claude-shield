//! `cowork-plugin`: the shield plugin for Claude Cowork, its zip, and its SessionStart script.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::*;

const EXPECTED_FILES: [&str; 9] = [
    ".claude-plugin/plugin.json",
    "agents/shield-builder.md",
    "agents/shield-scout.md",
    "hooks/hooks.json",
    "hooks/session-start.sh",
    "rules/cowork-rules.md",
    "skills/shield-handoff/SKILL.md",
    "skills/shield-plan/SKILL.md",
    "skills/shield-unstuck/SKILL.md",
];

/// Words of the CLI rules that mean nothing in Cowork, where no claude-shield program runs.
const CLI_ONLY_WORDS: [&str; 8] =
    ["advisor", "/ship", "/code-review", "/btw", "/steward", "/compact", "/clear", "claude-shield reports"];

fn out_dir(sandbox: &Sandbox) -> PathBuf {
    sandbox.home.join(".claude-shield").join("cowork")
}

fn plugin_dir(sandbox: &Sandbox) -> PathBuf {
    out_dir(sandbox).join("shield")
}

/// Whether this machine has zip. The rust:1.89 image of the Linux test run has none.
fn has_zip() -> bool {
    let found = Command::new("sh").arg("-c").arg("command -v zip").output().unwrap();
    found.status.success()
}

/// Runs `cowork-plugin` with its default folder and returns the plugin folder. Without zip the
/// folder is still written, and the command exits 1.
fn built_plugin(sandbox: &Sandbox) -> PathBuf {
    let result = sandbox.cli(&["cowork-plugin"]);
    if has_zip() {
        assert_eq!(result.code, 0, "{}", result.both());
    } else {
        assert_eq!(result.code, 1, "{}", result.both());
        assert!(result.stdout.contains("zip is not installed"), "{}", result.stdout);
    }
    plugin_dir(sandbox)
}

fn collect_files(folder: &Path, base: &Path, found: &mut BTreeMap<String, Vec<u8>>) {
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_files(&path, base, found);
            continue;
        }
        let relative = path.strip_prefix(base).unwrap().display().to_string();
        found.insert(relative, fs::read(&path).unwrap());
    }
}

fn files_of(folder: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut found = BTreeMap::new();
    collect_files(folder, folder, &mut found);
    found
}

fn file_names(folder: &Path) -> Vec<String> {
    let files = files_of(folder);
    files.into_keys().collect()
}

fn expected_names() -> Vec<String> {
    EXPECTED_FILES.iter().map(|name| name.to_string()).collect()
}

fn template(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("templates").join(relative);
    read(&path)
}

fn single_quoted(path: &Path) -> String {
    let text = path.display().to_string();
    let escaped = text.replace('\'', r"'\''");
    format!("'{escaped}'")
}

fn session_start_command(plugin: &Path) -> String {
    let hooks = read_json(&plugin.join("hooks").join("hooks.json"));
    let command = &hooks["hooks"]["SessionStart"][0]["hooks"][0]["command"];
    command.as_str().unwrap().to_string()
}

/// The SessionStart command run by /bin/sh the way Claude Code runs it, from the plugin at
/// `plugin`, with `home` as HOME.
fn run_session_start(sandbox: &Sandbox, plugin: &Path, home: &Path) -> Output {
    let command = session_start_command(plugin);
    let root = single_quoted(plugin);
    let home_value = single_quoted(home);
    let script = format!("export CLAUDE_PLUGIN_ROOT={root}; export HOME={home_value}; {command}");
    sandbox.shell(&script, "{\"hook_event_name\": \"SessionStart\", \"source\": \"startup\"}")
}

fn zip_entries(zip: &Path) -> Vec<String> {
    let listed = Command::new("unzip").arg("-Z1").arg(zip).output().unwrap();
    assert!(listed.status.success(), "{}", String::from_utf8_lossy(&listed.stderr));
    let text = String::from_utf8(listed.stdout).unwrap();
    let mut entries = Vec::new();
    for line in text.lines() {
        let is_folder = line.ends_with('/');
        if is_folder {
            continue;
        }
        entries.push(line.to_string());
    }
    entries.sort();
    entries
}

#[test]
fn cowork_plugin_writes_the_documented_layout() {
    let sandbox = Sandbox::new();
    let plugin = built_plugin(&sandbox);
    assert_eq!(file_names(&plugin), expected_names());
    let manifest = read_json(&plugin.join(".claude-plugin").join("plugin.json"));
    assert_eq!(manifest["name"], "shield");
    assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
    let description = manifest["description"].as_str().unwrap();
    assert!(!description.is_empty());
}

#[test]
fn cowork_plugin_writes_the_zip() {
    if !has_zip() {
        eprintln!("zip is not installed here: cowork_plugin_says_so_without_zip covers this machine");
        return;
    }
    let sandbox = Sandbox::new();
    let result = sandbox.cli(&["cowork-plugin"]);
    assert_eq!(result.code, 0, "{}", result.both());
    let zip = out_dir(&sandbox).join("shield.zip");
    assert!(result.stdout.contains(&zip.display().to_string()), "{}", result.stdout);
    assert!(result.stdout.contains("Upload plugin"), "{}", result.stdout);
    let entries = zip_entries(&zip);
    assert_eq!(entries, expected_names());
    let has_bin = entries.iter().any(|entry| entry.starts_with("bin/"));
    assert!(!has_bin, "{entries:?}");

    // zip adds to an archive that exists, so an entry a new version drops must not survive.
    let stale = sandbox.tmp.join("stale.md");
    write(&stale, "old\n");
    let added = Command::new("zip").arg("-q").arg("-j").arg(&zip).arg(&stale).status().unwrap();
    assert!(added.success());
    assert!(zip_entries(&zip).contains(&"stale.md".to_string()));
    let again = sandbox.cli(&["cowork-plugin"]);
    assert_eq!(again.code, 0, "{}", again.both());
    assert_eq!(zip_entries(&zip), expected_names());
}

#[test]
fn cowork_plugin_says_so_without_zip() {
    let sandbox = Sandbox::new();
    let zip = out_dir(&sandbox).join("shield.zip");
    write(&zip, "an old zip\n");
    let path_without_zip = sandbox.stubs.display().to_string();
    let result = sandbox.cli_with(&sandbox.tmp, &["cowork-plugin"], "", &[("PATH", &path_without_zip)]);
    assert_eq!(result.code, 1, "{}", result.both());
    assert!(result.stdout.contains("zip is not installed"), "{}", result.stdout);
    assert!(result.stdout.contains("zip -q -r -X ../shield.zip"), "{}", result.stdout);
    assert_eq!(file_names(&plugin_dir(&sandbox)), expected_names());
    assert!(!zip.exists(), "an old zip would be uploaded as if it were new");
}

#[test]
fn cowork_session_start_is_silent_when_the_cli_install_is_there() {
    let sandbox = Sandbox::new();
    let plugin = built_plugin(&sandbox);
    let program = sandbox.home.join(".claude-shield").join("bin").join("claude-shield");
    write(&program, "#!/bin/sh\n");
    make_executable(&program);
    let result = run_session_start(&sandbox, &plugin, &sandbox.home);
    assert_eq!(result.code, 0, "{}", result.both());
    assert_eq!(result.stdout, "");
    assert_eq!(result.stderr, "");
}

#[test]
fn cowork_plugin_has_no_bin_dir_and_no_absolute_path() {
    let sandbox = Sandbox::new();
    let plugin = built_plugin(&sandbox);
    assert!(!plugin.join("bin").exists());
    let home = sandbox.home.display().to_string();
    for (name, bytes) in files_of(&plugin) {
        let text = String::from_utf8(bytes).unwrap();
        assert!(!text.contains("/Users/"), "{name} names /Users/");
        assert!(!text.contains(&home), "{name} names the home folder");
        assert!(!text.contains("~/.claude"), "{name} names ~/.claude");
        // Only the install test of the SessionStart script may name the CLI program.
        let names_the_program = text.contains(".claude-shield/bin");
        let is_the_script = name == "hooks/session-start.sh";
        assert!(!names_the_program || is_the_script, "{name} names .claude-shield/bin");
    }
}

#[test]
fn cowork_hooks_only_start_the_session() {
    let sandbox = Sandbox::new();
    let plugin = built_plugin(&sandbox);
    let hooks = read_json(&plugin.join("hooks").join("hooks.json"));
    let events = hooks["hooks"].as_object().unwrap();
    let event_names: Vec<&str> = events.keys().map(String::as_str).collect();
    assert_eq!(event_names, vec!["SessionStart"]);
    let command = session_start_command(&plugin);
    assert!(command.contains("\"${CLAUDE_PLUGIN_ROOT}/hooks/session-start.sh\""), "{command}");
    for (name, bytes) in files_of(&plugin) {
        let text = String::from_utf8(bytes).unwrap();
        assert!(!text.contains("PreToolUse"), "{name} names PreToolUse");
        assert!(!text.contains("permissionDecision"), "{name} names permissionDecision");
    }
}

#[test]
fn cowork_session_start_prints_the_rules_from_a_path_with_spaces() {
    let sandbox = Sandbox::new();
    let plugin = built_plugin(&sandbox);
    let spaced = sandbox.tmp.join("Application Support").join("rpm").join("plugin_x");
    fs::create_dir_all(spaced.parent().unwrap()).unwrap();
    let copied = Command::new("cp").arg("-R").arg(&plugin).arg(&spaced).status().unwrap();
    assert!(copied.success());
    let home = sandbox.tmp.join("home without the install");
    fs::create_dir_all(&home).unwrap();
    let result = run_session_start(&sandbox, &spaced, &home);
    assert_eq!(result.code, 0, "{}", result.both());
    let rules = read(&spaced.join("rules").join("cowork-rules.md"));
    assert_eq!(result.stdout, rules);
    assert_eq!(result.stderr, "");
}

#[test]
fn cowork_plugin_skills_and_agents_match_the_templates() {
    let sandbox = Sandbox::new();
    let plugin = built_plugin(&sandbox);
    for skill in ["shield-plan", "shield-unstuck"] {
        let written = read(&plugin.join("skills").join(skill).join("SKILL.md"));
        let relative = format!("skills/{skill}/SKILL.md");
        assert_eq!(written, template(&relative), "{skill}");
    }
    let handoff = read(&plugin.join("skills").join("shield-handoff").join("SKILL.md"));
    assert_eq!(handoff, template("cowork/skills/shield-handoff/SKILL.md"));
    for agent in ["shield-scout", "shield-builder"] {
        let written = read(&plugin.join("agents").join(format!("{agent}.md")));
        let relative = format!("agents/{agent}.md");
        assert_eq!(written, template(&relative), "{agent}");
    }
}

/// The lines of the CLI handoff from its checklist to its size limit, which Cowork keeps as they are.
fn cli_handoff_checklist() -> Vec<String> {
    let cli = template("skills/shield-handoff/SKILL.md");
    let mut kept = Vec::new();
    let mut inside = false;
    for line in cli.lines() {
        if line == "- The goal." {
            inside = true;
        }
        if inside {
            kept.push(line.to_string());
        }
        if line.starts_with("Keep it under 60 lines") {
            break;
        }
    }
    kept
}

#[test]
fn cowork_handoff_keeps_the_checklist_and_drops_clear() {
    let sandbox = Sandbox::new();
    let plugin = built_plugin(&sandbox);
    let handoff = read(&plugin.join("skills").join("shield-handoff").join("SKILL.md"));
    assert!(handoff.starts_with("---\nname: shield-handoff\ndescription: "), "{handoff}");
    let checklist = cli_handoff_checklist();
    assert_eq!(checklist.len(), 9, "{checklist:?}");
    for line in checklist {
        assert!(handoff.contains(&line), "the Cowork handoff lost {line:?}");
    }
    for word in ["/clear", "/compact", "headless", "claude-shield appends", "by itself"] {
        assert!(!handoff.contains(word), "the Cowork handoff says {word:?}: {handoff}");
    }
    assert!(handoff.contains("open a new conversation"), "{handoff}");
    assert!(handoff.contains("\"Read .claude-shield/HANDOFF.md and continue.\""), "{handoff}");
}

#[test]
fn cowork_rules_keep_the_portable_rules_only() {
    let sandbox = Sandbox::new();
    let plugin = built_plugin(&sandbox);
    let rules = read(&plugin.join("rules").join("cowork-rules.md"));
    let starts = ["1. Answers:", "2. Autonomy:", "3. Before code", "4. To explore", "5. Keep tool output small"];
    let lines: Vec<&str> = rules.lines().collect();
    assert_eq!(lines.len(), 7, "{rules}");
    assert!(lines[0].starts_with("claude-shield rules"), "{rules}");
    for (index, start) in starts.iter().enumerate() {
        let line = lines[index + 1];
        assert!(line.starts_with(start), "line {}: {line}", index + 1);
    }
    let last = "6. After three failed tries at the same fix, stop and follow the shield-unstuck skill.";
    assert_eq!(lines[6], last);
    for word in CLI_ONLY_WORDS {
        assert!(!rules.contains(word), "the Cowork rules say {word:?}: {rules}");
    }
}

#[test]
fn cowork_plugin_is_stable() {
    let sandbox = Sandbox::new();
    let plugin = built_plugin(&sandbox);
    let first = files_of(&plugin);
    let again = built_plugin(&sandbox);
    assert_eq!(files_of(&again), first);
}

#[test]
fn cowork_plugin_replaces_its_own_old_copy() {
    let sandbox = Sandbox::new();
    let plugin = built_plugin(&sandbox);
    let stale = plugin.join("skills").join("old-skill").join("SKILL.md");
    write(&stale, "old\n");
    built_plugin(&sandbox);
    assert!(!stale.exists());
    assert_eq!(file_names(&plugin), expected_names());

    let other_out = sandbox.tmp.join("other");
    let other_plugin = other_out.join("shield");
    let other_manifest = other_plugin.join(".claude-plugin").join("plugin.json");
    write(&other_manifest, "{\"name\": \"someone-else\"}\n");
    write(&other_plugin.join("notes.md"), "keep me\n");
    let before = files_of(&other_plugin);
    let other_text = other_out.display().to_string();
    let refused = sandbox.cli(&["cowork-plugin", "--out", &other_text]);
    assert_eq!(refused.code, 1, "{}", refused.both());
    assert!(refused.stdout.contains("stays as it is"), "{}", refused.stdout);
    assert_eq!(files_of(&other_plugin), before);
    assert!(!other_out.join("shield.zip").exists());
}
