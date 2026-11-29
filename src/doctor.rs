//! `claude-shield doctor`: what works, what is missing, and where tokens leak.

use std::cmp::Ordering;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::config::{active_profile, load_config};
use crate::error::{Error, Result};
use crate::jsonio::read_json_or;
use crate::project::Stack;
use crate::tools::{self, Found, Stdin};
use crate::{
    assets, deny_rules, hints, install, json_value, memory, numeric, paths, project, prune, repository, savings, settings_file, strings, system,
    tokeneconomizer, transcript,
};

const OK: &str = "OK";
const WARN: &str = "WARN";
const FAIL: &str = "FAIL";

/// Model names with their rank, in this order: the first name found in the model id gives the rank.
const MODEL_RANK: [(&str, i64); 5] = [("haiku", 1), ("sonnet", 2), ("opus", 3), ("opusplan", 3), ("fable", 4)];
const BASE_CONTEXT_WARNING: i64 = 50_000;
const EXPECTED_EVENTS: [&str; 5] = ["SessionStart", "UserPromptSubmit", "PostToolUse", "PostToolUseFailure", "PreCompact"];
const NEWEST_TRANSCRIPTS: usize = 5;
/// More plugins than this and every message carries a heavy load of tool definitions.
const PLUGIN_LIMIT: usize = 5;
const CLAUDE_VERSION_TIMEOUT_SECONDS: u64 = 15;
const UNKNOWN_VERSION: &str = "unknown";

struct Report {
    rows: Vec<(&'static str, String)>,
}

impl Report {
    fn new() -> Report {
        Report { rows: Vec::new() }
    }

    fn add(&mut self, level: &'static str, text: impl Into<String>) {
        self.rows.push((level, text.into()));
    }

    fn count(&self, level: &str) -> usize {
        self.rows.iter().filter(|(row_level, _)| *row_level == level).count()
    }

    fn failures(&self) -> usize {
        self.count(FAIL)
    }

    fn warnings(&self) -> usize {
        self.count(WARN)
    }

    fn headline(&self) -> String {
        let failures = self.failures();
        let warnings = self.warnings();
        if failures > 0 {
            return format!("Result: {failures} problem(s) to fix, {warnings} warning(s).");
        }
        if warnings > 0 {
            return format!("Result: claude-shield works, with {warnings} warning(s).");
        }
        "Result: everything is in place.".to_string()
    }

    fn render(&self) -> String {
        let mut lines = vec![self.headline()];
        for (level, text) in &self.rows {
            lines.push(format!("[{level}] {text}"));
        }
        lines.join("\n")
    }
}

/// The rank of the first MODEL_RANK name inside the lowercased model id, None when the model is not
/// a string or names none of them.
fn rank(model: Option<&Value>) -> Option<i64> {
    let Some(Value::String(model)) = model else {
        return None;
    };
    let lowered = model.to_lowercase();
    let found = MODEL_RANK.iter().find(|(name, _)| lowered.contains(name));
    found.map(|(_, rank)| *rank)
}

/// The version `claude --version` prints: None when `claude` is not in PATH, "unknown" when it
/// cannot start, times out or prints nothing.
fn claude_version() -> Result<Option<String>> {
    let Some(executable) = system::which("claude") else {
        return Ok(None);
    };
    let argv = [executable.as_os_str(), OsStr::new("--version")];
    let attempt = tools::run_captured(&argv, Stdin::Inherit, Some(CLAUDE_VERSION_TIMEOUT_SECONDS))?;
    let Ok(captured) = attempt else {
        return Ok(Some(UNKNOWN_VERSION.to_string()));
    };
    let version = strings::strip(&captured.stdout);
    if version.is_empty() {
        return Ok(Some(UNKNOWN_VERSION.to_string()));
    }
    Ok(Some(version.to_string()))
}

fn check_claude(report: &mut Report) -> Result<()> {
    let version = claude_version()?;
    match version {
        None => report.add(FAIL, hints::claude_missing()),
        Some(version) => report.add(OK, format!("Claude Code {version}.")),
    }
    Ok(())
}

/// The name of Claude's folder for a project: every character but an ASCII letter or digit becomes
/// "-". A byte that is not UTF-8 counts as one character.
fn project_slug(path: &Path) -> String {
    let bytes = path.as_os_str().as_bytes();
    let mut slug = String::new();
    for chunk in bytes.utf8_chunks() {
        for c in chunk.valid().chars() {
            slug.push(slug_char(c));
        }
        for _ in chunk.invalid() {
            slug.push('-');
        }
    }
    slug
}

fn slug_char(c: char) -> char {
    if c.is_ascii_alphanumeric() {
        return c;
    }
    '-'
}

/// The transcripts of a folder: every entry whose name ends with ".jsonl", dotfiles and folders
/// included, in directory order. An unreadable folder gives nothing.
fn jsonl_entries(folder: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let is_transcript = name.as_bytes().ends_with(b".jsonl");
        if is_transcript {
            found.push(entry.path());
        }
    }
    found
}

/// The paths newest first by mtime, entries of the same mtime in directory order. A stat that fails
/// is an error.
fn newest_first(paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    let mut dated = Vec::new();
    for path in paths {
        let mtime = system::mtime(&path)?;
        dated.push((mtime, path));
    }
    dated.sort_by(newer_first);
    let sorted = dated.into_iter().map(|(_, path)| path).collect();
    Ok(sorted)
}

/// Descending mtime for a stable sort; equal mtimes compare equal.
fn newer_first(left: &(f64, PathBuf), right: &(f64, PathBuf)) -> Ordering {
    let order = right.0.partial_cmp(&left.0);
    order.unwrap_or(Ordering::Equal)
}

/// The 5 newest transcripts of Claude Code's folder for `cwd`, newest first; none when it has no
/// folder.
fn recent_transcripts(cwd: &Path) -> Result<Vec<PathBuf>> {
    let resolved = system::realpath(cwd)?;
    let slug = project_slug(&resolved);
    let folder = paths::claude_projects_dir().join(slug);
    if !system::is_dir(&folder) {
        return Ok(Vec::new());
    }
    let mut transcripts = newest_first(jsonl_entries(&folder))?;
    transcripts.truncate(NEWEST_TRANSCRIPTS);
    Ok(transcripts)
}

/// The starting context: tokens of the first reply in the latest local session for this folder,
/// from the newest of its 5 newest transcripts that holds one.
fn base_context(cwd: &Path) -> Result<Option<i64>> {
    for path in recent_transcripts(cwd)? {
        let usage = transcript::first_usage(&path)?;
        if let Some(found) = usage {
            return Ok(Some(found.tokens));
        }
    }
    Ok(None)
}

/// The tokens in thousands, rounded: a half goes to the even thousand.
fn thousands(tokens: i64) -> i64 {
    let exact = tokens as f64 / 1000.0;
    numeric::round_half_even(exact)
}

fn check_base_context(report: &mut Report, cwd: &Path) -> Result<()> {
    let Some(tokens) = base_context(cwd)? else {
        return Ok(());
    };
    let rounded = thousands(tokens);
    if tokens > BASE_CONTEXT_WARNING {
        report.add(
            WARN,
            format!(
                "Sessions here start at about {rounded}k tokens before you type: tools, MCP servers, plugins and instructions. Run /context in Claude to see what to turn off."
            ),
        );
        return Ok(());
    }
    report.add(OK, format!("Sessions here start at about {rounded}k tokens."));
    Ok(())
}

/// The installed program must be there, since the hook entries do nothing without it. Checked
/// only when installed.json says claude-shield is installed.
fn check_program(report: &mut Report) {
    if !system::exists(&paths::manifest_path()) {
        return;
    }
    let program = paths::installed_binary();
    let usable = system::is_file(&program) && system::is_executable(&program);
    let shown = program.display();
    if usable {
        report.add(OK, format!("Program: {shown}."));
        return;
    }
    report.add(
        FAIL,
        format!("The program {shown} is missing, so the hooks do nothing. Run `claude-shield install`."),
    );
}

fn is_registered_twice(count: &Value) -> bool {
    let count = count.as_i64().unwrap_or(0);
    count > 1
}

fn check_hooks(report: &mut Report, settings: &Map<String, Value>) {
    let events = settings_file::shield_events(settings);
    let mut missing = Vec::new();
    for event in EXPECTED_EVENTS {
        if !events.contains_key(event) {
            missing.push(event);
        }
    }
    if missing.is_empty() {
        let mut registered: Vec<&str> = events.keys().map(String::as_str).collect();
        registered.sort();
        report.add(OK, format!("Hooks registered: {}.", registered.join(", ")));
    } else {
        let joined = missing.join(", ");
        let settings_path = paths::settings_path();
        let shown = settings_path.display();
        report.add(FAIL, format!("Hooks missing in {shown}: {joined}. Run `claude-shield install`."));
    }
    check_program(report);
    let mut duplicated = Vec::new();
    for (event, count) in &events {
        if is_registered_twice(count) {
            duplicated.push(event.as_str());
        }
    }
    if !duplicated.is_empty() {
        let joined = duplicated.join(", ");
        report.add(WARN, format!("Hooks registered twice: {joined}. Run `claude-shield install` to clean up."));
    }
}

fn check_assets(report: &mut Report) {
    let mut missing_assets = Vec::new();
    for skill in assets::SKILLS {
        let skill_file = paths::claude_skills_dir().join(skill.name).join("SKILL.md");
        if !system::exists(&skill_file) {
            missing_assets.push(skill.name);
        }
    }
    for agent in assets::AGENTS {
        let agent_file = paths::claude_agents_dir().join(format!("{}.md", agent.name));
        if !system::exists(&agent_file) {
            missing_assets.push(agent.name);
        }
    }
    if !missing_assets.is_empty() {
        let joined = missing_assets.join(", ");
        report.add(FAIL, format!("Missing skills or agents: {joined}."));
        return;
    }
    let mut all_assets = assets::names(&assets::SKILLS);
    all_assets.extend(assets::names(&assets::AGENTS));
    let joined = all_assets.join(", ");
    report.add(OK, format!("Skills and agents in place: {joined}."));
}

/// The version installed.json records, None when the file or the version is missing.
fn installed_version() -> Option<String> {
    let manifest = read_json_or(&paths::manifest_path(), Value::Object(Map::new()));
    let recorded = manifest.get("version")?;
    let text = json_value::text_of(recorded);
    if text.is_empty() {
        return None;
    }
    Some(text)
}

fn check_installed_version(report: &mut Report) {
    let Some(installed) = installed_version() else {
        report.add(FAIL, "claude-shield is not installed. Run `claude-shield install`.");
        return;
    };
    let shield_home = paths::shield_home();
    let shown = shield_home.display();
    report.add(OK, format!("claude-shield {installed} installed in {shown}."));
    let version = paths::version();
    if installed == version {
        return;
    }
    // After `brew upgrade` or a newer npm package, this copy is the new one: installing it is the
    // update.
    let mut fix = "claude-shield update";
    if install::installed_from_a_package() {
        fix = "claude-shield install";
    }
    report.add(WARN, format!("This copy is {version} but {installed} is installed. Run `{fix}`."));
}

fn check_install(report: &mut Report, settings: &Map<String, Value>) -> Result<()> {
    check_installed_version(report);
    check_hooks(report, settings);
    check_assets(report);
    let link = paths::bin_link();
    // Homebrew's own bin folder holds the command: the install makes no link then.
    let needs_link = !install::installed_from_homebrew();
    if needs_link && !system::exists(&link) {
        let shown = link.display();
        report.add(WARN, format!("{shown} is missing, so your terminal may not find `claude-shield`. Run `claude-shield install`."));
    }
    Ok(())
}

/// The description of the active profile, "" when it has none. A profile of the wrong shape is an
/// error.
fn profile_description(config: &Value) -> Result<String> {
    let profile = active_profile(config)?;
    let description = json_value::get(profile, "description")?;
    let text = match description {
        Some(value) => json_value::text_of(value),
        None => String::new(),
    };
    Ok(text)
}

/// Claude Code wants an advisor at least as strong as the main model; unknown ranks pass.
fn ranks_below(advisor_rank: Option<i64>, main_rank: Option<i64>) -> bool {
    let (Some(advisor_rank), Some(main_rank)) = (advisor_rank, main_rank) else {
        return false;
    };
    advisor_rank < main_rank
}

fn quiet_settings(config: &Value) -> Result<Map<String, Value>> {
    let Some(quiet) = config.get("quiet_settings") else {
        return Ok(Map::new());
    };
    let Value::Object(quiet) = quiet else {
        return Err(json_value::wrong_kind("\"quiet_settings\" in config.json", "an object", quiet));
    };
    Ok(quiet.clone())
}

fn check_models(report: &mut Report, settings: &Map<String, Value>, config: &Value) -> Result<()> {
    let model = settings.get("model");
    let advisor = settings.get("advisorModel");
    let profile_value = json_value::item(config, "profile")?;
    let profile_name = json_value::text_of(profile_value);
    let description = profile_description(config)?;
    let mut profile_row = format!("Profile {profile_name}.");
    if !description.is_empty() {
        profile_row = format!("Profile {profile_name}, {description}");
    }
    report.add(OK, profile_row);
    let advisor = advisor.filter(|value| json_value::truthy(Some(value)));
    check_advisor(report, model, advisor);
    for (key, wanted) in quiet_settings(config)? {
        let current = settings.get(&key).unwrap_or(&Value::Null);
        if json_value::eq(current, &wanted) {
            continue;
        }
        let current_text = json_value::literal_of(current);
        let wanted_text = json_value::literal_of(&wanted);
        report.add(WARN, format!("{key} is {current_text}; {wanted_text} avoids background requests."));
    }
    Ok(())
}

fn check_advisor(report: &mut Report, model: Option<&Value>, advisor: Option<&Value>) {
    let Some(advisor) = advisor else {
        // Off is a choice: each advisor call is billed apart, and the install asks first.
        let model_text = json_value::field_text_or(model, "default");
        report.add(OK, format!("Main model {model_text}, advisor off. Turn it on with `/advisor opus`; each call is billed."));
        return;
    };
    let main_rank = rank(model);
    let advisor_rank = rank(Some(advisor));
    let advisor_text = json_value::text_of(advisor);
    if ranks_below(advisor_rank, main_rank) {
        let model_value = model.unwrap_or(&Value::Null);
        let model_text = json_value::text_of(model_value);
        report.add(
            WARN,
            format!(
                "The advisor ({advisor_text}) ranks below the main model ({model_text}); Claude Code requires an equal or stronger advisor."
            ),
        );
    } else {
        let model_text = json_value::field_text_or(model, "default");
        report.add(OK, format!("Main model {model_text}, advisor {advisor_text}."));
    }
}

/// The install turns the guard on only when rtk does not trim command output already, so
/// removing rtk later leaves neither.
fn check_noise_guard(report: &mut Report, settings: &Map<String, Value>, config: &Value) -> Result<()> {
    let events = settings_file::shield_events(settings);
    if events.is_empty() {
        return Ok(());
    }
    // Uninstalling rtk usually leaves its hook behind, and the hook then trims nothing.
    let rtk_hook = settings_file::has_rtk_hook(settings);
    let rtk_found = system::which("rtk").is_some();
    let rtk_filters = rtk_hook && rtk_found;
    let wanted = install::noise_guard_on(config, rtk_filters)?;
    let guard_on = events.contains_key(settings_file::NOISE_GUARD_EVENT.0);
    let unguarded = wanted && !guard_on;
    if !unguarded {
        return Ok(());
    }
    if rtk_hook {
        report.add(
            WARN,
            "Nothing trims long command output: rtk's hook is in settings.json but rtk is not installed. \
             Install rtk again, or remove its hook and run `claude-shield install` to turn the guard on.",
        );
        return Ok(());
    }
    report.add(
        WARN,
        "Nothing trims long command output: rtk is not connected and the noisy-command guard is off. \
         Run `claude-shield install` to turn the guard on.",
    );
    Ok(())
}

fn check_tools(report: &mut Report, settings: &Map<String, Value>) {
    for (tool, found) in tools::status(settings) {
        let name = tool.name;
        match found {
            Some(Found::Program(path)) => report.add(OK, format!("{name}: {}.", path.display())),
            Some(Found::Plugin { on: true, .. }) => report.add(OK, format!("{name}: enabled in Claude Code.")),
            Some(Found::Plugin { key, on: false }) => report.add(WARN, format!("{name} is turned off in Claude Code. To turn it on: claude plugin enable {key}")),
            None => report.add(WARN, format!("{name} is not installed ({}). Install: {}", tool.purpose, tool.manual)),
        }
    }
    let rtk_found = system::which("rtk").is_some();
    let rtk_unwired = rtk_found && !settings_file::has_rtk_hook(settings);
    if rtk_unwired {
        report.add(WARN, "rtk is installed but not connected to Claude Code. Run `rtk init --global`.");
    }
    let Some(Value::Object(plugins)) = settings.get("enabledPlugins") else {
        return;
    };
    let enabled = plugins.values().filter(|on| json_value::truthy(Some(on))).count();
    if enabled > PLUGIN_LIMIT {
        report.add(
            WARN,
            format!(
                "{enabled} plugins are on. Each one adds the descriptions of its skills and agents to every message: \
                 turn off the ones you do not use."
            ),
        );
    }
}

/// What keeps a TokenEconomizer that is on from doing its work. Both fail silently in sessions.
fn check_tokeneconomizer(report: &mut Report, settings: &Map<String, Value>) {
    if !tokeneconomizer::is_present(settings) {
        return;
    }
    if !tokeneconomizer::has_python() {
        report.add(WARN, "tokeneconomizer does nothing without Python 3.10 or later, and none was found. Install one, then start a new Claude Code session.");
    }
    let catalog = tokeneconomizer::catalog_path(settings);
    if !system::exists(&catalog) {
        report.add(
            WARN,
            "tokeneconomizer has no catalog of Claude Code's tools yet, so its pruning never weighs the tools loaded into every session. \
             To record it, run /tokeneconomizer:toolprune refresh-catalog in Claude Code.",
        );
    }
}

/// Tool search keeps MCP tool definitions out of the context until Claude needs one (on by
/// default, code.claude.com/docs/en/mcp.md, read 2026-11-27). Names what turns it off, so every
/// definition goes with every message.
fn check_tool_search(report: &mut Report, settings: &Map<String, Value>) {
    let settings_env = settings.get("env").and_then(Value::as_object);
    let tool_search = settings_env.and_then(|env| env.get("ENABLE_TOOL_SEARCH"));
    let tool_search_text = tool_search.and_then(Value::as_str);
    let settings_turn_it_off = tool_search_text.is_some_and(|value| value.eq_ignore_ascii_case("false"));
    if settings_turn_it_off {
        let shown = paths::settings_path();
        report.add(
            WARN,
            format!(
                "Tool search is off (ENABLE_TOOL_SEARCH=false in {}): the definition of every MCP tool \
                 goes with every message. Remove it so Claude Code loads them when needed.",
                shown.display()
            ),
        );
    }
    let betas_off = std::env::var("CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS").is_ok_and(|value| !value.is_empty());
    if betas_off {
        report.add(
            WARN,
            "Tool search is off (CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS is set in your environment): \
             the definition of every MCP tool goes with every message. Remove it if nothing else needs it.",
        );
    }
}

/// The newest of the recent transcripts here that holds a model reply: the transcript of a session
/// that just started is still empty. An unreadable transcript is skipped.
fn newest_replied_transcript(cwd: &Path) -> Result<Option<PathBuf>> {
    for path in recent_transcripts(cwd)? {
        let Ok(replies) = transcript::reply_count(&path) else {
            continue;
        };
        if replies > 0 {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

/// Tool pruning learns which tools a session loads from its `api-request-shape` lines, which Claude
/// Code writes since 2.1.295 and does not document: a session without them shows none.
fn check_tool_list(report: &mut Report, cwd: &Path) -> Result<()> {
    let Some(path) = newest_replied_transcript(cwd)? else {
        return Ok(());
    };
    let Ok(reading) = transcript::read_session(&path, 0) else {
        return Ok(());
    };
    if reading.has_tool_list {
        return Ok(());
    }
    let shown = path.display();
    report.add(
        WARN,
        format!(
            "The newest session here has no tool list in its transcript ({shown}), so tool pruning cannot see \
             which MCP tools sessions load. Before Claude Code 2.1.295, update Claude Code; on a newer one, its \
             transcript format changed and claude-shield needs an update."
        ),
    );
    Ok(())
}

/// Where tool pruning can run: what claude-shield hides and proposes in this repository, or that it
/// steps aside for TokenEconomizer. The state is only read, so doctor never creates the state folder.
fn check_prune(report: &mut Report, cwd: &Path, config: &Value, settings: &Map<String, Value>) -> Result<()> {
    let Some(main) = repository::main_checkout(cwd) else {
        return Ok(());
    };
    if !project::is_initializable(&main)? {
        return Ok(());
    }
    if tokeneconomizer::is_present(settings) {
        report.add(
            OK,
            "TokenEconomizer handles tool pruning here, so claude-shield's tool pruning and command facts are off.",
        );
        return Ok(());
    }
    check_tool_list(report, cwd)?;
    let state = match prune::load(&main) {
        Ok(state) => state,
        Err(error) => {
            let shown = prune::state_path(&main);
            report.add(
                WARN,
                format!(
                    "Tool pruning: {} cannot be read ({error}), so nothing new is hidden or proposed here until \
                     it is fixed.",
                    shown.display()
                ),
            );
            return Ok(());
        }
    };
    let settings = prune::settings(config);
    let current = project::find_git_root(cwd)?;
    let current = current.unwrap_or_else(|| main.clone());
    let checkouts = [main.as_path(), current.as_path()];
    let hidden = prune::applied_rules(&state).len();
    let proposal = deny_rules::open_proposal(&state, &settings.protect, &checkouts);
    let proposed = proposal.len();
    report.add(OK, format!("Tool pruning: {hidden} hidden, {proposed} proposed. `claude-shield prune` names them."));
    Ok(())
}

/// The stack names joined with ", ", or "no known manifest" when there are none.
fn stack_names(stacks: &[Stack]) -> String {
    let names: Vec<&str> = stacks.iter().map(|stack| stack.name.as_str()).collect();
    let joined = names.join(", ");
    if joined.is_empty() {
        return "no known manifest".to_string();
    }
    joined
}

/// The code map is wanted unless the project's graphify setting is the text "off".
fn graphify_wanted(config: &Value) -> Result<bool> {
    let project_config = json_value::item(config, "project")?;
    let graphify = json_value::get(project_config, "graphify")?;
    let graphify_text = graphify.and_then(Value::as_str);
    let is_off = graphify_text == Some("off");
    Ok(!is_off)
}

/// The last part of the path, "" for the filesystem root.
fn folder_name(path: &Path) -> String {
    let Some(name) = path.file_name() else {
        return String::new();
    };
    name.to_string_lossy().to_string()
}

fn check_workspace(report: &mut Report, cwd: &Path) -> Result<()> {
    let repos = project::workspace_repos(cwd)?;
    if repos.is_empty() {
        report.add(OK, "This folder is not a git repository: project init is skipped here.");
        return Ok(());
    }
    let count = project::repo_count_text(repos.len());
    report.add(OK, format!("Workspace of {count}: sessions here list them at start."));
    Ok(())
}

/// The lines Claude Code's docs advise each CLAUDE.md to stay under ("target under 200 lines per
/// CLAUDE.md file", https://code.claude.com/docs/en/memory.md, read 2026-11-27).
const CLAUDE_MD_LINE_TARGET: usize = 200;

/// The CLAUDE.md files every session here loads for sure: yours, then the project's at its git root,
/// or in this folder outside a repository. Files they import with @ are not followed.
fn instruction_files(cwd: &Path) -> Result<Vec<PathBuf>> {
    let mut files = vec![paths::claude_dir().join("CLAUDE.md")];
    let root = project::find_git_root(cwd)?;
    let root = root.unwrap_or_else(|| cwd.to_path_buf());
    for name in ["CLAUDE.md", "CLAUDE.local.md", ".claude/CLAUDE.md"] {
        files.push(root.join(name));
    }
    Ok(files)
}

fn check_instruction_files(report: &mut Report, cwd: &Path) -> Result<()> {
    for file in instruction_files(cwd)? {
        let Ok(text) = fs::read_to_string(&file) else {
            continue;
        };
        let lines = text.lines().count();
        if lines <= CLAUDE_MD_LINE_TARGET {
            continue;
        }
        let path = file.display();
        report.add(
            WARN,
            format!(
                "{path} has {lines} lines; Claude Code's docs advise under {CLAUDE_MD_LINE_TARGET} per CLAUDE.md, since it is loaded into every session."
            ),
        );
    }
    Ok(())
}

fn check_project(report: &mut Report, cwd: &Path, config: &Value) -> Result<()> {
    check_base_context(report, cwd)?;
    check_instruction_files(report, cwd)?;
    let Some(root) = project::find_git_root(cwd)? else {
        return check_workspace(report, cwd);
    };
    let stacks = project::detect_stacks(&root)?;
    let names = stack_names(&stacks);
    let root_name = folder_name(&root);
    report.add(OK, format!("Project {root_name}: {names}."));
    let graph = project::graph_file(&root);
    if system::exists(&graph) {
        report.add(OK, "Code map: graphify-out/graph.json is present.");
    } else if graphify_wanted(config)? {
        report.add(WARN, "No code map yet: it is built in the background at the next session start.");
    }
    let handoff = memory::file(&root, memory::HANDOFF);
    if system::exists(&handoff) {
        report.add(OK, "A handoff is waiting in .claude-shield/HANDOFF.md.");
    }
    let (ticked, still_open) = memory::plan_steps(&root)?;
    let total = ticked + still_open;
    if total > 0 {
        report.add(OK, format!("Plan: {ticked} of {total} steps ticked."));
    }
    Ok(())
}

fn check_errors_log(report: &mut Report) {
    let errors_log = paths::logs_dir().join("hook-errors.log");
    let Ok(metadata) = fs::metadata(&errors_log) else {
        return;
    };
    if metadata.len() > 0 {
        let shown = errors_log.display();
        report.add(WARN, format!("Hook errors were logged in {shown}. They never block Claude, but check them."));
    }
}

fn check_savings(report: &mut Report) {
    let totals = savings::recent_totals(7);
    if let Some(line) = savings::doctor_line(&totals) {
        report.add(OK, line);
    }
}

/// A config or settings error becomes a FAIL row and the report stops there with exit 1. An error
/// from the operating system is passed up, not shown as a row.
fn stopped(mut report: Report, error: Error) -> Result<(String, i32)> {
    if error.from_os {
        return Err(error);
    }
    report.add(FAIL, error.text);
    Ok((report.render(), 1))
}

/// The report text and the exit code, 1 when any row is a FAIL.
pub fn run(cwd: &Path) -> Result<(String, i32)> {
    let mut report = Report::new();
    check_claude(&mut report)?;
    let config = match load_config() {
        Ok(config) => config,
        Err(error) => return stopped(report, error),
    };
    if let Err(error) = active_profile(&config) {
        return stopped(report, error);
    }
    let settings = match settings_file::load(&paths::settings_path()) {
        Ok(settings) => settings,
        Err(error) => return stopped(report, error),
    };
    check_install(&mut report, &settings)?;
    check_models(&mut report, &settings, &config)?;
    check_tools(&mut report, &settings);
    check_tokeneconomizer(&mut report, &settings);
    check_noise_guard(&mut report, &settings, &config)?;
    check_tool_search(&mut report, &settings);
    check_prune(&mut report, cwd, &config, &settings)?;
    check_project(&mut report, cwd, &config)?;
    check_errors_log(&mut report);
    check_savings(&mut report);
    let mut exit_code = 0;
    if report.failures() > 0 {
        exit_code = 1;
    }
    Ok((report.render(), exit_code))
}
