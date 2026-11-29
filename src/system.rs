use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::{Error, Result};
use crate::fail;
use crate::strings::universal_newlines;

/// The file's text, with "\r\n" and "\r" read as "\n". Invalid UTF-8 is an error.
pub fn read_text_strict(path: &Path) -> Result<String> {
    let bytes = fs::read(path)?;
    let text = String::from_utf8(bytes)?;
    Ok(universal_newlines(&text))
}

/// The file's text, with "\r\n" and "\r" read as "\n". Invalid UTF-8 becomes U+FFFD.
pub fn read_text_lossy(path: &Path) -> Result<String> {
    let bytes = fs::read(path)?;
    let text = String::from_utf8_lossy(&bytes);
    Ok(universal_newlines(&text))
}

pub fn unix_time() -> f64 {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    elapsed.as_secs_f64()
}

pub fn unix_seconds() -> i64 {
    unix_time().trunc() as i64
}

/// The modification time, in seconds since the epoch. Symlinks are followed, and a missing file is
/// an error.
pub fn mtime(path: &Path) -> Result<f64> {
    let modified = fs::metadata(path)?.modified()?;
    let mtime = modified.duration_since(UNIX_EPOCH).map(|elapsed| elapsed.as_secs_f64());
    Ok(mtime.unwrap_or_else(|before| -before.duration().as_secs_f64()))
}

pub fn age_seconds(path: &Path) -> Result<f64> {
    let mtime = mtime(path)?;
    Ok(unix_time() - mtime)
}

/// Removes a folder and everything below it. A symlink is refused, so what it points to stays.
pub fn remove_tree(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    let is_link = metadata.file_type().is_symlink();
    if is_link {
        let text = format!("{} is a symbolic link, so claude-shield does not delete it.", path.display());
        return Err(Error { text, from_os: true });
    }
    fs::remove_dir_all(path)?;
    Ok(())
}

/// Removes a folder and everything below it, going on after any failure. A symlink or a file at
/// `path` itself is left in place, and links inside are removed without being followed.
pub fn remove_tree_ignoring_errors(path: &Path) {
    let is_real_folder = fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir());
    if is_real_folder {
        remove_entry_ignoring_errors(path);
    }
}

/// remove_tree_ignoring_errors, except `kept` and the folders that lead to it.
pub fn remove_tree_keeping(path: &Path, kept: &Path) {
    let is_real_folder = fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir());
    if !is_real_folder {
        return;
    }
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };
    for entry in entries.flatten() {
        let child = entry.path();
        if child == kept {
            continue;
        }
        if kept.starts_with(&child) {
            remove_tree_keeping(&child, kept);
            continue;
        }
        remove_entry_ignoring_errors(&child);
    }
}

fn remove_entry_ignoring_errors(path: &Path) {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    if !metadata.is_dir() {
        let _ = fs::remove_file(path);
        return;
    }
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            remove_entry_ignoring_errors(&entry.path());
        }
    }
    let _ = fs::remove_dir(path);
}

pub fn copy_with_times(source: &Path, target: &Path) -> Result<()> {
    std::fs::copy(source, target)?;
    let metadata = std::fs::metadata(source)?;
    let accessed = metadata.accessed()?;
    let modified = metadata.modified()?;
    let times = std::fs::FileTimes::new().set_accessed(accessed).set_modified(modified);
    std::fs::File::open(target)?.set_times(times)?;
    Ok(())
}

/// True when the path exists. Symlinks are followed, and any error counts as no.
pub fn exists(path: &Path) -> bool {
    fs::metadata(path).is_ok()
}

/// True for a folder. Symlinks are followed, and any error counts as no.
pub fn is_dir(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

/// True for a regular file. Symlinks are followed, and any error counts as no.
pub fn is_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
}

/// `path` below `base`, with "/" between the parts, or "." when both are the same folder. A path
/// outside `base` is an error.
pub fn relative_posix(path: &Path, base: &Path) -> Result<String> {
    let Ok(relative) = path.strip_prefix(base) else {
        fail!("{} is not inside {}.", path.display(), base.display());
    };
    let parts: Vec<String> = relative.components().map(|part| part.as_os_str().to_string_lossy().to_string()).collect();
    if parts.is_empty() {
        return Ok(".".to_string());
    }
    Ok(parts.join("/"))
}

enum Pending {
    Name(Vec<u8>),
    LinkDone(Vec<u8>),
}

/// The path with every symlink followed, never failing on a missing part. A missing or unreadable
/// part is kept as written and the rest is joined to it. `..` removes the last part of the path
/// resolved so far. A part caught in a symlink loop is kept as written. A NUL byte is an error.
pub fn realpath(path: &Path) -> Result<PathBuf> {
    let text = path.as_os_str().as_bytes();
    if text.contains(&0) {
        fail!("a path holds a NUL byte.");
    }
    let mut trimmed = text;
    while let Some(rest) = trimmed.strip_suffix(b"/") {
        trimmed = rest;
    }
    let mut pending: Vec<Pending> = trimmed.split(|byte| *byte == b'/').rev().map(|part| Pending::Name(part.to_vec())).collect();
    let mut part_count = pending.len();
    let mut resolved: Vec<u8> = if text.starts_with(b"/") {
        b"/".to_vec()
    } else {
        std::env::current_dir()?.as_os_str().as_bytes().to_vec()
    };
    let mut seen: HashMap<Vec<u8>, Option<Vec<u8>>> = HashMap::new();
    while part_count > 0 {
        let Some(next) = pending.pop() else {
            break;
        };
        let name = match next {
            Pending::LinkDone(link) => {
                seen.insert(link, Some(resolved.clone()));
                continue;
            }
            Pending::Name(name) => name,
        };
        part_count -= 1;
        if name.is_empty() || name == b"." {
            continue;
        }
        if name == b".." {
            resolved = parent_bytes(&resolved);
            continue;
        }
        let candidate = join_bytes(&resolved, &name);
        let candidate_path = Path::new(OsStr::from_bytes(&candidate));
        let is_link = fs::symlink_metadata(candidate_path).is_ok_and(|metadata| metadata.file_type().is_symlink());
        if !is_link {
            resolved = candidate;
            continue;
        }
        if let Some(cached) = seen.get(&candidate) {
            resolved = cached.clone().unwrap_or(candidate);
            continue;
        }
        let Ok(target) = fs::read_link(candidate_path) else {
            resolved = candidate;
            continue;
        };
        let target = target.as_os_str().as_bytes().to_vec();
        if target.starts_with(b"/") {
            resolved = b"/".to_vec();
        }
        seen.insert(candidate.clone(), None);
        pending.push(Pending::LinkDone(candidate));
        let target_parts: Vec<Pending> = target.split(|byte| *byte == b'/').rev().map(|part| Pending::Name(part.to_vec())).collect();
        part_count += target_parts.len();
        pending.extend(target_parts);
    }
    Ok(PathBuf::from(OsStr::from_bytes(&resolved)))
}

fn parent_bytes(path: &[u8]) -> Vec<u8> {
    let cut = path.iter().rposition(|byte| *byte == b'/').unwrap_or(0);
    if cut == 0 {
        return b"/".to_vec();
    }
    path[..cut].to_vec()
}

fn join_bytes(base: &[u8], name: &[u8]) -> Vec<u8> {
    let mut joined = base.to_vec();
    if base != b"/" {
        joined.push(b'/');
    }
    joined.extend_from_slice(name);
    joined
}

/// The first PATH entry holding an executable `name` that is not a folder; `name` is a bare program
/// name. An unset PATH means the system's default path, and an empty one finds nothing.
pub fn which(name: &str) -> Option<PathBuf> {
    let search = match std::env::var_os("PATH") {
        Some(value) => value.as_bytes().to_vec(),
        None => default_path(),
    };
    if search.is_empty() {
        return None;
    }
    let mut seen: Vec<&[u8]> = Vec::new();
    for directory in search.split(|byte| *byte == b':') {
        if seen.contains(&directory) {
            continue;
        }
        seen.push(directory);
        let candidate = if directory.is_empty() {
            PathBuf::from(name)
        } else {
            Path::new(OsStr::from_bytes(directory)).join(name)
        };
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    if !exists(path) || is_dir(path) {
        return false;
    }
    is_executable(path)
}

/// True when the current user may run the file, as access(2) with X_OK says.
pub fn is_executable(path: &Path) -> bool {
    let Ok(text) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: access() only reads the NUL-terminated path.
    let result = unsafe { libc::access(text.as_ptr(), libc::X_OK) };
    result == 0
}

/// The system's default PATH from confstr(_CS_PATH), for an unset PATH. "/bin:/usr/bin" when that
/// fails.
fn default_path() -> Vec<u8> {
    let mut buffer = vec![0u8; 1024];
    // SAFETY: confstr writes at most buffer.len() bytes, NUL included.
    let length = unsafe { libc::confstr(libc::_CS_PATH, buffer.as_mut_ptr().cast(), buffer.len()) };
    let fits = length > 0 && length <= buffer.len();
    if !fits {
        return b"/bin:/usr/bin".to_vec();
    }
    buffer.truncate(length - 1);
    buffer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn realpath_follows_links_and_keeps_missing_parts() {
        let dir = crate::testing::TempDir::new();
        let base = dir.path();
        fs::create_dir_all(base.join("real/inner")).unwrap();
        std::os::unix::fs::symlink(base.join("real"), base.join("link")).unwrap();
        std::os::unix::fs::symlink("inner/../..", base.join("real/up")).unwrap();
        std::os::unix::fs::symlink("loop", base.join("loop")).unwrap();
        assert_eq!(realpath(&base.join("link/inner")).unwrap(), base.join("real/inner"));
        assert_eq!(realpath(&base.join("link/missing/x/")).unwrap(), base.join("real/missing/x"));
        assert_eq!(realpath(&base.join("link/missing/../inner")).unwrap(), base.join("real/inner"));
        assert_eq!(realpath(&base.join("real/up")).unwrap(), base.to_path_buf());
        assert_eq!(realpath(&base.join("loop/a")).unwrap(), base.join("loop/a"));
        assert_eq!(realpath(Path::new("/")).unwrap(), PathBuf::from("/"));
        assert_eq!(realpath(Path::new("/..")).unwrap(), PathBuf::from("/"));
        assert!(realpath(Path::new("/a\0b")).is_err());
    }

    #[test]
    fn which_finds_executables_only() {
        let found = which("sh");
        assert!(found.is_some_and(|path| path.ends_with("sh")));
        assert_eq!(which("surely-no-such-program-here"), None);
    }
}
