use std::borrow::Borrow;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::cli::project_root;
use crate::config::{active_profile, load_config, save_config, ACTIVE_PROFILE_SETTINGS};
use crate::error::Result;
use crate::fail;
use crate::jsonio::{read_json_or, write_json_atomic};
use crate::orchestrator::{EXIT_ERROR, EXIT_STOPPED};
use crate::{install, json_value, memory, paths, progress, project, settings_file, strings, system};

fn name_of(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default();
    name.to_string_lossy().to_string()
}

fn joined_or<T: Borrow<str>>(items: &[T], default: &str) -> String {
    let joined = items.join(", ");
    if joined.is_empty() {
        return default.to_string();
    }
    joined
}

pub fn cmd_init(path: &str) -> Result<i32> {
    if !system::exists(Path::new(path)) {
        progress::result(&format!("Result: stopped. {path} does not exist."), false);
        return Ok(EXIT_ERROR);
    }
    let target = system::realpath(Path::new(path))?;
    let root = match project::find_git_root(&target)? {
        Some(root) => root,
        None => {
            let repos = project::workspace_repos(&target)?;
            if !repos.is_empty() {
                return init_workspace(&target, &repos);
            }
            target
        }
    };
    if !project::is_initializable(&root)? {
        progress::result("Result: skipped. claude-shield does not initialize your home folder or the filesystem root.", false);
        return Ok(EXIT_ERROR);
    }
    let config = load_config()?;
    let (stacks, graph) = project::ensure_initialized(&root, &config)?;
    let names: Vec<&str> = stacks.iter().map(|stack| stack.name.as_str()).collect();
    let described = joined_or(&names, "no known manifest");
    let root_name = name_of(&root);
    let context = project::context_lines(&stacks, &graph);
    let lines = [
        format!("Result: {root_name} is ready ({described})."),
        context,
        "Task memory lives in .claude-shield/, which git ignores.".to_string(),
    ];
    progress::result(&lines.join("\n"), true);
    Ok(0)
}

pub fn init_workspace(root: &Path, repos: &[PathBuf]) -> Result<i32> {
    let entries = project::ensure_workspace(root, repos)?;
    let count = project::repo_count_text(repos.len());
    let root_name = name_of(root);
    let context = project::workspace_context_lines(&entries);
    let lines = [
        format!("Result: {root_name} is ready as a workspace of {count}."),
        context,
        "Task memory lives in .claude-shield/ at this folder; nothing is written into the repos.".to_string(),
    ];
    progress::result(&lines.join("\n"), true);
    Ok(0)
}

pub fn cmd_done(force: bool) -> Result<i32> {
    let root = project_root()?;
    let (_ticked, still_open) = memory::plan_steps(&root)?;
    let refuses = still_open > 0 && !force;
    if refuses {
        let refusal = format!(
            "Result: not archived. PLAN.md still has {still_open} open steps.\n\
             Next: finish them with `claude-shield resume`, or archive anyway with `claude-shield done --force`."
        );
        progress::result(&refusal, false);
        return Ok(EXIT_STOPPED);
    }
    let decisions_text = memory::read(&root, memory::DECISIONS)?;
    let decisions = strings::strip(&decisions_text);
    let target = memory::archive_task(&root, "")?;
    let removed = memory::clear_tmp(&root)?;
    let config = load_config()?;
    let graph = project::refresh_graph_with(&root, &config, true, None)?;
    let debris = memory::debris_report(&root)?;
    let mut lines = Vec::new();
    match &target {
        None => lines.push("Result: nothing to archive.".to_string()),
        Some(target) => {
            let relative = system::relative_posix(target, &root)?;
            lines.push(format!("Result: task memory archived to {relative}."));
        }
    }
    if !decisions.is_empty() {
        lines.push(String::new());
        lines.push("Decisions of this task:".to_string());
        lines.push(decisions.to_string());
        lines.push(String::new());
    }
    lines.push(format!("- Throwaway files removed from .claude-shield/tmp/: {removed}."));
    lines.push(format!("- Code map: {graph}."));
    if memory::epic_open(&root) {
        lines.push("- Epic still open: DECISIONS.md stays for the next task. Close it with `claude-shield epic --close`.".to_string());
    }
    if !debris.is_empty() {
        lines.push("Warning: these files in the repository look like leftovers. claude-shield did not touch them:".to_string());
        for line in &debris {
            lines.push(format!("    {line}"));
        }
    }
    lines.push("Next: start the next task, or check the archive in .claude-shield/archive/.".to_string());
    progress::result(&lines.join("\n"), true);
    Ok(0)
}

/// An empty key counts as none.
pub fn cmd_epic(key: Option<&str>, title_words: &[String], close: bool) -> Result<i32> {
    let root = project_root()?;
    if close {
        return close_epic(&root);
    }
    let Some(key) = key.filter(|key| !key.is_empty()) else {
        return show_epic(&root);
    };
    if memory::epic_open(&root) {
        let current = memory::epic_title(&root)?;
        let shown = current.unwrap_or_else(|| "None".to_string());
        progress::result(&format!("Result: {shown} is already open. Close it first with `claude-shield epic --close`."), false);
        return Ok(EXIT_ERROR);
    }
    project::ensure_project_dir(&root)?;
    let title = title_words.join(" ");
    let epic = memory::start_epic(&root, key, &title)?;
    let relative = system::relative_posix(&epic, &root)?;
    let opened = format!(
        "Result: epic {key} opened in {relative}.\n\
         Every session now reads EPIC.md and DECISIONS.md first; `claude-shield done` keeps DECISIONS.md until the epic closes."
    );
    progress::result(&opened, true);
    Ok(0)
}

fn close_epic(root: &Path) -> Result<i32> {
    let Some(current) = memory::epic_title(root)? else {
        progress::result("Result: no epic is open.", false);
        return Ok(EXIT_ERROR);
    };
    let Some(target) = memory::archive_epic(root, &current)? else {
        fail!("EPIC.md and DECISIONS.md are gone, so the epic has nothing to archive.");
    };
    let relative = system::relative_posix(&target, root)?;
    progress::result(&format!("Result: epic closed and archived to {relative}."), true);
    Ok(0)
}

fn show_epic(root: &Path) -> Result<i32> {
    match memory::epic_title(root)? {
        None => progress::result("Result: no epic is open. Open one with `claude-shield epic PROJ-142 \"title\"`.", true),
        Some(current) => progress::result(&format!("Result: {current} is open. Its memory: .claude-shield/EPIC.md and DECISIONS.md."), true),
    }
    Ok(0)
}

/// Records the user's values for uninstall.
pub fn cmd_profile(name: Option<&str>) -> Result<i32> {
    let mut config = load_config()?;
    let Some(name) = name.filter(|name| !name.is_empty()) else {
        return list_profiles(&config);
    };
    let profiles = json_value::item(&config, "profiles")?;
    if !json_value::contains(profiles, name)? {
        progress::result(&format!("Result: unknown profile '{name}'."), false);
        return Ok(EXIT_ERROR);
    }
    // Read first: a settings.json that is not valid JSON stops before the config changes.
    let settings_path = paths::settings_path();
    let mut settings = settings_file::load(&settings_path)?;
    set_profile(&mut config, name);
    save_config(&config)?;
    let manifest_path = paths::manifest_path();
    let empty = Value::Object(Map::new());
    let recorded = read_json_or(&manifest_path, empty);
    let mut manifest = manifest_object(recorded);
    settings_file::backup(&settings_path)?;
    let mut changed = Vec::new();
    let mut advisor_written = None;
    let profile = active_profile(&config)?;
    for (key, value) in profile_settings(profile)? {
        let applied = settings_file::apply_key(&mut settings, &mut manifest, key, value, true)?;
        if applied {
            let shown = json_value::setting_text(value);
            changed.push(format!("{key}={shown}"));
        }
        let wrote_advisor = applied && key == install::ADVISOR_KEY;
        if wrote_advisor {
            advisor_written = Some(json_value::text_of(value));
        }
    }
    settings_file::save(&settings_path, &settings)?;
    write_json_atomic(&manifest_path, &Value::Object(manifest))?;
    let summary = joined_or(&changed, "no change needed");
    let mut active = format!(
        "Result: profile {name} is active ({summary}).\n\
         New sessions use it. `claude-shield uninstall` puts your previous values back."
    );
    if let Some(model) = advisor_written {
        let notice = install::advisor_notice(&model);
        active.push_str(&format!("\nWarning: {notice}"));
    }
    progress::result(&active, true);
    Ok(0)
}

fn list_profiles(config: &Value) -> Result<i32> {
    let profiles = json_value::item(config, "profiles")?;
    let Value::Object(profiles) = profiles else {
        return Err(json_value::wrong_kind("\"profiles\" in config.json", "an object", profiles));
    };
    for (profile_name, profile) in profiles {
        let active = json_value::item(config, "profile")?;
        let listed = Value::from(profile_name.as_str());
        let is_active = json_value::eq(&listed, active);
        let mut marker = " ";
        if is_active {
            marker = "*";
        }
        let description = profile_description(profile)?;
        println!("{marker} {profile_name}: {description}");
    }
    println!("Switch with `claude-shield profile <name>`.");
    Ok(0)
}

/// "" when the key is missing; an error when the profile is not a dict.
fn profile_description(profile: &Value) -> Result<String> {
    let description = json_value::get(profile, "description")?;
    let text = description.map(json_value::text_of).unwrap_or_default();
    Ok(text)
}

/// load_config always gives a dict, so any other type is left alone.
fn set_profile(config: &mut Value, name: &str) {
    if let Value::Object(map) = config {
        map.insert("profile".to_string(), Value::from(name));
    }
}

/// Empty when the manifest is not a dict.
fn manifest_object(manifest: Value) -> Map<String, Value> {
    match manifest {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// Empty when the key is missing; an error when it is not a dict.
fn profile_settings(profile: &Value) -> Result<Vec<(&String, &Value)>> {
    let Some(settings) = json_value::get(profile, "settings")? else {
        return Ok(Vec::new());
    };
    let Value::Object(map) = settings else {
        return Err(json_value::wrong_kind(ACTIVE_PROFILE_SETTINGS, "an object", settings));
    };
    Ok(map.iter().collect())
}
