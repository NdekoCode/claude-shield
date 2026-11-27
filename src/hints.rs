//! The shell files follow Claude Code's install troubleshooting page
//! (https://code.claude.com/docs/en/troubleshoot-install, read 2026-11-27).

use std::path::{Path, PathBuf};

use crate::{paths, system};

const EXPORT_LINE: &str = r#"export PATH="$HOME/.local/bin:$PATH""#;

/// The files bash reads on macOS, where Terminal starts it as a login shell: only the first one
/// that exists is read.
const BASH_LOGIN_FILES: [&str; 3] = [".bash_profile", ".bash_login", ".profile"];

pub const CLAUDE_SETUP_PAGE: &str = "https://code.claude.com/docs/en/setup";

const OTHER_SHELL_FIX: &str = "Add ~/.local/bin to PATH in your shell's configuration, then open a new terminal.";

/// None for a shell with no known file.
fn profile_file(shell: &str, macos: bool, exists: &dyn Fn(&str) -> bool) -> Option<&'static str> {
    if shell == "zsh" {
        return Some(".zshrc");
    }
    if shell != "bash" {
        return None;
    }
    if !macos {
        return Some(".bashrc");
    }
    let found = BASH_LOGIN_FILES.iter().find(|name| exists(name));
    let file = found.copied().unwrap_or(BASH_LOGIN_FILES[0]);
    Some(file)
}

/// With ZDOTDIR set, zsh reads its .zshrc from there instead of HOME.
fn local_bin_fix_for(shell: &str, macos: bool, zdotdir: bool, exists: &dyn Fn(&str) -> bool) -> Vec<String> {
    let Some(file) = profile_file(shell, macos, exists) else {
        return vec![OTHER_SHELL_FIX.to_string()];
    };
    let mut target = format!("~/{file}");
    let zsh_reads_zdotdir = shell == "zsh" && zdotdir;
    if zsh_reads_zdotdir {
        target = format!("\"$ZDOTDIR/{file}\"");
    }
    let command = format!("echo '{EXPORT_LINE}' >> {target}");
    vec!["Run this once, then open a new terminal:".to_string(), command]
}

/// "" when SHELL is unset.
fn shell_name() -> String {
    let shell_path = std::env::var_os("SHELL").unwrap_or_default();
    let name = Path::new(&shell_path).file_name().unwrap_or_default();
    name.to_string_lossy().into_owned()
}

pub fn local_bin_fix() -> Vec<String> {
    let shell = shell_name();
    let home = paths::home();
    let exists = |name: &str| system::exists(&home.join(name));
    let macos = cfg!(target_os = "macos");
    let zdotdir = std::env::var_os("ZDOTDIR").is_some_and(|value| !value.is_empty());
    local_bin_fix_for(&shell, macos, zdotdir, &exists)
}

fn claude_launcher() -> PathBuf {
    paths::bin_link().with_file_name("claude")
}

fn not_installed() -> String {
    format!("The `claude` command is not in PATH. Install Claude Code from {CLAUDE_SETUP_PAGE}, then open a new terminal.")
}

/// Lines after the first are indented.
pub fn claude_missing() -> String {
    let launcher = claude_launcher();
    if !system::exists(&launcher) {
        return not_installed();
    }
    let mut lines = vec![format!("The `claude` command is not in PATH, but Claude Code is installed at {}.", launcher.display())];
    lines.extend(local_bin_fix());
    lines.join("\n  ")
}

/// None when a launcher sits in ~/.local/bin: the warning about ~/.local/bin covers it.
pub fn claude_install_warning() -> Option<String> {
    if system::which("claude").is_some() {
        return None;
    }
    if system::exists(&claude_launcher()) {
        return None;
    }
    Some(not_installed())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none_exist(_name: &str) -> bool {
        false
    }

    fn command_for(file: &str) -> Vec<String> {
        let command = format!("echo 'export PATH=\"$HOME/.local/bin:$PATH\"' >> ~/{file}");
        vec!["Run this once, then open a new terminal:".to_string(), command]
    }

    #[test]
    fn zsh_gets_its_zshrc() {
        assert_eq!(local_bin_fix_for("zsh", true, false, &none_exist), command_for(".zshrc"));
        assert_eq!(local_bin_fix_for("zsh", false, false, &none_exist), command_for(".zshrc"));
        let in_zdotdir = "echo 'export PATH=\"$HOME/.local/bin:$PATH\"' >> \"$ZDOTDIR/.zshrc\"";
        assert_eq!(local_bin_fix_for("zsh", true, true, &none_exist)[1], in_zdotdir);
        assert_eq!(local_bin_fix_for("bash", false, true, &none_exist), command_for(".bashrc"));
    }

    #[test]
    fn bash_on_linux_gets_its_bashrc() {
        assert_eq!(local_bin_fix_for("bash", false, false, &none_exist), command_for(".bashrc"));
    }

    #[test]
    fn bash_on_macos_gets_the_login_file_it_reads() {
        assert_eq!(local_bin_fix_for("bash", true, false, &none_exist), command_for(".bash_profile"));
        let profile_only = |name: &str| name == ".profile";
        assert_eq!(local_bin_fix_for("bash", true, false, &profile_only), command_for(".profile"));
        let both = |name: &str| name == ".profile" || name == ".bash_profile";
        assert_eq!(local_bin_fix_for("bash", true, false, &both), command_for(".bash_profile"));
    }

    #[test]
    fn another_shell_gets_a_sentence() {
        for shell in ["fish", "nu", ""] {
            assert_eq!(local_bin_fix_for(shell, true, false, &none_exist), vec![OTHER_SHELL_FIX.to_string()], "{shell}");
        }
    }
}
