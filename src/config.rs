//! User configuration for the hook: ~/.claude-shield/config.json on top of the shipped defaults.
//! The defaults are compiled into the binary from templates/config.default.json.

use serde_json::{Map, Value};

use crate::error::Result;
use crate::jsonio::{read_json_exact, read_json_or, write_json_atomic};
use crate::{fail, json_value, paths};

const DEFAULTS: &str = include_str!("../templates/config.default.json");

pub fn load_defaults() -> Result<Value> {
    let defaults = serde_json::from_str(DEFAULTS)?;
    Ok(defaults)
}

pub fn fill_missing(target: &mut Map<String, Value>, defaults: &Map<String, Value>) {
    for (key, default_value) in defaults {
        let Some(current) = target.get_mut(key) else {
            target.insert(key.clone(), default_value.clone());
            continue;
        };
        if let (Value::Object(current_map), Value::Object(default_map)) = (current, default_value) {
            fill_missing(current_map, default_map);
        }
    }
}

/// A broken or non-object user file falls back to the defaults.
pub fn load_config_safe() -> Result<Value> {
    let user_config = read_json_or(&paths::config_path(), Value::Object(Map::new()));
    let mut merged = match user_config {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    if let Value::Object(defaults) = load_defaults()? {
        fill_missing(&mut merged, &defaults);
    }
    Ok(Value::Object(merged))
}

/// An invalid or non-object file is an error naming it; an operating system error is returned as it is.
pub fn load_config() -> Result<Value> {
    let path = paths::config_path();
    let empty = Value::Object(Map::new());
    let user_config = match read_json_exact(&path, empty) {
        Ok(user_config) => user_config,
        Err(error) if error.from_os => return Err(error),
        Err(error) => fail!("{} is not valid JSON: {error}", path.display()),
    };
    let Value::Object(mut merged) = user_config else {
        fail!("{} must hold a JSON object.", path.display());
    };
    if let Value::Object(defaults) = load_defaults()? {
        fill_missing(&mut merged, &defaults);
    }
    Ok(Value::Object(merged))
}

pub fn save_config(config: &Value) -> Result<()> {
    write_json_atomic(&paths::config_path(), config)
}

pub const ACTIVE_PROFILE_SETTINGS: &str = "\"settings\" of the active profile in config.json";

pub fn active_profile(config: &Value) -> Result<&Value> {
    let name = config.get("profile").unwrap_or(&Value::Null);
    let profiles = config.get("profiles");
    let found = match (profiles, name) {
        (Some(Value::Object(map)), Value::String(key)) => map.get(key),
        _ => None,
    };
    if let Some(profile) = found {
        return Ok(profile);
    }
    let mut known: Vec<String> = match profiles {
        Some(Value::Object(map)) => map.keys().cloned().collect(),
        _ => Vec::new(),
    };
    known.sort();
    let known = known.join(", ");
    let name = json_value::text_of(name);
    fail!("Unknown profile '{name}'. Known profiles: {known}.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn object(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(map) => map,
            _ => panic!("not an object"),
        }
    }

    #[test]
    fn user_values_win_and_missing_keys_come_from_the_defaults() {
        let mut target = object(json!({"guards": {"noise_guard": "off"}, "extra": 1}));
        let defaults = object(json!({"guards": {"noise_guard": "auto", "max_same_failures": 3}, "run": {"a": 1}}));
        fill_missing(&mut target, &defaults);
        let expected = json!({"guards": {"noise_guard": "off", "max_same_failures": 3}, "extra": 1, "run": {"a": 1}});
        assert_eq!(Value::Object(target.clone()), expected);
        let keys: Vec<&String> = target.keys().collect();
        assert_eq!(keys, ["guards", "extra", "run"]);
    }

    #[test]
    fn a_user_value_of_another_type_is_kept() {
        let mut target = object(json!({"guards": "broken"}));
        let defaults = object(json!({"guards": {"noise_guard": "auto"}}));
        fill_missing(&mut target, &defaults);
        assert_eq!(Value::Object(target), json!({"guards": "broken"}));
    }

    #[test]
    fn the_built_in_defaults_parse() {
        let defaults = load_defaults().unwrap();
        assert_eq!(defaults["guards"]["max_same_failures"], json!(3));
        assert_eq!(defaults["run"]["tool_call_grace"], json!(10));
    }
}
