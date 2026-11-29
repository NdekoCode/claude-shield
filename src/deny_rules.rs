//! Deny rules in a checkout's `.claude/settings.local.json`, the file where Claude Code reads the
//! person's own `permissions.deny` for that folder. claude-shield records each name it adds in the
//! repository's pruning state before it writes the file, and only ever removes names it recorded,
//! so the entries the person wrote stay as they are. It refuses a file it cannot change safely: one
//! that does not hold a JSON object, one git tracks (a rule there would reach everyone who clones
//! the repository), and one that is a symlink or lies past a symlink leading out of the checkout.

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::error::Result;
use crate::jsonio::{read_json, read_json_exact, write_json_atomic};
use crate::prune::{self, ProposedRule, PruneState};
use crate::{fail, memory, paths, project, strings, system};

const SETTINGS_FOLDER: &str = ".claude";
const SETTINGS_NAME: &str = "settings.local.json";
const INDEX_FILE: &str = "prune-repos.json";
const INDEX_KEY: &str = "repositories";

pub fn settings_file(checkout: &Path) -> PathBuf {
    checkout.join(SETTINGS_FOLDER).join(SETTINGS_NAME)
}

/// A checkout's settings file that passed the path guards, and its path from the checkout's root
/// with "/" separators, as git takes it.
struct Target {
    file: PathBuf,
    relative: String,
}

fn is_symlink(path: &Path) -> bool {
    let metadata = fs::symlink_metadata(path);
    metadata.is_ok_and(|metadata| metadata.file_type().is_symlink())
}

fn checked_target(checkout: &Path) -> Result<Target> {
    let file = settings_file(checkout);
    if is_symlink(&file) {
        fail!("{} is a symbolic link, so claude-shield leaves it alone.", file.display());
    }
    let real_checkout = system::realpath(checkout)?;
    let real_file = system::realpath(&file)?;
    let inside = system::relative_posix(&real_file, &real_checkout);
    let Ok(relative) = inside else {
        fail!(
            "{} leads out of {} through a symbolic link, so claude-shield leaves it alone.",
            file.display(),
            checkout.display()
        );
    };
    Ok(Target { file, relative })
}

/// A settings file's object; `exists` is false when there is no file.
struct Settings {
    exists: bool,
    fields: Map<String, Value>,
}

/// A blank file reads as an empty object. A number serde_json cannot keep exactly is refused like
/// invalid JSON, since writing the file back would change it.
fn read_settings(file: &Path) -> Result<Settings> {
    let bytes = match fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(Settings { exists: false, fields: Map::new() });
        }
        Err(error) => return Err(error.into()),
    };
    let blank = bytes.iter().all(u8::is_ascii_whitespace);
    if blank {
        return Ok(Settings { exists: true, fields: Map::new() });
    }
    let parsed = match read_json_exact(file, Value::Null) {
        Ok(parsed) => parsed,
        Err(error) if error.from_os => return Err(error),
        Err(error) => fail!("{} is not valid JSON, so claude-shield leaves it alone: {error}", file.display()),
    };
    let Value::Object(fields) = parsed else {
        fail!("{} does not hold a JSON object, so claude-shield leaves it alone.", file.display());
    };
    Ok(Settings { exists: true, fields })
}

/// The entries of `permissions.deny` as written. Refused when `permissions` is not an object or
/// `deny` is not a list, since claude-shield would have to replace what the person wrote.
fn deny_entries(file: &Path, fields: &Map<String, Value>) -> Result<Vec<Value>> {
    let Some(permissions) = fields.get("permissions") else {
        return Ok(Vec::new());
    };
    let Value::Object(permissions) = permissions else {
        fail!("\"permissions\" in {} is not an object, so claude-shield leaves the file alone.", file.display());
    };
    let Some(deny) = permissions.get("deny") else {
        return Ok(Vec::new());
    };
    let Value::Array(entries) = deny else {
        fail!("\"permissions.deny\" in {} is not a list, so claude-shield leaves the file alone.", file.display());
    };
    Ok(entries.clone())
}

fn entry_names(entries: &[Value]) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for entry in entries {
        if let Some(name) = entry.as_str() {
            names.insert(name.to_string());
        }
    }
    names
}

/// `permissions` and `deny` keep their place among the other keys; a missing one goes last.
fn set_deny(fields: &mut Map<String, Value>, entries: Vec<Value>) {
    let permissions = fields.entry("permissions").or_insert_with(|| Value::Object(Map::new()));
    if let Value::Object(permissions) = permissions {
        permissions.insert("deny".to_string(), Value::Array(entries));
    }
}

/// git prints the path when it tracks the file. A git that cannot answer counts as a refusal, so
/// claude-shield never writes a file that may be shared.
fn refuse_tracked(checkout: &Path, target: &Target) -> Result<()> {
    let listed = memory::run_git(checkout, &["ls-files", "--", &target.relative])?;
    let Some(listed) = listed else {
        fail!("git could not say whether it tracks {}, so claude-shield leaves it alone.", target.file.display());
    };
    let tracked = !strings::strip(&listed).is_empty();
    if tracked {
        fail!(
            "git tracks {}: a rule written there would reach everyone who clones the repository, so \
             claude-shield leaves it alone.",
            target.file.display()
        );
    }
    Ok(())
}

/// The common git folder's `info/exclude` holds the line, so every checkout of the repository
/// ignores the file.
fn exclude_from_git(checkout: &Path, target: &Target) -> Result<()> {
    let ignored = memory::run_git(checkout, &["check-ignore", "-q", "--", &target.relative])?;
    if ignored.is_some() {
        return Ok(());
    }
    let pattern = format!("/{}", target.relative);
    project::add_git_exclude(checkout, &pattern)?;
    Ok(())
}

fn file_key(target: &Target) -> String {
    target.file.to_string_lossy().to_string()
}

/// Records `names` under the settings file; returns those it did not hold yet.
fn record(state: &mut PruneState, key: &str, names: &[String]) -> Vec<String> {
    let written = state.applied.entry(key.to_string()).or_default();
    let mut fresh = Vec::new();
    for name in names {
        let inserted = written.insert(name.clone());
        if inserted {
            fresh.push(name.clone());
        }
    }
    fresh
}

fn unrecord(state: &mut PruneState, key: &str, names: &[String]) {
    let Some(written) = state.applied.get_mut(key) else {
        return;
    };
    for name in names {
        written.remove(name);
    }
    if written.is_empty() {
        state.applied.remove(key);
    }
}

/// Adds `rules` after the entries of `permissions.deny` in the checkout's settings file, and
/// returns the names it added. A name already there is neither added nor recorded: it stays the
/// person's. The added names go into `state.applied` and the state is saved before the file is
/// written, so a crash in between still leaves a record of them; a failed write takes the record
/// back. Every guard runs before anything is recorded.
pub fn apply(main: &Path, state: &mut PruneState, checkout: &Path, rules: &[String]) -> Result<Vec<String>> {
    let target = checked_target(checkout)?;
    let settings = read_settings(&target.file)?;
    let entries = deny_entries(&target.file, &settings.fields)?;
    let present = entry_names(&entries);
    let mut added: Vec<String> = Vec::new();
    for rule in rules {
        let listed = present.contains(rule);
        let repeated = added.contains(rule);
        if listed || repeated {
            continue;
        }
        added.push(rule.clone());
    }
    if added.is_empty() {
        return Ok(added);
    }
    refuse_tracked(checkout, &target)?;
    let key = file_key(&target);
    let fresh = record(state, &key, &added);
    prune::save(main, state)?;
    let written = write_added(checkout, &target, settings, entries, &added);
    if let Err(error) = written {
        unrecord(state, &key, &fresh);
        let _ = prune::save(main, state);
        return Err(error);
    }
    Ok(added)
}

fn write_added(checkout: &Path, target: &Target, settings: Settings, mut entries: Vec<Value>, added: &[String]) -> Result<()> {
    if !settings.exists {
        exclude_from_git(checkout, target)?;
    }
    for name in added {
        entries.push(Value::from(name.as_str()));
    }
    let mut fields = settings.fields;
    set_deny(&mut fields, entries);
    write_json_atomic(&target.file, &Value::Object(fields))
}

/// The name of a deny entry claude-shield may remove: asked for, and recorded as its own.
fn removable(entry: &Value, requested: &BTreeSet<String>, ours: &BTreeSet<String>) -> Option<String> {
    let name = entry.as_str()?;
    let asked = requested.contains(name);
    let recorded = ours.contains(name);
    let both = asked && recorded;
    if !both {
        return None;
    }
    Some(name.to_string())
}

/// Removes from the checkout's settings file each name of `requested` that claude-shield recorded
/// in any checkout of the repository: a desktop worktree starts with a copy of the main checkout's
/// file, rules included. A name claude-shield never recorded stays. Returns the names removed; a
/// missing file removes nothing. The state is left as it is: the caller forgets the names once every
/// file is clean.
pub fn restore(state: &PruneState, checkout: &Path, requested: &BTreeSet<String>) -> Result<Vec<String>> {
    let file = settings_file(checkout);
    let missing = fs::symlink_metadata(&file).is_err();
    if missing {
        return Ok(Vec::new());
    }
    let target = checked_target(checkout)?;
    let settings = read_settings(&target.file)?;
    let entries = deny_entries(&target.file, &settings.fields)?;
    let ours = prune::applied_rules(state);
    let mut remaining = Vec::new();
    let mut removed: Vec<String> = Vec::new();
    for entry in entries {
        let Some(name) = removable(&entry, requested, &ours) else {
            remaining.push(entry);
            continue;
        };
        if !removed.contains(&name) {
            removed.push(name);
        }
    }
    if removed.is_empty() {
        return Ok(removed);
    }
    refuse_tracked(checkout, &target)?;
    let mut fields = settings.fields;
    set_deny(&mut fields, remaining);
    write_json_atomic(&target.file, &Value::Object(fields))?;
    Ok(removed)
}

/// Drops the records of `names` from every settings file.
pub fn forget(state: &mut PruneState, names: &BTreeSet<String>) {
    for written in state.applied.values_mut() {
        written.retain(|name| !names.contains(name));
    }
    state.applied.retain(|_, written| !written.is_empty());
}

/// The main checkout, then every other checkout `git worktree list --porcelain` names that still
/// exists. Only the main checkout when git cannot answer.
pub fn checkouts(main: &Path) -> Result<Vec<PathBuf>> {
    let mut found = vec![main.to_path_buf()];
    let listing = memory::run_git(main, &["worktree", "list", "--porcelain"])?;
    let listing = listing.unwrap_or_default();
    for line in strings::splitlines(&listing) {
        let Some(path) = line.strip_prefix("worktree ") else {
            continue;
        };
        let folder = Path::new(path);
        if !system::is_dir(folder) {
            continue;
        }
        let resolved = system::realpath(folder)?;
        if !found.contains(&resolved) {
            found.push(resolved);
        }
    }
    Ok(found)
}

/// The deny entries of a checkout's settings file; none when it cannot be read.
fn denied_in(checkout: &Path) -> BTreeSet<String> {
    let file = settings_file(checkout);
    let Ok(settings) = read_settings(&file) else {
        return BTreeSet::new();
    };
    let Ok(entries) = deny_entries(&file, &settings.fields) else {
        return BTreeSet::new();
    };
    entry_names(&entries)
}

/// The repository's proposal: `prune::proposal`, less each rule that a deny entry of these
/// checkouts' settings files already covers, such as one the person wrote by hand.
pub fn open_proposal(state: &PruneState, protect: &[String], checkouts: &[&Path]) -> Vec<ProposedRule> {
    let mut denied = BTreeSet::new();
    for checkout in checkouts {
        let entries = denied_in(checkout);
        denied.extend(entries);
    }
    let proposal = prune::proposal(state, protect);
    prune::without_denied(proposal, &denied)
}

/// What a write or a restore did: the rules it wrote or gave back, the names changed in each
/// settings file, and why each refused file was refused.
#[derive(Debug, Default, PartialEq)]
pub struct Outcome {
    pub rules: BTreeSet<String>,
    pub changed: Vec<(PathBuf, Vec<String>)>,
    pub refused: Vec<String>,
}

/// Writes `rules` into the main checkout's settings file and, when `current` is another checkout,
/// into that one's too: the desktop app copies the main checkout's file only into the worktrees it
/// creates. The repository joins the index of `prune restore --all` before any file is written.
pub fn apply_everywhere(main: &Path, state: &mut PruneState, current: &Path, rules: &[String], index: &Path) -> Result<Outcome> {
    let mut outcome = Outcome::default();
    if rules.is_empty() {
        return Ok(outcome);
    }
    add_to_index(index, main)?;
    let mut targets = vec![main.to_path_buf()];
    let elsewhere = current != main;
    if elsewhere {
        targets.push(current.to_path_buf());
    }
    for checkout in targets {
        let applied = apply(main, state, &checkout, rules);
        match applied {
            Ok(added) => {
                if added.is_empty() {
                    continue;
                }
                outcome.rules.extend(added.iter().cloned());
                outcome.changed.push((settings_file(&checkout), added));
            }
            Err(error) => outcome.refused.push(error.text),
        }
    }
    if state.applied.is_empty() {
        remove_from_index(index, main)?;
    }
    Ok(outcome)
}

/// Gives back the names of `requested` that claude-shield wrote, in the settings file of every
/// checkout of the repository and of `current`. Once every file is clean the names are forgotten;
/// a refused file keeps them all recorded, so the same command finishes the job once the person
/// fixes that file. With `keep`, they are never proposed again. Saves the state, and takes the
/// repository out of the index once claude-shield holds no rule there.
pub fn restore_everywhere(
    main: &Path,
    state: &mut PruneState,
    current: Option<&Path>,
    requested: &BTreeSet<String>,
    keep: bool,
    index: &Path,
) -> Result<Outcome> {
    let mut targets = checkouts(main)?;
    if let Some(current) = current {
        let listed = targets.iter().any(|checkout| checkout == current);
        if !listed {
            targets.push(current.to_path_buf());
        }
    }
    let ours = prune::applied_rules(state);
    let given_back: BTreeSet<String> = requested.intersection(&ours).cloned().collect();
    let mut outcome = Outcome { rules: given_back.clone(), ..Outcome::default() };
    for checkout in &targets {
        let restored = restore(state, checkout, &given_back);
        match restored {
            Ok(removed) => {
                if removed.is_empty() {
                    continue;
                }
                outcome.changed.push((settings_file(checkout), removed));
            }
            Err(error) => outcome.refused.push(error.text),
        }
    }
    if keep {
        state.kept.extend(given_back.iter().cloned());
    }
    let all_clean = outcome.refused.is_empty();
    if all_clean {
        forget(state, &given_back);
    }
    prune::save(main, state)?;
    if state.applied.is_empty() {
        remove_from_index(index, main)?;
    }
    Ok(outcome)
}

/// `~/.claude-shield/prune-repos.json`: the main checkouts of the repositories where claude-shield
/// holds rules, so `prune restore --all` finds them from anywhere.
pub fn index_path() -> PathBuf {
    paths::shield_home().join(INDEX_FILE)
}

/// The repositories of the index, oldest first; none before the first write.
pub fn indexed(index: &Path) -> Result<Vec<PathBuf>> {
    let value = read_json(index, json!({}))?;
    let mut found = Vec::new();
    let Some(Value::Array(items)) = value.get(INDEX_KEY) else {
        return Ok(found);
    };
    for item in items {
        if let Some(text) = item.as_str() {
            found.push(PathBuf::from(text));
        }
    }
    Ok(found)
}

fn write_index(index: &Path, repositories: &[PathBuf]) -> Result<()> {
    let mut items = Vec::new();
    for repository in repositories {
        let text = repository.to_string_lossy();
        items.push(Value::from(text.as_ref()));
    }
    let mut fields = Map::new();
    fields.insert(INDEX_KEY.to_string(), Value::Array(items));
    write_json_atomic(index, &Value::Object(fields))
}

pub fn add_to_index(index: &Path, main: &Path) -> Result<()> {
    let mut repositories = indexed(index)?;
    let listed = repositories.iter().any(|repository| repository == main);
    if listed {
        return Ok(());
    }
    repositories.push(main.to_path_buf());
    write_index(index, &repositories)
}

pub fn remove_from_index(index: &Path, main: &Path) -> Result<()> {
    let mut repositories = indexed(index)?;
    let before = repositories.len();
    repositories.retain(|repository| repository != main);
    let unchanged = repositories.len() == before;
    if unchanged {
        return Ok(());
    }
    write_index(index, &repositories)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::process::Command;

    const PERSON: &str = r#"{
  "model": "sonnet",
  "permissions": {"allow": ["Bash(make test)"], "deny": ["mcp__person__tool", "mcp__alpha"], "ask": []},
  "env": {"A": "1"}
}"#;

    fn git(folder: &Path, args: &[&str]) -> String {
        let output = Command::new("git").arg("-C").arg(folder).args(args).output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "git {args:?}: {stderr}");
        String::from_utf8(output.stdout).unwrap()
    }

    /// A committed repository whose git reads no ignore file of this machine.
    fn repo(parent: &Path, name: &str) -> PathBuf {
        let folder = parent.join(name);
        fs::create_dir_all(&folder).unwrap();
        git(&folder, &["init", "-q"]);
        let no_excludes = parent.join("no-excludes").display().to_string();
        let settings = [
            ("user.email", "test@example.com"),
            ("user.name", "Test"),
            ("commit.gpgsign", "false"),
            ("core.excludesFile", no_excludes.as_str()),
        ];
        for (key, value) in settings {
            git(&folder, &["config", key, value]);
        }
        fs::write(folder.join("README.md"), "demo\n").unwrap();
        git(&folder, &["add", "-A"]);
        git(&folder, &["commit", "-q", "-m", "init"]);
        folder
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn names(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    fn name_set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    fn read_value(file: &Path) -> Value {
        let text = fs::read_to_string(file).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    fn deny_of(file: &Path) -> Vec<String> {
        let value = read_value(file);
        let entries = value.pointer("/permissions/deny").and_then(Value::as_array);
        let entries = entries.cloned().unwrap_or_default();
        let mut found = Vec::new();
        for entry in entries {
            let name = entry.as_str().unwrap();
            found.push(name.to_string());
        }
        found
    }

    fn status(folder: &Path) -> String {
        git(folder, &["status", "--porcelain", "--untracked-files=all"])
    }

    fn exclude_text(main: &Path) -> String {
        let path = main.join(".git").join("info").join("exclude");
        fs::read_to_string(path).unwrap_or_default()
    }

    /// Each refusal leaves the file as it was and records nothing.
    #[track_caller]
    fn assert_refused(main: &Path, file_text: Option<&str>, why: &str) {
        let mut state = PruneState::default();
        let rules = names(&["mcp__beta__archive"]);
        let error = apply(main, &mut state, main, &rules).unwrap_err();
        assert!(error.to_string().contains(why), "{error}");
        assert_eq!(state, PruneState::default());
        assert!(!prune::state_path(main).exists());
        let file = settings_file(main);
        let now = fs::read_to_string(&file).ok();
        assert_eq!(now.as_deref(), file_text, "{}", file.display());
    }

    #[test]
    fn deny_rules_keep_what_the_person_wrote() {
        let dir = TempDir::new();
        let main = repo(dir.path(), "main");
        let file = settings_file(&main);
        write(&file, PERSON);
        let mut state = PruneState::default();
        let rules = names(&["mcp__alpha", "mcp__beta__archive", "mcp__delta"]);
        let added = apply(&main, &mut state, &main, &rules).unwrap();
        assert_eq!(added, names(&["mcp__beta__archive", "mcp__delta"]));
        let written = read_value(&file);
        let keys: Vec<&String> = written.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["model", "permissions", "env"]);
        let permission_keys: Vec<&String> = written["permissions"].as_object().unwrap().keys().collect();
        assert_eq!(permission_keys, ["allow", "deny", "ask"]);
        assert_eq!(written["permissions"]["allow"], json!(["Bash(make test)"]));
        assert_eq!(written["env"], json!({"A": "1"}));
        let all = ["mcp__person__tool", "mcp__alpha", "mcp__beta__archive", "mcp__delta"];
        assert_eq!(deny_of(&file), names(&all));
        let key = file.to_string_lossy().to_string();
        assert_eq!(state.applied[&key], name_set(&["mcp__beta__archive", "mcp__delta"]));
        assert_eq!(prune::load(&main).unwrap(), state);
        assert!(apply(&main, &mut state, &main, &rules).unwrap().is_empty());

        let asked = name_set(&["mcp__alpha", "mcp__person__tool", "mcp__delta"]);
        let removed = restore(&state, &main, &asked).unwrap();
        assert_eq!(removed, names(&["mcp__delta"]));
        assert_eq!(deny_of(&file), names(&all[..3]));
        let written = read_value(&file);
        assert_eq!(written["permissions"]["allow"], json!(["Bash(make test)"]));
        let missing = repo(dir.path(), "missing");
        assert!(restore(&state, &missing, &asked).unwrap().is_empty());

        let tracked = repo(dir.path(), "tracked");
        let tracked_text = "{\"permissions\": {}}\n";
        write(&settings_file(&tracked), tracked_text);
        git(&tracked, &["add", "-A"]);
        git(&tracked, &["commit", "-q", "-m", "settings"]);
        assert_refused(&tracked, Some(tracked_text), "git tracks");

        let linked = repo(dir.path(), "linked");
        let outside = dir.path().join("outside").join(".claude");
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, linked.join(".claude")).unwrap();
        assert_refused(&linked, None, "leads out of");
        assert!(!outside.join(SETTINGS_NAME).exists());

        let file_link = repo(dir.path(), "file-link");
        let elsewhere = dir.path().join("elsewhere.json");
        fs::write(&elsewhere, "{}\n").unwrap();
        fs::create_dir_all(file_link.join(".claude")).unwrap();
        symlink(&elsewhere, settings_file(&file_link)).unwrap();
        assert_refused(&file_link, Some("{}\n"), "is a symbolic link");

        let odd_files = [
            ("list", "[1, 2]\n", "does not hold a JSON object"),
            ("broken", "{not json", "is not valid JSON"),
            ("odd-permissions", "{\"permissions\": \"all\"}\n", "is not an object"),
            ("odd-deny", "{\"permissions\": {\"deny\": \"mcp__x\"}}\n", "is not a list"),
        ];
        for (name, text, why) in odd_files {
            let folder = repo(dir.path(), name);
            write(&settings_file(&folder), text);
            assert_refused(&folder, Some(text), why);
        }

        let blank = repo(dir.path(), "blank");
        write(&settings_file(&blank), "\n");
        let mut blank_state = PruneState::default();
        apply(&blank, &mut blank_state, &blank, &rules).unwrap();
        assert_eq!(deny_of(&settings_file(&blank)), rules);

        let fresh = repo(dir.path(), "fresh");
        let mut fresh_state = PruneState::default();
        apply(&fresh, &mut fresh_state, &fresh, &rules).unwrap();
        assert_eq!(deny_of(&settings_file(&fresh)), rules);
        assert_eq!(status(&fresh), "");
        let excluded = exclude_text(&fresh);
        let has_line = excluded.lines().any(|line| line == "/.claude/settings.local.json");
        assert!(has_line, "{excluded}");

        let ignored = repo(dir.path(), "ignored");
        fs::write(ignored.join(".gitignore"), ".claude/\n").unwrap();
        git(&ignored, &["add", "-A"]);
        git(&ignored, &["commit", "-q", "-m", "ignore"]);
        let mut ignored_state = PruneState::default();
        apply(&ignored, &mut ignored_state, &ignored, &rules).unwrap();
        assert_eq!(status(&ignored), "");
        assert!(!exclude_text(&ignored).contains("settings.local.json"));
    }

    #[test]
    fn a_failed_write_takes_its_record_back() {
        let dir = TempDir::new();
        let main = repo(dir.path(), "main");
        let folder = main.join(".claude");
        write(&settings_file(&main), "{}\n");
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o555)).unwrap();
        let mut state = PruneState::default();
        let rules = names(&["mcp__alpha"]);
        let result = apply(&main, &mut state, &main, &rules);
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(result.is_err());
        assert_eq!(state, PruneState::default());
        assert_eq!(prune::load(&main).unwrap(), PruneState::default());
        let left = fs::read_to_string(settings_file(&main)).unwrap();
        assert_eq!(left, "{}\n");
    }

    #[test]
    fn restore_reaches_every_checkout_and_forgets_once_all_are_clean() {
        let dir = TempDir::new();
        let main = repo(dir.path(), "main");
        let side = dir.path().join("side");
        git(&main, &["worktree", "add", "-q", "-b", "side", side.to_str().unwrap()]);
        let side = fs::canonicalize(&side).unwrap();
        assert_eq!(checkouts(&main).unwrap(), vec![main.clone(), side.clone()]);
        let index = dir.path().join("home").join(INDEX_FILE);
        let mut state = PruneState::default();
        let rules = names(&["mcp__alpha", "mcp__delta"]);
        let written = apply_everywhere(&main, &mut state, &main, &rules, &index).unwrap();
        assert_eq!(written.rules, name_set(&["mcp__alpha", "mcp__delta"]));
        assert!(written.refused.is_empty());
        assert_eq!(indexed(&index).unwrap(), vec![main.clone()]);
        // The desktop app copies the main checkout's file into each worktree it creates.
        let main_file = settings_file(&main);
        let side_file = settings_file(&side);
        write(&side_file, "[\"not an object\"]\n");
        let all = prune::applied_rules(&state);

        let refused = restore_everywhere(&main, &mut state, None, &all, true, &index).unwrap();
        assert_eq!(refused.refused.len(), 1, "{refused:?}");
        assert_eq!(deny_of(&main_file), Vec::<String>::new());
        assert_eq!(prune::applied_rules(&state), all);
        assert_eq!(indexed(&index).unwrap(), vec![main.clone()]);

        write(&side_file, r#"{"permissions": {"deny": ["mcp__alpha", "mcp__person", "mcp__delta"]}}"#);
        let restored = restore_everywhere(&main, &mut state, Some(&side), &all, true, &index).unwrap();
        assert!(restored.refused.is_empty(), "{restored:?}");
        assert_eq!(restored.changed, vec![(side_file.clone(), names(&["mcp__alpha", "mcp__delta"]))]);
        assert_eq!(deny_of(&side_file), names(&["mcp__person"]));
        assert!(state.applied.is_empty());
        assert_eq!(state.kept, all);
        assert_eq!(prune::load(&main).unwrap(), state);
        assert!(indexed(&index).unwrap().is_empty());
    }

    #[test]
    fn the_index_lists_each_repository_once() {
        let dir = TempDir::new();
        let index = dir.path().join(INDEX_FILE);
        assert!(indexed(&index).unwrap().is_empty());
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        for repository in [&first, &second, &first] {
            add_to_index(&index, repository).unwrap();
        }
        assert_eq!(indexed(&index).unwrap(), vec![first.clone(), second.clone()]);
        remove_from_index(&index, &first).unwrap();
        assert_eq!(indexed(&index).unwrap(), vec![second]);
        fs::write(&index, "{not json").unwrap();
        assert!(add_to_index(&index, &first).is_err());
    }
}
