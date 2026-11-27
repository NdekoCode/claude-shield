//! Install, update and uninstall claude-shield for the current user.
//!
//! Footprint: ~/.claude-shield/ (bin, config, backups, state, savings), ~/.local/bin/claude-shield, three
//! skills and two agents named shield-*, and tagged hook entries in ~/.claude/settings.json.
//! Nothing else in ~/.claude is written; ~/.claude/CLAUDE.md is never touched (the rules reach
//! Claude through the SessionStart hook).

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::error::Result;
use crate::jsonio::{read_json_or, write_json_atomic};
use crate::tools::{self, Attempt, Captured, Stdin};
use crate::{assets, config, fail, hints, json_value, paths, settings_file, strings, system};

pub const BUILD_TIMEOUT_SECONDS: u64 = 600;
const GIT_PULL_TIMEOUT_SECONDS: u64 = 120;
const NO_TERMINAL_TOOLS: &str = "Companion tools: not added, there is no terminal to ask. To add them, run the install again with --with-tools.";

pub const SHELL_FUNCTION: &str = r#"# claude-shield: `claude "a task in words"` runs a multi-session `claude-shield run`.
# `claude` alone, `claude <subcommand>`, flags, and `claude --no-shield ...` behave as before.
claude() {
  if [ "$1" = "--no-shield" ]; then
    shift
    command claude "$@"
    return
  fi
  if [ "$#" -eq 1 ] && [ "${1#-}" = "$1" ] && [ "${1#* }" != "$1" ]; then
    claude-shield run "$1"
    return
  fi
  command claude "$@"
}
"#;

const TOOL_UPGRADES: [(&str, &[&str]); 2] = [
    ("graphify", &["uv", "tool", "upgrade", "graphifyy"]),
    ("caveman", &["npm", "install", "-g", "@caveman-ai/cli@latest"]),
];

fn is_named_part(part: &&[u8]) -> bool {
    let is_empty = part.is_empty();
    let is_dot = *part == b".";
    !is_empty && !is_dot
}

/// Two leading slashes are kept, as POSIX allows.
fn normalized_path(path: &Path) -> PathBuf {
    let bytes = path.as_os_str().as_bytes();
    let has_double_root = bytes.starts_with(b"//") && !bytes.starts_with(b"///");
    let root: &[u8] = if has_double_root {
        b"//"
    } else if bytes.starts_with(b"/") {
        b"/"
    } else {
        b""
    };
    let pieces = bytes.split(|byte| *byte == b'/');
    let parts: Vec<&[u8]> = pieces.filter(is_named_part).collect();
    let mut normal = root.to_vec();
    normal.extend(parts.join(&b'/'));
    if normal.is_empty() {
        return PathBuf::from(".");
    }
    PathBuf::from(OsStr::from_bytes(&normal))
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink())
}

/// Fails on an unknown profile, before anything is saved.
const PROFILE_QUESTION: &str = "Which profile? pro20 is made for Claude Pro ($20), max100 for Claude Max ($100). [pro20/max100, default pro20] ";

/// max100 when the answer names it, else pro20.
fn asked_profile() -> String {
    let answer = crate::cli::ask(PROFILE_QUESTION).unwrap_or_default();
    let answer = answer.trim().to_lowercase();
    if answer == "max100" {
        return answer;
    }
    "pro20".to_string()
}

/// A first install on a terminal asks; a config without a saved profile takes pro20.
fn resolved_config(profile_name: Option<&str>, terminal: bool) -> Result<Value> {
    let existing = read_json_or(&paths::config_path(), Value::Null);
    let mut existing = match existing {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    let first_install = !existing.contains_key("profile");
    let defaults = config::load_defaults()?;
    if let Value::Object(default_map) = &defaults {
        config::fill_missing(&mut existing, default_map);
    }
    let mut chosen_profile = profile_name.filter(|name| !name.is_empty()).map(str::to_string);
    let should_ask = chosen_profile.is_none() && first_install && terminal;
    if should_ask {
        chosen_profile = Some(asked_profile());
    }
    if let Some(name) = chosen_profile {
        existing.insert("profile".to_string(), json!(name));
    }
    let mut config = Value::Object(existing);
    replace_old_defaults(&mut config, &defaults);
    config::active_profile(&config)?;
    Ok(config)
}

/// Defaults that earlier installs saved into config.json and that changed since.
fn old_defaults() -> Vec<(&'static str, Value)> {
    vec![
        // Warned a fresh session after a few exchanges on a 200k window.
        ("/guards/handoff_window_ratio", json!(0.6)),
        // Fable can bill usage credits, and `claude -p` bills it without asking.
        ("/profiles/max100/run/review_model", json!("fable")),
        (
            "/profiles/max100/description",
            json!("Claude Max ($100): Opus plans, Sonnet builds, Fable advises and reviews."),
        ),
        // The descriptions read as a claim about the user's plan.
        (
            "/profiles/max100/description",
            json!("Claude Max ($100): Opus plans and reviews, Sonnet builds, Fable advises."),
        ),
        (
            "/profiles/pro20/description",
            json!("Claude Pro ($20): Sonnet does the work, Opus advises, Haiku explores."),
        ),
    ]
}

/// A saved old default becomes the current one. Any other saved value is the user's choice.
fn replace_old_defaults(config: &mut Value, defaults: &Value) {
    for (pointer, old_default) in old_defaults() {
        let Some(current_default) = defaults.pointer(pointer) else {
            continue;
        };
        let Some(saved) = config.pointer_mut(pointer) else {
            continue;
        };
        if *saved != old_default {
            continue;
        }
        *saved = current_default.clone();
    }
}

fn read_manifest() -> Map<String, Value> {
    let manifest = read_json_or(&paths::manifest_path(), Value::Object(Map::new()));
    match manifest {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn write_manifest(manifest: Map<String, Value>) -> Result<()> {
    write_json_atomic(&paths::manifest_path(), &Value::Object(manifest))
}

fn install_assets() -> Result<()> {
    for skill in assets::SKILLS {
        let folder = paths::claude_skills_dir().join(skill.name);
        if system::exists(&folder) {
            system::remove_tree(&folder)?;
        }
        fs::create_dir_all(&folder)?;
        fs::write(folder.join("SKILL.md"), skill.text)?;
    }
    let agents_dir = paths::claude_agents_dir();
    fs::create_dir_all(&agents_dir)?;
    for agent in assets::AGENTS {
        let target = agents_dir.join(format!("{}.md", agent.name));
        fs::write(&target, agent.text)?;
    }
    Ok(())
}

fn remove_assets() -> Result<()> {
    for skill in assets::SKILLS {
        let target = paths::claude_skills_dir().join(skill.name);
        if system::exists(&target) {
            system::remove_tree(&target)?;
        }
    }
    for agent in assets::AGENTS {
        let target = paths::claude_agents_dir().join(format!("{}.md", agent.name));
        if system::exists(&target) {
            fs::remove_file(&target)?;
        }
    }
    Ok(())
}

fn is_on_path(folder: &Path) -> bool {
    let search = std::env::var_os("PATH").unwrap_or_default();
    let folder = folder.as_os_str().as_bytes();
    let mut entries = search.as_bytes().split(|byte| *byte == b':');
    entries.any(|entry| entry == folder)
}

/// True when both paths name the same file once links are resolved. A missing file matches nothing.
fn is_same_file(left: &Path, right: &Path) -> bool {
    let Ok(left) = fs::canonicalize(left) else {
        return false;
    };
    let Ok(right) = fs::canonicalize(right) else {
        return false;
    };
    left == right
}

fn place_copy(running: &Path, temporary: &Path, target: &Path) -> Result<()> {
    fs::copy(running, temporary)?;
    fs::set_permissions(temporary, fs::Permissions::from_mode(0o755))?;
    fs::rename(temporary, target)?;
    Ok(())
}

/// Copied through a temporary name in the same folder and a rename, so the old file is replaced
/// and never written over: macOS kills a signed binary whose file changed in place. Skipped when
/// the running program is that file already, as in a reinstall through the link.
fn install_binary() -> Result<PathBuf> {
    let target = paths::installed_binary();
    let running = std::env::current_exe()?;
    if is_same_file(&running, &target) {
        return Ok(target);
    }
    let folder = paths::program_dir();
    fs::create_dir_all(&folder)?;
    let temporary_name = format!(".claude-shield.{}.tmp", std::process::id());
    let temporary = folder.join(temporary_name);
    let placed = place_copy(&running, &temporary, &target);
    if placed.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    placed?;
    Ok(target)
}

/// Returns a warning with the command that fixes it when that folder is not in PATH. A file there
/// that is not a link stops the install.
fn link_bin(binary: &Path) -> Result<Option<String>> {
    let link = paths::bin_link();
    let link_folder = link.parent().map(Path::to_path_buf).unwrap_or_default();
    fs::create_dir_all(&link_folder)?;
    if is_symlink(&link) {
        fs::remove_file(&link)?;
    } else if system::exists(&link) {
        fail!("{} exists and is not a claude-shield link. Move it away and install again.", link.display());
    }
    symlink(binary, &link)?;
    if is_on_path(&link_folder) {
        return Ok(None);
    }
    let mut lines = vec![format!("{} is not in your PATH, so your terminal will not find `claude-shield`.", link_folder.display())];
    lines.extend(hints::local_bin_fix());
    let warning = lines.join("\n  ");
    Ok(Some(warning))
}

/// Removed once settings.json and the link point at the new program.
fn remove_old_app() -> Result<Option<PathBuf>> {
    let app = paths::app_dir();
    if !system::exists(&app) {
        return Ok(None);
    }
    system::remove_tree(&app)?;
    Ok(Some(app))
}

/// Removes ~/.local/bin/claude-shield only when it is a link into ~/.claude-shield: bin/, or
/// app/bin of the old layout.
fn unlink_bin() -> Result<()> {
    let link = paths::bin_link();
    if !is_symlink(&link) {
        return Ok(());
    }
    let pointed = fs::read_link(&link)?;
    let points_into_shield_home = pointed.starts_with(paths::shield_home());
    if points_into_shield_home {
        fs::remove_file(&link)?;
    }
    Ok(())
}

/// The stderr of a finished run, or its stdout when stderr is empty.
fn stderr_or_stdout(captured: &Captured) -> &str {
    if captured.stderr.is_empty() {
        return &captured.stdout;
    }
    &captured.stderr
}

/// The last line of stderr (or of stdout when stderr is empty), cut to 200 characters; the exit
/// code when there is no output.
fn last_output_line(captured: &Captured) -> String {
    let output = stderr_or_stdout(captured);
    let lines = strings::splitlines(strings::strip(output));
    let Some(last) = lines.last() else {
        return format!("exit code {}", captured.returncode);
    };
    strings::take_chars(last, 200).to_string()
}

fn cargo_build(cargo: &Path, cargo_manifest: &Path, target_dir: &Path) -> Result<Attempt> {
    let argv = [
        cargo.as_os_str(),
        OsStr::new("build"),
        OsStr::new("--release"),
        OsStr::new("--quiet"),
        OsStr::new("--manifest-path"),
        cargo_manifest.as_os_str(),
        OsStr::new("--target-dir"),
        target_dir.as_os_str(),
    ];
    tools::run_captured(&argv, Stdin::Null, Some(BUILD_TIMEOUT_SECONDS))
}

/// Whether the noisy-command guard is on, from guards.noise_guard: "on" is on, "auto" or a missing
/// setting is on only when rtk does not filter command output already, anything else is off.
fn noise_guard_on(config: &Value, rtk_present: bool) -> Result<bool> {
    let guards = json_value::item(config, "guards")?;
    let setting = json_value::get(guards, "noise_guard")?;
    let Some(setting) = setting else {
        return Ok(!rtk_present);
    };
    if setting.as_str() == Some("auto") {
        return Ok(!rtk_present);
    }
    Ok(setting.as_str() == Some("on"))
}

/// None when the key is missing. An error naming `place` when it is not an object.
fn items_of(value: &Value, key: &str, place: &str) -> Result<Map<String, Value>> {
    let found = json_value::get(value, key)?;
    match found {
        None => Ok(Map::new()),
        Some(Value::Object(map)) => Ok(map.clone()),
        Some(other) => Err(json_value::wrong_kind(place, "an object", other)),
    }
}

struct SettingsSummary {
    backup: PathBuf,
    noise_guard: bool,
    changed_keys: Vec<String>,
}

struct SettingsChange {
    settings: Map<String, Value>,
    manifest: Map<String, Value>,
    noise_guard: bool,
    changed_keys: Vec<String>,
}

/// The install also runs it on the first read of settings.json, before any write, so a
/// settings.json, config.json or installed.json of the wrong shape stops it there instead of
/// halfway.
fn changed_settings(mut settings: Map<String, Value>, mut manifest: Map<String, Value>, config: &Value, force_profile: bool, command: &str) -> Result<SettingsChange> {
    let rtk_present = settings_file::has_rtk_hook(&settings);
    let noise_guard = noise_guard_on(config, rtk_present)?;
    manifest.shift_remove("hook_binary");
    settings_file::remove_shield_hooks(&mut settings);
    settings_file::add_shield_hooks(&mut settings, command, noise_guard)?;
    let mut changed_keys = Vec::new();
    let profile = config::active_profile(config)?;
    for (key, value) in &items_of(profile, "settings", config::ACTIVE_PROFILE_SETTINGS)? {
        let changed = settings_file::apply_key(&mut settings, &mut manifest, key, value, force_profile)?;
        if changed {
            changed_keys.push(format!("{key}={}", json_value::setting_text(value)));
        }
    }
    for (key, value) in &items_of(config, "quiet_settings", "\"quiet_settings\" in config.json")? {
        let changed = settings_file::apply_key(&mut settings, &mut manifest, key, value, false)?;
        if changed {
            changed_keys.push(format!("{key}={}", json_value::setting_text(value)));
        }
    }
    Ok(SettingsChange { settings, manifest, noise_guard, changed_keys })
}

fn update_settings(settings: Map<String, Value>, config: &Value, force_profile: bool, binary: &Path) -> Result<SettingsSummary> {
    let settings_path = paths::settings_path();
    let manifest = read_manifest();
    let backup = settings_file::backup(&settings_path)?;
    let command = settings_file::hook_command(binary, "");
    let change = changed_settings(settings, manifest, config, force_profile, &command)?;
    settings_file::save(&settings_path, &change.settings)?;
    let mut manifest = change.manifest;
    manifest.insert("version".to_string(), json!(paths::version()));
    let installed_at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    manifest.insert("installed_at".to_string(), json!(installed_at));
    write_manifest(manifest)?;
    Ok(SettingsSummary { backup, noise_guard: change.noise_guard, changed_keys: change.changed_keys })
}

/// The checkout `update` builds from. A given --source is recorded as its real path. Without one
/// the recorded checkout stays, except the app/ folder of the old layout, which is no checkout.
fn record_source(manifest: &mut Map<String, Value>, source: Option<&Path>) -> Result<()> {
    if let Some(source) = source {
        let resolved = system::realpath(&normalized_path(source))?;
        manifest.insert("source".to_string(), json!(resolved.display().to_string()));
        return Ok(());
    }
    let old_app = system::realpath(&paths::app_dir())?;
    let old_app_text = old_app.display().to_string();
    let recorded = manifest.get("source").and_then(Value::as_str);
    let recorded_old_app = recorded == Some(old_app_text.as_str());
    if recorded_old_app {
        manifest.shift_remove("source");
    }
    Ok(())
}

/// An unknown profile stops it before anything changes.
pub enum ToolChoice {
    Skip,
    /// No flag and no terminal to ask on: none, with a line on how to add them.
    NoTerminal,
    All,
    Ask,
}

pub fn install(source: Option<&Path>, tools: ToolChoice, profile_name: Option<&str>, terminal: bool) -> Result<i32> {
    // Read first: a settings.json that is not valid JSON stops the install before any change, and
    // so does a dry run of the settings change that fails on a value of the wrong shape.
    let current = settings_file::load(&paths::settings_path())?;
    let config = resolved_config(profile_name, terminal)?;
    let force_profile = profile_name.is_some_and(|name| !name.is_empty());
    changed_settings(current.clone(), read_manifest(), &config, force_profile, "")?;
    config::save_config(&config)?;
    let mut manifest = read_manifest();
    record_source(&mut manifest, source)?;
    // From the first read: a "hooks" key that `rtk init` creates later is not the user's.
    if !manifest.contains_key("hooks_key_existed") {
        let hooks_key_existed = current.contains_key("hooks");
        manifest.insert("hooks_key_existed".to_string(), json!(hooks_key_existed));
    }
    write_manifest(manifest)?;
    let rtk_hook_present = settings_file::has_rtk_hook(&current);
    let tool_lines = match tools {
        ToolChoice::Skip => vec!["Companion tools: skipped (--no-tools).".to_string()],
        ToolChoice::NoTerminal => vec![NO_TERMINAL_TOOLS.to_string()],
        ToolChoice::All => tools::ensure_tools(&config, rtk_hook_present, &mut |_| true)?,
        ToolChoice::Ask => tools::ensure_tools(&config, rtk_hook_present, &mut crate::cli::ask_yes)?,
    };
    let binary = install_binary()?;
    install_assets()?;
    // Read again: `rtk init --global` may have added its hook to settings.json meanwhile.
    let settings = settings_file::load(&paths::settings_path())?;
    let rtk_filters = settings_file::has_rtk_hook(&settings);
    let summary = update_settings(settings, &config, force_profile, &binary)?;
    let path_warning = link_bin(&binary)?;
    let old_app = remove_old_app()?;
    let version = paths::version();
    let mut lines = vec![format!("Result: claude-shield {version} is installed. Open a new Claude session to use it.")];
    if let Some(warning) = path_warning {
        lines.push(format!("Warning: {warning}"));
    }
    if let Some(warning) = hints::claude_install_warning() {
        lines.push(format!("Warning: {warning}"));
    }
    lines.push(format!("- Settings backup: {}", summary.backup.display()));
    lines.push("- Hooks: SessionStart, UserPromptSubmit, PostToolUse, PostToolUseFailure, PreCompact.".to_string());
    lines.push(format!("- Program: {}.", binary.display()));
    if let Some(app) = old_app {
        lines.push(format!("- Old install removed: {}.", app.display()));
    }
    if summary.noise_guard {
        lines.push("- Noisy-command guard: on (PreToolUse on Bash).".to_string());
    } else if rtk_filters {
        lines.push("- Noisy-command guard: off, rtk already filters command output.".to_string());
    } else {
        lines.push("- Noisy-command guard: off, as guards.noise_guard in config.json says.".to_string());
    }
    if summary.changed_keys.is_empty() {
        lines.push("- Settings: your existing values were kept.".to_string());
    } else {
        let joined = summary.changed_keys.join(", ");
        lines.push(format!("- Settings set by claude-shield: {joined}."));
    }
    let skills = assets::names(&assets::SKILLS).join(", ");
    let agents = assets::names(&assets::AGENTS).join(", ");
    let profile = json_value::item(&config, "profile")?;
    let profile = json_value::text_of(profile);
    lines.push(format!("- Profile: {profile}. Skills: {skills}. Agents: {agents}."));
    for line in tool_lines {
        lines.push(format!("- {line}"));
    }
    lines.push("Next: run `claude-shield doctor` to check everything.".to_string());
    println!("{}", lines.join("\n"));
    Ok(0)
}

fn is_empty_object(value: Option<&Value>) -> bool {
    matches!(value, Some(Value::Object(map)) if map.is_empty())
}

/// Config and backups stay unless `purge`.
pub fn uninstall(purge: bool) -> Result<i32> {
    let settings_path = paths::settings_path();
    let manifest = read_manifest();
    let mut restored = Vec::new();
    if system::exists(&settings_path) {
        let mut settings = settings_file::load(&settings_path)?;
        settings_file::backup(&settings_path)?;
        settings_file::remove_shield_hooks(&mut settings);
        let hooks_now_empty = is_empty_object(settings.get("hooks"));
        let hooks_key_existed = manifest.get("hooks_key_existed").is_none_or(|value| json_value::truthy(Some(value)));
        let drop_hooks_key = hooks_now_empty && !hooks_key_existed;
        if drop_hooks_key {
            settings.shift_remove("hooks");
        }
        restored = settings_file::restore_keys(&mut settings, &manifest)?;
        settings_file::save(&settings_path, &settings)?;
    }
    remove_assets()?;
    unlink_bin()?;
    for folder in [paths::program_dir(), paths::app_dir()] {
        if system::exists(&folder) {
            system::remove_tree(&folder)?;
        }
    }
    let manifest_path = paths::manifest_path();
    if system::exists(&manifest_path) {
        fs::remove_file(&manifest_path)?;
    }
    let mut lines = vec!["Result: claude-shield is removed from Claude Code.".to_string()];
    if !restored.is_empty() {
        let restored_list = restored.join(", ");
        lines.push(format!("- Settings put back to your values: {restored_list}."));
    }
    for line in tools::removal_lines()? {
        lines.push(format!("- {line}"));
    }
    lines.push("- Project folders named .claude-shield/ were left in place (they hold your plans and decisions).".to_string());
    let shield_home = paths::shield_home();
    if purge {
        system::remove_tree_ignoring_errors(&shield_home);
        lines.push(format!("- {} deleted (config, backups, state, savings history).", shield_home.display()));
    } else {
        lines.push(format!("- Config, settings backups and the savings history kept in {}. Use --purge to delete them.", shield_home.display()));
    }
    println!("{}", lines.join("\n"));
    Ok(0)
}

fn git_pull(source: &Path) -> Result<String> {
    if !system::exists(&source.join(".git")) {
        return Ok("Source folder is not a git checkout: building from its current files.".to_string());
    }
    let argv = [
        OsStr::new("git"),
        OsStr::new("-C"),
        source.as_os_str(),
        OsStr::new("pull"),
        OsStr::new("--ff-only"),
        OsStr::new("--quiet"),
    ];
    let attempt = tools::run_captured(&argv, Stdin::Inherit, Some(GIT_PULL_TIMEOUT_SECONDS))?;
    let captured = match attempt {
        Ok(captured) => captured,
        Err(error) => return Ok(format!("git pull failed ({error}): building from its current files.")),
    };
    if captured.returncode != 0 {
        let output = strings::strip(stderr_or_stdout(&captured));
        let detail = strings::take_chars(output, 300);
        return Ok(format!("git pull failed ({detail}): building from its current files."));
    }
    Ok("Source updated with git pull.".to_string())
}

enum Build {
    Done(PathBuf),
    Failed(String),
}

fn build_checkout(cargo: &Path, checkout: &Path) -> Result<Build> {
    let cargo_manifest = checkout.join("Cargo.toml");
    let target_dir = checkout.join("target");
    println!("Building claude-shield with cargo, the first time takes a minute or two...");
    let attempt = cargo_build(cargo, &cargo_manifest, &target_dir)?;
    let captured = match attempt {
        Ok(captured) => captured,
        Err(error) => return Ok(Build::Failed(error.to_string())),
    };
    if captured.returncode != 0 {
        let detail = last_output_line(&captured);
        return Ok(Build::Failed(detail));
    }
    let built = target_dir.join("release").join("claude-shield");
    if !system::is_file(&built) {
        let missing = format!("no program at {}", built.display());
        return Ok(Build::Failed(missing));
    }
    Ok(Build::Done(built))
}

/// The freshly built program installs itself, so the new code does the install. Its stdout is
/// passed through, then its stderr when it failed, both on stdout. Its stdin is empty: its output
/// is captured, so a question it asked would wait unseen, and with no terminal it asks nothing.
fn install_with(program: &Path, checkout: &Path) -> Result<i32> {
    let argv = [
        program.as_os_str(),
        OsStr::new("install"),
        OsStr::new("--no-tools"),
        OsStr::new("--source"),
        checkout.as_os_str(),
    ];
    let attempt = tools::run_captured(&argv, Stdin::Null, None)?;
    let captured = attempt?;
    print!("{}", captured.stdout);
    if captured.returncode != 0 {
        print!("{}", captured.stderr);
    }
    Ok(captured.returncode)
}

/// Upgrades graphify and caveman when they are installed, through the package manager that
/// installs them, then says where rtk stands: it is never updated here (tools::rtk_update_line).
fn upgrade_tools() -> Result<Vec<String>> {
    let mut lines = Vec::new();
    for (name, command) in TOOL_UPGRADES {
        if system::which(name).is_none() {
            lines.push(format!("{name}: not installed, skipped."));
            continue;
        }
        let program = command[0];
        if system::which(program).is_none() {
            lines.push(format!("{name}: `{program}` not found, update it by hand."));
            continue;
        }
        let argv: Vec<&OsStr> = command.iter().map(OsStr::new).collect();
        let attempt = tools::run_captured(&argv, Stdin::Null, Some(tools::INSTALL_TIMEOUT_SECONDS))?;
        let captured = match attempt {
            Ok(captured) => captured,
            Err(error) => {
                lines.push(format!("{name}: update failed ({error})."));
                continue;
            }
        };
        if captured.returncode == 0 {
            lines.push(format!("{name}: up to date."));
        } else {
            let joined = command.join(" ");
            lines.push(format!("{name}: update failed, see `{joined}`."));
        }
    }
    match system::which("rtk") {
        None => lines.push("rtk: not installed, skipped.".to_string()),
        Some(found) => lines.push(tools::rtk_update_line(&found)?),
    }
    Ok(lines)
}

fn recorded_checkout(manifest: &Map<String, Value>) -> Option<PathBuf> {
    let recorded = manifest.get("source").and_then(Value::as_str)?;
    if recorded.is_empty() {
        return None;
    }
    let checkout = normalized_path(Path::new(recorded));
    let cargo_manifest = checkout.join("Cargo.toml");
    if !system::exists(&cargo_manifest) {
        return None;
    }
    Some(checkout)
}

/// The checkout and cargo are checked before anything changes; a failed build leaves the
/// installed program as it was.
pub fn update(with_tools: bool) -> Result<i32> {
    if !system::exists(&paths::manifest_path()) {
        println!("Result: no install found. Run ./install.sh from a claude-shield checkout first.");
        return Ok(1);
    }
    let manifest = read_manifest();
    let Some(checkout) = recorded_checkout(&manifest) else {
        println!("Result: this install has no checkout to update from. Run ./install.sh from a new claude-shield checkout.");
        return Ok(1);
    };
    let Some(cargo) = system::which("cargo") else {
        println!(
            "Result: cargo is not installed, so the update cannot be built. Install Rust from https://rustup.rs, then run `claude-shield update` again."
        );
        return Ok(1);
    };
    let pull_note = git_pull(&checkout)?;
    println!("{pull_note}");
    let build = build_checkout(&cargo, &checkout)?;
    let program = match build {
        Build::Done(program) => program,
        Build::Failed(reason) => {
            println!("Result: the build failed ({reason}). Your installed claude-shield did not change.");
            return Ok(1);
        }
    };
    let code = install_with(&program, &checkout)?;
    if with_tools {
        for line in upgrade_tools()? {
            println!("- {line}");
        }
    }
    Ok(code)
}

pub fn shell_init() -> String {
    SHELL_FUNCTION.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defaults() -> Value {
        json!({
            "guards": {"handoff_window_ratio": 0.8},
            "profiles": {"max100": {"description": "Opus reviews.", "run": {"review_model": "opus"}}}
        })
    }

    #[test]
    fn the_old_default_ratio_becomes_the_current_one() {
        let mut config = json!({"guards": {"handoff_window_ratio": 0.6}});
        replace_old_defaults(&mut config, &defaults());
        assert_eq!(config["guards"]["handoff_window_ratio"], json!(0.8));
    }

    #[test]
    fn the_old_fable_review_of_max100_becomes_the_current_one() {
        let old_description = "Claude Max ($100): Opus plans, Sonnet builds, Fable advises and reviews.";
        let mut config = json!({"profiles": {"max100": {"description": old_description, "run": {"review_model": "fable"}}}});
        replace_old_defaults(&mut config, &defaults());
        assert_eq!(config["profiles"]["max100"]["run"]["review_model"], json!("opus"));
        assert_eq!(config["profiles"]["max100"]["description"], json!("Opus reviews."));
    }

    #[test]
    fn values_chosen_by_the_user_stay() {
        let mut config = json!({
            "guards": {"handoff_window_ratio": 0.7},
            "profiles": {
                "max100": {"description": "Mine.", "run": {"review_model": "sonnet"}},
                "mine": {"run": {"review_model": "fable"}}
            }
        });
        let before = config.clone();
        replace_old_defaults(&mut config, &defaults());
        assert_eq!(config, before);
    }

    #[test]
    fn a_config_without_those_keys_is_left_alone() {
        let mut config = json!({});
        replace_old_defaults(&mut config, &defaults());
        assert_eq!(config, json!({}));
    }
}
