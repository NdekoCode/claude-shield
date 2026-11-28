//! Reversible edits of ~/.claude/settings.json.
//!
//! Rules: never rewrite a file we could not parse, back it up before every write, tag our hooks so
//! uninstall removes exactly them, and record every key we set so uninstall puts the user's own
//! value back.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::error::Result;
use crate::jsonio::{read_json_exact, write_json_atomic};
use crate::{fail, json_value, paths, system};

pub const SHIELD_HOOK_EVENTS: [(&str, Option<&str>, i64); 5] = [
    ("SessionStart", None, 20),
    ("UserPromptSubmit", None, 10),
    ("PostToolUse", None, 10),
    ("PostToolUseFailure", None, 10),
    ("PreCompact", None, 10),
];
pub const NOISE_GUARD_EVENT: (&str, Option<&str>, i64) = ("PreToolUse", Some("Bash"), 10);

/// The settings as a JSON object. Invalid JSON, a number that cannot be kept exactly, or
/// anything but an object stops here, before anything is written.
pub fn load(path: &Path) -> Result<Map<String, Value>> {
    let empty = Value::Object(Map::new());
    let settings = match read_json_exact(path, empty) {
        Ok(settings) => settings,
        Err(error) if error.from_os => return Err(error),
        Err(error) => fail!("{} is not valid JSON, so claude-shield leaves it alone: {error}", path.display()),
    };
    match settings {
        Value::Object(map) => Ok(map),
        _ => fail!("{} must hold a JSON object.", path.display()),
    }
}

/// A copy in ~/.claude-shield/backups/settings.<local time>.json; the path itself when missing.
pub fn backup(path: &Path) -> Result<PathBuf> {
    if !system::exists(path) {
        return Ok(path.to_path_buf());
    }
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let target = paths::backups_dir().join(format!("settings.{stamp}.json"));
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    system::copy_with_times(path, &target)?;
    Ok(target)
}

pub fn save(path: &Path, settings: &Map<String, Value>) -> Result<()> {
    let value = Value::Object(settings.clone());
    write_json_atomic(path, &value)
}

fn argument_suffix(argument: &str) -> String {
    if argument.is_empty() {
        return String::new();
    }
    format!(" {argument}")
}

/// Shell command for one hook entry run by the Rust binary. A missing program would make the shell
/// fail with code 127 and Claude Code report a hook error: the `test -x` guard turns a deleted or
/// half-updated install into a silent no-op instead.
pub fn hook_command(binary: &Path, argument: &str) -> String {
    let suffix = argument_suffix(argument);
    let binary = binary.display();
    format!("test -x \"{binary}\" || exit 0; exec \"{binary}\" hook{suffix}")
}

pub fn is_shield_command(command: &str) -> bool {
    paths::HOOK_MARKERS.iter().any(|marker| command.contains(marker))
}

pub fn is_shield_hook(hook: &Value) -> bool {
    let Some(command) = hook.get("command") else {
        return false;
    };
    match command {
        Value::String(text) => is_shield_command(text),
        _ => false,
    }
}

fn iter_hooks(settings: &Map<String, Value>) -> Vec<(&str, &Value)> {
    let mut found = Vec::new();
    let Some(Value::Object(hooks)) = settings.get("hooks") else {
        return found;
    };
    for (event, groups) in hooks {
        let Value::Array(groups) = groups else {
            continue;
        };
        for group in groups {
            let Some(Value::Array(inner)) = group.get("hooks") else {
                continue;
            };
            for hook in inner {
                found.push((event.as_str(), hook));
            }
        }
    }
    found
}

pub fn has_rtk_hook(settings: &Map<String, Value>) -> bool {
    for (event, hook) in iter_hooks(settings) {
        if event != "PreToolUse" || !hook.is_object() {
            continue;
        }
        let command = json_value::field_text_or(hook.get("command"), "");
        let mentions_rtk = command.contains("rtk");
        let mentions_hook = command.contains("hook");
        if mentions_rtk && mentions_hook {
            return true;
        }
    }
    false
}

pub fn shield_events(settings: &Map<String, Value>) -> Map<String, Value> {
    let mut counts = Map::new();
    for (event, hook) in iter_hooks(settings) {
        if !is_shield_hook(hook) {
            continue;
        }
        let count = counts.get(event).and_then(Value::as_i64).unwrap_or(0);
        counts.insert(event.to_string(), json!(count + 1));
    }
    counts
}

/// The group without its claude-shield entries: Some(group) to keep, None to drop it.
fn trimmed_group(group: &Value) -> Option<Value> {
    let Some(Value::Array(inner)) = group.get("hooks") else {
        return Some(group.clone());
    };
    let kept_inner: Vec<Value> = inner.iter().filter(|hook| !is_shield_hook(hook)).cloned().collect();
    if kept_inner.len() == inner.len() {
        return Some(group.clone());
    }
    if kept_inner.is_empty() {
        return None;
    }
    let mut trimmed = group.clone();
    if let Value::Object(map) = &mut trimmed {
        map.insert("hooks".to_string(), Value::Array(kept_inner));
    }
    Some(trimmed)
}

pub fn remove_shield_hooks(settings: &mut Map<String, Value>) {
    let Some(Value::Object(hooks)) = settings.get_mut("hooks") else {
        return;
    };
    let events: Vec<String> = hooks.keys().cloned().collect();
    for event in events {
        let Some(Value::Array(groups)) = hooks.get(&event) else {
            continue;
        };
        let kept_groups: Vec<Value> = groups.iter().filter_map(trimmed_group).collect();
        if kept_groups.is_empty() {
            hooks.shift_remove(&event);
            continue;
        }
        hooks.insert(event, Value::Array(kept_groups));
    }
}

fn shield_group(matcher: Option<&str>, command: &str, timeout: i64) -> Value {
    let mut group = Map::new();
    if let Some(matcher) = matcher {
        group.insert("matcher".to_string(), json!(matcher));
    }
    let entry = json!({"type": "command", "command": command, "timeout": timeout});
    group.insert("hooks".to_string(), json!([entry]));
    Value::Object(group)
}

fn hooks_map(settings: &mut Map<String, Value>) -> Result<&mut Map<String, Value>> {
    let hooks = settings.entry("hooks").or_insert_with(|| Value::Object(Map::new()));
    match hooks {
        Value::Object(map) => Ok(map),
        other => Err(json_value::wrong_kind("\"hooks\" in settings.json", "an object", other)),
    }
}

pub fn add_shield_hooks(settings: &mut Map<String, Value>, command: &str, noise_guard: bool) -> Result<()> {
    let mut events = SHIELD_HOOK_EVENTS.to_vec();
    if noise_guard {
        events.push(NOISE_GUARD_EVENT);
    }
    let hooks = hooks_map(settings)?;
    for (event, matcher, timeout) in events {
        let groups = hooks.entry(event).or_insert_with(|| Value::Array(Vec::new()));
        let Value::Array(groups) = groups else {
            let place = format!("\"hooks\".{event:?} in settings.json");
            return Err(json_value::wrong_kind(&place, "an array", groups));
        };
        groups.push(shield_group(matcher, command, timeout));
    }
    Ok(())
}

fn key_records(manifest: &mut Map<String, Value>) -> Result<&mut Map<String, Value>> {
    let records = manifest.entry("keys").or_insert_with(|| Value::Object(Map::new()));
    match records {
        Value::Object(map) => Ok(map),
        other => Err(json_value::wrong_kind("\"keys\" in installed.json", "an object", other)),
    }
}

/// Sets `key`; without `force`, only when the user has no value yet. Records the original.
pub fn apply_key(settings: &mut Map<String, Value>, manifest: &mut Map<String, Value>, key: &str, value: &Value, force: bool) -> Result<bool> {
    let present = settings.contains_key(key);
    if present && !force {
        return Ok(false);
    }
    // Gone after claude-shield wrote it, or refused at install: the owner's choice, which only
    // choosing a profile by name overrides.
    let left_out_by_owner = !present && has_record(manifest, key);
    if left_out_by_owner && !force {
        return Ok(false);
    }
    let same_value = settings.get(key).is_some_and(|current| json_value::eq(current, value));
    if present && same_value {
        return Ok(false);
    }
    let original = settings.get(key).cloned().unwrap_or(Value::Null);
    let records = key_records(manifest)?;
    let has_record = records.get(key).is_some_and(|record| !record.is_null());
    if !has_record {
        let record = json!({"original_present": present, "original": original});
        records.insert(key.to_string(), record);
    }
    settings.insert(key.to_string(), value.clone());
    let Some(Value::Object(record)) = records.get_mut(key) else {
        fail!("\"keys\".{key:?} in installed.json should be an object.");
    };
    record.insert("written".to_string(), value.clone());
    Ok(true)
}

/// Whether installed.json has a record for `key`: claude-shield wrote it once, or the owner
/// refused it at install.
pub fn has_record(manifest: &Map<String, Value>, key: &str) -> bool {
    let Some(Value::Object(records)) = manifest.get("keys") else {
        return false;
    };
    records.get(key).is_some_and(|record| !record.is_null())
}

/// Records that the owner refused `key`, so later installs and updates leave it out.
pub fn refuse_key(manifest: &mut Map<String, Value>, key: &str) -> Result<()> {
    let records = key_records(manifest)?;
    let recorded = records.get(key).is_some_and(|record| !record.is_null());
    if !recorded {
        records.insert(key.to_string(), json!({"original_present": false, "original": null}));
    }
    Ok(())
}

/// Puts back the user's values for keys claude-shield set, unless the user changed them since.
pub fn restore_keys(settings: &mut Map<String, Value>, manifest: &Map<String, Value>) -> Result<Vec<String>> {
    let mut restored = Vec::new();
    let records = match manifest.get("keys") {
        None => return Ok(restored),
        Some(Value::Object(records)) => records,
        Some(other) => return Err(json_value::wrong_kind("\"keys\" in installed.json", "an object", other)),
    };
    for (key, record) in records {
        let Value::Object(record) = record else {
            let place = format!("\"keys\".{key:?} in installed.json");
            return Err(json_value::wrong_kind(&place, "an object", record));
        };
        let written = record.get("written").unwrap_or(&Value::Null);
        let still_ours = settings.get(key).is_some_and(|current| json_value::eq(current, written));
        if !still_ours {
            continue;
        }
        if json_value::truthy(record.get("original_present")) {
            let original = record.get("original").cloned().unwrap_or(Value::Null);
            settings.insert(key.clone(), original);
        } else {
            settings.shift_remove(key);
        }
        restored.push(key.clone());
    }
    Ok(restored)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jsonio::pretty_json;
    use std::path::PathBuf;

    const RUST_HOOK: &str = "test -x \"/h/.claude-shield/app/hooks/shield-hook\" || exit 0; exec \"/h/.claude-shield/app/hooks/shield-hook\" hook";

    /// tests/fixtures/settings.json holds the expected results.
    fn table() -> Value {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/settings.json");
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    fn object(value: &Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    fn text(map: &Map<String, Value>) -> String {
        pretty_json(&Value::Object(map.clone()))
    }

    #[test]
    fn remove_shield_hooks_matches_the_fixtures() {
        for case in table()["remove"].as_array().unwrap() {
            let mut settings = object(&case["settings"]);
            remove_shield_hooks(&mut settings);
            assert_eq!(text(&settings), pretty_json(&case["result"]), "{}", case["name"]);
        }
    }

    #[test]
    fn add_shield_hooks_matches_the_fixtures() {
        for case in table()["add"].as_array().unwrap() {
            let mut settings = object(&case["settings"]);
            let noise_guard = case["noise_guard"].as_bool().unwrap();
            let result = add_shield_hooks(&mut settings, RUST_HOOK, noise_guard);
            let expects_error = !case["error"].is_null();
            assert_eq!(result.is_err(), expects_error, "{}", case["name"]);
            if !expects_error {
                assert_eq!(text(&settings), pretty_json(&case["result"]), "{}", case["name"]);
            }
        }
    }

    #[test]
    fn apply_key_matches_the_fixtures() {
        for case in table()["apply_key"].as_array().unwrap() {
            let current = &case["current"];
            let mut settings = Map::new();
            let custom_manifest = case["manifest_before"] != serde_json::json!({"version": "1"});
            if custom_manifest {
                settings.insert("effortLevel".to_string(), current.clone());
            } else if current != "missing" {
                settings.insert("first".to_string(), serde_json::json!(1));
                settings.insert("effortLevel".to_string(), current.clone());
                settings.insert("last".to_string(), serde_json::json!(2));
            } else {
                settings.insert("first".to_string(), serde_json::json!(1));
                settings.insert("last".to_string(), serde_json::json!(2));
            }
            let mut manifest = object(&case["manifest_before"]);
            let force = case["force"].as_bool().unwrap();
            let label = format!("{current} -> {} force={force}", case["value"]);
            let result = apply_key(&mut settings, &mut manifest, "effortLevel", &case["value"], force);
            let expects_error = !case["error"].is_null();
            assert_eq!(result.is_err(), expects_error, "{label}");
            if !expects_error {
                assert_eq!(Value::Bool(result.unwrap()), case["result"], "{label}");
            }
            assert_eq!(text(&settings), pretty_json(&case["settings"]), "{label}");
            assert_eq!(text(&manifest), pretty_json(&case["manifest"]), "{label}");
        }
    }

    #[test]
    fn restore_keys_matches_the_fixtures() {
        for case in table()["restore_keys"].as_array().unwrap() {
            let mut settings = object(&case["settings_before"]);
            let manifest = object(&case["manifest"]);
            let result = restore_keys(&mut settings, &manifest);
            let expects_error = !case["error"].is_null();
            assert_eq!(result.is_err(), expects_error, "{}", case["manifest"]);
            if !expects_error {
                assert_eq!(serde_json::json!(result.unwrap()), case["result"]);
                assert_eq!(text(&settings), pretty_json(&case["settings"]));
            }
        }
    }

    #[test]
    fn rtk_hook_and_shield_events_match_the_fixtures() {
        let table = table();
        for case in table["has_rtk_hook"].as_array().unwrap() {
            let settings = object(&case["settings"]);
            assert_eq!(Value::Bool(has_rtk_hook(&settings)), case["result"], "{}", case["name"]);
        }
        for case in table["shield_events"].as_array().unwrap() {
            let settings = object(&case["settings"]);
            assert_eq!(text(&shield_events(&settings)), pretty_json(&case["result"]), "{}", case["name"]);
        }
    }

    #[test]
    fn a_key_the_owner_removed_stays_out_until_a_profile_is_chosen() {
        let mut settings = Map::new();
        let mut manifest = object(&serde_json::json!({"keys": {"advisorModel": {"original_present": false, "original": null, "written": "opus"}}}));
        let value = serde_json::json!("opus");
        let changed = apply_key(&mut settings, &mut manifest, "advisorModel", &value, false).unwrap();
        assert!(!changed);
        assert!(settings.is_empty(), "{settings:?}");
        let forced = apply_key(&mut settings, &mut manifest, "advisorModel", &value, true).unwrap();
        assert!(forced);
        assert_eq!(settings["advisorModel"], value);
    }
}
