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
use crate::{assets, config, fail, hints, json_value, paths, progress, settings_file, strings, system, tokeneconomizer};

pub const BUILD_TIMEOUT_SECONDS: u64 = 600;
const GIT_PULL_TIMEOUT_SECONDS: u64 = 120;
const NO_TERMINAL_TEXT: &str = "not added, there is no terminal to ask";
const NO_TERMINAL_HINT: &str = "To add them, run the install again with --with-tools";
const HOOK_EVENTS: &str = "SessionStart, UserPromptSubmit, PostToolUse, PostToolUseFailure, PreCompact";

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

const TOOL_UPGRADES: [(&tools::Tool, &[&str]); 2] = [
    (&tools::TOOLS[1], &["uv", "tool", "upgrade", "graphifyy"]),
    (&tools::TOOLS[2], &["npm", "install", "-g", "@caveman-ai/cli@latest"]),
];
const UPDATE_HINT: &str = "Open a new Claude session to use the new version.";
const CHANNEL_BREW: &str = "brew";
const CHANNEL_NPM: &str = "npm";
const NPM_PACKAGE: &str = "@ndekocode/claude-shield";
const RELEASES_URL: &str = "https://github.com/NdekoCode/claude-shield/releases/latest";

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

pub(crate) const ADVISOR_KEY: &str = "advisorModel";

/// The advisor this install would turn on: the profile's, when settings.json has none and
/// claude-shield neither set one before nor heard a no.
fn advisor_to_turn_on(settings: &Map<String, Value>, manifest: &Map<String, Value>, config: &Value) -> Result<Option<String>> {
    let profile = config::active_profile(config)?;
    let profile_settings = items_of(profile, "settings", config::ACTIVE_PROFILE_SETTINGS)?;
    let Some(advisor) = profile_settings.get(ADVISOR_KEY) else {
        return Ok(None);
    };
    let has_one = settings.contains_key(ADVISOR_KEY);
    let decided = settings_file::has_record(manifest, ADVISOR_KEY);
    if has_one || decided {
        return Ok(None);
    }
    Ok(Some(json_value::text_of(advisor)))
}

/// Each advisor call sends the whole conversation to a stronger model, billed apart: the owner
/// says yes before it is on. Short enough for an 80-column terminal, since questions do not wrap.
fn advisor_question(model: &str) -> String {
    format!("Turn on the advisor ({model})? Each call costs extra usage. [y/N] ")
}

/// Whether the owner said yes. A no is recorded in installed.json, so later installs and updates
/// leave the advisor off.
fn ask_about_advisor(settings: &Map<String, Value>, manifest: &mut Map<String, Value>, config: &Value, ask: &mut dyn FnMut(&str) -> bool) -> Result<bool> {
    let Some(model) = advisor_to_turn_on(settings, manifest, config)? else {
        return Ok(false);
    };
    let wanted = ask(&advisor_question(&model));
    if !wanted {
        settings_file::refuse_key(manifest, ADVISOR_KEY)?;
    }
    Ok(wanted)
}

/// For an advisor turned on without the owner's yes: no terminal to ask on, or a profile chosen by
/// name. `/advisor off` removes the key, and a removed key stays out of later installs.
pub(crate) fn advisor_notice(model: &str) -> String {
    format!(
        "The advisor is on ({model}): each call sends the whole conversation and costs extra usage. \
         Type `/advisor off` in Claude to turn it off; it stays off when you update."
    )
}

fn unasked_advisor_warning(written: Option<&str>, owner_said_yes: bool) -> Option<String> {
    if owner_said_yes {
        return None;
    }
    written.map(advisor_notice)
}

/// Whether the noisy-command guard is on, from guards.noise_guard: "on" is on, "auto" or a missing
/// setting is on only when rtk does not filter command output already, anything else is off.
pub(crate) fn noise_guard_on(config: &Value, rtk_present: bool) -> Result<bool> {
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
    advisor_written: Option<String>,
}

struct SettingsChange {
    settings: Map<String, Value>,
    manifest: Map<String, Value>,
    noise_guard: bool,
    changed_keys: Vec<String>,
    /// The advisor model this change writes, if it writes one.
    advisor_written: Option<String>,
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
    let mut advisor_written = None;
    let profile = config::active_profile(config)?;
    for (key, value) in &items_of(profile, "settings", config::ACTIVE_PROFILE_SETTINGS)? {
        let changed = settings_file::apply_key(&mut settings, &mut manifest, key, value, force_profile)?;
        if changed {
            changed_keys.push(format!("{key}={}", json_value::setting_text(value)));
        }
        let wrote_advisor = changed && key == ADVISOR_KEY;
        if wrote_advisor {
            advisor_written = Some(json_value::text_of(value));
        }
    }
    for (key, value) in &items_of(config, "quiet_settings", "\"quiet_settings\" in config.json")? {
        let changed = settings_file::apply_key(&mut settings, &mut manifest, key, value, false)?;
        if changed {
            changed_keys.push(format!("{key}={}", json_value::setting_text(value)));
        }
    }
    Ok(SettingsChange { settings, manifest, noise_guard, changed_keys, advisor_written })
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
    Ok(SettingsSummary {
        backup,
        noise_guard: change.noise_guard,
        changed_keys: change.changed_keys,
        advisor_written: change.advisor_written,
    })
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

/// The package manager that put `running` on disk, read from its real path: Homebrew keeps each
/// formula under <prefix>/Cellar/<name>/<version>/bin, and npm, pnpm and bun keep packages under a
/// node_modules folder. None for any other place, the installed copy included.
fn package_channel(running: &Path) -> Option<&'static str> {
    let parts: Vec<&OsStr> = running.iter().collect();
    let cellar = OsStr::new("Cellar");
    let name = OsStr::new("claude-shield");
    let in_cellar = parts.windows(2).any(|pair| pair[0] == cellar && pair[1] == name);
    if in_cellar {
        return Some(CHANNEL_BREW);
    }
    let node_modules = OsStr::new("node_modules");
    let in_node_modules = parts.contains(&node_modules);
    if in_node_modules {
        return Some(CHANNEL_NPM);
    }
    None
}

/// The tool that ran the npm package, from the user agent npm, pnpm, bun and yarn set for the
/// programs they start: "pnpm/10.20.0 npm/? node/v24.12.0 darwin arm64" gives "pnpm".
fn npm_runner(user_agent: Option<&str>) -> &'static str {
    let agent = user_agent.unwrap_or("");
    let product = agent.split_whitespace().next().unwrap_or("");
    let name = product.split('/').next().unwrap_or("");
    match name {
        "pnpm" => "pnpm",
        "bun" => "bun",
        "yarn" => "yarn",
        _ => "npm",
    }
}

/// The command that runs the latest npm package with `runner`.
fn npm_run_command(runner: &str) -> &'static str {
    match runner {
        "pnpm" => "pnpm dlx",
        "bun" => "bunx",
        "yarn" => "yarn dlx",
        _ => "npx",
    }
}

/// Records where this install came from. A given --source is a checkout. A binary that Homebrew
/// or an npm package manager put on disk records that channel and drops the recorded checkout, so
/// `update` never rebuilds an old checkout over it. Any other binary, the installed copy
/// reinstalling itself included, keeps what was recorded.
fn record_origin(manifest: &mut Map<String, Value>, source: Option<&Path>, running: &Path) -> Result<()> {
    if source.is_some() {
        manifest.shift_remove("channel");
        manifest.shift_remove("runner");
        return record_source(manifest, source);
    }
    let real = system::realpath(running)?;
    let Some(channel) = package_channel(&real) else {
        return record_source(manifest, None);
    };
    manifest.shift_remove("source");
    manifest.insert("channel".to_string(), json!(channel));
    if channel == CHANNEL_NPM {
        let user_agent = std::env::var("npm_config_user_agent").ok();
        let runner = npm_runner(user_agent.as_deref());
        manifest.insert("runner".to_string(), json!(runner));
    } else {
        manifest.shift_remove("runner");
    }
    Ok(())
}

/// The channel installed.json records, "" when none is.
fn recorded_channel(manifest: &Map<String, Value>) -> &str {
    manifest.get("channel").and_then(Value::as_str).unwrap_or("")
}

/// True when installed.json says Homebrew installed the program.
pub fn installed_from_homebrew() -> bool {
    let manifest = read_manifest();
    recorded_channel(&manifest) == CHANNEL_BREW
}

/// True when installed.json names a package manager to update through.
pub fn installed_from_a_package() -> bool {
    let manifest = read_manifest();
    let channel = recorded_channel(&manifest);
    channel == CHANNEL_BREW || channel == CHANNEL_NPM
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
    let running = std::env::current_exe()?;
    record_origin(&mut manifest, source, &running)?;
    let from_homebrew = recorded_channel(&manifest) == CHANNEL_BREW;
    // A profile chosen by name is applied whole, its advisor too.
    let asks_about_advisor = terminal && !force_profile;
    let mut owner_wants_advisor = false;
    if asks_about_advisor {
        owner_wants_advisor = ask_about_advisor(&current, &mut manifest, &config, &mut crate::cli::ask_yes)?;
    }
    // From the first read: a "hooks" key that `rtk init` creates later is not the user's.
    if !manifest.contains_key("hooks_key_existed") {
        let hooks_key_existed = current.contains_key("hooks");
        manifest.insert("hooks_key_existed".to_string(), json!(hooks_key_existed));
    }
    write_manifest(manifest)?;
    let tool_report = match tools {
        ToolChoice::Skip => ToolReport::Skipped,
        ToolChoice::NoTerminal => ToolReport::NoTerminal,
        ToolChoice::All => ToolReport::Lines(tools::ensure_tools(&config, &current, tools::Answers::AllYes)?),
        ToolChoice::Ask => ToolReport::Lines(tools::ensure_tools(&config, &current, tools::Answers::Typed(&mut crate::cli::ask_yes))?),
    };
    let binary = install_binary()?;
    install_assets()?;
    // Read again: `rtk init --global` may have added its hook to settings.json meanwhile.
    let settings = settings_file::load(&paths::settings_path())?;
    let rtk_filters = settings_file::has_rtk_hook(&settings);
    let settings_summary = update_settings(settings, &config, force_profile, &binary)?;
    // Homebrew's own bin folder is on PATH: our link would shadow it there, and after a
    // `brew upgrade` the old copy would then reinstall itself.
    let path_warning = if from_homebrew {
        unlink_bin()?;
        None
    } else {
        link_bin(&binary)?
    };
    let old_app = remove_old_app()?;
    let mut warnings = Vec::new();
    if let Some(warning) = path_warning {
        warnings.push(warning);
    }
    if let Some(warning) = hints::claude_install_warning() {
        warnings.push(warning);
    }
    let advisor_written = settings_summary.advisor_written.as_deref();
    if let Some(warning) = unasked_advisor_warning(advisor_written, owner_wants_advisor) {
        warnings.push(warning);
    }
    let profile = json_value::item(&config, "profile")?;
    let profile = json_value::text_of(profile);
    let installed = Installed { binary, settings: settings_summary, rtk_filters, old_app, warnings, profile, tools: tool_report };
    let plain = installed.plain();
    let summary = installed.summary();
    progress::summary(&plain, &summary);
    Ok(0)
}

/// What an install did, for its report.
struct Installed {
    binary: PathBuf,
    settings: SettingsSummary,
    rtk_filters: bool,
    old_app: Option<PathBuf>,
    warnings: Vec<String>,
    profile: String,
    tools: ToolReport,
}

impl Installed {
    /// The report printed outside the rail.
    fn plain(&self) -> String {
        let version = paths::version();
        let mut lines = vec![format!("Result: claude-shield {version} is installed. Open a new Claude session to use it.")];
        for warning in &self.warnings {
            lines.push(format!("Warning: {warning}"));
        }
        lines.push(format!("- Settings backup: {}", self.settings.backup.display()));
        lines.push(format!("- Hooks: {HOOK_EVENTS}."));
        lines.push(format!("- Program: {}.", self.binary.display()));
        if let Some(app) = &self.old_app {
            lines.push(format!("- Old install removed: {}.", app.display()));
        }
        lines.push(format!("- Noisy-command guard: {}.", self.noise_guard()));
        if self.settings.changed_keys.is_empty() {
            lines.push("- Settings: your existing values were kept.".to_string());
        } else {
            let joined = self.settings.changed_keys.join(", ");
            lines.push(format!("- Settings set by claude-shield: {joined}."));
        }
        let skills = skill_names();
        let agents = agent_names();
        lines.push(format!("- Profile: {}. Skills: {skills}. Agents: {agents}.", self.profile));
        for line in self.tools.plain_lines() {
            lines.push(format!("- {line}"));
        }
        lines.push("Next: run `claude-shield doctor` to check everything.".to_string());
        lines.join("\n")
    }

    /// The same on the rail: the program with what it set up under it, then one item per tool.
    fn summary(&self) -> progress::Summary {
        let backup = paths::tilde(&self.settings.backup);
        let mut lines = vec![
            progress::Line::labeled("profile", &self.profile),
            progress::Line::labeled("skills", &skill_names()),
            progress::Line::labeled("agents", &agent_names()),
            progress::Line::labeled("hooks", HOOK_EVENTS),
            progress::Line::labeled("settings", &self.settings_text()),
            progress::Line::labeled("backup", &backup),
            progress::Line::labeled("noise guard", self.noise_guard()),
        ];
        if let Some(app) = &self.old_app {
            let removed = format!("{} (old install)", paths::tilde(app));
            lines.push(progress::Line::labeled("removed", &removed));
        }
        let name = paths::tilde(&self.binary);
        let program = progress::Item { icon: None, state: progress::State::Done, name, detail: String::new(), lines };
        let mut items = vec![program];
        items.extend(self.tools.items());
        let title = format!("Installed claude-shield {}", paths::version());
        let hint = "Open a new Claude session to use it. To check it: claude-shield doctor".to_string();
        let warnings = self.warnings.iter().map(|warning| paths::tilde_text(warning)).collect();
        progress::Summary { title, items, warnings, hint }
    }

    fn noise_guard(&self) -> &'static str {
        if self.settings.noise_guard {
            return "on (PreToolUse on Bash)";
        }
        if self.rtk_filters {
            return "off, rtk already filters command output";
        }
        "off, as guards.noise_guard in config.json says"
    }

    fn settings_text(&self) -> String {
        if self.settings.changed_keys.is_empty() {
            return "your existing values were kept".to_string();
        }
        let joined = self.settings.changed_keys.join(", ");
        format!("set {joined}")
    }
}

fn skill_names() -> String {
    assets::names(&assets::SKILLS).join(", ")
}

fn agent_names() -> String {
    assets::names(&assets::AGENTS).join(", ")
}

/// The companion tools' part of an install report.
enum ToolReport {
    Skipped,
    NoTerminal,
    Lines(Vec<tools::ToolLine>),
}

impl ToolReport {
    fn plain_lines(&self) -> Vec<String> {
        match self {
            ToolReport::Skipped => vec!["Companion tools: skipped (--no-tools).".to_string()],
            ToolReport::NoTerminal => vec![format!("Companion tools: {NO_TERMINAL_TEXT}. {NO_TERMINAL_HINT}.")],
            ToolReport::Lines(lines) => lines.iter().map(tools::ToolLine::plain).collect(),
        }
    }

    fn items(&self) -> Vec<progress::Item> {
        match self {
            ToolReport::Skipped => vec![companion_item("skipped (--no-tools)", None)],
            ToolReport::NoTerminal => vec![companion_item(NO_TERMINAL_TEXT, Some(NO_TERMINAL_HINT))],
            ToolReport::Lines(lines) => tools::summary_items(lines),
        }
    }
}

fn companion_item(detail: &str, hint: Option<&str>) -> progress::Item {
    let lines = hint.map(progress::Line::note).into_iter().collect();
    let name = "companion tools".to_string();
    progress::Item { icon: None, state: progress::State::Off, name, detail: detail.to_string(), lines }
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
    // Read after the restore above; a missing file reads as empty.
    let settings_now = settings_file::load(&settings_path)?;
    let removals = tools::removals(&settings_now)?;
    let shield_home = paths::shield_home();
    let mut kept_clone = None;
    if purge {
        kept_clone = purge_home(&shield_home, &settings_now);
    }
    let removed = Removed { restored, removals, shield_home, purge, kept_clone };
    progress::summary(&removed.plain(), &removed.summary());
    Ok(0)
}

/// TokenEconomizer's clone, kept by a purge, and the marketplace that reads it.
struct KeptClone {
    folder: PathBuf,
    marketplace: String,
}

/// Deletes claude-shield's home folder. TokenEconomizer's clone stays while Claude Code reads the
/// plugin from it: the uninstall leaves the plugin installed.
fn purge_home(shield_home: &Path, settings: &Map<String, Value>) -> Option<KeptClone> {
    let Some(marketplace) = tokeneconomizer::clone_marketplace(settings) else {
        system::remove_tree_ignoring_errors(shield_home);
        return None;
    };
    let folder = tokeneconomizer::clone_dir();
    system::remove_tree_keeping(shield_home, &folder);
    Some(KeptClone { folder, marketplace })
}

/// What an uninstall did, for its report.
struct Removed {
    restored: Vec<String>,
    removals: Vec<(&'static tools::Tool, String)>,
    shield_home: PathBuf,
    purge: bool,
    kept_clone: Option<KeptClone>,
}

impl Removed {
    fn plain(&self) -> String {
        let mut lines = vec!["Result: claude-shield is removed from Claude Code.".to_string()];
        if !self.restored.is_empty() {
            let restored_list = self.restored.join(", ");
            lines.push(format!("- Settings put back to your values: {restored_list}."));
        }
        for (tool, removal) in &self.removals {
            lines.push(format!("- {}", tools::removal_line(tool, removal)));
        }
        lines.push("- Project folders named .claude-shield/ were left in place (they hold your plans and decisions).".to_string());
        let home = self.shield_home.display();
        if let Some(kept) = &self.kept_clone {
            let clone = kept.folder.display();
            let marketplace = &kept.marketplace;
            lines.push(format!(
                "- {home} deleted (config, backups, state, savings history) except {clone}, which Claude Code reads TokenEconomizer from. Delete it after `claude plugin marketplace remove {marketplace}`."
            ));
        } else if self.purge {
            lines.push(format!("- {home} deleted (config, backups, state, savings history)."));
        } else {
            lines.push(format!("- Config, settings backups and the savings history kept in {home}. Use --purge to delete them."));
        }
        lines.join("\n")
    }

    /// The same on the rail: what left Claude Code, what stays, then each tool that stays.
    fn summary(&self) -> progress::Summary {
        let mut removed_lines = Vec::new();
        if !self.restored.is_empty() {
            let restored_list = self.restored.join(", ");
            removed_lines.push(progress::Line::labeled("settings put back", &restored_list));
        }
        let removed = progress::Item {
            icon: None,
            state: progress::State::Done,
            name: "hooks, skills, agents and program".to_string(),
            detail: "removed".to_string(),
            lines: removed_lines,
        };
        let home = paths::tilde(&self.shield_home);
        let home_item = if let Some(kept) = &self.kept_clone {
            let clone = paths::tilde(&kept.folder);
            let marketplace = &kept.marketplace;
            let note = format!(
                "config, backups, state, savings history; {clone} stays while Claude Code reads TokenEconomizer from it: delete it after claude plugin marketplace remove {marketplace}"
            );
            plain_item(progress::State::Done, &home, "deleted", &note)
        } else if self.purge {
            plain_item(progress::State::Done, &home, "deleted", "config, backups, state, savings history")
        } else {
            plain_item(progress::State::Off, &home, "kept", "config, settings backups and the savings history; --purge deletes them")
        };
        let projects = plain_item(progress::State::Off, ".claude-shield/ in your projects", "kept", "they hold your plans and decisions");
        let mut items = vec![removed, home_item, projects];
        for (tool, removal) in &self.removals {
            let hint = format!("To remove it: {removal}");
            let lines = vec![progress::Line::note(&hint)];
            let item = progress::Item { icon: Some(tool.icon), state: progress::State::Off, name: tool.name.to_string(), detail: "stays installed".to_string(), lines };
            items.push(item);
        }
        let title = "Removed claude-shield".to_string();
        let hint = "New Claude sessions start without claude-shield.".to_string();
        progress::Summary { title, items, warnings: Vec::new(), hint }
    }
}

fn plain_item(state: progress::State, name: &str, detail: &str, note: &str) -> progress::Item {
    let lines = vec![progress::Line::note(note)];
    progress::Item { icon: None, state, name: name.to_string(), detail: detail.to_string(), lines }
}

/// None when the pull worked, otherwise why the build uses the files as they are.
fn git_pull(source: &Path) -> Result<Option<String>> {
    if !system::exists(&source.join(".git")) {
        return Ok(Some("Source folder is not a git checkout: building from its current files.".to_string()));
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
        Err(error) => return Ok(Some(format!("git pull failed ({error}): building from its current files."))),
    };
    if captured.returncode != 0 {
        let output = strings::strip(stderr_or_stdout(&captured));
        let detail = strings::take_chars(output, 300);
        return Ok(Some(format!("git pull failed ({detail}): building from its current files.")));
    }
    Ok(None)
}

enum Build {
    Done(PathBuf),
    Failed(String),
}

/// On an error, the drop of the spinner erases it before the error is printed.
fn build_checkout(cargo: &Path, checkout: &Path) -> Result<Build> {
    let plain_line = "Building claude-shield with cargo, the first time takes a minute or two...";
    let wait = progress::task(plain_line, "Building claude-shield with cargo", "Built claude-shield with cargo");
    let build = built_checkout(cargo, checkout)?;
    let succeeded = matches!(build, Build::Done(_));
    wait.done(succeeded);
    Ok(build)
}

fn built_checkout(cargo: &Path, checkout: &Path) -> Result<Build> {
    let cargo_manifest = checkout.join("Cargo.toml");
    let target_dir = checkout.join("target");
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
    // With the rail open, a version that knows the variable draws its own result on it.
    let columns = progress::rail_columns();
    let mut variables = Vec::new();
    if let Some(columns) = columns {
        variables.push((progress::RAIL_COLUMNS_VARIABLE, columns.to_string()));
    }
    let attempt = tools::run_captured_with(&argv, Stdin::Null, None, &variables)?;
    let captured = attempt?;
    let plain = captured.stdout.starts_with("Result:");
    let drawn = columns.is_some() && !plain;
    if drawn {
        progress::drawn_elsewhere(&captured.stdout, UPDATE_HINT);
    } else {
        progress::report_output(&captured.stdout);
    }
    if captured.returncode != 0 {
        progress::report_output(&captured.stderr);
    }
    Ok(captured.returncode)
}

/// Upgrades graphify and caveman when they are installed, through the package manager that
/// installs them, then says where rtk stands: it is never updated here (tools::rtk_update_line).
/// TokenEconomizer moves to its pin only when Claude Code reads it from claude-shield's clone.
fn upgrade_tools(settings: &Map<String, Value>) -> Result<Vec<tools::ToolLine>> {
    let mut lines = Vec::new();
    for (tool, command) in TOOL_UPGRADES {
        let name = tool.name;
        if system::which(name).is_none() {
            lines.push(tools::ToolLine::new(tool, progress::State::Off, "not installed, skipped"));
            continue;
        }
        let program = command[0];
        if system::which(program).is_none() {
            let text = format!("`{program}` not found, update it by hand");
            lines.push(tools::ToolLine::new(tool, progress::State::Attention, &text));
            continue;
        }
        let argv: Vec<&OsStr> = command.iter().map(OsStr::new).collect();
        let attempt = tools::run_captured(&argv, Stdin::Null, Some(tools::INSTALL_TIMEOUT_SECONDS))?;
        let captured = match attempt {
            Ok(captured) => captured,
            Err(error) => {
                let text = format!("update failed ({error})");
                lines.push(tools::ToolLine::new(tool, progress::State::Failed, &text));
                continue;
            }
        };
        if captured.returncode == 0 {
            lines.push(tools::ToolLine::new(tool, progress::State::Done, "up to date"));
        } else {
            let joined = command.join(" ");
            let text = format!("update failed, see `{joined}`");
            lines.push(tools::ToolLine::new(tool, progress::State::Failed, &text));
        }
    }
    match system::which("rtk") {
        None => lines.push(tools::ToolLine::new(&tools::TOOLS[0], progress::State::Off, "not installed, skipped")),
        Some(found) => lines.push(tools::rtk_update_line(&found)?),
    }
    lines.push(tokeneconomizer::update(tools::TOKENECONOMIZER, settings)?);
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

/// The refusal that names the package manager's own update, None when no package manager
/// installed the program.
fn package_update_command(manifest: &Map<String, Value>) -> Option<String> {
    let channel = recorded_channel(manifest);
    if channel == CHANNEL_BREW {
        let text = "Result: claude-shield came from Homebrew. To update, run `brew upgrade claude-shield`, then `claude-shield install`.";
        return Some(text.to_string());
    }
    if channel != CHANNEL_NPM {
        return None;
    }
    let runner = manifest.get("runner").and_then(Value::as_str).unwrap_or("npm");
    let command = npm_run_command(runner);
    let text = format!("Result: claude-shield came from npm. To update, run `{command} {NPM_PACKAGE}@latest install`.");
    Some(text)
}

/// The checkout and cargo are checked before anything changes; a failed build leaves the
/// installed program as it was.
pub fn update(with_tools: bool) -> Result<i32> {
    if !system::exists(&paths::manifest_path()) {
        progress::refusal("Result: no install found. Run `claude-shield install` first.");
        return Ok(1);
    }
    let manifest = read_manifest();
    if let Some(command) = package_update_command(&manifest) {
        progress::refusal(&command);
        return Ok(1);
    }
    let Some(checkout) = recorded_checkout(&manifest) else {
        let text = format!(
            "Result: this install has no checkout to update from. Download the latest release from {RELEASES_URL} and run its `claude-shield install`, or run ./install.sh from a new checkout."
        );
        progress::refusal(&text);
        return Ok(1);
    };
    let Some(cargo) = system::which("cargo") else {
        progress::refusal(
            "Result: cargo is not installed, so the update cannot be built. Install Rust from https://rustup.rs, then run `claude-shield update` again.",
        );
        return Ok(1);
    };
    match git_pull(&checkout)? {
        None => progress::step("Source updated with git pull."),
        Some(problem) => progress::warn(&problem),
    }
    let build = build_checkout(&cargo, &checkout)?;
    let program = match build {
        Build::Done(program) => program,
        Build::Failed(reason) => {
            progress::refusal(&format!("Result: the build failed ({reason}). Your installed claude-shield did not change."));
            return Ok(1);
        }
    };
    let code = install_with(&program, &checkout)?;
    if with_tools {
        // Read after the new program's install, which rewrites settings.json.
        let settings = settings_file::load(&paths::settings_path())?;
        let lines = upgrade_tools(&settings)?;
        let plain: Vec<String> = lines.iter().map(|line| format!("- {}", line.plain())).collect();
        let items = tools::summary_items(&lines);
        let title = "Companion tools".to_string();
        let summary = progress::Summary { title, items, warnings: Vec::new(), hint: UPDATE_HINT.to_string() };
        progress::summary(&plain.join("\n"), &summary);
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

    fn advisor_config() -> Value {
        json!({
            "profile": "pro20",
            "profiles": {"pro20": {"settings": {"model": "sonnet", "advisorModel": "opus"}}},
            "guards": {}
        })
    }

    /// The questions asked, each answered with `answer`, and the settings the install then writes.
    fn install_answering(settings: Map<String, Value>, mut manifest: Map<String, Value>, answer: bool) -> (Vec<String>, Map<String, Value>) {
        let config = advisor_config();
        let mut asked = Vec::new();
        let mut ask = |question: &str| {
            asked.push(question.to_string());
            answer
        };
        let said_yes = ask_about_advisor(&settings, &mut manifest, &config, &mut ask).unwrap();
        assert_eq!(said_yes, answer && !asked.is_empty());
        let change = changed_settings(settings, manifest, &config, false, "").unwrap();
        let warning = unasked_advisor_warning(change.advisor_written.as_deref(), said_yes);
        assert_eq!(warning, None, "an install that asked says nothing more");
        (asked, change.settings)
    }

    /// The warning of an install that does not ask, as with no terminal or a profile chosen by name.
    fn warning_without_asking(settings: Map<String, Value>, force_profile: bool) -> Option<String> {
        let config = advisor_config();
        let change = changed_settings(settings, Map::new(), &config, force_profile, "").unwrap();
        unasked_advisor_warning(change.advisor_written.as_deref(), false)
    }

    #[test]
    fn a_no_to_the_advisor_keeps_it_out_of_the_settings() {
        let (asked, settings) = install_answering(Map::new(), Map::new(), false);
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert!(asked[0].starts_with("Turn on the advisor (opus)?"), "{}", asked[0]);
        assert!(asked[0].contains("extra usage"), "{}", asked[0]);
        assert!(!settings.contains_key("advisorModel"), "{settings:?}");
        assert_eq!(settings["model"], json!("sonnet"));
    }

    #[test]
    fn a_yes_to_the_advisor_turns_it_on() {
        let (_, settings) = install_answering(Map::new(), Map::new(), true);
        assert_eq!(settings["advisorModel"], json!("opus"));
    }

    #[test]
    fn the_advisor_question_comes_once_and_never_over_the_owner_s_value() {
        let mut own = Map::new();
        own.insert("advisorModel".to_string(), json!("sonnet"));
        let (asked, settings) = install_answering(own, Map::new(), true);
        assert!(asked.is_empty(), "{asked:?}");
        assert_eq!(settings["advisorModel"], json!("sonnet"));
        let mut refused = Map::new();
        settings_file::refuse_key(&mut refused, "advisorModel").unwrap();
        let (asked, settings) = install_answering(Map::new(), refused, true);
        assert!(asked.is_empty(), "{asked:?}");
        assert!(!settings.contains_key("advisorModel"), "{settings:?}");
    }

    #[test]
    fn an_install_that_cannot_ask_says_the_advisor_is_on() {
        let warning = warning_without_asking(Map::new(), false).expect("a warning");
        assert!(warning.starts_with("The advisor is on (opus): "), "{warning}");
        assert!(warning.contains("extra usage"), "{warning}");
        assert!(warning.contains("`/advisor off`"), "{warning}");
    }

    #[test]
    fn a_profile_chosen_by_name_says_it_replaced_the_owner_s_advisor() {
        let mut own = Map::new();
        own.insert("advisorModel".to_string(), json!("sonnet"));
        let kept = warning_without_asking(own.clone(), false);
        assert_eq!(kept, None);
        let replaced = warning_without_asking(own, true).expect("a warning");
        assert!(replaced.starts_with("The advisor is on (opus): "), "{replaced}");
        let mut same = Map::new();
        same.insert("advisorModel".to_string(), json!("opus"));
        let unchanged = warning_without_asking(same, true);
        assert_eq!(unchanged, None, "an advisor already on is no news");
    }

    #[test]
    fn a_config_without_those_keys_is_left_alone() {
        let mut config = json!({});
        replace_old_defaults(&mut config, &defaults());
        assert_eq!(config, json!({}));
    }
}
