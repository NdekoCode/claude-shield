//! The compaction window of a session, read the way the Claude Code docs describe it: an
//! environment variable first, then the settings files from the highest precedence down, then a
//! default that depends on the model's context. Claude Code compacts a little below the window
//! (COMPACTION_RESERVE). A model with the 1M context and no window set stays Unknown: the docs
//! only say "about 967k", and growth warns hundreds of thousands of tokens before a share would.

use std::env;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::error::Result;
use crate::json_value;
use crate::jsonio::read_json_or;
use crate::paths;

/// The smallest window Claude Code accepts.
pub const MIN_WINDOW: i64 = 100_000;
/// The largest window Claude Code accepts.
pub const MAX_WINDOW: i64 = 1_000_000;
pub const STANDARD_CONTEXT: i64 = 200_000;
pub const LONG_CONTEXT: i64 = 1_000_000;
/// How far below its window Claude Code compacts. The docs give about 967k for a 1M window and
/// no number for a window set by hand, so it was measured: on 2026-11-27, over
/// the 300 automatic compactions (compact_boundary entries) in one machine's transcripts under
/// ~/.claude/projects, made by Claude Code 2.1.270 to 2.1.332. Sessions with a 400k window
/// compacted at 365k to 370k (146 of 200, on 2.1.325 to 2.1.331), sessions with the 1M context
/// and no window at 950k to 975k, and a 100k window between 55k and 75k.
/// CLAUDE_CODE_AUTOCOMPACT_PCT_OVERRIDE can move compaction earlier; it is not read.
pub const COMPACTION_RESERVE: i64 = 33_000;

/// The family and version in a model id, such as `opus-4-7` in `claude-opus-4-7`. Versions have
/// one or two digits, so a date after the family (`sonnet-20241022`) is no version.
static FAMILY_VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(opus|sonnet|haiku)-(\d{1,2})(?:-(\d{1,2}))?(?:[^0-9]|$)").expect("valid pattern"));
static DATE_SUFFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"-\d{8}$").expect("valid pattern"));

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Window {
    /// The session's window, in tokens; it compacts COMPACTION_RESERVE below it.
    Known(i64),
    /// No fixed number: "auto", or a 1M model with no window set.
    Unknown,
}

impl Window {
    pub fn tokens(self) -> Option<i64> {
        match self {
            Window::Known(size) => Some(size),
            Window::Unknown => None,
        }
    }

    pub fn compaction_point(self) -> Option<i64> {
        let size = self.tokens()?;
        point_of(size)
    }
}

/// None for a window too small for the reserve, such as a guards.context_window_tokens of 30k.
pub fn point_of(size: i64) -> Option<i64> {
    let point = size - COMPACTION_RESERVE;
    if point <= 0 {
        return None;
    }
    Some(point)
}

pub struct Sources {
    /// guards.context_window_tokens of claude-shield's config, when it is above 0.
    pub configured: Option<i64>,
    /// CLAUDE_CODE_AUTO_COMPACT_WINDOW as it is set.
    pub env_window: Option<String>,
    /// CLAUDE_CODE_DISABLE_1M_CONTEXT is set to 1.
    pub disable_1m: bool,
    /// The parsed settings files, the highest precedence first.
    pub settings: Vec<Value>,
}

/// The sources of a session whose project is `project_root`: claude-shield's config, the
/// environment, then the project's local and shared settings and the user's. Managed settings and
/// --settings are not read: the hook cannot see the flag, and managed files rarely set a window.
pub fn read_sources(config: &Value, project_root: &Path) -> Result<Sources> {
    let guards = json_value::item(config, "guards")?;
    let configured_value = json_value::get(guards, "context_window_tokens")?;
    let configured = whole_number(configured_value).filter(|found| *found > 0);
    let env_window = env::var("CLAUDE_CODE_AUTO_COMPACT_WINDOW").ok();
    let disable_value = env::var("CLAUDE_CODE_DISABLE_1M_CONTEXT").ok();
    let disable_1m = disable_value.as_deref() == Some("1");
    let claude_folder = project_root.join(".claude");
    let files = [claude_folder.join("settings.local.json"), claude_folder.join("settings.json"), paths::settings_path()];
    let mut settings = Vec::new();
    for file in &files {
        let parsed = read_json_or(file, Value::Null);
        if parsed.is_object() {
            settings.push(parsed);
        }
    }
    Ok(Sources { configured, env_window, disable_1m, settings })
}

/// An int that is not a bool, or a string of ASCII digits, read as a number. None for anything
/// else, a float included.
fn whole_number(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => digits_value(text),
        _ => None,
    }
}

fn digits_value(text: &str) -> Option<i64> {
    let all_digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    if !all_digits {
        return None;
    }
    text.parse().ok()
}

/// One usable autoCompactWindow value of a settings file.
enum Setting {
    Auto,
    Tokens(i64),
}

/// The context of `model` in tokens: 1M for the Fable models, Opus 4.7 and later, Sonnet 5 and
/// later, Haiku 5.5 and later, and any id with `[1m]`; 200k for every other model, and for every
/// model when `disable_1m` is set.
pub fn model_context(model: &str, disable_1m: bool) -> i64 {
    if disable_1m {
        return STANDARD_CONTEXT;
    }
    let lowered = model.to_lowercase();
    let asks_for_1m = lowered.contains("[1m]");
    if asks_for_1m || has_native_1m(&lowered) {
        return LONG_CONTEXT;
    }
    STANDARD_CONTEXT
}

fn has_native_1m(lowered: &str) -> bool {
    if lowered.contains("fable") {
        return true;
    }
    let Some(found) = FAMILY_VERSION.captures(lowered) else {
        return false;
    };
    let family = &found[1];
    let major: u32 = found[2].parse().unwrap_or(0);
    let minor_text = found.get(3).map_or("0", |minor| minor.as_str());
    let minor: u32 = minor_text.parse().unwrap_or(0);
    let version = (major, minor);
    match family {
        "opus" => version >= (4, 7),
        "sonnet" => version >= (5, 0),
        "haiku" => version >= (5, 5),
        _ => false,
    }
}

/// The window the session compacts at. claude-shield's own setting wins, then the environment
/// variable, then the first usable value in the settings files. A window that is set is capped at
/// the model's context. With no window set, a 200k model compacts at its context and a 1M model
/// has no fixed point.
pub fn compaction_window(model: &str, sources: &Sources) -> Window {
    if let Some(configured) = sources.configured {
        return Window::Known(configured);
    }
    let context = model_context(model, sources.disable_1m);
    let from_env = sources.env_window.as_deref().and_then(env_size);
    if let Some(size) = from_env {
        return Window::Known(size.min(context));
    }
    for file in &sources.settings {
        let Some(setting) = file_setting(file, model) else {
            continue;
        };
        return match setting {
            Setting::Auto => Window::Unknown,
            Setting::Tokens(size) => Window::Known(size.min(context)),
        };
    }
    if context > STANDARD_CONTEXT {
        return Window::Unknown;
    }
    Window::Known(context)
}

fn parse_size(text: &str) -> Option<i64> {
    let trimmed = text.trim();
    let lowered = trimmed.to_lowercase();
    let (digits, multiplier) = if let Some(number) = lowered.strip_suffix('k') {
        (number.to_string(), 1_000)
    } else if let Some(number) = lowered.strip_suffix('m') {
        (number.to_string(), 1_000_000)
    } else {
        (lowered.clone(), 1)
    };
    let all_digits = !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit());
    if !all_digits {
        return None;
    }
    let number: i64 = digits.parse().ok()?;
    number.checked_mul(multiplier)
}

/// The environment variable's window: under 100k counts as 100k and over 1M as 1M, as Claude
/// Code reads it. None for a value that is not a size, which Claude Code ignores.
fn env_size(text: &str) -> Option<i64> {
    let size = parse_size(text)?;
    Some(size.clamp(MIN_WINDOW, MAX_WINDOW))
}

/// An autoCompactWindow value: "auto", or a size of at least 100k as a number or a text.
/// Anything else is not usable and the lookup goes on.
fn setting_of(value: &Value) -> Option<Setting> {
    let size = match value {
        Value::Number(number) => number.as_i64()?,
        Value::String(text) if text.trim().eq_ignore_ascii_case("auto") => return Some(Setting::Auto),
        Value::String(text) => parse_size(text)?,
        _ => return None,
    };
    if size < MIN_WINDOW {
        return None;
    }
    Some(Setting::Tokens(size))
}

/// The window one settings file sets for `model`: its modelSettings entry first, then the
/// top-level key.
fn file_setting(file: &Value, model: &str) -> Option<Setting> {
    let wanted = model_key(model);
    let model_settings = file.get("modelSettings").and_then(Value::as_object);
    let entries = model_settings.into_iter().flatten();
    for (name, entry) in entries {
        let same_model = model_key(name) == wanted;
        if !same_model {
            continue;
        }
        let value = entry.get("autoCompactWindow");
        if let Some(setting) = value.and_then(setting_of) {
            return Some(setting);
        }
    }
    let top_level = file.get("autoCompactWindow");
    top_level.and_then(setting_of)
}

/// A model id as a modelSettings key matches it: lowercase, without `[1m]` and a trailing date.
pub(crate) fn model_key(model: &str) -> String {
    let lowered = model.trim().to_lowercase();
    let without_1m = lowered.replace("[1m]", "");
    let without_date = DATE_SUFFIX.replace(&without_1m, "");
    without_date.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sources() -> Sources {
        Sources { configured: None, env_window: None, disable_1m: false, settings: Vec::new() }
    }

    fn with_settings(settings: Vec<Value>) -> Sources {
        let mut found = sources();
        found.settings = settings;
        found
    }

    fn with_env(text: &str) -> Sources {
        let mut found = sources();
        found.env_window = Some(text.to_string());
        found
    }

    #[test]
    fn model_context_follows_the_model_family() {
        let standard = ["claude-3-5-sonnet-20241022", "claude-sonnet-4-20250514", "claude-haiku-4-5-20251001", "claude-opus-4-6", "claude-haiku-5", "gpt-x"];
        for model in standard {
            assert_eq!(model_context(model, false), STANDARD_CONTEXT, "{model}");
        }
        let long = ["claude-opus-5", "claude-opus-5-20260101", "claude-opus-4-7", "claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5", "claude-fable-5-2", "claude-sonnet-4-6[1m]"];
        for model in long {
            assert_eq!(model_context(model, false), LONG_CONTEXT, "{model}");
            assert_eq!(model_context(model, true), STANDARD_CONTEXT, "{model}");
        }
    }

    #[test]
    fn with_no_window_a_1m_model_has_no_fixed_point() {
        assert_eq!(compaction_window("claude-opus-5-5", &sources()), Window::Unknown);
        assert_eq!(compaction_window("claude-opus-4-6", &sources()), Window::Known(200_000));
        let mut disabled = sources();
        disabled.disable_1m = true;
        assert_eq!(compaction_window("claude-opus-5-5", &disabled), Window::Known(200_000));
    }

    #[test]
    fn the_environment_value_takes_suffixes_and_limits() {
        assert_eq!(compaction_window("claude-opus-5-5", &with_env("300k")), Window::Known(300_000));
        assert_eq!(compaction_window("claude-opus-5-5", &with_env("1M")), Window::Known(1_000_000));
        assert_eq!(compaction_window("claude-opus-5-5", &with_env(" 250000 ")), Window::Known(250_000));
        assert_eq!(compaction_window("claude-opus-5-5", &with_env("50000")), Window::Known(100_000));
        assert_eq!(compaction_window("claude-opus-5-5", &with_env("2000000")), Window::Known(1_000_000));
        assert_eq!(compaction_window("claude-opus-5-5", &with_env("lots")), Window::Unknown);
        assert_eq!(compaction_window("claude-opus-4-6", &with_env("400k")), Window::Known(200_000));
    }

    #[test]
    fn the_environment_value_wins_over_the_settings() {
        let mut found = with_env("300k");
        found.settings = vec![json!({"autoCompactWindow": 500_000})];
        assert_eq!(compaction_window("claude-opus-5-5", &found), Window::Known(300_000));
    }

    #[test]
    fn claude_shields_own_setting_wins() {
        let mut found = with_env("300k");
        found.configured = Some(150_000);
        assert_eq!(compaction_window("claude-opus-5-5", &found), Window::Known(150_000));
    }

    #[test]
    fn within_a_file_the_model_key_wins() {
        let file = json!({"autoCompactWindow": 500_000, "modelSettings": {"claude-opus-5-5": {"autoCompactWindow": 400_000}}});
        assert_eq!(compaction_window("claude-opus-5-5", &with_settings(vec![file.clone()])), Window::Known(400_000));
        assert_eq!(compaction_window("claude-sonnet-5-5", &with_settings(vec![file])), Window::Known(500_000));
    }

    #[test]
    fn a_higher_file_wins_over_a_lower_one() {
        let project = json!({"autoCompactWindow": 300_000});
        let user = json!({"modelSettings": {"claude-opus-5-5": {"autoCompactWindow": 400_000}}});
        assert_eq!(compaction_window("claude-opus-5-5", &with_settings(vec![project, user])), Window::Known(300_000));
    }

    #[test]
    fn unusable_values_are_skipped() {
        let project = json!({"autoCompactWindow": 50_000, "modelSettings": {"claude-opus-5-5": {"autoCompactWindow": true}}});
        let user = json!({"autoCompactWindow": "400k"});
        assert_eq!(compaction_window("claude-opus-5-5", &with_settings(vec![project, user])), Window::Known(400_000));
        let odd = json!({"autoCompactWindow": [1], "modelSettings": "x"});
        assert_eq!(compaction_window("claude-opus-5-5", &with_settings(vec![odd])), Window::Unknown);
    }

    #[test]
    fn auto_has_no_fixed_point() {
        let file = json!({"autoCompactWindow": 400_000, "modelSettings": {"claude-opus-5-5": {"autoCompactWindow": "auto"}}});
        assert_eq!(compaction_window("claude-opus-5-5", &with_settings(vec![file])), Window::Unknown);
    }

    #[test]
    fn model_keys_match_dated_and_1m_ids() {
        let file = json!({"modelSettings": {"Claude-Opus-5-5": {"autoCompactWindow": 400_000}}});
        let settings = vec![file];
        let found = with_settings(settings);
        assert_eq!(compaction_window("claude-opus-5-5-20261101", &found), Window::Known(400_000));
        assert_eq!(compaction_window("claude-opus-5-5[1m]", &found), Window::Known(400_000));
        assert_eq!(compaction_window("claude-opus-5", &found), Window::Unknown);
    }

    #[test]
    fn a_set_window_is_capped_at_the_model_context() {
        let file = json!({"autoCompactWindow": 600_000});
        assert_eq!(compaction_window("claude-opus-4-6", &with_settings(vec![file])), Window::Known(200_000));
    }

    #[test]
    fn claude_code_compacts_33k_below_the_window() {
        assert_eq!(Window::Known(400_000).compaction_point(), Some(367_000));
        assert_eq!(Window::Known(100_000).compaction_point(), Some(67_000));
        assert_eq!(Window::Known(30_000).compaction_point(), None);
        assert_eq!(Window::Known(33_000).compaction_point(), None);
        assert_eq!(Window::Unknown.compaction_point(), None);
    }

    #[test]
    fn whole_number_skips_bools_and_floats() {
        assert_eq!(whole_number(Some(&json!(400000))), Some(400000));
        assert_eq!(whole_number(Some(&json!("400000"))), Some(400000));
        assert_eq!(whole_number(Some(&json!(true))), None);
        assert_eq!(whole_number(Some(&json!(4.0))), None);
        assert_eq!(whole_number(Some(&json!("4e5"))), None);
        assert_eq!(whole_number(Some(&json!(""))), None);
    }
}
