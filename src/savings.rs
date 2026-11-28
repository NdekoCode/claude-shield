//! What claude-shield saved on a run, as an estimate: fresh sessions instead of one long
//! conversation, and cheaper models for the steps that need less. The spent side is always Claude
//! Code's measured cost; only the side without claude-shield is priced, from templates/prices.json.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use serde_json::{json, Value};

use crate::json_value;
use crate::paths;
use crate::tools;
use crate::window::{self, Sources, Window};

const PRICES_TEXT: &str = include_str!("../templates/prices.json");
const MILLION: f64 = 1_000_000.0;
/// Below this many dollars, a run saved nothing worth a line.
const NO_SAVING: f64 = 0.005;
/// The phases claude-shield adds only to check the work. Without claude-shield nobody would run
/// them, so they are spent and never in the cost without it.
const REVIEW_PHASES: [&str; 2] = ["plan review", "final review"];
/// The phases opusplan runs on Opus; every other phase runs on Sonnet.
const OPUSPLAN_PLAN_PHASES: [&str; 2] = ["plan", "plan update"];

static PRICES: LazyLock<Value> = LazyLock::new(|| serde_json::from_str(PRICES_TEXT).expect("templates/prices.json is valid JSON"));

/// Dollars per million tokens of one model.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Prices {
    pub input: f64,
    pub cache_write_5m: f64,
    pub cache_write_1h: f64,
    pub cache_read: f64,
    pub output: f64,
}

/// One model's share of a call, as modelUsage reports it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelUsage {
    pub model: String,
    pub input: i64,
    pub output: i64,
    pub cache_write_5m: i64,
    pub cache_write_1h: i64,
    pub cache_read: i64,
    pub cost: f64,
    pub context_window: i64,
}

#[derive(Clone, Debug, Default)]
pub struct RunCall {
    pub phase: String,
    /// The model claude-shield asked for, such as "sonnet".
    pub requested_model: String,
    pub session_id: String,
    /// The context at the end of the call.
    pub tokens: i64,
    pub turns: i64,
    /// The context at the start of the session, from the hook's meter.
    pub start_tokens: Option<i64>,
    pub models: Vec<ModelUsage>,
}

/// The model the user's own Claude Code sessions run on.
#[derive(Clone, Debug, PartialEq)]
pub enum Baseline {
    Model(String),
    /// Opus for planning, Sonnet for the rest.
    OpusPlan,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FreshSessions {
    /// Context tokens that one long conversation would have re-read.
    pub tokens: i64,
    pub dollars: f64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CheaperModels {
    pub dollars: f64,
    /// The families of the steps that ran on a model other than the baseline, such as "haiku".
    pub families: Vec<String>,
    /// The baseline as the text names it, such as "opus".
    pub baseline: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Estimate {
    pub spent: f64,
    pub fresh: FreshSessions,
    /// Why the cheaper-models estimate was skipped, as the text says it.
    pub cheaper: Result<CheaperModels, String>,
}

impl Estimate {
    pub fn saved(&self) -> f64 {
        let mut saved = self.fresh.dollars;
        if let Ok(cheaper) = &self.cheaper {
            saved += cheaper.dollars;
        }
        saved
    }
}

/// The date the prices were read.
pub fn prices_date() -> String {
    json_value::field_text_or(PRICES.get("as_of"), "")
}

/// The key of `model` in the price table: its own id without `[1m]` and a date, else the model
/// an alias such as "opus" stands for.
fn price_key(model: &str) -> Option<String> {
    let key = window::model_key(model);
    let models = PRICES.get("models")?;
    if models.get(&key).is_some() {
        return Some(key);
    }
    let aliases = PRICES.get("aliases")?;
    let aliased = aliases.get(&key)?.as_str()?;
    Some(aliased.to_string())
}

/// The model id an alias such as "haiku" stands for in the price table, None for no alias.
pub fn alias_target(alias: &str) -> Option<String> {
    let aliases = PRICES.get("aliases")?;
    let target = aliases.get(alias)?.as_str()?;
    Some(target.to_string())
}

pub fn prices_of(model: &str) -> Option<Prices> {
    let key = price_key(model)?;
    let row = PRICES.get("models")?.get(&key)?;
    let price = |name: &str| row.get(name).and_then(Value::as_f64);
    Some(Prices {
        input: price("input")?,
        cache_write_5m: price("cache_write_5m")?,
        cache_write_1h: price("cache_write_1h")?,
        cache_read: price("cache_read")?,
        output: price("output")?,
    })
}

/// The alias of a priced model, such as "haiku" for claude-haiku-5-5, else its key.
fn family_of(model: &str) -> String {
    let Some(key) = price_key(model) else {
        return window::model_key(model);
    };
    let aliases = PRICES.get("aliases").and_then(Value::as_object);
    for (alias, target) in aliases.into_iter().flatten() {
        if target.as_str() == Some(key.as_str()) {
            return alias.clone();
        }
    }
    key
}

fn priced(usage: &ModelUsage, prices: &Prices) -> f64 {
    let input = usage.input as f64 * prices.input;
    let output = usage.output as f64 * prices.output;
    let short_writes = usage.cache_write_5m as f64 * prices.cache_write_5m;
    let long_writes = usage.cache_write_1h as f64 * prices.cache_write_1h;
    let reads = usage.cache_read as f64 * prices.cache_read;
    let total = input + output + short_writes + long_writes + reads;
    total / MILLION
}

fn is_review(phase: &str) -> bool {
    REVIEW_PHASES.contains(&phase)
}

/// The modelUsage entry of the model the call asked for: the same id, or the id that holds the
/// requested alias. Subagent models of the call are not it.
fn main_usage(call: &RunCall) -> Option<&ModelUsage> {
    let wanted = window::model_key(&call.requested_model);
    if wanted.is_empty() {
        return None;
    }
    for usage in &call.models {
        let name = window::model_key(&usage.model);
        let same_id = name == wanted;
        let holds_alias = name.contains(&wanted);
        if same_id || holds_alias {
            return Some(usage);
        }
    }
    None
}

/// The calls of one session, merged: a repair resumes the session it repairs.
struct SessionUnit<'a> {
    session_id: &'a str,
    turns: i64,
    largest: i64,
    start: Option<i64>,
    main: Option<&'a ModelUsage>,
}

fn session_units(calls: &[RunCall]) -> Vec<SessionUnit<'_>> {
    let mut units: Vec<SessionUnit> = Vec::new();
    for call in calls {
        let counted = !is_review(&call.phase) && !call.session_id.is_empty();
        if !counted {
            continue;
        }
        let position = units.iter().position(|unit| unit.session_id == call.session_id);
        let Some(position) = position else {
            let unit = SessionUnit {
                session_id: &call.session_id,
                turns: call.turns,
                largest: call.tokens,
                start: call.start_tokens,
                main: main_usage(call),
            };
            units.push(unit);
            continue;
        };
        let unit = &mut units[position];
        unit.turns += call.turns;
        unit.largest = unit.largest.max(call.tokens);
        if unit.start.is_none() {
            unit.start = call.start_tokens;
        }
        if unit.main.is_none() {
            unit.main = main_usage(call);
        }
    }
    units
}

/// Where a session on `usage`'s model compacts: the reserve below its window. A window too small
/// to hold the reserve is its own point.
fn compaction_point(usage: &ModelUsage, sources: &Sources) -> i64 {
    let size = window_size(usage, sources);
    window::point_of(size).unwrap_or(size)
}

fn window_size(usage: &ModelUsage, sources: &Sources) -> i64 {
    let window = window::compaction_window(&usage.model, sources);
    if let Window::Known(size) = window {
        return size;
    }
    if usage.context_window > 0 {
        return usage.context_window;
    }
    window::model_context(&usage.model, sources.disable_1m)
}

/// Without fresh sessions, each session would also carry what every earlier session added, up to
/// where it compacts, and re-read it on each of its requests. Priced as cache reads of its model.
pub fn fresh_sessions(calls: &[RunCall], sources: &Sources) -> FreshSessions {
    let units = session_units(calls);
    // 0 is an unknown size (no transcript): it must not become another session's start.
    let known_sizes = units.iter().map(|unit| unit.largest).filter(|size| *size > 0);
    let smallest = known_sizes.min().unwrap_or(0);
    let mut carried: i64 = 0;
    let mut found = FreshSessions::default();
    for unit in &units {
        let start = unit.start.unwrap_or(smallest);
        let growth = (unit.largest - start).max(0);
        if let Some(main) = unit.main {
            let room = (compaction_point(main, sources) - start).max(0);
            let extra_per_turn = carried.min(room);
            let extra = unit.turns.saturating_mul(extra_per_turn);
            found.tokens = found.tokens.saturating_add(extra);
            if let Some(prices) = prices_of(&main.model) {
                found.dollars += extra as f64 * prices.cache_read / MILLION;
            }
        }
        carried = carried.saturating_add(growth);
    }
    found
}

/// The user's own model: the value claude-shield replaced in settings.json (the install manifest
/// keeps it) while the value it wrote is still there, else the current one. The same rule as
/// the uninstall: a model the user set after the install is their own choice.
pub fn baseline_setting(manifest: &Value, settings: &Value) -> Option<Value> {
    let current = settings.get("model");
    let Some(record) = manifest.pointer("/keys/model") else {
        return current.cloned();
    };
    let written = record.get("written").unwrap_or(&Value::Null);
    let still_ours = current.is_some_and(|current| json_value::eq(current, written));
    let replaced = json_value::truthy(record.get("original_present"));
    let put_back = still_ours && replaced;
    if put_back {
        return record.get("original").cloned();
    }
    current.cloned()
}

pub fn baseline_of(setting: Option<&Value>) -> Result<Baseline, String> {
    let text = setting.and_then(Value::as_str).unwrap_or("");
    let model = text.trim().to_lowercase();
    let no_model = model.is_empty() || model == "default";
    if no_model {
        return Err("your Claude Code model is not set, so there is nothing to compare with".to_string());
    }
    if model == "opusplan" {
        return Ok(Baseline::OpusPlan);
    }
    if prices_of(&model).is_none() {
        return Err(format!("no price for {model}"));
    }
    Ok(Baseline::Model(model))
}

fn baseline_model(baseline: &Baseline, phase: &str) -> String {
    match baseline {
        Baseline::Model(model) => model.clone(),
        Baseline::OpusPlan if OPUSPLAN_PLAN_PHASES.contains(&phase) => "opus".to_string(),
        Baseline::OpusPlan => "sonnet".to_string(),
    }
}

fn baseline_name(baseline: &Baseline) -> String {
    match baseline {
        Baseline::Model(model) => family_of(model),
        Baseline::OpusPlan => "opusplan".to_string(),
    }
}

/// Each step on another model than the user's own: its tokens at the baseline's prices less what
/// it cost. Steps that cost more than the baseline count against the saving.
pub fn cheaper_models(calls: &[RunCall], baseline: &Baseline) -> CheaperModels {
    let mut found = CheaperModels { baseline: baseline_name(baseline), ..CheaperModels::default() };
    for call in calls {
        if is_review(&call.phase) {
            continue;
        }
        let Some(main) = main_usage(call) else {
            continue;
        };
        let wanted = baseline_model(baseline, &call.phase);
        let same_model = price_key(&main.model) == price_key(&wanted);
        if same_model {
            continue;
        }
        let Some(prices) = prices_of(&wanted) else {
            continue;
        };
        let without = priced(main, &prices);
        let difference = without - main.cost;
        found.dollars += difference;
        if difference <= 0.0 {
            continue;
        }
        let family = family_of(&main.model);
        if !found.families.contains(&family) {
            found.families.push(family);
        }
    }
    found.dollars = found.dollars.max(0.0);
    found
}

fn token_amount(tokens: i64) -> String {
    if tokens < 1000 {
        return tokens.to_string();
    }
    if tokens < 1_000_000 {
        let thousands = (tokens as f64 / 1000.0).round();
        return format!("{thousands}k");
    }
    let millions = tokens as f64 / MILLION;
    format!("{millions:.1}M")
}

fn joined(names: &[String]) -> String {
    let Some((last, rest)) = names.split_last() else {
        return String::new();
    };
    if rest.is_empty() {
        return last.clone();
    }
    format!("{} and {last}", rest.join(", "))
}

/// Tokens first, for an owner on a plan with no API key, then the dollars at API prices.
fn tokens_then(tokens: i64, dollars: &str) -> String {
    if tokens <= 0 {
        return dollars.to_string();
    }
    let amount = token_amount(tokens);
    format!("{amount} tokens, {dollars}")
}

/// The saving so far, for the row under a running session: "saved about 120k tokens, $0.42".
/// None until there is one.
pub fn so_far_text(estimate: &Estimate) -> Option<String> {
    let saved = estimate.saved();
    if saved < NO_SAVING {
        return None;
    }
    let dollars = format!("${saved:.2}");
    let amount = tokens_then(estimate.fresh.tokens, &dollars);
    Some(format!("saved about {amount}"))
}

pub fn run_text(estimate: &Estimate) -> String {
    let saved = estimate.saved();
    let mut lines = Vec::new();
    if saved < NO_SAVING {
        lines.push("No saving on this run (estimate).".to_string());
    } else {
        let without = estimate.spent + saved;
        let percent = (saved / without * 100.0).round();
        let dollars = format!("${saved:.2} of ${without:.2} ({percent}%)");
        let amount = tokens_then(estimate.fresh.tokens, &dollars);
        lines.push(format!("Saved about {amount} on this run (estimate)."));
    }
    let fresh = estimate.fresh;
    if fresh.tokens > 0 {
        let amount = token_amount(fresh.tokens);
        lines.push(format!("- Fresh sessions: about {amount} fewer tokens re-read, ${:.2}.", fresh.dollars));
    } else {
        lines.push("- Fresh sessions: nothing carried over, no saving.".to_string());
    }
    match &estimate.cheaper {
        Err(reason) => lines.push(format!("- Cheaper models: not estimated: {reason}.")),
        Ok(cheaper) if cheaper.dollars < NO_SAVING => {
            lines.push(format!("- Cheaper models: no saving against {}.", cheaper.baseline));
        }
        Ok(cheaper) => {
            let families = joined(&cheaper.families);
            let dollars = cheaper.dollars;
            let baseline = &cheaper.baseline;
            lines.push(format!("- Cheaper models: ${dollars:.2}, steps on {families} instead of {baseline} (same tokens, at a lower price)."));
        }
    }
    lines.push("How it is counted: claude-shield savings --explain".to_string());
    lines.join("\n")
}

/// The savings ledger: one JSON line per finished run, for every project.
pub fn ledger_path() -> PathBuf {
    paths::shield_home().join("savings.jsonl")
}

/// cheaper_models is null when that estimate was skipped.
pub fn ledger_line(estimate: &Estimate, project: &Path, time: i64, date: &str) -> Value {
    let mut cheaper = Value::Null;
    if let Ok(found) = &estimate.cheaper {
        cheaper = Value::from(found.dollars);
    }
    json!({
        "time": time,
        "date": date,
        "project": project.display().to_string(),
        "spent": estimate.spent,
        "fresh_sessions": estimate.fresh.dollars,
        "fresh_tokens": estimate.fresh.tokens,
        "cheaper_models": cheaper,
    })
}

pub fn record(estimate: &Estimate, project: &Path) -> crate::error::Result<()> {
    let now = chrono::Local::now();
    let time = now.timestamp();
    let date = now.format("%Y-%m-%d %H:%M").to_string();
    let line = ledger_line(estimate, project, time, &date);
    let path = ledger_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
    writeln!(file, "{line}")?;
    Ok(())
}

const SECONDS_PER_DAY: i64 = 24 * 3600;
const LABEL_WIDTH: usize = 18;
const SPENT_WIDTH: usize = 9;
const WITHOUT_WIDTH: usize = 21;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Totals {
    pub runs: usize,
    pub spent: f64,
    pub fresh: f64,
    pub cheaper: f64,
    /// Runs whose cheaper-models estimate was skipped.
    pub not_estimated: usize,
    /// Context tokens the fresh sessions kept from being re-read: what counts on a plan with
    /// usage limits and no API key.
    pub fresh_tokens: i64,
}

impl Totals {
    pub fn saved(&self) -> f64 {
        self.fresh + self.cheaper
    }
}

fn number_of(line: &Value, key: &str) -> f64 {
    let value = line.get(key);
    value.and_then(Value::as_f64).unwrap_or(0.0)
}

/// `since` is in unix seconds. A line that is not JSON is skipped.
pub fn totals_since(ledger: &str, since: i64) -> Totals {
    let mut totals = Totals::default();
    for text in ledger.lines() {
        let Ok(line) = serde_json::from_str::<Value>(text) else {
            continue;
        };
        let time = line.get("time").and_then(Value::as_i64).unwrap_or(0);
        if time < since {
            continue;
        }
        totals.runs += 1;
        totals.spent += number_of(&line, "spent");
        totals.fresh += number_of(&line, "fresh_sessions");
        let fresh_tokens = line.get("fresh_tokens").and_then(Value::as_i64).unwrap_or(0);
        totals.fresh_tokens = totals.fresh_tokens.saturating_add(fresh_tokens);
        let cheaper = line.get("cheaper_models").and_then(Value::as_f64);
        match cheaper {
            Some(dollars) => totals.cheaper += dollars,
            None => totals.not_estimated += 1,
        }
    }
    totals
}

fn money(dollars: f64) -> String {
    format!("${dollars:.2}")
}

fn table_row(label: &str, spent: &str, without: &str, saved: &str) -> String {
    let row = format!("{label:<LABEL_WIDTH$}{spent:<SPENT_WIDTH$}{without:<WITHOUT_WIDTH$}{saved}");
    row.trim_end().to_string()
}

fn period_text(days: i64) -> String {
    if days == 1 {
        return "the last day".to_string();
    }
    format!("the last {days} days")
}

fn runs_text(runs: usize) -> String {
    if runs == 1 {
        return "1 run".to_string();
    }
    format!("{runs} runs")
}

pub fn summary_text(totals: &Totals, days: i64, rtk: Option<&str>) -> String {
    let period = period_text(days);
    if totals.runs == 0 {
        let mut lines = vec![format!(
            "No claude-shield run in {period}. Savings are counted for `claude-shield run`, `go`, `resume` and `quick`."
        )];
        if let Some(rtk) = rtk {
            lines.push(rtk.to_string());
        }
        return lines.join("\n");
    }
    let runs = runs_text(totals.runs);
    let saved = totals.saved();
    let without = totals.spent + saved;
    let mut lines = Vec::new();
    if saved < NO_SAVING {
        lines.push(format!("No saving in {period}, over {runs} (estimate)."));
    } else {
        let percent = (saved / without * 100.0).round();
        let dollars = format!("{} of {} ({percent}%)", money(saved), money(without));
        let amount = tokens_then(totals.fresh_tokens, &dollars);
        lines.push(format!("Saved about {amount} in {period}, over {runs} (estimate)."));
    }
    lines.push(table_row("", "Spent", "Without (estimate)", "Saved"));
    lines.push(table_row("Fresh sessions", "", "", &money(totals.fresh)));
    lines.push(table_row("Cheaper models", "", "", &money(totals.cheaper)));
    lines.push(table_row("Total", &money(totals.spent), &money(without), &money(saved)));
    if totals.not_estimated > 0 {
        let skipped = runs_text(totals.not_estimated);
        lines.push(format!("Cheaper models were not estimated for {skipped}: no Claude Code model of yours to compare with."));
    }
    lines.push("Interactive conversations: not estimated; claude-shield only warns there.".to_string());
    if let Some(rtk) = rtk {
        lines.push(rtk.to_string());
    }
    lines.push(format!("Prices of {}. How it is counted: claude-shield savings --explain", prices_date()));
    lines.join("\n")
}

const RTK_GAIN_TIMEOUT_SECONDS: u64 = 10;

/// The tokens rtk says it kept out of the context on `first_date` (YYYY-MM-DD) and after, from the
/// output of `rtk gain --daily --format json`. None when the text is not that JSON.
pub fn rtk_saved_since(gain_json: &str, first_date: &str) -> Option<i64> {
    let value: Value = serde_json::from_str(gain_json).ok()?;
    let days = value.get("daily")?.as_array()?;
    let mut saved = 0;
    for day in days {
        let date = day.get("date")?.as_str()?;
        if date < first_date {
            continue;
        }
        let tokens = day.get("saved_tokens")?.as_i64()?;
        saved += tokens;
    }
    Some(saved)
}

pub fn rtk_text(saved: i64, days: i64) -> String {
    let period = period_text(days);
    let amount = token_amount(saved);
    format!("rtk, its own count: {amount} tokens of command output kept out of the context in {period}.")
}

/// The first calendar day of the last `days` days, today included, as rtk writes dates.
fn first_rtk_date(days: i64) -> String {
    let today = chrono::Local::now().date_naive();
    let earlier_days = u64::try_from(days - 1).unwrap_or(0);
    let first = today.checked_sub_days(chrono::Days::new(earlier_days));
    let first = first.unwrap_or(chrono::NaiveDate::MIN);
    first.format("%Y-%m-%d").to_string()
}

/// None when rtk is not on PATH, fails, times out or prints something else: the summary then
/// leaves it out.
fn rtk_line(days: i64) -> Option<String> {
    let rtk = crate::system::which("rtk")?;
    let argv = [rtk.as_os_str(), OsStr::new("gain"), OsStr::new("--daily"), OsStr::new("--format"), OsStr::new("json")];
    let attempt = tools::run_captured(&argv, tools::Stdin::Null, Some(RTK_GAIN_TIMEOUT_SECONDS)).ok()?;
    let captured = attempt.ok()?;
    if captured.returncode != 0 {
        return None;
    }
    let first_date = first_rtk_date(days);
    let saved = rtk_saved_since(&captured.stdout, &first_date)?;
    Some(rtk_text(saved, days))
}

pub fn explain_text() -> String {
    let source = json_value::field_text_or(PRICES.get("source"), "");
    let lines = [
        format!("How claude-shield counts what it saved. Both savings are estimates, at the prices of {}", prices_date()),
        format!("({source})."),
        "- Spent: what Claude Code reported for each session, at API prices.".to_string(),
        "- Fresh sessions: without claude-shield, one conversation would do the whole task. Each later".to_string(),
        "  session would also carry what the earlier ones added, up to where it compacts, and re-read".to_string(),
        "  it on every request to the model. Those tokens are priced as cache reads of its model.".to_string(),
        "  This assumes you would never start over yourself: if you would have typed /clear between".to_string(),
        "  steps, you saved less. Read it as the most it could be.".to_string(),
        "- Cheaper models: each step on another model than your own Claude Code model (the one you had".to_string(),
        "  before claude-shield) is priced at your model, less what it cost. A step that cost more".to_string(),
        "  counts against the saving.".to_string(),
        "- Plan and final reviews are spent, never saved: without claude-shield nobody would run them.".to_string(),
        "- Interactive conversations are not estimated: claude-shield only warns there, you choose.".to_string(),
        "- rtk, its own count: what `rtk gain` reports for the same calendar days, today included. It".to_string(),
        "  is rtk's measure, it changes with rtk's version, and it is neither priced nor in the totals.".to_string(),
        format!("Every finished run adds one line to {}.", ledger_path().display()),
    ];
    lines.join("\n")
}

pub fn summary(days: i64, explain: bool) -> crate::error::Result<String> {
    if explain {
        return Ok(explain_text());
    }
    let totals = recent_totals(days);
    let rtk = rtk_line(days);
    Ok(summary_text(&totals, days, rtk.as_deref()))
}

/// No ledger file counts as no run.
pub fn recent_totals(days: i64) -> Totals {
    let ledger = fs::read_to_string(ledger_path()).unwrap_or_default();
    let now = chrono::Local::now().timestamp();
    let since = now - days.saturating_mul(SECONDS_PER_DAY);
    totals_since(&ledger, since)
}

/// The doctor's line about the last 7 days, None when no run finished in them.
pub fn doctor_line(totals: &Totals) -> Option<String> {
    if totals.runs == 0 {
        return None;
    }
    let runs = runs_text(totals.runs);
    let dollars = money(totals.saved());
    let saved = tokens_then(totals.fresh_tokens, &dollars);
    Some(format!("Savings: about {saved} in the last 7 days over {runs} (estimate). Details: claude-shield savings"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(model: &str, input: i64, output: i64, cache_read: i64, cost: f64) -> ModelUsage {
        ModelUsage { model: model.to_string(), input, output, cache_read, cost, context_window: 1_000_000, ..ModelUsage::default() }
    }

    fn call(phase: &str, requested: &str, session: &str, tokens: i64, turns: i64, start: Option<i64>, models: Vec<ModelUsage>) -> RunCall {
        RunCall {
            phase: phase.to_string(),
            requested_model: requested.to_string(),
            session_id: session.to_string(),
            tokens,
            turns,
            start_tokens: start,
            models,
        }
    }

    fn no_window() -> Sources {
        Sources { configured: None, env_window: None, disable_1m: false, settings: Vec::new() }
    }

    #[test]
    fn prices_follow_ids_dates_and_aliases() {
        let opus = prices_of("claude-opus-5-5").unwrap();
        assert_eq!(opus.input, 4.0);
        assert_eq!(opus.cache_read, 0.2);
        assert_eq!(prices_of("opus"), Some(opus));
        assert_eq!(prices_of("claude-haiku-4-5-20251001").unwrap().input, 1.0);
        assert_eq!(prices_of("claude-sonnet-4-6[1m]").unwrap().output, 15.0);
        assert_eq!(prices_of("gpt-x"), None);
        assert_eq!(family_of("claude-haiku-5-5"), "haiku");
        assert_eq!(family_of("claude-opus-4-6"), "claude-opus-4-6");
        assert!(!prices_date().is_empty());
    }

    #[test]
    fn one_session_saves_nothing_by_rotation() {
        let calls = vec![call("build session 1", "sonnet", "a", 90_000, 12, Some(30_000), vec![usage("claude-sonnet-5-5", 1, 1, 1, 0.1)])];
        assert_eq!(fresh_sessions(&calls, &no_window()), FreshSessions::default());
    }

    #[test]
    fn later_sessions_would_carry_the_earlier_growth() {
        let sonnet = || vec![usage("claude-sonnet-5-5", 1, 1, 1, 0.1)];
        let calls = vec![
            call("plan", "sonnet", "a", 50_000, 4, Some(30_000), sonnet()),
            call("plan review", "sonnet", "r", 80_000, 9, Some(30_000), sonnet()),
            call("build session 1", "sonnet", "b", 70_000, 10, Some(30_000), sonnet()),
            call("build session 2", "sonnet", "c", 40_000, 5, Some(30_000), sonnet()),
        ];
        // b carries a's 20k on 10 turns; c carries 20k + 40k on 5 turns. The review is left out.
        let found = fresh_sessions(&calls, &no_window());
        assert_eq!(found.tokens, 200_000 + 300_000);
        let expected_dollars = 500_000.0 * 0.1 / MILLION;
        assert!((found.dollars - expected_dollars).abs() < 1e-9, "{found:?}");
    }

    #[test]
    fn the_carried_context_stops_at_the_compaction_point() {
        let sonnet = || vec![usage("claude-sonnet-5-5", 1, 1, 1, 0.1)];
        let calls = vec![
            call("build session 1", "sonnet", "a", 330_000, 4, Some(30_000), sonnet()),
            call("build session 2", "sonnet", "b", 60_000, 2, Some(30_000), sonnet()),
        ];
        let mut sources = no_window();
        sources.env_window = Some("200k".to_string());
        // b compacts at 167k, so it has room for 137k of a's 300k growth.
        assert_eq!(fresh_sessions(&calls, &sources).tokens, 2 * 137_000);
    }

    #[test]
    fn a_repair_resumes_its_session() {
        let sonnet = || vec![usage("claude-sonnet-5-5", 1, 1, 1, 0.1)];
        let calls = vec![
            call("build session 1", "sonnet", "a", 60_000, 3, Some(30_000), sonnet()),
            call("build session 2", "sonnet", "b", 50_000, 2, Some(30_000), sonnet()),
            call("build session 2 (repair 1)", "sonnet", "b", 70_000, 4, None, sonnet()),
        ];
        // b is one session of 6 turns carrying a's 30k.
        assert_eq!(fresh_sessions(&calls, &no_window()).tokens, 6 * 30_000);
    }

    #[test]
    fn an_unknown_size_is_no_session_start() {
        let sonnet = || vec![usage("claude-sonnet-5-5", 1, 1, 1, 0.1)];
        let calls = vec![
            call("build session 1", "sonnet", "a", 0, 3, None, sonnet()),
            call("build session 2", "sonnet", "b", 50_000, 2, None, sonnet()),
            call("build session 3", "sonnet", "c", 40_000, 4, None, sonnet()),
        ];
        // a's size is unknown, so b starts at the smallest known size, 40k: it grew 10k, which c
        // carries on 4 turns. With 0 as b's start, b's whole 50k would count as growth.
        assert_eq!(fresh_sessions(&calls, &no_window()).tokens, 4 * 10_000);
    }

    #[test]
    fn the_baseline_is_the_users_own_model() {
        let manifest = json!({"keys": {"model": {"original_present": true, "original": "opus", "written": "sonnet"}}});
        let settings = json!({"model": "sonnet"});
        assert_eq!(baseline_setting(&manifest, &settings), Some(json!("opus")));
        let added = json!({"keys": {"model": {"original_present": false, "written": "opusplan"}}});
        assert_eq!(baseline_setting(&added, &json!({"model": "opusplan"})), Some(json!("opusplan")));
        assert_eq!(baseline_setting(&json!({}), &json!({})), None);
        let changed_since = json!({"model": "haiku"});
        assert_eq!(baseline_setting(&manifest, &changed_since), Some(json!("haiku")));
        assert_eq!(baseline_setting(&manifest, &json!({})), None);
        assert_eq!(baseline_of(Some(&json!("opusplan"))), Ok(Baseline::OpusPlan));
        assert_eq!(baseline_of(Some(&json!("Opus"))), Ok(Baseline::Model("opus".to_string())));
        assert!(baseline_of(None).is_err());
        assert!(baseline_of(Some(&json!("default"))).is_err());
        assert_eq!(baseline_of(Some(&json!("gpt-x"))), Err("no price for gpt-x".to_string()));
    }

    #[test]
    fn steps_on_cheaper_models_save_the_price_difference() {
        let haiku = usage("claude-haiku-5-5", 1_000_000, 100_000, 0, 0.15);
        let opus_plan = usage("claude-opus-5-5", 1_000_000, 0, 0, 4.0);
        let calls = vec![
            call("plan", "opus", "a", 0, 1, None, vec![opus_plan]),
            call("quick", "haiku", "b", 0, 1, None, vec![haiku]),
            call("final review", "haiku", "r", 0, 1, None, vec![usage("claude-haiku-5-5", 9_000_000, 0, 0, 0.9)]),
        ];
        let found = cheaper_models(&calls, &Baseline::Model("opus".to_string()));
        // The haiku step at opus prices: 1M x $4 + 100k x $20 = $6, less its $0.15.
        assert!((found.dollars - 5.85).abs() < 1e-9, "{found:?}");
        assert_eq!(found.families, vec!["haiku".to_string()]);
        assert_eq!(found.baseline, "opus");
    }

    #[test]
    fn opusplan_compares_plans_with_opus_and_the_rest_with_sonnet() {
        let calls = vec![
            call("plan", "opus", "a", 0, 1, None, vec![usage("claude-opus-5-5", 1_000_000, 0, 0, 4.0)]),
            call("build session 1", "sonnet", "b", 0, 1, None, vec![usage("claude-sonnet-5-5", 1_000_000, 0, 0, 2.0)]),
        ];
        let found = cheaper_models(&calls, &Baseline::OpusPlan);
        assert_eq!(found.dollars, 0.0);
        assert!(found.families.is_empty());
    }

    #[test]
    fn a_costlier_step_counts_against_the_saving() {
        let calls = vec![
            call("plan", "opus", "a", 0, 1, None, vec![usage("claude-opus-5-5", 1_000_000, 0, 0, 4.0)]),
            call("quick", "haiku", "b", 0, 1, None, vec![usage("claude-haiku-5-5", 1_000_000, 0, 0, 0.1)]),
        ];
        // At sonnet prices the opus plan costs $2 more and the haiku step $1.90 less.
        let found = cheaper_models(&calls, &Baseline::Model("sonnet".to_string()));
        assert_eq!(found.dollars, 0.0);
        assert_eq!(found.families, vec!["haiku".to_string()]);
    }

    #[test]
    fn the_run_text_gives_the_answer_first() {
        let estimate = Estimate {
            spent: 3.10,
            fresh: FreshSessions { tokens: 1_400_000, dollars: 2.10 },
            cheaper: Ok(CheaperModels { dollars: 4.60, families: vec!["haiku".to_string(), "sonnet".to_string()], baseline: "opus".to_string() }),
        };
        let expected = "Saved about 1.4M tokens, $6.70 of $9.80 (68%) on this run (estimate).\n\
                        - Fresh sessions: about 1.4M fewer tokens re-read, $2.10.\n\
                        - Cheaper models: $4.60, steps on haiku and sonnet instead of opus (same tokens, at a lower price).\n\
                        How it is counted: claude-shield savings --explain";
        assert_eq!(run_text(&estimate), expected);
    }

    #[test]
    fn the_saving_so_far_gives_tokens_then_dollars() {
        let fresh = FreshSessions { tokens: 120_000, dollars: 0.42 };
        let estimate = Estimate { spent: 1.0, fresh, cheaper: Err("no baseline".to_string()) };
        assert_eq!(so_far_text(&estimate), Some("saved about 120k tokens, $0.42".to_string()));
        let none = Estimate { spent: 1.0, fresh: FreshSessions::default(), cheaper: Err("no baseline".to_string()) };
        assert_eq!(so_far_text(&none), None);
    }

    #[test]
    fn a_run_without_saving_says_so() {
        let estimate = Estimate { spent: 1.0, fresh: FreshSessions::default(), cheaper: Err("no price for gpt-x".to_string()) };
        let expected = "No saving on this run (estimate).\n\
                        - Fresh sessions: nothing carried over, no saving.\n\
                        - Cheaper models: not estimated: no price for gpt-x.\n\
                        How it is counted: claude-shield savings --explain";
        assert_eq!(run_text(&estimate), expected);
    }

    #[test]
    fn token_amounts_read_short() {
        assert_eq!(token_amount(950), "950");
        assert_eq!(token_amount(41_600), "42k");
        assert_eq!(token_amount(1_400_000), "1.4M");
    }

    #[test]
    fn the_ledger_is_summed_over_the_period() {
        let ledger = [
            r#"{"time": 100, "spent": 9.0, "fresh_sessions": 9.0, "cheaper_models": 9.0}"#,
            r#"{"time": 2000, "spent": 2.0, "fresh_sessions": 1.5, "fresh_tokens": 41600, "cheaper_models": 2.5}"#,
            "not json",
            r#"{"time": 3000, "spent": 1.0, "fresh_sessions": 0.5, "cheaper_models": null}"#,
        ]
        .join("\n");
        let totals = totals_since(&ledger, 1000);
        let expected = Totals { runs: 2, spent: 3.0, fresh: 2.0, cheaper: 2.5, not_estimated: 1, fresh_tokens: 41_600 };
        assert_eq!(totals, expected);
    }

    #[test]
    fn the_summary_gives_the_answer_then_the_table() {
        let totals = Totals { runs: 6, spent: 22.10, fresh: 18.20, cheaper: 23.10, not_estimated: 0, fresh_tokens: 1_400_000 };
        let text = summary_text(&totals, 7, None);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "Saved about 1.4M tokens, $41.30 of $63.40 (65%) in the last 7 days, over 6 runs (estimate).");
        assert_eq!(lines[1], "                  Spent    Without (estimate)   Saved");
        assert_eq!(lines[2], "Fresh sessions                                  $18.20");
        assert_eq!(lines[4], "Total             $22.10   $63.40               $41.30");
        for line in &lines {
            assert!(line.chars().count() <= 100, "{line}");
        }
        let table_width = lines[4].chars().count();
        assert!(table_width <= 80, "{table_width}");
    }

    #[test]
    fn the_doctor_line_appears_once_a_run_finished() {
        assert_eq!(doctor_line(&Totals::default()), None);
        let totals = Totals { runs: 1, spent: 1.0, fresh: 0.25, cheaper: 1.0, not_estimated: 0, fresh_tokens: 0 };
        let expected = "Savings: about $1.25 in the last 7 days over 1 run (estimate). Details: claude-shield savings";
        assert_eq!(doctor_line(&totals).as_deref(), Some(expected));
        let with_tokens = Totals { fresh_tokens: 41_600, ..totals };
        let expected = "Savings: about 42k tokens, $1.25 in the last 7 days over 1 run (estimate). Details: claude-shield savings";
        assert_eq!(doctor_line(&with_tokens).as_deref(), Some(expected));
    }

    #[test]
    fn an_empty_ledger_says_which_commands_count() {
        let text = summary_text(&Totals::default(), 7, None);
        assert_eq!(text, "No claude-shield run in the last 7 days. Savings are counted for `claude-shield run`, `go`, `resume` and `quick`.");
    }

    #[test]
    fn rtk_s_count_sums_the_days_of_the_period() {
        let gain = r#"{"summary": {"total_saved": 9}, "daily": [
            {"date": "2026-11-20", "saved_tokens": 5000},
            {"date": "2026-11-21", "saved_tokens": 210424},
            {"date": "2026-11-27", "saved_tokens": 108758}
        ]}"#;
        assert_eq!(rtk_saved_since(gain, "2026-11-21"), Some(319182));
        assert_eq!(rtk_saved_since(gain, "2026-11-28"), Some(0));
        assert_eq!(rtk_saved_since("not json", "2026-11-21"), None);
        assert_eq!(rtk_saved_since(r#"{"summary": {}}"#, "2026-11-21"), None);
        let no_count = r#"{"daily": [{"date": "2026-11-27"}]}"#;
        assert_eq!(rtk_saved_since(no_count, "2026-11-21"), None);
    }

    #[test]
    fn rtk_s_count_follows_the_estimates() {
        let rtk = rtk_text(319182, 7);
        assert_eq!(rtk, "rtk, its own count: 319k tokens of command output kept out of the context in the last 7 days.");
        let totals = Totals { runs: 1, spent: 1.0, fresh: 0.25, cheaper: 1.0, not_estimated: 0, fresh_tokens: 0 };
        let text = summary_text(&totals, 7, Some(&rtk));
        let lines: Vec<&str> = text.lines().collect();
        let count = lines.len();
        assert_eq!(lines[count - 3], "Interactive conversations: not estimated; claude-shield only warns there.");
        assert_eq!(lines[count - 2], rtk);
        let empty = summary_text(&Totals::default(), 7, Some(&rtk));
        assert!(empty.ends_with(&format!(". Savings are counted for `claude-shield run`, `go`, `resume` and `quick`.\n{rtk}")), "{empty}");
    }

    #[test]
    fn the_explanation_names_both_estimates_and_the_price_date() {
        let text = explain_text();
        assert!(text.contains("- Fresh sessions:"), "{text}");
        assert!(text.contains("- Cheaper models:"), "{text}");
        assert!(text.contains(&prices_date()), "{text}");
        assert!(text.contains("/clear"), "{text}");
    }
}
