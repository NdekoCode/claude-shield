//! The repository a folder belongs to: its main checkout, found from any of its worktrees by reading
//! git's own files (no git process), and the lock on the state claude-shield keeps there.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use crate::error::Result;
use crate::{paths, project, strings, system};

const LOCK_FILE: &str = "prune.lock";
/// A lock older than this was left by a hook that died: Claude Code gives a SessionStart hook 20
/// seconds.
const STALE_LOCK_SECONDS: f64 = 30.0;
/// A SessionStart holds the lock for a moment at most, so a command waits this long before giving
/// up.
pub const COMMAND_LOCK_WAIT: Duration = Duration::from_secs(5);
const LOCK_POLL: Duration = Duration::from_millis(100);

/// The nearest folder at or above `start` that holds `.git`: a folder in a main checkout, a file in
/// a worktree or a submodule.
fn enclosing_checkout(start: &Path) -> Option<&Path> {
    let mut current = start;
    loop {
        let dot_git = current.join(".git");
        if dot_git.exists() {
            return Some(current);
        }
        current = current.parent()?;
    }
}

/// The git folder a `.git` file names (`gitdir: <path>`), read from the checkout when relative.
fn linked_git_dir(checkout: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(checkout.join(".git")).ok()?;
    let target = strings::strip(&text).strip_prefix("gitdir:")?;
    let target = strings::strip(target);
    let git_dir = checkout.join(target);
    if !git_dir.is_dir() {
        return None;
    }
    Some(git_dir)
}

/// The main checkout of the repository that holds `folder`, None outside git. In a worktree, `.git`
/// is a file naming the worktree's git folder, whose `commondir` file names the git folder it shares
/// with the main checkout. A submodule's git folder has no `commondir`: the submodule is its own
/// repository. A shared git folder not named `.git` belongs to a bare repository, which has no main
/// checkout, so it gives None.
pub fn main_checkout(folder: &Path) -> Option<PathBuf> {
    let start = fs::canonicalize(folder).ok()?;
    let checkout = enclosing_checkout(&start)?;
    let dot_git = checkout.join(".git");
    if dot_git.is_dir() {
        return Some(checkout.to_path_buf());
    }
    let git_dir = linked_git_dir(checkout)?;
    let Ok(common_text) = fs::read_to_string(git_dir.join("commondir")) else {
        return Some(checkout.to_path_buf());
    };
    let common = git_dir.join(strings::strip(&common_text));
    let common = fs::canonicalize(common).ok()?;
    let is_dot_git = common.file_name() == Some(OsStr::new(".git"));
    if !is_dot_git {
        return None;
    }
    let main = common.parent()?;
    Some(main.to_path_buf())
}

/// Where claude-shield keeps the state of the repository whose main checkout is `main`.
pub fn state_dir(main: &Path) -> PathBuf {
    paths::project_dir(main)
}

/// The lock on a repository's state, held until dropped.
#[derive(Debug)]
pub struct StateLock {
    path: PathBuf,
}

impl Drop for StateLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn create_lock(path: &Path) -> Result<Option<StateLock>> {
    let created = OpenOptions::new().write(true).create_new(true).open(path);
    match created {
        Ok(_) => Ok(Some(StateLock { path: path.to_path_buf() })),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// A lock that is gone since the first try counts as stale: the next try takes it.
fn is_stale(path: &Path) -> bool {
    match system::age_seconds(path) {
        Ok(age) => age > STALE_LOCK_SECONDS,
        Err(_) => true,
    }
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Takes the lock on the state of the repository whose main checkout is `main`, creating its state
/// folder (which keeps itself out of git). None while another session holds it: the caller skips
/// its work instead of waiting. A lock older than 30 seconds is taken over.
pub fn try_lock(main: &Path) -> Result<Option<StateLock>> {
    let folder = project::ensure_project_dir(main)?;
    let path = folder.join(LOCK_FILE);
    if let Some(lock) = create_lock(&path)? {
        return Ok(Some(lock));
    }
    if !is_stale(&path) {
        return Ok(None);
    }
    remove_if_present(&path)?;
    create_lock(&path)
}

/// `try_lock`, tried again until `wait` is spent: None after that.
pub fn lock_within(main: &Path, wait: Duration) -> Result<Option<StateLock>> {
    let started = Instant::now();
    loop {
        if let Some(lock) = try_lock(main)? {
            return Ok(Some(lock));
        }
        let waited = started.elapsed();
        if waited >= wait {
            return Ok(None);
        }
        thread::sleep(LOCK_POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;
    use std::fs::File;
    use std::time::{Duration, SystemTime};

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// The files `git worktree add` writes: a `.git` file in the worktree, and a folder under the main
    /// checkout's `.git/worktrees/` whose `commondir` points back up.
    fn add_worktree(main_git: &Path, worktree: &Path, gitdir_text: &str) {
        let git_dir = main_git.join("worktrees").join("side");
        write(&git_dir.join("commondir"), "../..\n");
        write(&git_dir.join("HEAD"), "ref: refs/heads/side\n");
        write(&worktree.join(".git"), &format!("gitdir: {gitdir_text}\n"));
    }

    #[test]
    fn a_worktree_leads_to_its_main_checkout() {
        let dir = TempDir::new();
        let main = dir.path().join("main");
        fs::create_dir_all(main.join(".git")).unwrap();
        fs::create_dir_all(main.join("src")).unwrap();
        let worktree = dir.path().join("side");
        let git_dir = main.join(".git/worktrees/side");
        add_worktree(&main.join(".git"), &worktree, &git_dir.display().to_string());
        fs::create_dir_all(worktree.join("src/deep")).unwrap();
        assert_eq!(main_checkout(&main), Some(main.clone()));
        assert_eq!(main_checkout(&main.join("src")), Some(main.clone()));
        assert_eq!(main_checkout(&worktree), Some(main.clone()));
        assert_eq!(main_checkout(&worktree.join("src/deep")), Some(main.clone()));
        let relative = dir.path().join("relative");
        add_worktree(&main.join(".git"), &relative, "../main/.git/worktrees/side");
        assert_eq!(main_checkout(&relative), Some(main.clone()));
    }

    #[test]
    fn a_submodule_is_its_own_repository_and_a_bare_one_has_no_main_checkout() {
        let dir = TempDir::new();
        let outer = dir.path().join("outer");
        let module_git = outer.join(".git/modules/lib");
        fs::create_dir_all(&module_git).unwrap();
        let module = outer.join("lib");
        write(&module.join(".git"), "gitdir: ../.git/modules/lib\n");
        assert_eq!(main_checkout(&module), Some(module.clone()));
        let bare = dir.path().join("project.git");
        fs::create_dir_all(&bare).unwrap();
        let worktree = dir.path().join("bare-side");
        add_worktree(&bare, &worktree, &bare.join("worktrees/side").display().to_string());
        assert_eq!(main_checkout(&worktree), None);
        let broken = dir.path().join("broken");
        write(&broken.join(".git"), "gitdir: /no/such/folder\n");
        assert_eq!(main_checkout(&broken), None);
        assert_eq!(main_checkout(&dir.path().join("missing")), None);
    }

    #[test]
    fn outside_git_there_is_no_main_checkout() {
        let dir = TempDir::new();
        let plain = dir.path().join("plain");
        fs::create_dir_all(&plain).unwrap();
        assert_eq!(main_checkout(&plain), None);
    }

    #[test]
    fn the_lock_is_held_until_dropped_and_taken_over_when_stale() {
        let dir = TempDir::new();
        let main = dir.path();
        let first = try_lock(main).unwrap();
        assert!(first.is_some());
        assert!(state_dir(main).join(".gitignore").exists());
        assert!(try_lock(main).unwrap().is_none());
        drop(first);
        let second = try_lock(main).unwrap();
        assert!(second.is_some());
        std::mem::forget(second);
        assert!(try_lock(main).unwrap().is_none());
        let path = state_dir(main).join(LOCK_FILE);
        let older = SystemTime::now() - Duration::from_secs(31);
        File::options().write(true).open(&path).unwrap().set_modified(older).unwrap();
        let taken_over = try_lock(main).unwrap();
        assert!(taken_over.is_some());
        drop(taken_over);
        assert!(!path.exists());
    }
}
