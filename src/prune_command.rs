//! `claude-shield prune`: what tool pruning hides and proposes in the current repository.
//! `prune apply` hides the proposal now, `prune restore` gives hidden tools back, and
//! `prune restore --all` does it in every repository claude-shield wrote rules in. While
//! TokenEconomizer is on, only the restores work: they never read Claude Code's settings, so a
//! broken settings file cannot keep tools hidden.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::deny_rules::{self, Outcome};
use crate::error::Result;
use crate::orchestrator::EXIT_ERROR;
use crate::prune::{self, Mode, Pass, ProposedRule, PruneState, Settings};
use crate::{config, fail, paths, project, repository, system};

const USAGE_ERROR: i32 = 2;

/// Runs `claude-shield prune [apply | restore [rule...]] [--all]` from `cwd`.
pub fn run(cwd: &Path, words: &[String], all: bool) -> Result<i32> {
    let action = words.first().map(String::as_str);
    let rest = words.get(1..).unwrap_or_default();
    match action {
        None if all => usage("--all only goes with `restore`."),
        None => status(cwd),
        Some("apply") if all => usage("--all only goes with `restore`."),
        Some("apply") if !rest.is_empty() => usage("`apply` takes no rule names: it hides the whole proposal."),
        Some("apply") => apply(cwd),
        Some("restore") if all && !rest.is_empty() => usage("name rules or use --all, not both."),
        Some("restore") if all => restore_all(),
        Some("restore") => restore(cwd, rest),
        Some(other) => usage(&format!("choose `apply` or `restore`, or nothing to see the status, not `{other}`.")),
    }
}

fn usage(message: &str) -> Result<i32> {
    eprintln!("claude-shield prune: {message}");
    Ok(USAGE_ERROR)
}

/// The main checkout of the repository that holds the current folder, and the checkout itself.
struct Place {
    main: PathBuf,
    current: PathBuf,
}

impl Place {
    fn checkouts(&self) -> [&Path; 2] {
        [self.main.as_path(), self.current.as_path()]
    }
}

/// None, with the reason printed, outside a repository or in one at the home folder, whose state
/// folder would be ~/.claude-shield itself.
fn place(cwd: &Path) -> Result<Option<Place>> {
    let main = repository::main_checkout(cwd);
    let current = project::find_git_root(cwd)?;
    let (Some(main), Some(current)) = (main, current) else {
        let shown = system::realpath(cwd)?;
        println!(
            "Result: stopped. {} is not in a git repository. Tool pruning works per repository: cd into \
             one first. `claude-shield prune restore --all` works from anywhere.",
            shown.display()
        );
        return Ok(None);
    };
    if !project::is_initializable(&main)? {
        println!(
            "Result: stopped. {} is your home folder or the file system root: claude-shield keeps no tool \
             pruning state there.",
            main.display()
        );
        return Ok(None);
    }
    Ok(Some(Place { main, current }))
}

fn locked(main: &Path) -> Result<Pass> {
    let pass = prune::open(main, repository::COMMAND_LOCK_WAIT)?;
    let Some(pass) = pass else {
        fail!(
            "another claude-shield is updating the tool pruning state of {}. Run the same command again \
             in a moment.",
            main.display()
        );
    };
    Ok(pass)
}

fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Off => "off",
        Mode::Propose => "propose",
        Mode::Auto => "auto",
    }
}

fn total_tokens(proposal: &[ProposedRule]) -> u64 {
    let mut total = 0;
    for rule in proposal {
        total += rule.tokens;
    }
    total
}

fn status_text(main: &Path, settings: &Settings, state: &PruneState, proposal: &[ProposedRule]) -> String {
    let mode = mode_name(settings.mode);
    let shown = paths::tilde(main);
    let heading = format!("Tool pruning in {shown} (prune.mode: {mode}).");
    let mut lines = vec![heading];
    let hidden = prune::applied_rules(state);
    if hidden.is_empty() {
        lines.push("Hidden: none.".to_string());
    } else {
        lines.push(format!("Hidden by claude-shield ({}):", hidden.len()));
        for rule in &hidden {
            lines.push(format!("  {rule}"));
        }
    }
    if proposal.is_empty() {
        lines.push(format!(
            "Proposed: none. A tool is proposed once it sat unused here over {} prompts in {} sessions, or over \
             {} sessions.",
            prune::MIN_PROMPTS,
            prune::MIN_SESSIONS_FOR_PROMPTS,
            prune::ENOUGH_SESSIONS
        ));
    } else {
        let total = total_tokens(proposal);
        lines.push(format!("Proposed ({}), about {total} tokens on every request:", proposal.len()));
        for rule in proposal {
            lines.push(format!(
                "  {}: {} tokens, unused in {} sessions over {} prompts",
                rule.rule, rule.tokens, rule.sessions, rule.prompts
            ));
        }
        lines.push("Next: hide them from the next session on with `claude-shield prune apply`.".to_string());
    }
    if !hidden.is_empty() {
        lines.push(
            "Get hidden tools back with `claude-shield prune restore`, or one of them with \
             `claude-shield prune restore <rule>`."
                .to_string(),
        );
    }
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

fn status(cwd: &Path) -> Result<i32> {
    if let Some(line) = prune::stepped_aside_line()? {
        println!("{line}");
        return Ok(0);
    }
    let Some(place) = place(cwd)? else {
        return Ok(EXIT_ERROR);
    };
    let config = config::load_config()?;
    let settings = prune::settings(&config);
    let state = prune::load(&place.main)?;
    let proposal = deny_rules::open_proposal(&state, &settings.protect, &place.checkouts());
    let text = status_text(&place.main, &settings, &state, &proposal);
    print!("{text}");
    Ok(0)
}

fn file_list(outcome: &Outcome) -> String {
    let mut files = Vec::new();
    for (file, _) in &outcome.changed {
        files.push(paths::tilde(file));
    }
    files.join(", ")
}

fn refusal_lines(outcome: &Outcome, lines: &mut Vec<String>) {
    for refusal in &outcome.refused {
        lines.push(format!("Refused: {refusal}"));
    }
}

fn exit_code(outcome: &Outcome) -> i32 {
    if outcome.refused.is_empty() {
        return 0;
    }
    EXIT_ERROR
}

fn applied_text(outcome: &Outcome) -> String {
    let mut lines = Vec::new();
    if outcome.rules.is_empty() {
        lines.push("Result: nothing written.".to_string());
    } else {
        lines.push("Hidden from the next session on:".to_string());
        for rule in &outcome.rules {
            lines.push(format!("  {rule}"));
        }
        lines.push(format!("Written in {}.", file_list(outcome)));
    }
    refusal_lines(outcome, &mut lines);
    if !outcome.rules.is_empty() {
        lines.push(
            "Next: if a task needs one of them, give it back with `claude-shield prune restore <rule>`, or all \
             of them with `claude-shield prune restore`."
                .to_string(),
        );
    }
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

fn apply(cwd: &Path) -> Result<i32> {
    if let Some(line) = prune::stepped_aside_line()? {
        println!("{line}");
        return Ok(0);
    }
    let Some(place) = place(cwd)? else {
        return Ok(EXIT_ERROR);
    };
    let config = config::load_config()?;
    let settings = prune::settings(&config);
    let mut pass = locked(&place.main)?;
    let proposal = deny_rules::open_proposal(&pass.state, &settings.protect, &place.checkouts());
    if proposal.is_empty() {
        println!("Result: nothing to hide yet. `claude-shield prune` says what claude-shield waits for.");
        return Ok(0);
    }
    let rules = prune::rule_names(&proposal);
    let index = deny_rules::index_path();
    let outcome = deny_rules::apply_everywhere(&place.main, &mut pass.state, &place.current, &rules, &index)?;
    let rest = deny_rules::open_proposal(&pass.state, &settings.protect, &place.checkouts());
    prune::update_pending(&mut pass.state, &rest, system::unix_time());
    prune::save(&place.main, &pass.state)?;
    print!("{}", applied_text(&outcome));
    Ok(exit_code(&outcome))
}

/// The lines of one repository's restore.
fn restored_lines(main: &Path, outcome: &Outcome) -> Vec<String> {
    let names: Vec<&str> = outcome.rules.iter().map(String::as_str).collect();
    let listed = names.join(", ");
    let shown = paths::tilde(main);
    let heading = format!("Given back in {shown}: {listed}.");
    let mut lines = vec![heading];
    if !outcome.changed.is_empty() {
        lines.push(format!("Removed from {}.", file_list(outcome)));
    }
    refusal_lines(outcome, &mut lines);
    if outcome.refused.is_empty() {
        lines.push(
            "Claude Code loads these tools again from the next session on, and claude-shield will not propose them \
             again in this repository."
                .to_string(),
        );
    } else {
        lines.push("These rules stay recorded: fix the file above, then run the same command again.".to_string());
    }
    lines
}

fn print_lines(lines: &[String]) {
    for line in lines {
        println!("{line}");
    }
}

fn restore(cwd: &Path, names: &[String]) -> Result<i32> {
    let Some(place) = place(cwd)? else {
        return Ok(EXIT_ERROR);
    };
    let mut pass = locked(&place.main)?;
    let ours = prune::applied_rules(&pass.state);
    let mut requested = ours.clone();
    if !names.is_empty() {
        requested = names.iter().cloned().collect();
    }
    let mut lines = Vec::new();
    for name in requested.difference(&ours) {
        lines.push(format!("claude-shield did not write {name} here, so it leaves it alone."));
    }
    let given_back: BTreeSet<&String> = requested.intersection(&ours).collect();
    if given_back.is_empty() {
        lines.push(format!("Result: claude-shield hides no such tool in {}.", paths::tilde(&place.main)));
        print_lines(&lines);
        let named = !names.is_empty();
        if named {
            return Ok(EXIT_ERROR);
        }
        return Ok(0);
    }
    let index = deny_rules::index_path();
    let outcome = deny_rules::restore_everywhere(&place.main, &mut pass.state, Some(&place.current), &requested, true, &index)?;
    lines.extend(restored_lines(&place.main, &outcome));
    print_lines(&lines);
    Ok(exit_code(&outcome))
}

/// Restores every rule of one indexed repository. A repository whose main checkout is gone took its
/// rules with it, and leaves the index.
fn restore_repository(main: &Path, index: &Path) -> Result<(Vec<String>, i32)> {
    if !system::is_dir(main) {
        deny_rules::remove_from_index(index, main)?;
        let line = format!("{}: gone, nothing to give back.", paths::tilde(main));
        return Ok((vec![line], 0));
    }
    let mut pass = locked(main)?;
    let ours = prune::applied_rules(&pass.state);
    if ours.is_empty() {
        deny_rules::remove_from_index(index, main)?;
        let line = format!("{}: nothing hidden.", paths::tilde(main));
        return Ok((vec![line], 0));
    }
    let outcome = deny_rules::restore_everywhere(main, &mut pass.state, None, &ours, true, index)?;
    let lines = restored_lines(main, &outcome);
    Ok((lines, exit_code(&outcome)))
}

/// Works from any folder: the index names the repositories.
fn restore_all() -> Result<i32> {
    let index = deny_rules::index_path();
    let repositories = deny_rules::indexed(&index)?;
    if repositories.is_empty() {
        println!("Result: claude-shield hides no tool in any repository.");
        return Ok(0);
    }
    let mut code = 0;
    for main in repositories {
        let restored = restore_repository(&main, &index);
        match restored {
            Ok((lines, repository_code)) => {
                print_lines(&lines);
                code = code.max(repository_code);
            }
            Err(error) => {
                println!("Result: stopped in {}. {error}", paths::tilde(&main));
                code = EXIT_ERROR;
            }
        }
    }
    Ok(code)
}
