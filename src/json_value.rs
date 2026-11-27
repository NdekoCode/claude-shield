use serde_json::Value;

use crate::error::{Error, Result};
use crate::fail;
use crate::jsonio::inline_json;
use crate::numeric::float_repr;
use crate::strings::strip;

/// Equality of two parsed JSON values: numbers compare by value (true == 1 == 1.0), lists item by
/// item, dicts by their keys and values whatever the key order.
pub fn eq(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Array(left_items), Value::Array(right_items)) => lists_equal(left_items, right_items),
        (Value::Object(left_map), Value::Object(right_map)) => dicts_equal(left_map, right_map),
        (Value::String(left_text), Value::String(right_text)) => left_text == right_text,
        (Value::Null, Value::Null) => true,
        _ => numbers_equal(left, right),
    }
}

fn lists_equal(left: &[Value], right: &[Value]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter().zip(right).all(|(left_item, right_item)| eq(left_item, right_item))
}

fn dicts_equal(left: &serde_json::Map<String, Value>, right: &serde_json::Map<String, Value>) -> bool {
    if left.len() != right.len() {
        return false;
    }
    for (key, left_item) in left {
        let Some(right_item) = right.get(key) else {
            return false;
        };
        if !eq(left_item, right_item) {
            return false;
        }
    }
    true
}

enum Exact {
    Int(i128),
    Float(f64),
}

fn exact(value: &Value) -> Option<Exact> {
    match value {
        Value::Bool(flag) => Some(Exact::Int(i128::from(*flag))),
        Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                return Some(Exact::Int(i128::from(int)));
            }
            if let Some(unsigned) = number.as_u64() {
                return Some(Exact::Int(i128::from(unsigned)));
            }
            number.as_f64().map(Exact::Float)
        }
        _ => None,
    }
}

fn numbers_equal(left: &Value, right: &Value) -> bool {
    let (Some(left_number), Some(right_number)) = (exact(left), exact(right)) else {
        return false;
    };
    match (left_number, right_number) {
        (Exact::Int(left_int), Exact::Int(right_int)) => left_int == right_int,
        (Exact::Float(left_float), Exact::Float(right_float)) => left_float == right_float,
        (Exact::Int(int), Exact::Float(float)) => int_equals_float(int, float),
        (Exact::Float(float), Exact::Int(int)) => int_equals_float(int, float),
    }
}

/// Compares an int and a float exactly, without rounding the int to a float first.
fn int_equals_float(int: i128, float: f64) -> bool {
    let integral = float.is_finite() && float.fract() == 0.0;
    if !integral {
        return false;
    }
    let in_range = float.abs() < 1.7e38;
    in_range && float as i128 == int
}

pub fn text_of(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        _ => literal_of(value),
    }
}

/// The text of a field read with `get`, or `default` when the field is missing or falsy.
pub fn field_text_or(value: Option<&Value>, default: &str) -> String {
    match value {
        Some(found) if truthy(Some(found)) => text_of(found),
        _ => default.to_string(),
    }
}

/// The literal of a parsed JSON value: None, True and False for null and the booleans, numbers in
/// float_repr's form, quoted strings (see str_literal), lists in [] and dicts in {}, items joined
/// by ", ".
pub fn literal_of(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(number) => number_str(number),
        Value::String(text) => str_literal(text),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(literal_of).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map.iter().map(|(key, item)| format!("{}: {}", str_literal(key), literal_of(item))).collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

fn number_str(number: &serde_json::Number) -> String {
    if number.is_f64() {
        let value = number.as_f64().unwrap_or(0.0);
        return float_repr(value);
    }
    number.to_string()
}

/// The quoted literal of a string: single quotes unless the text holds a single quote and no double
/// one, backslash escapes for the quote, the backslash, tab, newline, carriage return and every
/// character that does not print.
pub fn str_literal(text: &str) -> String {
    let has_single = text.contains('\'');
    let has_double = text.contains('"');
    let quote = if has_single && !has_double { '"' } else { '\'' };
    let mut out = String::new();
    out.push(quote);
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ if c == quote => {
                out.push('\\');
                out.push(c);
            }
            _ if is_printable(c) => out.push(c),
            _ => out.push_str(&escaped_code_point(c)),
        }
    }
    out.push(quote);
    out
}

fn escaped_code_point(c: char) -> String {
    let code = c as u32;
    if code < 0x100 {
        return format!("\\x{code:02x}");
    }
    if code < 0x10000 {
        return format!("\\u{code:04x}");
    }
    format!("\\U{code:08x}")
}

/// Whether a character shows as itself in a literal. Outside ASCII this follows a table of the
/// control, format, separator and private-use ranges; unassigned code points count as printable.
fn is_printable(c: char) -> bool {
    let code = c as u32;
    if code < 0x80 {
        return (0x20..0x7f).contains(&code);
    }
    let not_printable = matches!(
        code,
        0x80..=0xa0
            | 0xad
            | 0x600..=0x605
            | 0x61c
            | 0x6dd
            | 0x70f
            | 0x1680
            | 0x180e
            | 0x2000..=0x200f
            | 0x2028..=0x202f
            | 0x205f..=0x2064
            | 0x2066..=0x206f
            | 0x3000
            | 0xe000..=0xf8ff
            | 0xfeff
            | 0xfff9..=0xfffb
            | 0xfffe..=0xffff
            | 0xe0001
            | 0xe0020..=0xe007f
            | 0xf0000..=0x10ffff
    );
    !not_printable
}

/// `value[key]` on a parsed JSON dict. A missing key or a value that is not a dict is an error.
pub fn item<'a>(value: &'a Value, key: &str) -> Result<&'a Value> {
    let Value::Object(map) = value else {
        fail!("expected an object holding {key:?}, found {}.", kind_of(value));
    };
    match map.get(key) {
        Some(found) => Ok(found),
        None => Err(Error::new(format!("{key:?} is missing."))),
    }
}

/// `value.get(key)`: None for a missing key, an error when the value is not a dict.
pub fn get<'a>(value: &'a Value, key: &str) -> Result<Option<&'a Value>> {
    let Value::Object(map) = value else {
        fail!("expected an object holding {key:?}, found {}.", kind_of(value));
    };
    Ok(map.get(key))
}

/// A setting's value as settings.json shows it: a string as it is, anything else as JSON (`false`,
/// `null`, `[1, 2]`), so a printed list of settings reads like the file.
pub fn setting_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => inline_json(other),
    }
}

pub fn kind_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

pub fn wrong_kind(place: &str, expected: &str, found: &Value) -> Error {
    let kind = kind_of(found);
    Error::new(format!("{place} should be {expected}, found {kind}."))
}

/// False for a missing field and for null, false, 0, "", [] and {}. True for anything else.
pub fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

/// `item in container` for a parsed JSON value: a substring of a str, an element of a list, a key
/// of a dict. Anything else is an error.
pub fn contains(container: &Value, item: &str) -> Result<bool> {
    match container {
        Value::String(text) => Ok(text.contains(item)),
        Value::Array(items) => Ok(items.iter().any(|element| element.as_str() == Some(item))),
        Value::Object(map) => Ok(map.contains_key(item)),
        other => Err(Error::new(format!("expected a string, an array or an object, found {}.", kind_of(other)))),
    }
}

/// The float in a parsed JSON value: a number, a bool, or a string holding a number with whitespace
/// around it allowed. Anything else is an error.
pub fn float_of(value: &Value) -> Result<f64> {
    match value {
        Value::Bool(flag) => Ok(f64::from(u8::from(*flag))),
        Value::Number(number) => Ok(number.as_f64().unwrap_or(0.0)),
        Value::String(text) => float_from_text(text),
        other => Err(Error::new(format!("expected a number, found {}.", kind_of(other)))),
    }
}

fn float_from_text(text: &str) -> Result<f64> {
    let stripped = strip(text);
    let without_underscores = remove_digit_underscores(stripped);
    let parsed = without_underscores.as_deref().and_then(|clean| clean.parse::<f64>().ok());
    match parsed {
        Some(value) => Ok(value),
        None => Err(Error::new(format!("{text:?} is not a number."))),
    }
}

/// Drops each underscore that sits between two digits ("1_000"). Any other underscore makes the
/// text invalid.
fn remove_digit_underscores(text: &str) -> Option<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut clean = String::new();
    for (index, c) in chars.iter().enumerate() {
        if *c != '_' {
            clean.push(*c);
            continue;
        }
        let before = index.checked_sub(1).and_then(|previous| chars.get(previous));
        let after = chars.get(index + 1);
        let between_digits = before.is_some_and(char::is_ascii_digit) && after.is_some_and(char::is_ascii_digit);
        if !between_digits {
            return None;
        }
    }
    Some(clean)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use crate::testing::fixture_cases;
    use std::path::Path;
    use crate::strings::universal_newlines;
    use crate::system::relative_posix;

    #[test]
    fn text_of_matches_the_fixtures() {
        for case in fixture_cases("conversions", "str_of_json") {
            let source = case["json"].as_str().unwrap();
            let value: Value = serde_json::from_str(source).unwrap();
            assert_eq!(text_of(&value), case["str"].as_str().unwrap(), "{source}");
        }
    }

    #[test]
    fn empty_and_zero_values_are_falsy() {
        let falsy = [json!(null), json!(false), json!(0), json!(0.0), json!(""), json!([]), json!({})];
        for value in falsy {
            assert!(!truthy(Some(&value)), "{value}");
        }
        assert!(!truthy(None));
        let truthy_values = [json!(true), json!(-1), json!(0.5), json!("0"), json!([0]), json!({"a": 0})];
        for value in truthy_values {
            assert!(truthy(Some(&value)), "{value}");
        }
    }

    #[test]
    fn contains_float_of_and_relative_posix_edge_cases() {
        assert!(contains(&json!("a no test specified"), "no test specified").unwrap());
        assert!(contains(&json!(["x"]), "x").unwrap());
        assert!(!contains(&json!([["x"]]), "x").unwrap());
        assert!(contains(&json!({"x": 1}), "x").unwrap());
        assert!(contains(&json!(5), "x").is_err());
        assert_eq!(float_of(&json!(" 1_5.5 ")).unwrap(), 15.5);
        assert_eq!(float_of(&json!(true)).unwrap(), 1.0);
        assert!(float_of(&json!("1__5")).is_err());
        assert!(float_of(&json!(null)).is_err());
        assert_eq!(relative_posix(Path::new("/w/api"), Path::new("/w")).unwrap(), "api");
        assert_eq!(relative_posix(Path::new("/w"), Path::new("/w")).unwrap(), ".");
        assert!(relative_posix(Path::new("/x"), Path::new("/w")).is_err());
        assert_eq!(universal_newlines("a\r\nb\rc\n"), "a\nb\nc\n");
    }

    #[test]
    fn shape_errors_name_the_json_kind() {
        let not_object = item(&json!([1]), "profiles").unwrap_err();
        assert_eq!(not_object.to_string(), "expected an object holding \"profiles\", found an array.");
        let missing = item(&json!({}), "profiles").unwrap_err();
        assert_eq!(missing.to_string(), "\"profiles\" is missing.");
        let not_container = contains(&json!(3), "x").unwrap_err();
        assert_eq!(not_container.to_string(), "expected a string, an array or an object, found a number.");
        let not_number = float_of(&json!("ten")).unwrap_err();
        assert_eq!(not_number.to_string(), "\"ten\" is not a number.");
        let null_value = float_of(&json!(null)).unwrap_err();
        assert_eq!(null_value.to_string(), "expected a number, found null.");
    }
}
