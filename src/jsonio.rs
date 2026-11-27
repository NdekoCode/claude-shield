//! Small JSON helpers: tolerant reads and atomic writes. Files are written in one fixed layout,
//! byte for byte (see pretty_json).

use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::error::{Error, Result};
use crate::numeric;

/// The parsed file, or `default` when it does not exist. Invalid JSON and other read errors
/// are errors, so callers never overwrite a file they could not read.
pub fn read_json(path: &Path, default: Value) -> Result<Value> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(default),
        Err(error) => return Err(error.into()),
    };
    let parsed = serde_json::from_slice(&bytes)?;
    Ok(parsed)
}

pub fn read_json_or(path: &Path, default: Value) -> Value {
    let fallback = default.clone();
    let result = read_json(path, default);
    result.unwrap_or(fallback)
}

/// Like read_json, but a number that serde_json cannot keep exactly stops the read, so a file
/// rewritten from the parsed value never loses a digit of the user's numbers.
pub fn read_json_exact(path: &Path, default: Value) -> Result<Value> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(default),
        Err(error) => return Err(error.into()),
    };
    let parsed = serde_json::from_slice(&bytes)?;
    if let Some(number) = inexact_number(&bytes) {
        let message = format!("the number {number} cannot be kept exactly");
        return Err(Error::new(message));
    }
    Ok(parsed)
}

/// The first number token, outside strings, that serde_json would change: an integer beyond 64 bits
/// (it becomes a float) or `-0` (it becomes -0.0, where the file said an integer zero).
fn inexact_number(bytes: &[u8]) -> Option<String> {
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'"' {
            index = skip_string(bytes, index + 1);
            continue;
        }
        let starts_number = byte == b'-' || byte.is_ascii_digit();
        if !starts_number {
            index += 1;
            continue;
        }
        let end = number_end(bytes, index);
        let token = String::from_utf8_lossy(&bytes[index..end]).to_string();
        if integer_is_inexact(&token) {
            return Some(token);
        }
        index = end;
    }
    None
}

fn skip_string(bytes: &[u8], mut index: usize) -> usize {
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'\\' {
            index += 2;
            continue;
        }
        index += 1;
        if byte == b'"' {
            break;
        }
    }
    index
}

fn number_end(bytes: &[u8], mut index: usize) -> usize {
    while index < bytes.len() {
        let byte = bytes[index];
        let in_number = byte.is_ascii_digit() || matches!(byte, b'-' | b'+' | b'.' | b'e' | b'E');
        if !in_number {
            break;
        }
        index += 1;
    }
    index
}

fn integer_is_inexact(token: &str) -> bool {
    let is_float = token.contains(['.', 'e', 'E']);
    if is_float {
        return false;
    }
    if token == "-0" {
        return true;
    }
    let fits_signed = token.parse::<i64>().is_ok();
    let fits_unsigned = token.parse::<u64>().is_ok();
    !fits_signed && !fits_unsigned
}

/// File layout: two-space indent, `": "` after keys, `{}` and `[]` for empty containers, non-ASCII as is.
pub fn pretty_json(data: &Value) -> String {
    let mut text = String::new();
    write_value(&mut text, data, 0);
    text
}

fn write_value(text: &mut String, value: &Value, level: usize) {
    match value {
        Value::Null => text.push_str("null"),
        Value::Bool(flag) => text.push_str(if *flag { "true" } else { "false" }),
        Value::Number(number) => text.push_str(&number_text(number)),
        Value::String(string) => text.push_str(&string_text(string)),
        Value::Array(items) => write_array(text, items, level),
        Value::Object(map) => write_object(text, map, level),
    }
}

fn number_text(number: &serde_json::Number) -> String {
    if number.is_f64() {
        let float = number.as_f64().unwrap_or(f64::NAN);
        return float_text(float);
    }
    number.to_string()
}

/// NaN, Infinity and -Infinity stand in for the values JSON has no syntax for.
fn float_text(float: f64) -> String {
    if float.is_nan() {
        return "NaN".to_string();
    }
    if float.is_infinite() {
        let infinity = if float > 0.0 { "Infinity" } else { "-Infinity" };
        return infinity.to_string();
    }
    numeric::float_repr(float)
}

/// serde_json escapes exactly the characters that layout escapes: the quote, the backslash and the
/// control characters below 0x20, in lowercase hex.
fn string_text(string: &str) -> String {
    let quoted = serde_json::to_string(string);
    quoted.unwrap_or_default()
}

fn newline_indent(text: &mut String, level: usize) {
    text.push('\n');
    let spaces = "  ".repeat(level);
    text.push_str(&spaces);
}

fn write_array(text: &mut String, items: &[Value], level: usize) {
    if items.is_empty() {
        text.push_str("[]");
        return;
    }
    text.push('[');
    for (position, item) in items.iter().enumerate() {
        if position > 0 {
            text.push(',');
        }
        newline_indent(text, level + 1);
        write_value(text, item, level + 1);
    }
    newline_indent(text, level);
    text.push(']');
}

fn write_object(text: &mut String, map: &serde_json::Map<String, Value>, level: usize) {
    if map.is_empty() {
        text.push_str("{}");
        return;
    }
    text.push('{');
    for (position, (key, item)) in map.iter().enumerate() {
        if position > 0 {
            text.push(',');
        }
        newline_indent(text, level + 1);
        text.push_str(&string_text(key));
        text.push_str(": ");
        write_value(text, item, level + 1);
    }
    newline_indent(text, level);
    text.push('}');
}

/// One line with `", "` and `": "` separators and every character outside printable ASCII as \uXXXX
/// (a surrogate pair above U+FFFF), the form the --settings argument of a headless session takes.
pub fn inline_json(value: &Value) -> String {
    let mut text = String::new();
    write_inline_json(&mut text, value);
    text
}

fn write_inline_json(text: &mut String, value: &Value) {
    match value {
        Value::Null => text.push_str("null"),
        Value::Bool(true) => text.push_str("true"),
        Value::Bool(false) => text.push_str("false"),
        Value::Number(number) => text.push_str(&number_text(number)),
        Value::String(string) => push_ascii_string(text, string),
        Value::Array(items) => push_inline_array(text, items),
        Value::Object(map) => push_inline_object(text, map),
    }
}

fn push_inline_array(text: &mut String, items: &[Value]) {
    text.push('[');
    for (position, item) in items.iter().enumerate() {
        if position > 0 {
            text.push_str(", ");
        }
        write_inline_json(text, item);
    }
    text.push(']');
}

fn push_inline_object(text: &mut String, map: &serde_json::Map<String, Value>) {
    text.push('{');
    for (position, (key, item)) in map.iter().enumerate() {
        if position > 0 {
            text.push_str(", ");
        }
        push_ascii_string(text, key);
        text.push_str(": ");
        write_inline_json(text, item);
    }
    text.push('}');
}

fn push_ascii_string(text: &mut String, string: &str) {
    text.push('"');
    for c in string.chars() {
        push_ascii_char(text, c);
    }
    text.push('"');
}

/// As json's ensure_ascii encoder writes it: short escapes for the usual controls, lowercase
/// `\uXXXX` (surrogate pairs above the BMP) outside space to `~`.
fn push_ascii_char(text: &mut String, c: char) {
    match c {
        '\\' => text.push_str("\\\\"),
        '"' => text.push_str("\\\""),
        '\u{8}' => text.push_str("\\b"),
        '\u{c}' => text.push_str("\\f"),
        '\n' => text.push_str("\\n"),
        '\r' => text.push_str("\\r"),
        '\t' => text.push_str("\\t"),
        ' '..='~' => text.push(c),
        _ => push_unicode_escape(text, c),
    }
}

fn push_unicode_escape(text: &mut String, c: char) {
    let mut units = [0u16; 2];
    for unit in c.encode_utf16(&mut units) {
        let escape = format!("\\u{unit:04x}");
        text.push_str(&escape);
    }
}

const MAX_LINKS: usize = 40;

/// Written to a temporary file and renamed into place. A symlink is followed, so the file it points
/// to is replaced and the link stays. An existing file keeps its permissions, set before any content,
/// so a private file is never readable by others, even for a moment.
pub fn write_json_atomic(path: &Path, data: &Value) -> Result<()> {
    let target = link_target(path)?;
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let file_name = target.file_name().unwrap_or_default().to_string_lossy();
    let temp_name = format!("{}.tmp-{}", file_name, std::process::id());
    let temp_path = target.with_file_name(temp_name);
    let mut text = pretty_json(data);
    text.push('\n');
    let existing_permissions = fs::metadata(&target).ok().map(|metadata| metadata.permissions());
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    if let Some(permissions) = &existing_permissions {
        options.mode(permissions.mode());
    }
    let mut temp_file = options.open(&temp_path)?;
    // A leftover temporary file keeps its old mode when opened, so the mode is set again here.
    if let Some(permissions) = existing_permissions {
        temp_file.set_permissions(permissions)?;
    }
    temp_file.write_all(text.as_bytes())?;
    drop(temp_file);
    fs::rename(&temp_path, &target)?;
    Ok(())
}

/// The file `path` stands for: the end of its chain of symlinks, which may not exist yet, or
/// `path` itself. A relative link is read from the folder of the link.
fn link_target(path: &Path) -> Result<PathBuf> {
    let mut current = path.to_path_buf();
    for _ in 0..MAX_LINKS {
        let Ok(metadata) = fs::symlink_metadata(&current) else {
            return Ok(current);
        };
        if !metadata.file_type().is_symlink() {
            return Ok(current);
        }
        let pointed = fs::read_link(&current)?;
        let folder = current.parent().unwrap_or(Path::new(""));
        current = folder.join(pointed);
    }
    Err(Error::new(format!("{} is a chain of more than {MAX_LINKS} symlinks.", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;
    use serde_json::json;
    use std::path::PathBuf;

    fn hex_bytes(text: &str) -> Vec<u8> {
        let pairs = text.as_bytes().chunks(2);
        let digits = pairs.map(|pair| std::str::from_utf8(pair).unwrap());
        digits.map(|digit| u8::from_str_radix(digit, 16).unwrap()).collect()
    }

    #[test]
    fn inline_json_escapes_non_ascii() {
        let value = json!({"a": [1, "Ω😀"], "b": 1.5, "c": null, "d": "q\"\\\n\t\u{1}"});
        let expected = r#"{"a": [1, "\u03a9\ud83d\ude00"], "b": 1.5, "c": null, "d": "q\"\\\n\t\u0001"}"#;
        assert_eq!(inline_json(&value), expected);
    }

    /// Each case gives the text the file must be written back as, or "error" when it must be refused.
    #[test]
    fn reads_and_writes_each_case_of_the_shared_table() {
        let table_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/json.json");
        let table: Value = serde_json::from_slice(&fs::read(table_path).unwrap()).unwrap();
        let dir = TempDir::new();
        for case in table["cases"].as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let source = dir.path().join("in.json");
            fs::write(&source, hex_bytes(case["hex"].as_str().unwrap())).unwrap();
            let read = read_json_exact(&source, json!({}));
            let expected = case["expected"].as_str().unwrap();
            let refused = expected == "error";
            if refused {
                assert!(read.is_err(), "{name}: Rust should refuse it");
                continue;
            }
            let target = dir.path().join("out.json");
            write_json_atomic(&target, &read.unwrap()).unwrap();
            let written = fs::read_to_string(&target).unwrap();
            assert_eq!(written, expected, "{name}");
        }
    }

    #[test]
    fn a_missing_file_gives_the_default() {
        let dir = TempDir::new();
        let missing = dir.path().join("missing.json");
        assert_eq!(read_json(&missing, json!({"a": 1})).unwrap(), json!({"a": 1}));
        assert_eq!(read_json_or(&missing, json!([])), json!([]));
    }

    #[test]
    fn invalid_json_is_an_error_for_read_json_only() {
        let dir = TempDir::new();
        let broken = dir.path().join("broken.json");
        fs::write(&broken, "{not json").unwrap();
        assert!(read_json(&broken, json!({})).is_err());
        assert_eq!(read_json_or(&broken, json!({})), json!({}));
    }

    #[test]
    fn a_folder_is_an_error_not_a_missing_file() {
        let dir = TempDir::new();
        assert!(read_json(dir.path(), json!({})).is_err());
        assert_eq!(read_json_or(dir.path(), json!({"x": 0})), json!({"x": 0}));
    }

    #[test]
    fn writes_keep_key_order_and_end_with_a_newline() {
        let dir = TempDir::new();
        let target = dir.path().join("deep").join("state.json");
        let data = json!({"zeta": 1, "alpha": [], "mid": {}});
        write_json_atomic(&target, &data).unwrap();
        let text = fs::read_to_string(&target).unwrap();
        assert_eq!(text, "{\n  \"zeta\": 1,\n  \"alpha\": [],\n  \"mid\": {}\n}\n");
        let leftovers = fs::read_dir(target.parent().unwrap()).unwrap().count();
        assert_eq!(leftovers, 1);
    }

    #[test]
    fn non_ascii_text_is_written_as_is() {
        let dir = TempDir::new();
        let target = dir.path().join("text.json");
        write_json_atomic(&target, &json!({"name": "Ω"})).unwrap();
        let text = fs::read_to_string(&target).unwrap();
        assert!(text.contains("\"Ω\""));
    }

    #[test]
    fn a_link_to_a_missing_file_creates_the_file() {
        let dir = TempDir::new();
        let link = dir.path().join("settings.json");
        std::os::unix::fs::symlink("real/settings.json", &link).unwrap();
        write_json_atomic(&link, &json!({"a": 1})).unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        let written = fs::read_to_string(dir.path().join("real/settings.json")).unwrap();
        assert_eq!(written, "{\n  \"a\": 1\n}\n");
    }

    #[test]
    fn a_private_file_stays_private_over_a_leftover_temporary_file() {
        let dir = TempDir::new();
        let target = dir.path().join("config.json");
        fs::write(&target, "{}\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        let leftover = dir.path().join(format!("config.json.tmp-{}", std::process::id()));
        fs::write(&leftover, "a longer leftover that the new content must replace").unwrap();
        fs::set_permissions(&leftover, fs::Permissions::from_mode(0o644)).unwrap();
        write_json_atomic(&target, &json!({"a": 1})).unwrap();
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(fs::read_to_string(&target).unwrap(), "{\n  \"a\": 1\n}\n");
        assert!(!leftover.exists());
    }

    #[test]
    fn a_loop_of_links_stops_with_a_message() {
        let dir = TempDir::new();
        let first = dir.path().join("a.json");
        let second = dir.path().join("b.json");
        std::os::unix::fs::symlink(&second, &first).unwrap();
        std::os::unix::fs::symlink(&first, &second).unwrap();
        let error = write_json_atomic(&first, &json!({})).unwrap_err();
        assert!(error.to_string().contains("is a chain of more than 40 symlinks"), "{error}");
    }
}
