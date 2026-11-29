//! `claude-shield facts`: the command facts learned in the current repository, numbered, and
//! `facts forget <number>`, which drops one for good. Both step aside while TokenEconomizer is on.

use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::facts::{self, FactsState};
use crate::orchestrator::EXIT_ERROR;
use crate::{config, fail, paths, project, prune, repository, system};

const USAGE_ERROR: i32 = 2;

/// Runs `claude-shield facts [forget <number>]` from `cwd`.
pub fn run(cwd: &Path, words: &[String]) -> Result<i32> {
    let action = words.first().map(String::as_str);
    let rest = words.get(1..).unwrap_or_default();
    match action {
        None => list(cwd),
        Some("forget") => forget_from_words(cwd, rest),
        Some(other) => usage(&format!("choose `forget <number>`, or nothing to list the facts, not `{other}`.")),
    }
}

fn usage(message: &str) -> Result<i32> {
    eprintln!("claude-shield facts: {message}");
    Ok(USAGE_ERROR)
}

fn forget_from_words(cwd: &Path, words: &[String]) -> Result<i32> {
    let [number] = words else {
        return usage("`forget` takes one fact number, as `claude-shield facts` shows it.");
    };
    let Ok(number) = number.parse::<usize>() else {
        return usage(&format!("`{number}` is not a fact number."));
    };
    forget(cwd, number)
}

/// The main checkout of the repository that holds `cwd`. None, with the reason printed, outside a
/// repository or in one at the home folder, whose state folder would be ~/.claude-shield itself.
fn main_checkout(cwd: &Path) -> Result<Option<PathBuf>> {
    let Some(main) = repository::main_checkout(cwd) else {
        let shown = system::realpath(cwd)?;
        println!(
            "Result: stopped. {} is not in a git repository. Command facts are learned per repository: cd into \
             one first.",
            shown.display()
        );
        return Ok(None);
    };
    if !project::is_initializable(&main)? {
        println!(
            "Result: stopped. {} is your home folder or the file system root: claude-shield keeps no command \
             facts there.",
            main.display()
        );
        return Ok(None);
    }
    Ok(Some(main))
}

fn list_text(main: &Path, state: &FactsState, enabled: bool) -> String {
    let shown = paths::tilde(main);
    let mut lines = Vec::new();
    if state.active.is_empty() {
        lines.push(format!(
            "No command facts in {shown} yet. A fact is learned once 3 sessions here show the same repair: a \
             command fails because its program or a module is missing, then another spelling of it works."
        ));
    } else {
        lines.push(format!("Command facts learned in {shown}:"));
        for (place, fact) in state.active.iter().enumerate() {
            let number = place + 1;
            lines.push(format!("{number}. {}", fact.text()));
        }
        lines.push(
            "Each session here gets the first ones at start. Drop one for good with `claude-shield facts forget \
             <number>`."
                .to_string(),
        );
    }
    if !enabled {
        lines.push("facts.enabled is false in the config: sessions get none of them, and nothing new is learned.".to_string());
    }
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

fn list(cwd: &Path) -> Result<i32> {
    if let Some(line) = prune::stepped_aside_line()? {
        println!("{line}");
        return Ok(0);
    }
    let Some(main) = main_checkout(cwd)? else {
        return Ok(EXIT_ERROR);
    };
    let config = config::load_config()?;
    let enabled = facts::enabled(&config);
    let state = facts::load(&main)?;
    print!("{}", list_text(&main, &state, enabled));
    Ok(0)
}

fn has_fact(state: &FactsState, number: usize) -> bool {
    let Some(place) = number.checked_sub(1) else {
        return false;
    };
    place < state.active.len()
}

fn print_no_such_fact(main: &Path, number: usize) {
    let shown = paths::tilde(main);
    println!("Result: no fact {number} in {shown}. `claude-shield facts` lists them.");
}

/// Checks the number before taking the lock, which would create the state folder.
fn forget(cwd: &Path, number: usize) -> Result<i32> {
    if let Some(line) = prune::stepped_aside_line()? {
        println!("{line}");
        return Ok(0);
    }
    let Some(main) = main_checkout(cwd)? else {
        return Ok(EXIT_ERROR);
    };
    let known = facts::load(&main)?;
    if !has_fact(&known, number) {
        print_no_such_fact(&main, number);
        return Ok(EXIT_ERROR);
    }
    let lock = repository::lock_within(&main, repository::COMMAND_LOCK_WAIT)?;
    let Some(_lock) = lock else {
        fail!(
            "another claude-shield is updating the command facts of {}. Run the same command again in a moment.",
            main.display()
        );
    };
    let mut state = facts::load(&main)?;
    let Some(fact) = facts::forget(&mut state, number) else {
        print_no_such_fact(&main, number);
        return Ok(EXIT_ERROR);
    };
    facts::save(&main, &state)?;
    let shown = paths::tilde(&main);
    println!("Forgotten for good in {shown}: {}", fact.text());
    println!("claude-shield will not learn it again in this repository.");
    Ok(0)
}
