//! `cowork-plugin`: the claude-shield rules, skills and agents as a plugin for Claude Cowork, which
//! does not read ~/.claude. The plugin ships text only: one SessionStart hook prints the rules and
//! blocks nothing. The guards that need the claude-shield program (noise guard, loop breaker,
//! context warnings) stay out.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};

use crate::error::Result;
use crate::jsonio::{pretty_json, read_json_or};
use crate::{assets, paths, progress, rules, strings, system};

/// Plugin names that start with "claude-" are reserved, so the plugin is not called claude-shield.
pub const PLUGIN_NAME: &str = "shield";

const DESCRIPTION: &str = "claude-shield for Cowork: short answers, small tool output, plans before code. \
     Rules, skills and agents only; it blocks nothing.";
const HOOKS: &str = include_str!("../templates/cowork/hooks.json");
const SESSION_START: &str = include_str!("../templates/cowork/session-start.sh");

/// Skills whose Cowork copy differs from the CLI one: Cowork has no /clear, and no claude-shield
/// program appends the git status or restarts a run from the handoff.
const COWORK_SKILLS: [assets::Asset; 1] = [assets::Asset {
    name: "shield-handoff",
    text: include_str!("../templates/cowork/skills/shield-handoff/SKILL.md"),
}];

/// What the zip holds, at the root of the archive as Cowork expects.
const ZIPPED: [&str; 5] = [".claude-plugin", "hooks", "rules", "skills", "agents"];

fn default_out_dir() -> PathBuf {
    paths::shield_home().join("cowork")
}

/// Writes OUT/shield/ and OUT/shield.zip, OUT being `out` or ~/.claude-shield/cowork.
pub fn cmd_cowork_plugin(out: Option<&Path>) -> Result<i32> {
    let given = out.map(Path::to_path_buf);
    let chosen = given.unwrap_or_else(default_out_dir);
    let out_dir = std::path::absolute(&chosen)?;
    let plugin_dir = out_dir.join(PLUGIN_NAME);
    if !may_replace(&plugin_dir)? {
        let refusal = format!(
            "Result: stopped. {} holds something other than the {PLUGIN_NAME} plugin, so it stays as it is.\n\
             Next: run it again with --out set to another folder.",
            plugin_dir.display()
        );
        progress::result(&refusal, false);
        return Ok(1);
    }
    if system::exists(&plugin_dir) {
        system::remove_tree(&plugin_dir)?;
    }
    write_plugin(&plugin_dir)?;
    let zip_path = out_dir.join(format!("{PLUGIN_NAME}.zip"));
    // zip adds to an archive that exists, so the files a new version drops would stay in it.
    if system::exists(&zip_path) {
        fs::remove_file(&zip_path)?;
    }
    let Some(zip) = system::which("zip") else {
        print_without_zip(&plugin_dir);
        return Ok(1);
    };
    let mut command = Command::new(zip);
    command.args(["-q", "-r", "-X"]).arg(&zip_path).args(ZIPPED).current_dir(&plugin_dir);
    let zipped = command.output()?;
    if !zipped.status.success() {
        let stderr = String::from_utf8_lossy(&zipped.stderr);
        let failure = format!(
            "Result: stopped. zip failed: {}\n- The plugin folder is ready: {}",
            strings::strip(&stderr),
            plugin_dir.display()
        );
        progress::result(&failure, false);
        return Ok(1);
    }
    print_ready(&plugin_dir, &zip_path);
    Ok(0)
}

fn may_replace(folder: &Path) -> Result<bool> {
    if !system::exists(folder) {
        return Ok(true);
    }
    if !system::is_dir(folder) {
        return Ok(false);
    }
    let mut entries = fs::read_dir(folder)?;
    let is_empty = entries.next().is_none();
    if is_empty {
        return Ok(true);
    }
    let manifest_path = folder.join(".claude-plugin").join("plugin.json");
    let manifest = read_json_or(&manifest_path, Value::Null);
    let name = manifest.get("name").and_then(Value::as_str);
    Ok(name == Some(PLUGIN_NAME))
}

fn write_plugin(folder: &Path) -> Result<()> {
    let manifest = json!({"name": PLUGIN_NAME, "version": paths::version(), "description": DESCRIPTION});
    let manifest_text = format!("{}\n", pretty_json(&manifest));
    write_file(&folder.join(".claude-plugin").join("plugin.json"), &manifest_text)?;
    let hooks_dir = folder.join("hooks");
    write_file(&hooks_dir.join("hooks.json"), HOOKS)?;
    let script = hooks_dir.join("session-start.sh");
    write_file(&script, SESSION_START)?;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
    let rules_text = format!("{}\n", rules::cowork_rules());
    write_file(&folder.join("rules").join("cowork-rules.md"), &rules_text)?;
    for skill in assets::SKILLS {
        let target = folder.join("skills").join(skill.name).join("SKILL.md");
        write_file(&target, cowork_skill_text(&skill))?;
    }
    for agent in assets::AGENTS {
        let target = folder.join("agents").join(format!("{}.md", agent.name));
        write_file(&target, agent.text)?;
    }
    Ok(())
}

fn cowork_skill_text(skill: &assets::Asset) -> &'static str {
    let replacement = COWORK_SKILLS.iter().find(|cowork| cowork.name == skill.name);
    match replacement {
        Some(cowork) => cowork.text,
        None => skill.text,
    }
}

fn write_file(path: &Path, text: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, text)?;
    Ok(())
}

fn quoted(path: &Path) -> String {
    let text = path.display().to_string();
    let escaped = text.replace('\'', r"'\''");
    format!("'{escaped}'")
}

fn print_without_zip(plugin_dir: &Path) {
    let folders = ZIPPED.join(" ");
    let lines = [
        format!("Result: the {PLUGIN_NAME} plugin folder is ready, but zip is not installed, so there is no zip to upload."),
        format!("- Folder: {}", plugin_dir.display()),
        format!("Next: install zip, then run `cd {} && zip -q -r -X ../{PLUGIN_NAME}.zip {folders}`.", quoted(plugin_dir)),
    ];
    progress::result(&lines.join("\n"), false);
}

fn print_ready(plugin_dir: &Path, zip_path: &Path) {
    let skills = assets::names(&assets::SKILLS).join(", ");
    let agents = assets::names(&assets::AGENTS).join(", ");
    let lines = [
        format!("Result: the {PLUGIN_NAME} plugin for Cowork is ready: {}", zip_path.display()),
        "- It sends the claude-shield rules from the first command of each Cowork conversation and blocks nothing.".to_string(),
        format!("- Skills: {skills}. Agents: {agents}."),
        format!("- Folder: {}", plugin_dir.display()),
        "- Silent where the claude-shield install runs, so the rules never arrive twice.".to_string(),
        "Next: in the Claude app, open Customize, then Plugins, then Add, then Upload plugin, and pick the zip.".to_string(),
        "After each claude-shield update, run this again and upload the new zip.".to_string(),
    ];
    progress::result(&lines.join("\n"), true);
}
