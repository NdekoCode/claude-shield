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
    fn project_dir_is_the_hidden_folder() {
        let root = Path::new("/repo");
        assert_eq!(project_dir(root), PathBuf::from("/repo/.claude-shield"));
    }
}
