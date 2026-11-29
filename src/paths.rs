use std::env;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

pub const PROJECT_DIR_NAME: &str = ".claude-shield";
pub const HOOK_MARKER: &str = "shield_hook.py";
/// What every claude-shield hook command holds: the hook script of 0.1.0 installs, the
/// app/hooks/shield-hook binary of the old layout, then the installed program.
pub const HOOK_MARKERS: [&str; 3] = [HOOK_MARKER, "/hooks/shield-hook", "claude-shield\" hook"];

/// Compiled in from Cargo.toml, so a copy of the binary knows it without the checkout.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// HOME without trailing slashes, "/" when that leaves nothing, the password database when unset.
pub fn home() -> PathBuf {
    let from_env = env::var_os("HOME");
    match from_env {
        Some(value) => home_from_env(&value),
        None => home_from_password_database(),
    }
}

fn home_from_env(value: &OsStr) -> PathBuf {
    let mut bytes = value.as_bytes();
    while let Some(rest) = bytes.strip_suffix(b"/") {
        bytes = rest;
    }
    if bytes.is_empty() {
        return PathBuf::from("/");
    }
    PathBuf::from(OsStr::from_bytes(bytes))
}

/// `path` as the skills CLI shows one: "~/..." under the home folder.
pub fn tilde(path: &Path) -> String {
    tilde_under(path, &home())
}

/// Each path under the home folder in `text` written with "~", for a line on the rail.
pub fn tilde_text(text: &str) -> String {
    let home = home();
    tilde_text_under(text, &home)
}

/// A path right after a quote stays whole: `~` does not expand inside quotes, so a command copied
/// from the text would break.
fn tilde_text_under(text: &str, home: &Path) -> String {
    let root_home = home == Path::new("/");
    if root_home {
        return text.to_string();
    }
    let prefix = format!("{}/", home.display());
    let mut shown = String::new();
    let mut rest = text;
    while let Some(found) = rest.find(&prefix) {
        let (before, after) = rest.split_at(found);
        shown.push_str(before);
        let after_single = before.ends_with('\'');
        let after_double = before.ends_with('"');
        let quoted = after_single || after_double;
        if quoted {
            shown.push_str(&prefix);
        } else {
            shown.push_str("~/");
        }
        rest = &after[prefix.len()..];
    }
    shown.push_str(rest);
    shown
}

fn tilde_under(path: &Path, home: &Path) -> String {
    let shown = path.display().to_string();
    let root_home = home == Path::new("/");
    if root_home {
        return shown;
    }
    let Ok(rest) = path.strip_prefix(home) else {
        return shown;
    };
    if rest.as_os_str().is_empty() {
        return "~".to_string();
    }
    format!("~/{}", rest.display())
}

fn home_from_password_database() -> PathBuf {
    let found = env::home_dir();
    found.unwrap_or_else(|| PathBuf::from("~"))
}

fn overridden_dir(name: &str) -> Option<PathBuf> {
    let value = env::var_os(name)?;
    if value.is_empty() {
        return None;
    }
    Some(PathBuf::from(value))
}

pub fn claude_dir() -> PathBuf {
    let override_dir = overridden_dir("CLAUDE_CONFIG_DIR");
    override_dir.unwrap_or_else(|| home().join(".claude"))
}

pub fn settings_path() -> PathBuf {
    claude_dir().join("settings.json")
}

pub fn claude_skills_dir() -> PathBuf {
    claude_dir().join("skills")
}

pub fn claude_agents_dir() -> PathBuf {
    claude_dir().join("agents")
}

pub fn claude_projects_dir() -> PathBuf {
    claude_dir().join("projects")
}

pub fn shield_home() -> PathBuf {
    let override_dir = overridden_dir("CLAUDE_SHIELD_HOME");
    override_dir.unwrap_or_else(|| home().join(".claude-shield"))
}

/// TokenEconomizer's own state folder, found the way it finds it.
pub fn tokeneconomizer_home() -> PathBuf {
    let override_dir = overridden_dir("TOKENECONOMIZER_HOME");
    override_dir.unwrap_or_else(|| home().join(".tokeneconomizer"))
}

pub fn config_path() -> PathBuf {
    shield_home().join("config.json")
}

pub fn app_dir() -> PathBuf {
    shield_home().join("app")
}

pub fn program_dir() -> PathBuf {
    shield_home().join("bin")
}

pub fn installed_binary() -> PathBuf {
    program_dir().join("claude-shield")
}

pub fn manifest_path() -> PathBuf {
    shield_home().join("installed.json")
}

pub fn backups_dir() -> PathBuf {
    shield_home().join("backups")
}

pub fn bin_link() -> PathBuf {
    home().join(".local").join("bin").join("claude-shield")
}

pub fn logs_dir() -> PathBuf {
    shield_home().join("logs")
}

pub fn sessions_state_dir() -> PathBuf {
    shield_home().join("state").join("sessions")
}

pub fn project_dir(root: &Path) -> PathBuf {
    root.join(PROJECT_DIR_NAME)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_drops_trailing_slashes_like_expanduser() {
        assert_eq!(home_from_env(OsStr::new("/Users/me/")), PathBuf::from("/Users/me"));
        assert_eq!(home_from_env(OsStr::new("/Users/me")), PathBuf::from("/Users/me"));
        assert_eq!(home_from_env(OsStr::new("//")), PathBuf::from("/"));
        assert_eq!(home_from_env(OsStr::new("")), PathBuf::from("/"));
    }

    #[test]
    fn tilde_shortens_only_paths_under_home() {
        let home = Path::new("/Users/me");
        assert_eq!(tilde_under(Path::new("/Users/me/.claude-shield/bin/claude-shield"), home), "~/.claude-shield/bin/claude-shield");
        assert_eq!(tilde_under(Path::new("/Users/me"), home), "~");
        assert_eq!(tilde_under(Path::new("/Users/meadow/x"), home), "/Users/meadow/x");
        assert_eq!(tilde_under(Path::new("/opt/x"), Path::new("/")), "/opt/x");
    }

    #[test]
    fn tilde_text_shortens_each_path_under_home() {
        let home = Path::new("/Users/me");
        let warning = "/Users/me/.local/bin is not in your PATH. Copy /Users/me/a to /Users/meadow/b.";
        assert_eq!(tilde_text_under(warning, home), "~/.local/bin is not in your PATH. Copy ~/a to /Users/meadow/b.");
        assert_eq!(tilde_text_under("/x/y", Path::new("/")), "/x/y");
    }

    #[test]
    fn tilde_text_keeps_a_quoted_path_whole() {
        let home = Path::new("/Users/me");
        let next = "Next: run `cd '/Users/me/a b' && zip x`, then open \"/Users/me/c\" or /Users/me/d.";
        let expected = "Next: run `cd '/Users/me/a b' && zip x`, then open \"/Users/me/c\" or ~/d.";
        assert_eq!(tilde_text_under(next, home), expected);
    }

    #[test]
    fn project_dir_is_the_hidden_folder() {
        let root = Path::new("/repo");
        assert_eq!(project_dir(root), PathBuf::from("/repo/.claude-shield"));
    }
}
