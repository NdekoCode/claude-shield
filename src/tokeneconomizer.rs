//! TokenEconomizer (https://github.com/microsoft/TokenEconomizer), a Claude Code plugin that
//! claude-shield can add as a companion tool.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::error::Result;
use crate::progress::State;
use crate::tools::{self, Answers, Tool, ToolLine};
use crate::{json_value, paths, system};

/// The plugin's name: the part of an `enabledPlugins` key before the `@`, whatever the marketplace.
pub const PLUGIN: &str = "tokeneconomizer";

/// Its repository and the commit claude-shield was tried with, so every install gets the same one.
pub const TE_GIT: &str = "https://github.com/microsoft/TokenEconomizer";
pub const TE_REV: &str = "7993da53b42288263e2837c96707a2fc30f90066";

/// Set to 1, it turns the whole plugin off for that claude (its README, "Settings"). Each session
/// a claude-shield run starts gets it.
pub const DISABLE_ENV: &str = "TE_DISABLE";

/// Where it keeps its state, ~/.tokeneconomizer when unset (its plugin/paths.py at TE_REV).
const HOME_ENV: &str = "TOKENECONOMIZER_HOME";

/// The values of DISABLE_ENV that turn it off, once trimmed and lowercased (its config.py at TE_REV).
const DISABLE_VALUES: [&str; 4] = ["1", "true", "yes", "on"];

/// The key claude-shield installs it under: its clone adds a marketplace of the same name.
const PLUGIN_KEY: &str = "tokeneconomizer@tokeneconomizer";

/// The names its hook tries, in the same order (plugin/scripts/te-hook at TE_REV).
const PYTHONS: [&str; 8] = ["python3", "python3.15", "python3.14", "python3.13", "python3.12", "python3.11", "python3.10", "python"];

/// Its hook's own probe, run with `-E -S`: exit code 0 on Python 3.10 or later.
const PYTHON_PROBE: &str = "import sys; sys.exit(sys.version_info < (3, 10))";

const PROBE_TIMEOUT_SECONDS: u64 = 10;

/// Where TokenEconomizer stands in ~/.claude/settings.json.
#[derive(Debug, PartialEq)]
pub enum Setup {
    /// Turned on, under this `enabledPlugins` key.
    On(String),
    /// Installed but turned off, under this `enabledPlugins` key.
    Off(String),
    /// Its marketplace is known, but no plugin from it is installed.
    MarketplaceOnly,
    Absent,
}

/// Whether `key` names TokenEconomizer: `tokeneconomizer@` and any marketplace.
fn names_plugin(key: &str) -> bool {
    let Some((name, _marketplace)) = key.split_once('@') else {
        return false;
    };
    name == PLUGIN
}

/// A key that is on wins over one that is off, as Claude Code then runs the plugin.
pub fn setup(settings: &Map<String, Value>) -> Setup {
    let mut turned_off = None;
    if let Some(Value::Object(plugins)) = settings.get("enabledPlugins") {
        for (key, on) in plugins {
            if !names_plugin(key) {
                continue;
            }
            if json_value::truthy(Some(on)) {
                return Setup::On(key.clone());
            }
            turned_off.get_or_insert_with(|| key.clone());
        }
    }
    if let Some(key) = turned_off {
        return Setup::Off(key);
    }
    let marketplaces = settings.get("extraKnownMarketplaces");
    let marketplace = marketplaces.and_then(|known| known.get(PLUGIN));
    if marketplace.is_some() {
        return Setup::MarketplaceOnly;
    }
    Setup::Absent
}

/// Whether TokenEconomizer runs in the session this process belongs to. Only then does it prune
/// tools and keep facts, so only then do claude-shield's own tool pruning and learned facts step
/// aside. Off in every session of a claude-shield run, which sets TE_DISABLE.
pub fn is_present(settings: &Map<String, Value>) -> bool {
    let from_process = env::var(DISABLE_ENV).ok();
    present_with(settings, from_process)
}

/// is_present, given TE_DISABLE from this process's environment.
fn present_with(settings: &Map<String, Value>, process_disable: Option<String>) -> bool {
    let setup = setup(settings);
    let turned_on = matches!(setup, Setup::On(_));
    if !turned_on {
        return false;
    }
    // Claude Code sets the `env` block of settings.json in every session, over what it inherits.
    let from_settings = settings_env(settings, DISABLE_ENV);
    let disable = from_settings.or(process_disable);
    let disabled = disable.is_some_and(|value| turns_off(&value));
    !disabled
}

/// A variable from the `env` block of settings.json.
fn settings_env(settings: &Map<String, Value>, name: &str) -> Option<String> {
    let block = settings.get("env")?;
    let value = block.get(name)?;
    let text = value.as_str()?;
    Some(text.to_string())
}

/// Whether TE_DISABLE set to `value` turns it off, read the way it reads it.
fn turns_off(value: &str) -> bool {
    let trimmed = value.trim();
    let lowered = trimmed.to_lowercase();
    DISABLE_VALUES.contains(&lowered.as_str())
}

/// Claude Code reads the plugin straight from this folder, so it stays as long as the plugin does.
pub fn clone_dir() -> PathBuf {
    paths::shield_home().join("tools").join("TokenEconomizer")
}

/// Written by `/tokeneconomizer:toolprune refresh-catalog`. Without it, its pruning knows only
/// the tools sessions used or deferred, never the ones loaded into every session.
pub fn catalog_path(settings: &Map<String, Value>) -> PathBuf {
    let home = state_home(settings);
    home.join("hosts").join("claude").join("catalog.json")
}

/// Its state folder as its hooks find it: Claude Code sets the `env` block of settings.json in
/// their sessions, over this process's own environment.
fn state_home(settings: &Map<String, Value>) -> PathBuf {
    let from_settings = settings_env(settings, HOME_ENV);
    let Some(home) = from_settings.filter(|home| !home.is_empty()) else {
        return paths::tokeneconomizer_home();
    };
    PathBuf::from(home)
}

pub fn question(tool: &Tool) -> String {
    let purpose = tool.purpose;
    let clone = clone_dir();
    let clone = clone.display();
    let changes = tool.changes;
    format!("Install TokenEconomizer, which {purpose}? It clones {TE_GIT} at a pinned commit into {clone}, adds it to Claude Code as a plugin, and {changes}. [y/N] ")
}

/// Its tool pruning writes deny rules into each repository's .claude/settings.local.json, which
/// removing the plugin leaves behind. claude-shield's own marketplace goes too, with its clone; one
/// the user added may hold other plugins, so it stays.
pub fn removal(key: &str, settings: &Map<String, Value>) -> String {
    let plugin = format!("/tokeneconomizer:toolprune restore in each repository where it left tools out, then claude plugin uninstall {key}");
    let Some(marketplace) = our_marketplace(settings) else {
        return plugin;
    };
    let clone = clone_dir();
    let clone = clone.display();
    format!("{plugin}, then claude plugin marketplace remove {marketplace} and delete {clone}")
}

/// The first of git, claude and a Python 3.10 that is missing; None when all three are found.
fn missing_requirement() -> Option<&'static str> {
    if tools::find("git").is_none() {
        return Some("git");
    }
    if tools::find("claude").is_none() {
        return Some("Claude Code's `claude` command");
    }
    if !has_python() {
        return Some("Python 3.10 or later, which its hooks run on");
    }
    None
}

/// Without one, its hooks find no Python and do nothing, silently. A probe that fails in any way,
/// its output unreadable included, counts as a Python that is not new enough.
pub fn has_python() -> bool {
    for name in PYTHONS {
        if tools::find(name).is_none() {
            continue;
        }
        let probe = [name, "-E", "-S", "-c", PYTHON_PROBE];
        let attempt = tools::run_words(&probe, PROBE_TIMEOUT_SECONDS);
        let new_enough = matches!(attempt, Ok(Ok(captured)) if captured.returncode == 0);
        if new_enough {
            return true;
        }
    }
    false
}

/// The install's line for TokenEconomizer. One the user added already is left alone in any form,
/// and only a typed yes adds it: its loop judge makes billed model calls and its pruning writes
/// deny rules by itself.
pub fn ensure(tool: &'static Tool, settings: &Map<String, Value>, answers: &mut Answers) -> Result<ToolLine> {
    match setup(settings) {
        Setup::On(_) => return Ok(ToolLine::new(tool, State::Done, "already installed")),
        Setup::Off(key) => {
            let hint = format!("To turn it on: claude plugin enable {key}");
            return Ok(ToolLine::hinted(tool, State::Off, "installed but turned off in Claude Code", hint));
        }
        Setup::MarketplaceOnly => {
            let hint = format!("To install it from there: claude plugin install {PLUGIN_KEY}");
            return Ok(ToolLine::hinted(tool, State::Off, "its marketplace is in Claude Code without the plugin, left as is", hint));
        }
        Setup::Absent => {}
    }
    // Refused before the requirements are probed: --with-tools never adds it anyway.
    let Answers::Typed(ask) = answers else {
        let hint = format!("To add it: {}", tool.manual);
        return Ok(ToolLine::hinted(tool, State::Off, "not added, it needs your typed yes", hint));
    };
    if let Some(missing) = missing_requirement() {
        let text = format!("not installed, it needs {missing}");
        let hint = format!("Once it is there: {}", tool.manual);
        return Ok(ToolLine::hinted(tool, State::Off, &text, hint));
    }
    let question = question(tool);
    if !ask(&question) {
        return Ok(tools::declined_line(tool, false));
    }
    install(tool)
}

/// Clones it at the pin, or moves a clone an earlier install left to the pin, then adds the clone
/// to Claude Code as a marketplace and installs the plugin from it.
fn install(tool: &'static Tool) -> Result<ToolLine> {
    let clone = clone_dir();
    if let Some(parent) = clone.parent() {
        fs::create_dir_all(parent)?;
    }
    let clone_text = clone.display().to_string();
    let left_behind = system::exists(&clone.join(".git"));
    let mut steps = pin_steps(&clone_text, left_behind);
    steps.push(vec!["claude", "plugin", "marketplace", "add", &clone_text]);
    steps.push(vec!["claude", "plugin", "install", PLUGIN_KEY]);
    if let Some(command) = first_failure(&steps)? {
        let text = format!("install stopped at `{command}`");
        let hint = retry_hint(tool, &command);
        return Ok(ToolLine::hinted(tool, State::Failed, &text, hint));
    }
    let text = format!("installed at commit {}, the one claude-shield pins", short_pin());
    Ok(ToolLine::new(tool, State::Done, &text))
}

/// `update --tools`' line. Claude Code reads the plugin straight from its marketplace folder,
/// so when that folder is claude-shield's clone, moving the clone to the pin is the whole update.
pub fn update(tool: &'static Tool, settings: &Map<String, Value>) -> Result<ToolLine> {
    let key = match setup(settings) {
        Setup::On(key) => key,
        Setup::Off(key) => key,
        Setup::MarketplaceOnly | Setup::Absent => return Ok(ToolLine::new(tool, State::Off, "not installed, skipped")),
    };
    if !read_from_our_clone(settings, &key) {
        return Ok(ToolLine::new(tool, State::Off, "installed another way, left as is"));
    }
    let clone_text = clone_dir().display().to_string();
    let steps = pin_steps(&clone_text, true);
    if let Some(command) = first_failure(&steps)? {
        let text = format!("update stopped at `{command}`");
        return Ok(ToolLine::new(tool, State::Failed, &text));
    }
    let text = format!("at commit {}, the one claude-shield pins", short_pin());
    Ok(ToolLine::new(tool, State::Done, &text))
}

/// Whether the marketplace that `key` names is claude-shield's clone.
fn read_from_our_clone(settings: &Map<String, Value>, key: &str) -> bool {
    let Some((_name, marketplace)) = key.split_once('@') else {
        return false;
    };
    let ours = our_marketplace(settings);
    ours == Some(marketplace)
}

/// The marketplace through which Claude Code still reads claude-shield's clone, which then must
/// stay. A clone already gone has nothing left to keep.
pub fn clone_marketplace(settings: &Map<String, Value>) -> Option<String> {
    let ours = our_marketplace(settings)?;
    let on_disk = system::exists(&clone_dir());
    if !on_disk {
        return None;
    }
    Some(ours.to_string())
}

/// The marketplace whose folder is claude-shield's clone, as `claude plugin marketplace add
/// <folder>` records it in settings.json.
fn our_marketplace(settings: &Map<String, Value>) -> Option<&str> {
    let Some(Value::Object(known)) = settings.get("extraKnownMarketplaces") else {
        return None;
    };
    let clone = clone_dir();
    for (name, entry) in known {
        let source = entry.get("source");
        let path = source.and_then(|source| source.get("path"));
        let Some(path) = path.and_then(Value::as_str) else {
            continue;
        };
        if same_folder(Path::new(path), &clone) {
            return Some(name);
        }
    }
    None
}

/// Equal as written, or once symbolic links are resolved: Claude Code may record either form.
fn same_folder(recorded: &Path, clone: &Path) -> bool {
    if recorded == clone {
        return true;
    }
    let Ok(recorded) = fs::canonicalize(recorded) else {
        return false;
    };
    let Ok(clone) = fs::canonicalize(clone) else {
        return false;
    };
    recorded == clone
}

/// Clones it, or fetches the pin into the clone already there, then checks the pin out.
fn pin_steps(clone_text: &str, cloned: bool) -> Vec<Vec<&str>> {
    let mut steps = Vec::new();
    if cloned {
        steps.push(vec!["git", "-C", clone_text, "fetch", "--quiet", "origin", TE_REV]);
    } else {
        steps.push(vec!["git", "clone", "--quiet", TE_GIT, clone_text]);
    }
    steps.push(vec!["git", "-C", clone_text, "checkout", "--quiet", "--detach", TE_REV]);
    steps
}

/// Once its marketplace is added, a second install leaves it alone (Setup::MarketplaceOnly), so
/// when only the plugin install failed, that command alone finishes the job.
fn retry_hint(tool: &Tool, failed: &str) -> String {
    let plugin_step = format!("claude plugin install {PLUGIN_KEY}");
    if failed == plugin_step {
        return format!("To finish it: {plugin_step}");
    }
    format!("To try again: {}", tool.manual)
}

/// Runs `steps` in order and gives the first that did not succeed, as its command line.
fn first_failure(steps: &[Vec<&str>]) -> Result<Option<String>> {
    for step in steps {
        let attempt = tools::run_words(step, tools::INSTALL_TIMEOUT_SECONDS)?;
        let done = attempt.is_ok_and(|captured| captured.returncode == 0);
        if !done {
            return Ok(Some(step.join(" ")));
        }
    }
    Ok(None)
}

fn short_pin() -> &'static str {
    &TE_REV[..7]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn settings(value: Value) -> Map<String, Value> {
        let Value::Object(map) = value else {
            panic!("settings must be an object");
        };
        map
    }

    fn plugins(entries: Value) -> Map<String, Value> {
        settings(json!({"enabledPlugins": entries}))
    }

    #[test]
    fn a_plugin_turned_on_from_any_marketplace_is_present() {
        let ours = plugins(json!({"tokeneconomizer@tokeneconomizer": true}));
        assert_eq!(setup(&ours), Setup::On("tokeneconomizer@tokeneconomizer".to_string()));
        assert!(present_with(&ours, None));
        let fork = plugins(json!({"tokeneconomizer@my-fork": true}));
        assert_eq!(setup(&fork), Setup::On("tokeneconomizer@my-fork".to_string()));
        assert!(present_with(&fork, None));
    }

    /// A run's sessions inherit TE_DISABLE=1; settings.json can set it for every session.
    #[test]
    fn te_disable_turns_a_plugin_that_is_on_off() {
        let on = plugins(json!({"tokeneconomizer@tokeneconomizer": true}));
        assert!(!present_with(&on, Some("1".to_string())));
        assert!(!present_with(&on, Some(" True ".to_string())));
        assert!(present_with(&on, Some("0".to_string())));
        let mut disabled_in_settings = on.clone();
        disabled_in_settings.insert("env".to_string(), json!({"TE_DISABLE": "yes"}));
        assert!(!present_with(&disabled_in_settings, None));
        let mut enabled_in_settings = on.clone();
        enabled_in_settings.insert("env".to_string(), json!({"TE_DISABLE": "0"}));
        assert!(present_with(&enabled_in_settings, Some("1".to_string())));
    }

    /// Turned off, or only its marketplace known, it prunes nothing.
    #[test]
    fn a_plugin_turned_off_or_only_its_marketplace_is_not_present() {
        let off = plugins(json!({"tokeneconomizer@my-fork": false}));
        assert_eq!(setup(&off), Setup::Off("tokeneconomizer@my-fork".to_string()));
        assert!(!present_with(&off, None));
        let source = json!({"source": "directory", "path": "/elsewhere/TokenEconomizer"});
        let marketplace_only = settings(json!({"extraKnownMarketplaces": {"tokeneconomizer": {"source": source}}}));
        assert_eq!(setup(&marketplace_only), Setup::MarketplaceOnly);
        assert!(!present_with(&marketplace_only, None));
    }

    #[test]
    fn a_key_turned_on_wins_over_one_turned_off() {
        let both = plugins(json!({"tokeneconomizer@a": false, "tokeneconomizer@b": true}));
        assert_eq!(setup(&both), Setup::On("tokeneconomizer@b".to_string()));
    }

    #[test]
    fn only_the_exact_plugin_name_counts() {
        let near_misses = plugins(json!({"a@b": true, "tokeneconomizer-extras@x": true, "tokeneconomizer": true}));
        assert_eq!(setup(&near_misses), Setup::Absent);
        assert!(!present_with(&near_misses, None));
        let other_marketplace = settings(json!({"extraKnownMarketplaces": {"tokeneconomizer-extras": {}}}));
        assert_eq!(setup(&other_marketplace), Setup::Absent);
        assert!(!present_with(&settings(json!({})), None));
    }

    #[test]
    fn a_folder_reached_through_a_link_is_the_same_folder() {
        let dir = crate::testing::TempDir::new();
        let clone = dir.path().join("TokenEconomizer");
        fs::create_dir_all(&clone).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path(), &link).unwrap();
        assert!(same_folder(&clone, &clone));
        assert!(same_folder(&link.join("TokenEconomizer"), &clone));
        assert!(!same_folder(&dir.path().join("elsewhere"), &clone));
    }

    /// The person says yes knowing what it does on its own afterwards.
    #[test]
    fn the_question_names_the_deny_rules_and_the_billed_calls() {
        let tool = &tools::TOOLS[3];
        assert_eq!(tool.name, PLUGIN);
        let question = question(tool);
        assert!(question.contains("deny rules into each repository's .claude/settings.local.json"), "{question}");
        assert!(question.contains("a billed model call"), "{question}");
        assert!(question.contains(TE_GIT), "{question}");
    }
}
