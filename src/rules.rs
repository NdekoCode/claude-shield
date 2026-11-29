use serde_json::Value;

use crate::error::Result;
use crate::fail;
use crate::numeric::{self, Num};
use crate::prune::ProposedRule;
use crate::{json_value, strings};

const SESSION_RULES: &str = include_str!("../templates/rules/session-rules.md");

const NUMBER_WORDS: [&str; 9] = ["two", "three", "four", "five", "six", "seven", "eight", "nine", "ten"];

/// What every run session is told, whether or not the owner answers its questions.
macro_rules! run_session_rules {
    () => {
        concat!(
            "Decide reversible choices yourself. Never do what cannot be undone (push, delete data, pay, ",
            "write to anyone): list it under \"## Needs you\" in .claude-shield/HANDOFF.md and end your turn. ",
            "When claude-shield reports a large context or a used-up budget, finish the current step, ",
            "use the shield-handoff skill, then end your turn at once: the run restarts you from the handoff."
        )
    };
}

const HEADLESS_NOTE: &str = concat!(
    "This is a headless claude-shield run: nobody reads your questions until the run ends. ",
    run_session_rules!()
);

/// Without it Claude never asks: its rules would say nobody reads the questions.
const LIVE_NOTE: &str = concat!(
    "This claude-shield run shows on the owner's terminal, and the owner answers AskUserQuestion live: ",
    "when a choice is the owner's to make, ask it there with its options and go on with the answer. ",
    run_session_rules!()
);

const COMPACT_INSTRUCTIONS: &str = concat!(
    "Write the summary as a handoff for a new you who remembers nothing: ",
    "the goal; what is done and how it was checked; what was decided and why; ",
    "what did not work, so nobody tries it again; the files touched; the exact next step. ",
    "Mark anything that was believed but not checked."
);

/// For conversations only: a run has its own reviews, and each advisor call sends the whole
/// conversation to another model.
const ADVISOR_RULE: &str = "Consult the advisor";

/// The starts of the rules that Cowork has no use for: the advisor, the CLI's slash commands, and
/// the context and loop reports that only the claude-shield program sends (the Cowork plugin ships
/// text, no program).
const COWORK_DROPPED_RULES: [&str; 4] = [
    ADVISOR_RULE,
    "Before a commit, suggest /code-review",
    "When claude-shield reports a large context",
    "When claude-shield reports a loop",
];

/// What replaces the loop report in Cowork, where nothing counts the failed tries.
const COWORK_LOOP_RULE: &str = "After three failed tries at the same fix, stop and follow the shield-unstuck skill.";

pub fn session_rules(headless: bool) -> String {
    let text = strings::strip(SESSION_RULES);
    if !headless {
        return text.to_string();
    }
    let rules = without_rules(text, &[ADVISOR_RULE]);
    format!("{rules}\n{HEADLESS_NOTE}")
}

/// The rules of a run session whose questions the owner answers as they come.
pub fn live_session_rules() -> String {
    let text = strings::strip(SESSION_RULES);
    let rules = without_rules(text, &[ADVISOR_RULE]);
    format!("{rules}\n{LIVE_NOTE}")
}

pub fn cowork_rules() -> String {
    let text = strings::strip(SESSION_RULES);
    let kept = without_rules(text, &COWORK_DROPPED_RULES);
    let number = rule_count(&kept) + 1;
    format!("{kept}\n{number}. {COWORK_LOOP_RULE}")
}

fn without_rules(text: &str, dropped: &[&str]) -> String {
    let mut lines = Vec::new();
    let mut number = 0;
    for line in text.lines() {
        let Some(rule) = numbered_rule(line) else {
            lines.push(line.to_string());
            continue;
        };
        let is_dropped = dropped.iter().any(|start| rule.starts_with(start));
        if is_dropped {
            continue;
        }
        number += 1;
        lines.push(format!("{number}. {rule}"));
    }
    lines.join("\n")
}

fn rule_count(text: &str) -> usize {
    text.lines().filter(|line| numbered_rule(line).is_some()).count()
}

fn numbered_rule(line: &str) -> Option<&str> {
    let (start, rule) = line.split_once(". ")?;
    start.parse::<u32>().ok()?;
    Some(rule)
}

/// A count from 2 to 10 in words ("three" for 3 and for 3.0), digits for anything else.
fn times(count: Num) -> String {
    let word = count.integral().and_then(|int| {
        let index = usize::try_from(int - 2).ok()?;
        NUMBER_WORDS.get(index)
    });
    match word {
        Some(word) => word.to_string(),
        None => count.to_string(),
    }
}

pub fn unstuck_message(count: Num, what: &str, headless: bool) -> String {
    let times = times(count);
    let mut lines = vec![
        format!("claude-shield: {what}"),
        format!("Stop. You've tried this {times} times and it's not working."),
        "Don't write any more code.".to_string(),
        "Tell me what you think the problem is, in two lines.".to_string(),
        "List what you've tried, and why each one failed.".to_string(),
        "Give me three different ideas, not variations of the last one.".to_string(),
        "I'll pick one. Then go.".to_string(),
    ];
    if headless {
        let note = concat!(
            "Headless run: write all of this under \"## Blocked\" in .claude-shield/HANDOFF.md, ",
            "then end your turn. The user picks an idea from there."
        );
        lines.push(note.to_string());
    }
    lines.join("\n")
}

/// Tokens in thousands, rounded to the nearest and halves to the even one: "2k" for 1500 and 2500.
fn thousands(tokens: Num) -> String {
    let rounded = numeric::round_half_even(tokens.as_f64() / 1000.0);
    format!("{rounded}k")
}

/// The interactive choice: /compact keeps this task (the PreCompact hook writes the summary
/// as a handoff), /clear starts another one. No handoff before /clear: a fresh one would be
/// picked up by the next session, which is about something else.
const COMPACT_OR_CLEAR: &str = "to go on with this task, type /compact (the summary is written as a handoff); \
     to start another task, type /clear.";

/// " (69% of the 167k at which Claude Code compacts)" for 115k tokens and a point at 167k, or
/// " (past the 67k at which Claude Code compacts)" once the tokens reach the point.
fn point_share(tokens: i64, point: i64) -> String {
    let point_size = thousands(Num::Int(point));
    if tokens >= point {
        return format!(" (past the {point_size} at which Claude Code compacts)");
    }
    let share = (tokens * 100) as f64 / point as f64;
    let percent = numeric::round_half_even(share);
    format!(" ({percent}% of the {point_size} at which Claude Code compacts)")
}

/// Growth below this is left out of the context warning, where it would read "0k were added".
const SMALLEST_GROWTH_SHOWN: f64 = 1000.0;

/// `point` is where the session compacts, None when it has no fixed point; the text then gives
/// no share. Growth under 1k, as in a fresh session warned for its share, is left out.
pub fn context_message(level: i64, tokens: i64, point: Option<i64>, growth: Num, headless: bool) -> String {
    let size = thousands(Num::Int(tokens));
    let mut share = String::new();
    if let Some(point) = point {
        share = point_share(tokens, point);
    }
    let shows_growth = growth.as_f64() >= SMALLEST_GROWTH_SHOWN;
    let mut growth_clause = String::new();
    if shows_growth {
        let added = thousands(growth);
        growth_clause = format!("; {added} were added in this session");
    }
    let facts = format!("claude-shield: the context holds {size} tokens{share}{growth_clause}. Every turn re-reads all of it.");
    let action = if headless {
        "Finish the current step, use the shield-handoff skill, then end your turn.".to_string()
    } else if level >= 2 {
        format!("Do not start a new step. Tell the user now: {COMPACT_OR_CLEAR}")
    } else {
        format!("At the next clean break (never in the middle of an edit), tell the user: {COMPACT_OR_CLEAR}")
    };
    format!("{facts} {action}")
}

/// `calls` is the configured limit as read from JSON, printed as `text_of` prints it.
pub fn budget_message(calls: &Value) -> String {
    let calls = json_value::text_of(calls);
    format!(
        "claude-shield: this session has used its budget of {calls} tool calls. \
         Finish the current step, tick it in PLAN.md, use the shield-handoff skill, then end your turn. \
         A fresh session continues from the handoff."
    )
}

pub fn budget_exceeded_message() -> &'static str {
    concat!(
        "claude-shield: the session budget is used up. Only reading and writing in .claude-shield/ ",
        "are allowed now. Write .claude-shield/HANDOFF.md with the shield-handoff skill and end your turn."
    )
}

pub fn epic_notice(title: &str) -> String {
    format!(
        "Epic open: {title}. Read .claude-shield/EPIC.md and .claude-shield/DECISIONS.md \
         before planning, so earlier decisions and dead ends carry over."
    )
}

/// The anchor of a session that works on one task of an epic, so it leaves the others alone.
pub fn epic_task_notice(number: usize, total: usize, task: &str) -> String {
    format!(
        "This session works on task {number} of {total} of the epic: {task}. \
         The other tasks get their own sessions: do not start them."
    )
}

pub fn cold_cache_message(tokens: i64, idle_minutes: i64) -> String {
    let size = thousands(Num::Int(tokens));
    format!(
        "claude-shield: this conversation holds {size} tokens and its prompt cache expired \
         ({idle_minutes} min since the last reply), so this message re-reads all of it at full price. \
         For another task, type /clear first. To go on with this task, type /compact first."
    )
}

/// Errors on a blank command, which has no first line to show.
pub fn noise_message(command: &str, suggestion: &str) -> Result<String> {
    let lines = strings::splitlines(strings::strip(command));
    let Some(first_line) = lines.first() else {
        fail!("noise_message: the command is blank");
    };
    let short = strings::take_chars(first_line, 80);
    let text = format!(
        "claude-shield: `{short}` prints a lot of output into the conversation. \
         Run it again with the output limited, for example: `{suggestion}`."
    );
    Ok(text)
}

/// How many hidden rules the in-force line names before "and N more".
const IN_FORCE_NAMES: usize = 8;

/// The SessionStart line of a new tool pruning proposal. The model's own shell cannot write the
/// settings file, and hiding tools needs the person's yes, so the person runs the command. In auto
/// mode the line says the rules come by themselves once the repository is quiet.
pub fn prune_proposal(proposal: &[ProposedRule], auto: bool) -> String {
    let mut total = 0;
    let mut items = Vec::new();
    for rule in proposal {
        total += rule.tokens;
        let room_left = items.len() < IN_FORCE_NAMES;
        if room_left {
            items.push(format!("{} ({} tokens)", rule.rule, rule.tokens));
        }
    }
    let mut listed = items.join(", ");
    let more = proposal.len() - items.len();
    if more > 0 {
        // A server with one used tool lists its others one by one: on real transcripts the full
        // line reached 25,000 characters.
        let rest = format!(" and {more} more (`claude-shield prune` lists them all)");
        listed.push_str(&rest);
    }
    let found = format!(
        "claude-shield: MCP tools never used in this repository's sessions cost about {total} tokens on \
         every request: {listed}."
    );
    if auto {
        return format!(
            "{found} claude-shield hides them by itself once the other sessions here have been idle for \
             an hour. To hide them now, the person types `claude-shield prune apply` in a terminal."
        );
    }
    format!(
        "{found} To hide them from the next session on, the person types `claude-shield prune apply` in \
         a terminal. Tell the person once; do not run it yourself."
    )
}

/// The SessionStart line while claude-shield's deny rules are in force.
pub fn prune_in_force(hidden: &[String]) -> String {
    let mut shown = Vec::new();
    for name in hidden.iter().take(IN_FORCE_NAMES) {
        shown.push(name.as_str());
    }
    let mut listed = shown.join(", ");
    let more = hidden.len() - shown.len();
    if more > 0 {
        let rest = format!(" and {more} more");
        listed.push_str(&rest);
    }
    format!(
        "claude-shield hides MCP tools this repository never used: {listed}. If a task needs one, the \
         person types `claude-shield prune restore` in a terminal, and Claude Code loads them again \
         from the next session on."
    )
}

/// The SessionStart line once claude-shield gave its deny rules back because TokenEconomizer prunes
/// tools by itself.
pub const PRUNE_GIVEN_BACK: &str = "claude-shield gave back the MCP tools it hid in this repository, because TokenEconomizer \
                                    now handles tool pruning: from the next session on, Claude Code loads them unless \
                                    TokenEconomizer hides them.";

pub fn compact_instructions(user_focus: Option<&Value>) -> String {
    let focus = match user_focus {
        Some(Value::String(text)) => strings::strip(text),
        _ => "",
    };
    if focus.is_empty() {
        return COMPACT_INSTRUCTIONS.to_string();
    }
    format!("{COMPACT_INSTRUCTIONS}\nUser focus for this summary: {focus}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn table() -> Value {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rules.json");
        let text = std::fs::read_to_string(path).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    fn cases(table: &Value, name: &str) -> Vec<Value> {
        table[name].as_array().unwrap().clone()
    }

    fn num(value: &Value) -> Num {
        Num::of(Some(value)).unwrap()
    }

    #[test]
    fn unstuck_messages_match_the_fixtures() {
        let table = table();
        for case in cases(&table, "unstuck_message") {
            let args = case["args"].as_array().unwrap();
            let text = unstuck_message(num(&args[0]), args[1].as_str().unwrap(), args[2].as_bool().unwrap());
            assert_eq!(text, case["text"].as_str().unwrap(), "{args:?}");
        }
    }

    fn facts_of<'a>(text: &'a str, end: &str) -> &'a str {
        let (facts, _action) = text.split_once(end).unwrap();
        facts
    }

    /// Headless texts match the recorded ones whole. The interactive actions changed since the
    /// recording, so those cases match on the facts only, and the new actions are checked below.
    #[test]
    fn context_messages_match_the_fixtures() {
        let table = table();
        for case in cases(&table, "context_message") {
            let args = case["args"].as_array().unwrap();
            let level = args[0].as_i64().unwrap();
            let tokens = args[1].as_i64().unwrap();
            let window = args[2].as_i64().unwrap();
            let headless = args[4].as_bool().unwrap();
            let text = context_message(level, tokens, Some(window), num(&args[3]), headless);
            let recorded_text = case["text"].as_str().unwrap();
            if headless {
                assert_eq!(text, recorded_text, "{args:?}");
                continue;
            }
            let facts_end = "Every turn re-reads all of it.";
            assert_eq!(facts_of(&text, facts_end), facts_of(recorded_text, facts_end), "{args:?}");
        }
    }

    #[test]
    fn interactive_context_messages_offer_compact_and_clear() {
        let facts = "claude-shield: the context holds 115k tokens (69% of the 167k at which Claude Code compacts); \
                     95k were added in this session. Every turn re-reads all of it.";
        let first = context_message(1, 115_000, Some(167_000), Num::Int(95_000), false);
        let first_expected = format!(
            "{facts} At the next clean break (never in the middle of an edit), tell the user: \
             to go on with this task, type /compact (the summary is written as a handoff); \
             to start another task, type /clear."
        );
        assert_eq!(first, first_expected);
        let second = context_message(2, 115_000, Some(167_000), Num::Int(95_000), false);
        let second_expected = format!(
            "{facts} Do not start a new step. Tell the user now: \
             to go on with this task, type /compact (the summary is written as a handoff); \
             to start another task, type /clear."
        );
        assert_eq!(second, second_expected);
    }

    #[test]
    fn a_context_message_without_a_window_gives_no_share() {
        let text = context_message(1, 115_000, None, Num::Int(95_000), true);
        let expected = "claude-shield: the context holds 115k tokens; 95k were added in this session. \
                        Every turn re-reads all of it. \
                        Finish the current step, use the shield-handoff skill, then end your turn.";
        assert_eq!(text, expected);
    }

    #[test]
    fn a_context_message_leaves_out_growth_under_1k() {
        let text = context_message(1, 300_000, Some(367_000), Num::Int(400), false);
        assert!(!text.contains("were added"), "{text}");
        assert!(text.starts_with("claude-shield: the context holds 300k tokens (82% of the 367k at which Claude Code compacts). Every turn"), "{text}");
        let text = context_message(1, 300_000, Some(367_000), Num::Int(1_000), false);
        assert!(text.contains("compacts); 1k were added in this session. Every turn"), "{text}");
    }

    #[test]
    fn budget_messages_match_the_fixtures() {
        let table = table();
        for case in cases(&table, "budget_message") {
            assert_eq!(budget_message(&case["calls"]), case["text"].as_str().unwrap());
        }
        assert_eq!(budget_exceeded_message(), table["budget_exceeded_message"].as_str().unwrap());
    }

    /// The facts match the recorded ones; the advice changed since the recording.
    #[test]
    fn cold_cache_messages_offer_clear_and_compact() {
        let table = table();
        let facts_end = "at full price.";
        for case in cases(&table, "cold_cache_message") {
            let args = case["args"].as_array().unwrap();
            let text = cold_cache_message(args[0].as_i64().unwrap(), args[1].as_i64().unwrap());
            let recorded_text = case["text"].as_str().unwrap();
            assert_eq!(facts_of(&text, facts_end), facts_of(recorded_text, facts_end), "{args:?}");
            let advice = " For another task, type /clear first. To go on with this task, type /compact first.";
            assert!(text.ends_with(advice), "{text}");
        }
    }

    #[test]
    fn noise_and_compact_texts_match_the_fixtures() {
        let table = table();
        for case in cases(&table, "noise_message") {
            let args = case["args"].as_array().unwrap();
            let text = noise_message(args[0].as_str().unwrap(), args[1].as_str().unwrap()).unwrap();
            assert_eq!(text, case["text"].as_str().unwrap());
        }
        assert!(noise_message("  \n ", "x").is_err());
        for case in cases(&table, "compact_instructions") {
            assert_eq!(compact_instructions(Some(&case["focus"])), case["text"].as_str().unwrap());
        }
        assert_eq!(compact_instructions(None), COMPACT_INSTRUCTIONS);
    }

    /// Interactive rules match the recorded ones whole. Headless rules lost the advisor rule since
    /// the recording; that case is checked below.
    #[test]
    fn session_rules_and_epic_notice_match_the_fixtures() {
        let table = table();
        for case in cases(&table, "session_rules") {
            let headless = case["headless"].as_bool().unwrap();
            if headless {
                continue;
            }
            assert_eq!(session_rules(false), case["text"].as_str().unwrap());
        }
        for case in cases(&table, "epic_notice") {
            assert_eq!(epic_notice(case["title"].as_str().unwrap()), case["text"].as_str().unwrap());
        }
    }

    fn rule_numbers(text: &str) -> Vec<u32> {
        let mut numbers = Vec::new();
        for line in text.lines() {
            let Some((start, _rule)) = line.split_once(". ") else {
                continue;
            };
            if let Ok(number) = start.parse::<u32>() {
                numbers.push(number);
            }
        }
        numbers
    }

    #[test]
    fn headless_rules_leave_out_the_advisor_and_keep_the_numbers_in_a_row() {
        let headless = session_rules(true);
        assert!(!headless.contains("advisor"), "{headless}");
        assert_eq!(rule_numbers(&headless), (1..=8).collect::<Vec<u32>>());
        assert!(headless.contains("8. When claude-shield reports a loop"));
        assert!(headless.ends_with(HEADLESS_NOTE));
    }

    #[test]
    fn live_rules_say_the_owner_answers_questions() {
        let live = live_session_rules();
        assert!(!live.contains("advisor"), "{live}");
        assert_eq!(rule_numbers(&live), (1..=8).collect::<Vec<u32>>());
        assert!(live.ends_with(LIVE_NOTE));
        assert!(live.contains("answers AskUserQuestion live"));
        assert!(!live.contains("nobody reads"));
        assert!(live.contains("## Needs you"));
    }

    #[test]
    fn interactive_rules_keep_the_advisor() {
        let interactive = session_rules(false);
        assert!(interactive.contains("6. Consult the advisor"));
        assert_eq!(rule_numbers(&interactive), (1..=9).collect::<Vec<u32>>());
    }

    #[test]
    fn cowork_rules_keep_the_first_five_and_end_with_the_loop_rule() {
        let cowork = cowork_rules();
        assert_eq!(rule_numbers(&cowork), (1..=6).collect::<Vec<u32>>());
        let last = format!("6. {COWORK_LOOP_RULE}");
        assert!(cowork.ends_with(&last), "{cowork}");
        let interactive = session_rules(false);
        let first_five: Vec<&str> = interactive.lines().take(6).collect();
        assert!(cowork.starts_with(&first_five.join("\n")), "{cowork}");
    }

    /// A reworded template rule would slip past the drop list and reach Cowork.
    #[test]
    fn every_rule_cowork_drops_is_in_the_template() {
        let interactive = session_rules(false);
        for start in COWORK_DROPPED_RULES {
            assert!(has_rule_starting_with(&interactive, start), "no rule starts with {start:?}");
        }
    }

    #[test]
    fn the_in_force_line_names_eight_rules_at_most() {
        let few: Vec<String> = ["mcp__alpha", "mcp__beta__archive"].iter().map(|name| name.to_string()).collect();
        let line = prune_in_force(&few);
        assert!(line.contains("never used: mcp__alpha, mcp__beta__archive. If"), "{line}");
        assert!(line.contains("`claude-shield prune restore`"), "{line}");
        let many: Vec<String> = (1..=11).map(|number| format!("mcp__server{number}")).collect();
        let line = prune_in_force(&many);
        assert!(line.contains("mcp__server8 and 3 more."), "{line}");
        assert!(!line.contains("mcp__server9"), "{line}");
    }

    #[test]
    fn the_proposal_line_counts_tokens_per_rule_and_in_all() {
        let rule = |name: &str, tokens: u64| ProposedRule {
            rule: name.to_string(),
            tools: vec![format!("{name}__tool")],
            tokens,
            sessions: 5,
            prompts: 20,
        };
        let rules = [rule("mcp__alpha", 300), rule("mcp__delta", 45)];
        for auto in [false, true] {
            let line = prune_proposal(&rules, auto);
            assert!(line.contains("about 345 tokens"), "{line}");
            assert!(line.contains("mcp__alpha (300 tokens), mcp__delta (45 tokens)."), "{line}");
            assert!(line.contains("`claude-shield prune apply`"), "{line}");
            assert!(!line.contains("__tool"), "{line}");
            assert_eq!(line.contains("by itself"), auto, "{line}");
            assert!(!line.contains("more"), "{line}");
        }
        let names = (1..=11).map(|number| format!("mcp__server{number}"));
        let many: Vec<ProposedRule> = names.map(|name| rule(&name, 10)).collect();
        let line = prune_proposal(&many, false);
        assert!(line.contains("about 110 tokens"), "{line}");
        assert!(line.contains("mcp__server8 (10 tokens) and 3 more (`claude-shield prune` lists them all)."), "{line}");
        assert!(!line.contains("mcp__server9"), "{line}");
    }

    fn has_rule_starting_with(text: &str, start: &str) -> bool {
        for line in text.lines() {
            let Some(rule) = numbered_rule(line) else {
                continue;
            };
            if rule.starts_with(start) {
                return true;
            }
        }
        false
    }
}
