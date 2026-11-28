//! What a run shows while it works. On a terminal, a run is drawn the way the skills CLI
//! (vercel-labs/skills, built on @clack/prompts) draws its steps: a rail, one mark per step and
//! a spinner with a timer while a session or a test run goes on. A headless session writes
//! nothing to the terminal itself, so the spinner also shows what its last event says it does.
//! In a pipe, a file or the test suite, the plain lines stay as they were, with a spinner on
//! stderr when only stderr is a terminal.

use std::env;
use std::io::{self, IsTerminal, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::FileTypeExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// The rail's symbols, spinner frames and frame delays of @clack/prompts (common.ts, spinner.ts).
struct Symbols {
    bar: &'static str,
    start: &'static str,
    end: &'static str,
    step: &'static str,
    active: &'static str,
    warn: &'static str,
    failed: &'static str,
    error: &'static str,
    frames: &'static [&'static str],
    tick: Duration,
    /// Between a session's label and what it does now; not one of clack's.
    dot: &'static str,
    bar_h: &'static str,
    corner_top_right: &'static str,
    connect_left: &'static str,
    corner_bottom_right: &'static str,
    /// The marks of a summary's items, after the skills CLI's ✓ and ✗.
    done: &'static str,
    off: &'static str,
    cross: &'static str,
}

const UNICODE_SYMBOLS: Symbols = Symbols {
    bar: "│",
    start: "┌",
    end: "└",
    step: "◇",
    active: "◆",
    warn: "▲",
    failed: "▲",
    error: "■",
    frames: &["◒", "◐", "◓", "◑"],
    tick: Duration::from_millis(80),
    dot: "·",
    bar_h: "─",
    corner_top_right: "╮",
    connect_left: "├",
    corner_bottom_right: "╯",
    done: "✓",
    off: "○",
    cross: "✗",
};

/// clack's fallbacks, used where is-unicode-supported says no: TERM=linux, the Linux text console.
const ASCII_SYMBOLS: Symbols = Symbols {
    bar: "|",
    start: "T",
    end: "—",
    step: "o",
    active: "*",
    warn: "!",
    failed: "x",
    error: "x",
    frames: &["•", "o", "O", "0"],
    tick: Duration::from_millis(120),
    dot: "-",
    bar_h: "-",
    corner_top_right: "+",
    connect_left: "+",
    corner_bottom_right: "+",
    done: "+",
    off: "-",
    cross: "x",
};

const PLAIN_UNICODE_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const PLAIN_ASCII_FRAMES: [&str; 4] = ["-", "\\", "|", "/"];
const PLAIN_TICK: Duration = Duration::from_millis(80);
/// A wait shorter than this draws nothing, so quick steps do not flicker.
const FIRST_FRAME_AFTER: Duration = Duration::from_millis(500);
const FALLBACK_WIDTH: usize = 80;
/// More than any terminal shows: the rest of a long command is never drawn.
const ACTIVITY_CHARS: usize = 400;
const ERASE_LINE: &str = "\r\x1b[2K";
const TITLE: &str = " claude-shield ";
/// The skills CLI's logo font (ANSI Shadow): the name takes 94 columns on one line.
const BIG_CLAUDE: [&str; 6] = [
    " ██████╗██╗      █████╗ ██╗   ██╗██████╗ ███████╗",
    "██╔════╝██║     ██╔══██╗██║   ██║██╔══██╗██╔════╝",
    "██║     ██║     ███████║██║   ██║██║  ██║█████╗  ",
    "██║     ██║     ██╔══██║██║   ██║██║  ██║██╔══╝  ",
    "╚██████╗███████╗██║  ██║╚██████╔╝██████╔╝███████╗",
    " ╚═════╝╚══════╝╚═╝  ╚═╝ ╚═════╝ ╚═════╝ ╚══════╝",
];
const BIG_SHIELD: [&str; 6] = [
    "███████╗██╗  ██╗██╗███████╗██╗     ██████╗ ",
    "██╔════╝██║  ██║██║██╔════╝██║     ██╔══██╗",
    "███████╗███████║██║█████╗  ██║     ██║  ██║",
    "╚════██║██╔══██║██║██╔══╝  ██║     ██║  ██║",
    "███████║██║  ██║██║███████╗███████╗██████╔╝",
    "╚══════╝╚═╝  ╚═╝╚═╝╚══════╝╚══════╝╚═════╝ ",
];
const BIG_GAP: &str = "  ";
/// A 3-by-5 pixel font in half blocks, so the name stays on one line down to 50 columns.
const SMALL_CLAUDE: [&str; 3] = ["█▀▀ █   █▀█ █ █ █▀▄ █▀▀", "█   █   █▀█ █ █ █ █ █▀▀", "▀▀▀ ▀▀▀ ▀ ▀ ▀▀▀ ▀▀  ▀▀▀"];
const SMALL_SHIELD: [&str; 3] = ["█▀▀ █ █ ▀█▀ █▀▀ █   █▀▄", "▀▀█ █▀█  █  █▀▀ █   █ █", "▀▀▀ ▀ ▀ ▀▀▀ ▀▀▀ ▀▀▀ ▀▀ "];
const SMALL_GAP: &str = "   ";
/// Shades of Claude's orange, light to dark, one per line of each word.
const BIG_SHADES: [u8; 6] = [216, 216, 209, 209, 173, 173];
const SMALL_SHADES: [u8; 3] = [216, 209, 173];

#[derive(Clone, Copy, Debug)]
struct Style {
    rich: bool,
    color: bool,
    unicode: bool,
}

#[derive(Clone, Copy, Debug)]
enum Color {
    Gray,
    Green,
    Yellow,
    Red,
    /// Claude's orange, where clack has magenta and cyan.
    Claude,
    /// picocolors' dim, for the words after an item and the labels under it.
    Dim,
}

/// How a row of a command's summary went: its mark's color shows it, its words say it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum State {
    Done,
    Off,
    Attention,
    Failed,
}

/// What the rail ended with: clack puts one bar line between blocks, never two.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Last {
    Bar,
    Text,
    Mark,
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Text,
    Step,
    Warn,
    Failed,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    Stdout,
    Stderr,
}

struct View {
    open: bool,
    last: Last,
    frame_on: Option<Target>,
    next: Option<String>,
    /// A summary's "Done!" line, shown only when the command went through.
    done: Option<String>,
}

/// Drawing and printing both hold it, so a printed line never lands in the middle of a frame.
static VIEW: Mutex<View> = Mutex::new(View { open: false, last: Last::Mark, frame_on: None, next: None, done: None });
/// What the running session does now. Apart from VIEW: the thread that reads the session sets it
/// for every event, and VIEW can be held by a write to a paused terminal (Ctrl-S, a stalled SSH
/// link). Waiting there would stop the reading, and the session would block on its full pipe.
static ACTIVITY: Mutex<Option<String>> = Mutex::new(None);
static STYLE: OnceLock<Style> = OnceLock::new();

/// A spinner that runs until `done` or a drop. The cursor stays visible: a SIGKILL or the
/// Ctrl-C handler's _exit would leave a hidden cursor behind.
pub struct Wait {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    started: Instant,
    /// What the line says when the wait ends: the running label after a failure.
    label: String,
    done_label: String,
    rich: bool,
}

/// A command's report, split the way the rail shows it.
#[derive(Debug, Default, PartialEq)]
struct Report {
    title: Option<String>,
    stopped: bool,
    body: Vec<String>,
    warnings: Vec<String>,
    next: Option<String>,
    /// The last line was a warning, so an indented line goes on with it.
    in_warning: bool,
}

/// A command's result drawn as the skills CLI ends an install: a note titled `title` with one
/// item per thing set up, each warning after it, then "Done!" and the hint in the outro.
pub struct Summary {
    pub title: String,
    pub items: Vec<Item>,
    pub warnings: Vec<String>,
    pub hint: String,
}

/// One item of a summary: a mark, its name, dim words after it, then lines under it.
pub struct Item {
    /// A tool's own mark, drawn in its state's color; None draws the state's mark.
    pub icon: Option<&'static str>,
    pub state: State,
    pub name: String,
    pub detail: String,
    pub lines: Vec<Line>,
}

/// A line under an item: a dim label and its text, or dim text alone when the label is empty.
pub struct Line {
    pub label: String,
    pub text: String,
}

impl Line {
    pub fn labeled(label: &str, text: &str) -> Line {
        Line { label: label.to_string(), text: text.to_string() }
    }

    pub fn note(text: &str) -> Line {
        Line { label: String::new(), text: text.to_string() }
    }
}

/// A row of a note: the lead never wraps; the tail wraps under the lead's end, in its color.
struct Row {
    lead: String,
    lead_width: usize,
    tail: String,
    tail_color: Option<Color>,
}

/// Set by `update` for the install it runs: that install draws on the parent's open rail,
/// into the pipe, this many columns wide, without a logo or an outro of its own.
pub const RAIL_COLUMNS_VARIABLE: &str = "CLAUDE_SHIELD_RAIL_COLUMNS";

/// Opens the rail with the logo and the title, as the skills CLI starts. Only on a terminal.
pub fn intro() {
    let style = style();
    if !style.rich {
        return;
    }
    let mut view = view_lock();
    view.open = true;
    view.last = Last::Mark;
    view.next = None;
    view.done = None;
    if embedded_columns().is_some() {
        return;
    }
    let width = terminal_width(Target::Stdout);
    let block = intro_block(width, style);
    write_out(Target::Stdout, &block);
}

/// True in the install that `update` runs: its stdout is drawn on the parent's rail.
pub fn is_embedded() -> bool {
    embedded_columns().is_some()
}

/// The width a child claude-shield should draw at, while this one's rail is open.
pub fn rail_columns() -> Option<usize> {
    if !is_open() {
        return None;
    }
    Some(terminal_width(Target::Stdout))
}

/// A child claude-shield drew `text` on this rail; "Done!" and `hint` close it if all goes well.
pub fn drawn_elsewhere(text: &str, hint: &str) {
    let style = style();
    let mut view = view_lock();
    erase_frame(&mut view);
    write_out(Target::Stdout, text);
    view.last = Last::Mark;
    view.done = Some(done_message(hint, style));
}

fn embedded_columns() -> Option<usize> {
    let value = env::var(RAIL_COLUMNS_VARIABLE).ok()?;
    let columns: usize = value.parse().ok()?;
    let usable_width = columns > 0;
    usable_width.then_some(columns)
}

/// Closes the rail with the last "Next:" line, or "Done!" after a run that went through.
pub fn outro(code: i32) {
    let style = style();
    let mut view = view_lock();
    if !rich_view(&view, style) {
        return;
    }
    erase_frame(&mut view);
    view.open = false;
    if embedded_columns().is_some() {
        // The parent closes its rail itself; a "Next:" from here still shows, as a line on it.
        if let Some(next) = view.next.take() {
            let (block, last) = text_block(&next, view.last, style);
            write_out(Target::Stdout, &block);
            view.last = last;
        }
        return;
    }
    let stored = view.next.take();
    let done = view.done.take();
    let message = outro_message(stored, done, code, style);
    let block = outro_block(&message, view.last, style);
    write_out(Target::Stdout, &block);
}

pub fn is_open() -> bool {
    let style = style();
    let view = view_lock();
    rich_view(&view, style)
}

/// One line or block of the run, on stdout.
pub fn say(text: &str) {
    show(Kind::Text, text);
}

/// The start of a step of the run, marked ◇ on the rail.
pub fn step(text: &str) {
    show(Kind::Step, text);
}

pub fn warn(text: &str) {
    show(Kind::Warn, text);
}

pub fn error(text: &str) {
    show(Kind::Error, text);
}

/// What to do next. On the rail it closes the run, as clack's outro does; elsewhere it prints.
pub fn next(text: &str) {
    let style = style();
    let mut view = view_lock();
    if !rich_view(&view, style) {
        drop(view);
        say(text);
        return;
    }
    view.next = Some(text.to_string());
}

/// The text to print before reading an answer: on the rail, clack's active mark ◆.
pub fn question(text: &str) -> String {
    let style = style();
    let mut view = view_lock();
    if !rich_view(&view, style) {
        return text.to_string();
    }
    erase_frame(&mut view);
    let prompt = question_block(text, view.last, style);
    view.last = Last::Text;
    prompt
}

/// A headless session. Plain: the "- phase: model, effort x..." line, then a spinner on stderr.
pub fn session(label: &str) -> Wait {
    let style = style();
    if !is_open() {
        say(&format!("- {label}..."));
        return start_wait("Claude is working", false, style);
    }
    let shown = capitalized(label);
    start_wait(&shown, true, style)
}

/// What the running session does now, drawn by the spinner from its next frame on.
pub fn activity(text: &str) {
    let line = one_line(text);
    *activity_lock() = Some(line);
}

/// A command's report, drawn on the rail the way the skills CLI ends an install: the Result line
/// titles a clack note around the other lines, each warning follows it, and the "Next:" line
/// closes the rail. Off the rail it prints as before.
pub fn report(text: &str) {
    print_report(text, "\n");
}

/// A report that says the command could not go on: on the rail its title gets clack's red ■.
pub fn refusal(text: &str) {
    let style = style();
    let mut view = view_lock();
    erase_frame(&mut view);
    if !rich_view(&view, style) {
        println!("{text}");
        return;
    }
    let mut report = Report::of(text);
    report.stopped = true;
    let columns = terminal_width(Target::Stdout);
    let (block, last) = report_block(&report, view.last, columns, style);
    write_out(Target::Stdout, &block);
    view.last = last;
}

/// The same for text that ends its own lines, such as the output of another claude-shield.
pub fn report_output(text: &str) {
    print_report(text, "");
}

/// A list of checks such as doctor's, drawn like the skills CLI's check command: the result,
/// then one row per check behind ✓, ▲ or ✗, with no logo and no rail. Elsewhere, as before.
pub fn checklist(text: &str) {
    let style = style();
    if !style.rich {
        println!("{text}");
        return;
    }
    let columns = terminal_width(Target::Stdout);
    let shown = crate::paths::tilde_text(text);
    let block = checklist_block(&shown, columns, style);
    write_out(Target::Stdout, &block);
}

/// A command's result. On the rail, `summary` as a note; elsewhere `plain`, as before.
pub fn summary(plain: &str, summary: &Summary) {
    let style = style();
    let mut view = view_lock();
    erase_frame(&mut view);
    if !rich_view(&view, style) {
        println!("{plain}");
        return;
    }
    let columns = terminal_width(Target::Stdout);
    let (block, last) = summary_block(summary, view.last, columns, style);
    write_out(Target::Stdout, &block);
    view.last = last;
    view.done = Some(done_message(&summary.hint, style));
}

/// A long step of a command, such as a build. Off the rail: its line, then the stderr spinner.
pub fn task(plain_line: &str, label: &str, done_label: &str) -> Wait {
    let style = style();
    if !is_open() {
        say(plain_line);
        return start_wait(label, false, style);
    }
    let mut wait = start_wait(label, true, style);
    wait.done_label = done_label.to_string();
    wait
}

/// The tests between sessions. They print their own result lines, so the spinner leaves none.
pub fn tests() -> Wait {
    let style = style();
    if !is_open() {
        return start_wait("running the tests", false, style);
    }
    start_wait("Running the tests", true, style)
}

impl Wait {
    /// Stops the spinner; on the rail, leaves the step's line with its time, ◇ or a red ▲.
    pub fn done(mut self, ok: bool) {
        self.halt();
        if !self.rich {
            return;
        }
        let timer = timer_text(self.started.elapsed());
        let mut kind = Kind::Step;
        let mut label = &self.done_label;
        if !ok {
            kind = Kind::Failed;
            label = &self.label;
        }
        let line = format!("{label} {timer}");
        show(kind, &line);
    }

    fn halt(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Joined before taking the lock: the thread may be waiting for it to draw.
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
        let mut view = view_lock();
        erase_frame(&mut view);
        drop(view);
        *activity_lock() = None;
    }
}

impl Drop for Wait {
    fn drop(&mut self) {
        self.halt();
    }
}

fn style() -> Style {
    *STYLE.get_or_init(detect_style)
}

fn detect_style() -> Style {
    let term = env::var("TERM").unwrap_or_default();
    let usable_term = usable(&term);
    let on_terminal = io::stdout().is_terminal();
    let embedded = embedded_columns().is_some();
    let rich = (on_terminal || embedded) && usable_term;
    // https://no-color.org: set and not empty.
    let no_color = env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty());
    let color = rich && !no_color;
    let unicode = term != "linux";
    Style { rich, color, unicode }
}

fn usable(term: &str) -> bool {
    let has_term = !term.is_empty();
    let dumb = term == "dumb";
    has_term && !dumb
}

fn rich_view(view: &View, style: Style) -> bool {
    style.rich && view.open
}

fn symbols(style: Style) -> &'static Symbols {
    if style.unicode {
        return &UNICODE_SYMBOLS;
    }
    &ASCII_SYMBOLS
}

fn show(kind: Kind, text: &str) {
    let style = style();
    let mut view = view_lock();
    erase_frame(&mut view);
    if !rich_view(&view, style) {
        println!("{text}");
        return;
    }
    let (block, last) = render(kind, text, view.last, style);
    write_out(Target::Stdout, &block);
    view.last = last;
}

fn print_report(text: &str, ending: &str) {
    let style = style();
    let mut view = view_lock();
    erase_frame(&mut view);
    if !rich_view(&view, style) {
        print!("{text}{ending}");
        return;
    }
    let report = Report::of(text);
    let columns = terminal_width(Target::Stdout);
    let (block, last) = report_block(&report, view.last, columns, style);
    write_out(Target::Stdout, &block);
    view.last = last;
    if let Some(next) = report.next {
        view.next = Some(next);
    }
}

impl Report {
    fn of(text: &str) -> Report {
        let mut report = Report::default();
        let trimmed = text.trim_end_matches('\n');
        if trimmed.is_empty() {
            return report;
        }
        for line in trimmed.split('\n') {
            report.take(line);
        }
        report
    }

    fn take(&mut self, line: &str) {
        let indented = line.starts_with("  ");
        let goes_on = self.in_warning && indented;
        if let (true, Some(warning)) = (goes_on, self.warnings.last_mut()) {
            warning.push('\n');
            warning.push_str(line);
            return;
        }
        self.in_warning = false;
        if let Some(rest) = line.strip_prefix("Warning: ") {
            self.warnings.push(rest.to_string());
            self.in_warning = true;
            return;
        }
        if line.starts_with("Next: ") {
            self.next = Some(line.to_string());
            return;
        }
        let nothing_yet = self.title.is_none() && self.body.is_empty();
        let result = line.strip_prefix("Result: ");
        if let (true, Some(rest)) = (nothing_yet, result) {
            self.stopped = rest.starts_with("stopped");
            self.title = Some(title_of(rest));
            return;
        }
        self.body.push(line.to_string());
    }
}

/// "nothing to archive." reads as a title once capitalized; the program's name stays lowercase.
fn title_of(result: &str) -> String {
    if result.starts_with("claude-shield") {
        return result.to_string();
    }
    capitalized(result)
}

fn report_block(report: &Report, last: Last, columns: usize, style: Style) -> (String, Last) {
    let (mut block, ends) = main_block(report, last, columns, style);
    let (warnings, after) = warning_blocks(&report.warnings, ends, columns, style);
    block.push_str(&warnings);
    (block, after)
}

/// clack never wraps a note's title, so a title too wide for the terminal gets a ◇ line instead.
fn main_block(report: &Report, last: Last, columns: usize, style: Style) -> (String, Last) {
    let symbols = symbols(style);
    let has_body = !report.body.is_empty();
    let Some(title) = &report.title else {
        if !has_body {
            return (String::new(), last);
        }
        let body = report.body.join("\n");
        return text_block(&body, last, style);
    };
    if report.stopped {
        return marked_with_body(symbols.error, Color::Red, title, &report.body, last, style);
    }
    if !has_body {
        return mark_block(symbols.step, Color::Green, title, last, style);
    }
    let title_width = title.chars().count();
    let title_fits = title_width + 6 <= columns;
    if !title_fits {
        return marked_with_body(symbols.step, Color::Green, title, &report.body, last, style);
    }
    let room = columns.saturating_sub(6);
    let rows = text_rows(&report.body, room);
    let block = note_block(title, &rows, last, style);
    (block, Last::Mark)
}

fn marked_with_body(symbol: &str, color: Color, title: &str, body: &[String], last: Last, style: Style) -> (String, Last) {
    let mut lines = vec![title.to_string()];
    lines.extend(body.iter().cloned());
    let text = lines.join("\n");
    mark_block(symbol, color, &text, last, style)
}

/// Each line of a text report, wrapped to `room` columns, with its width.
fn text_rows(body: &[String], room: usize) -> Vec<(String, usize)> {
    let mut rows = Vec::new();
    for line in body {
        for row in wrapped(line, room) {
            let width = row.chars().count();
            rows.push((row, width));
        }
    }
    rows
}

/// clack's note: the title on the top border, then each row between two bars, with an empty
/// row above and below them. The rows come wrapped, with their visible width.
fn note_block(title: &str, rows: &[(String, usize)], last: Last, style: Style) -> String {
    let symbols = symbols(style);
    let bar = paint(symbols.bar, Color::Gray, style.color);
    let title_width = title.chars().count();
    let widest = rows.iter().map(|(_, width)| *width).max().unwrap_or(0);
    let len = widest.max(title_width) + 2;
    let mut block = String::new();
    if last != Last::Bar {
        push_line(&mut block, &bar);
    }
    let mark = paint(symbols.step, Color::Green, style.color);
    let shown_title = paint(title, Color::Green, style.color);
    let rule_length = len.saturating_sub(title_width + 1).max(1);
    let rule = format!("{}{}", symbols.bar_h.repeat(rule_length), symbols.corner_top_right);
    let shown_rule = paint(&rule, Color::Gray, style.color);
    push_line(&mut block, &format!("{mark}  {shown_title} {shown_rule}"));
    let empty = (String::new(), 0);
    let framed = std::iter::once(&empty).chain(rows).chain(std::iter::once(&empty));
    for (row, width) in framed {
        let padding = " ".repeat(len - width);
        push_line(&mut block, &format!("{bar}  {row}{padding}{bar}"));
    }
    let bottom_rule = symbols.bar_h.repeat(len + 2);
    let bottom = format!("{}{bottom_rule}{}", symbols.connect_left, symbols.corner_bottom_right);
    push_line(&mut block, &paint(&bottom, Color::Gray, style.color));
    block
}

/// The note, or a ◇ line with the rows behind the bar when the title is too wide for one,
/// then each warning.
fn summary_block(summary: &Summary, last: Last, columns: usize, style: Style) -> (String, Last) {
    let rows = summary_rows(summary, style);
    let title_width = summary.title.chars().count();
    let title_fits = title_width + 6 <= columns;
    let room = columns.saturating_sub(6);
    let rows_fit = rows.iter().all(|row| row_fits(row, room));
    let boxed = title_fits && rows_fit;
    let (mut block, ends) = if boxed {
        let lines = fitted_rows(&rows, room, style);
        let note = note_block(&summary.title, &lines, last, style);
        (note, Last::Mark)
    } else {
        railed_rows(&summary.title, &rows, last, columns, style)
    };
    let (warnings, after) = warning_blocks(&summary.warnings, ends, columns, style);
    block.push_str(&warnings);
    (block, after)
}

/// Each warning after a ▲, wrapped to the terminal like clack's log.warn.
fn warning_blocks(warnings: &[String], last: Last, columns: usize, style: Style) -> (String, Last) {
    let warn = symbols(style).warn;
    let room = columns.saturating_sub(3);
    let mut block = String::new();
    let mut ends = last;
    for warning in warnings {
        let fitted = fitted_text(warning, room);
        let (text, after) = mark_block(warn, Color::Yellow, &fitted, ends, style);
        block.push_str(&text);
        ends = after;
    }
    (block, ends)
}

/// An indented line stays whole: it is a command to copy, and a break would cut it in two.
/// The terminal wraps it on its own, as it does off the rail.
fn fitted_text(text: &str, room: usize) -> String {
    let mut rows = Vec::new();
    for line in text.split('\n') {
        let indented = line.starts_with(' ');
        if indented {
            rows.push(line.to_string());
            continue;
        }
        rows.extend(wrapped(line, room));
    }
    rows.join("\n")
}

fn railed_rows(title: &str, rows: &[Row], last: Last, columns: usize, style: Style) -> (String, Last) {
    let bar = paint(symbols(style).bar, Color::Gray, style.color);
    let (mut block, ends) = mark_block(symbols(style).step, Color::Green, title, last, style);
    let room = columns.saturating_sub(3);
    for (line, _) in fitted_rows(rows, room, style) {
        push_line(&mut block, &rail_line(&bar, &line));
    }
    (block, ends)
}

fn summary_rows(summary: &Summary, style: Style) -> Vec<Row> {
    let mut rows = Vec::new();
    for item in &summary.items {
        rows.push(item_row(item, style));
        for line in &item.lines {
            rows.push(line_row(line, style));
        }
    }
    rows
}

/// "✓ name dim detail", as the skills CLI lists an installed skill.
fn item_row(item: &Item, style: Style) -> Row {
    let mark = item_mark(item, style);
    let color = state_color(item.state);
    let painted = paint(mark, color, style.color);
    let mut lead = format!("{painted} {}", item.name);
    let mut lead_width = mark.chars().count() + 1 + item.name.chars().count();
    let has_detail = !item.detail.is_empty();
    if has_detail {
        lead.push(' ');
        lead_width += 1;
    }
    Row { lead, lead_width, tail: item.detail.clone(), tail_color: Some(Color::Dim) }
}

/// Two columns in, under the item's name: "label: text" with the label dim, or dim text.
fn line_row(line: &Line, style: Style) -> Row {
    if line.label.is_empty() {
        return Row { lead: "  ".to_string(), lead_width: 2, tail: line.text.clone(), tail_color: Some(Color::Dim) };
    }
    let label = format!("{}:", line.label);
    let painted = paint(&label, Color::Dim, style.color);
    let lead = format!("  {painted} ");
    let lead_width = 2 + label.chars().count() + 1;
    Row { lead, lead_width, tail: line.text.clone(), tail_color: None }
}

/// The Linux console has no tool icons, so its items show their state's mark.
fn item_mark(item: &Item, style: Style) -> &'static str {
    if let (true, Some(icon)) = (style.unicode, item.icon) {
        return icon;
    }
    state_mark(item.state, style)
}

fn state_color(state: State) -> Color {
    match state {
        State::Done => Color::Green,
        State::Off => Color::Dim,
        State::Attention => Color::Yellow,
        State::Failed => Color::Red,
    }
}

/// A row's start never wraps, and neither does a path or a command in its tail, so a row whose
/// start or whole tail is wider than the note would push its border off the line.
fn row_fits(row: &Row, room: usize) -> bool {
    let start_fits = row.lead_width < room;
    let tail_room = room.saturating_sub(row.lead_width);
    let tail_stays_whole = keeps_whole(&row.tail, tail_room);
    start_fits && !tail_stays_whole
}

/// Each row wrapped to `room` columns, then painted, with its visible width. A tail that holds a
/// path or a command to copy stays whole, for the terminal to wrap.
fn fitted_rows(rows: &[Row], room: usize, style: Style) -> Vec<(String, usize)> {
    let mut lines = Vec::new();
    for row in rows {
        let tail_room = room.saturating_sub(row.lead_width);
        let indent = " ".repeat(row.lead_width);
        let mut pieces = wrapped(&row.tail, tail_room);
        if keeps_whole(&row.tail, tail_room) {
            pieces = vec![row.tail.clone()];
        }
        for (index, piece) in pieces.iter().enumerate() {
            let mut line = indent.clone();
            if index == 0 {
                line = row.lead.clone();
            }
            let painted = paint_tail(piece, row.tail_color, style);
            line.push_str(&painted);
            let width = row.lead_width + piece.chars().count();
            lines.push((line, width));
        }
    }
    lines
}

fn paint_tail(piece: &str, color: Option<Color>, style: Style) -> String {
    let Some(color) = color.filter(|_| !piece.is_empty()) else {
        return piece.to_string();
    };
    paint(piece, color, style.color)
}

/// A command's "Result:" report the way the skills CLI's init ends, without a rail: a blank line,
/// the result in green (red when `ok` is false), its lines, then the next step. Off a terminal,
/// the text as before.
pub fn result(text: &str, ok: bool) {
    let style = style();
    if !style.rich {
        println!("{text}");
        return;
    }
    let columns = terminal_width(Target::Stdout);
    let shown = crate::paths::tilde_text(text);
    let block = result_block(&shown, ok, columns, style);
    write_out(Target::Stdout, &block);
}

fn result_block(text: &str, ok: bool, columns: usize, style: Style) -> String {
    let mut lines = text.lines();
    let headline = lines.next().unwrap_or_default();
    let result = headline.strip_prefix("Result: ").unwrap_or(headline);
    let mut color = Color::Green;
    if !ok {
        color = Color::Red;
    }
    let mut block = String::from("\n");
    push_line(&mut block, &paint(&title_of(result), color, style.color));
    let mut body = Vec::new();
    let mut next = Vec::new();
    for line in lines {
        let next_started = !next.is_empty() || line.starts_with("Next: ");
        if next_started {
            next.push(line);
        } else {
            body.push(line);
        }
    }
    let room = columns.saturating_sub(3);
    if !body.is_empty() {
        block.push('\n');
    }
    for line in body {
        push_result_row(&mut block, line, room, style);
    }
    if !next.is_empty() {
        block.push('\n');
    }
    for line in next {
        push_next_row(&mut block, line, room, style);
    }
    block.push('\n');
    block
}

/// A line under the result, two columns in. A warning gets the yellow ▲; an indented line, a
/// command or a path to copy, stays whole.
fn push_result_row(block: &mut String, line: &str, room: usize, style: Style) {
    if line.is_empty() {
        block.push('\n');
        return;
    }
    if line.starts_with(' ') {
        push_line(block, &format!("  {line}"));
        return;
    }
    let mut start = "  ".to_string();
    let mut shown = line;
    if let Some(rest) = line.strip_prefix("Warning: ") {
        start = format!("{} ", paint(symbols(style).warn, Color::Yellow, style.color));
        shown = rest;
    }
    if keeps_whole(shown, room) {
        push_line(block, &format!("{start}{shown}"));
        return;
    }
    let mut indent = "  ";
    if shown.starts_with("- ") {
        indent = "    ";
    }
    for (index, piece) in wrapped(shown, room).iter().enumerate() {
        let mut lead = indent.to_string();
        if index == 0 {
            lead = start.clone();
        }
        push_line(block, &format!("{lead}{piece}"));
    }
}

/// A line to copy from stays whole, for the terminal to wrap: one with a word wider than `room`,
/// which a wrap would cut, or one whose wrap would split a `command` between backticks.
fn keeps_whole(line: &str, room: usize) -> bool {
    let long_word = line.split(' ').any(|word| word.chars().count() > room);
    if long_word {
        return true;
    }
    let pieces = wrapped(line, room);
    pieces.iter().any(|piece| piece.matches('`').count() % 2 == 1)
}

/// "Next:" in dim, then the step, as the skills CLI shows its next steps.
fn push_next_row(block: &mut String, line: &str, room: usize, style: Style) {
    let mut pieces = wrapped(line, room);
    if keeps_whole(line, room) {
        pieces = vec![line.to_string()];
    }
    for (index, piece) in pieces.iter().enumerate() {
        let mut row = piece.to_string();
        let first = index == 0;
        if let Some(rest) = piece.strip_prefix("Next:").filter(|_| first) {
            row = format!("{}{rest}", paint("Next:", Color::Dim, style.color));
        }
        push_line(block, &row);
    }
}

fn checklist_block(text: &str, columns: usize, style: Style) -> String {
    let mut lines = text.lines();
    let headline = lines.next().unwrap_or_default();
    let rows: Vec<(Option<State>, &str)> = lines.map(check_row).collect();
    let states = rows.iter().filter_map(|(state, _)| *state);
    let worst = states.max().unwrap_or(State::Done);
    let result = headline.strip_prefix("Result: ").unwrap_or(headline);
    let title = title_of(result);
    let mut block = String::from("\n");
    push_line(&mut block, &paint(&title, state_color(worst), style.color));
    block.push('\n');
    let room = columns.saturating_sub(3);
    for (state, row) in rows {
        let mark = match state {
            Some(state) => paint(state_mark(state, style), state_color(state), style.color),
            None => " ".to_string(),
        };
        for (index, piece) in wrapped(row, room).iter().enumerate() {
            let mut start = "  ".to_string();
            if index == 0 {
                start = format!("{mark} ");
            }
            push_line(&mut block, &format!("{start}{piece}"));
        }
    }
    block.push('\n');
    block
}

/// doctor's "[OK] ", "[WARN] " and "[FAIL] " rows; any other line has no mark.
fn check_row(line: &str) -> (Option<State>, &str) {
    let levels = [("[OK] ", State::Done), ("[WARN] ", State::Attention), ("[FAIL] ", State::Failed)];
    for (prefix, state) in levels {
        if let Some(rest) = line.strip_prefix(prefix) {
            return (Some(state), rest);
        }
    }
    (None, line)
}

fn state_mark(state: State, style: Style) -> &'static str {
    let symbols = symbols(style);
    match state {
        State::Done => symbols.done,
        State::Off => symbols.off,
        State::Attention => symbols.warn,
        State::Failed => symbols.cross,
    }
}

/// The skills CLI's last line: a green "Done!" and a dim hint.
fn done_message(hint: &str, style: Style) -> String {
    let done = paint("Done!", Color::Green, style.color);
    if hint.is_empty() {
        return done;
    }
    let spaced = format!("  {hint}");
    let painted = paint(&spaced, Color::Dim, style.color);
    format!("{done}{painted}")
}

/// clack wraps a note at spaces and breaks only a word longer than the room.
fn wrapped(line: &str, room: usize) -> Vec<String> {
    if room == 0 {
        return vec![line.to_string()];
    }
    let mut rows = Vec::new();
    let mut row = String::new();
    let mut started = false;
    for word in line.split(' ') {
        let row_width = row.chars().count();
        let word_width = word.chars().count();
        let fits = row_width + 1 + word_width <= room;
        if started && fits {
            row.push(' ');
            row.push_str(word);
            continue;
        }
        if started {
            rows.push(std::mem::take(&mut row));
        }
        started = true;
        let mut rest: Vec<char> = word.chars().collect();
        while rest.len() > room {
            let tail = rest.split_off(room);
            rows.push(rest.into_iter().collect());
            rest = tail;
        }
        row = rest.into_iter().collect();
    }
    rows.push(row);
    rows
}

fn render(kind: Kind, text: &str, last: Last, style: Style) -> (String, Last) {
    let symbols = symbols(style);
    match kind {
        Kind::Text => text_block(text, last, style),
        Kind::Step => mark_block(symbols.step, Color::Green, text, last, style),
        Kind::Warn => mark_block(symbols.warn, Color::Yellow, text, last, style),
        Kind::Failed => mark_block(symbols.failed, Color::Red, text, last, style),
        Kind::Error => mark_block(symbols.error, Color::Red, text, last, style),
    }
}

/// clack's log.message: a bar line to set the block apart, then each line behind the bar.
/// Consecutive lines of the run stay one block.
fn text_block(text: &str, last: Last, style: Style) -> (String, Last) {
    let bar = paint(symbols(style).bar, Color::Gray, style.color);
    let after_text = last == Last::Text;
    let after_bar = last == Last::Bar;
    let joined = after_text || after_bar;
    let blank = text.is_empty();
    let mut block = String::new();
    if !joined && !blank {
        push_line(&mut block, &bar);
    }
    for line in text.split('\n') {
        let railed = rail_line(&bar, line);
        push_line(&mut block, &railed);
    }
    let mut ends_with = Last::Text;
    if blank {
        ends_with = Last::Bar;
    }
    (block, ends_with)
}

/// clack's log.step, log.warn and log.error: the mark replaces the bar on the first line.
fn mark_block(symbol: &str, color: Color, text: &str, last: Last, style: Style) -> (String, Last) {
    let bar = paint(symbols(style).bar, Color::Gray, style.color);
    let mark = paint(symbol, color, style.color);
    let mut block = String::new();
    if last != Last::Bar {
        push_line(&mut block, &bar);
    }
    let mut lines = text.split('\n');
    let first = lines.next().unwrap_or_default();
    let first_line = rail_line(&mark, first);
    push_line(&mut block, &first_line);
    for line in lines {
        let railed = rail_line(&bar, line);
        push_line(&mut block, &railed);
    }
    (block, Last::Mark)
}

fn question_block(text: &str, last: Last, style: Style) -> String {
    let symbols = symbols(style);
    let (mut block, _) = mark_block(symbols.active, Color::Claude, text.trim_end(), last, style);
    let bar = paint(symbols.bar, Color::Gray, style.color);
    block.push_str(&bar);
    block.push_str("  ");
    block
}

/// The skills CLI's start: a blank line, the logo when it fits, a blank line, then clack's intro
/// with the name on a badge.
fn intro_block(width: usize, style: Style) -> String {
    let mut block = String::from("\n");
    let logo = logo_lines(width);
    if !logo.is_empty() {
        for (line, shade) in &logo {
            let shaded = paint_shade(line, *shade, style.color);
            push_line(&mut block, &shaded);
        }
        block.push('\n');
    }
    let start = paint(symbols(style).start, Color::Gray, style.color);
    let title = badge(TITLE, style.color);
    let first = format!("{start}  {title}");
    push_line(&mut block, &first);
    block
}

/// The name on one line, in the big font when it fits, else the small one. Only a terminal
/// under 50 columns gets the small font on two lines, and one under 24 gets no logo.
fn logo_lines(width: usize) -> Vec<(String, u8)> {
    let big = side_by_side(&BIG_CLAUDE, &BIG_SHIELD, BIG_GAP);
    if fits(&big, width) {
        return shaded(big, &BIG_SHADES);
    }
    let small = side_by_side(&SMALL_CLAUDE, &SMALL_SHIELD, SMALL_GAP);
    if fits(&small, width) {
        return shaded(small, &SMALL_SHADES);
    }
    let mut stacked = shaded(to_lines(&SMALL_CLAUDE), &SMALL_SHADES);
    stacked.extend(shaded(to_lines(&SMALL_SHIELD), &SMALL_SHADES));
    let stacked_lines: Vec<String> = stacked.iter().map(|(line, _)| line.clone()).collect();
    if fits(&stacked_lines, width) {
        return stacked;
    }
    Vec::new()
}

fn side_by_side(left: &[&str], right: &[&str], gap: &str) -> Vec<String> {
    let pairs = left.iter().zip(right);
    pairs.map(|(left_line, right_line)| format!("{left_line}{gap}{right_line}")).collect()
}

fn to_lines(rows: &[&str]) -> Vec<String> {
    rows.iter().map(|row| row.to_string()).collect()
}

/// A line as wide as the terminal may wrap, so the logo needs one more column.
fn fits(lines: &[String], width: usize) -> bool {
    let widest = lines.iter().map(|line| line.chars().count()).max().unwrap_or(0);
    widest < width
}

fn shaded(lines: Vec<String>, shades: &[u8]) -> Vec<(String, u8)> {
    lines.into_iter().zip(shades.iter().copied()).collect()
}

/// clack's outro: a bar line, then └ with the message, then a blank line.
fn outro_block(message: &str, last: Last, style: Style) -> String {
    let symbols = symbols(style);
    let bar = paint(symbols.bar, Color::Gray, style.color);
    let end = paint(symbols.end, Color::Gray, style.color);
    let mut block = String::new();
    if last != Last::Bar {
        push_line(&mut block, &bar);
    }
    let closing = rail_line(&end, message);
    push_line(&mut block, &closing);
    block.push('\n');
    block
}

fn outro_message(stored: Option<String>, done: Option<String>, code: i32, style: Style) -> String {
    if let Some(next) = stored {
        return next;
    }
    if code != 0 {
        return String::new();
    }
    done.unwrap_or_else(|| paint("Done!", Color::Green, style.color))
}

fn rail_line(prefix: &str, line: &str) -> String {
    if line.is_empty() {
        return prefix.to_string();
    }
    format!("{prefix}  {line}")
}

fn push_line(block: &mut String, line: &str) {
    block.push_str(line);
    block.push('\n');
}

/// Named ANSI colors, so the user's theme picks the shades, and Claude's orange; each reset inside the same text.
fn paint(text: &str, color: Color, on: bool) -> String {
    if !on {
        return text.to_string();
    }
    let (code, reset) = match color {
        Color::Gray => ("90", "39"),
        Color::Green => ("32", "39"),
        Color::Yellow => ("33", "39"),
        Color::Red => ("31", "39"),
        Color::Claude => ("38;5;173", "39"),
        Color::Dim => ("2", "22"),
    };
    format!("\x1b[{code}m{text}\x1b[{reset}m")
}

fn paint_shade(text: &str, shade: u8, on: bool) -> String {
    if !on {
        return text.to_string();
    }
    format!("\x1b[38;5;{shade}m{text}\x1b[39m")
}

/// The skills CLI's title badge, black on Claude's orange instead of cyan.
fn badge(text: &str, on: bool) -> String {
    if !on {
        return text.to_string();
    }
    format!("\x1b[48;5;173m\x1b[30m{text}\x1b[39m\x1b[49m")
}

fn start_wait(label: &str, rich: bool, style: Style) -> Wait {
    *activity_lock() = None;
    let started = Instant::now();
    let stop = Arc::new(AtomicBool::new(false));
    let target = target_of(rich);
    let mut thread = None;
    if can_animate(target) {
        let thread_stop = Arc::clone(&stop);
        let thread_label = label.to_string();
        let builder = thread::Builder::new().name("progress".to_string());
        let spawned = builder.spawn(move || draw_until_stopped(&thread_label, rich, started, style, &thread_stop));
        thread = spawned.ok();
    }
    Wait { stop, thread, started, label: label.to_string(), done_label: label.to_string(), rich }
}

/// The rail draws on stdout with the rest of the run; plain lines may go to a file, so their
/// spinner goes to stderr.
fn target_of(rich: bool) -> Target {
    if rich {
        return Target::Stdout;
    }
    Target::Stderr
}

fn can_animate(target: Target) -> bool {
    let on_terminal = match target {
        Target::Stdout => io::stdout().is_terminal(),
        Target::Stderr => io::stderr().is_terminal() && !stdout_is_pipe(),
    };
    let term = env::var("TERM").unwrap_or_default();
    on_terminal && usable(&term)
}

/// A pipe on stdout may lead to a pager on the same terminal, such as `| less`, where a frame
/// drawn on stderr would land on its screen.
fn stdout_is_pipe() -> bool {
    let Ok(descriptor) = io::stdout().as_fd().try_clone_to_owned() else {
        return false;
    };
    let file = std::fs::File::from(descriptor);
    let Ok(metadata) = file.metadata() else {
        return false;
    };
    metadata.file_type().is_fifo()
}

fn draw_until_stopped(label: &str, rich: bool, started: Instant, style: Style, stop: &AtomicBool) {
    wait_for(FIRST_FRAME_AFTER, stop);
    let (frames, tick) = frames_of(rich, style);
    let mut index = 0;
    let mut bar_due = rich;
    while !stop.load(Ordering::SeqCst) {
        let frame = frames[index % frames.len()];
        let drawn = draw(frame, label, bar_due, started.elapsed(), style, rich);
        if drawn {
            bar_due = false;
        }
        index += 1;
        wait_for(tick, stop);
    }
}

fn frames_of(rich: bool, style: Style) -> (&'static [&'static str], Duration) {
    if rich {
        let symbols = symbols(style);
        return (symbols.frames, symbols.tick);
    }
    if style.unicode {
        return (&PLAIN_UNICODE_FRAMES, PLAIN_TICK);
    }
    (&PLAIN_ASCII_FRAMES, PLAIN_TICK)
}

/// park_timeout can wake early, so the deadline and the stop flag decide.
fn wait_for(duration: Duration, stop: &AtomicBool) {
    let deadline = Instant::now() + duration;
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        thread::park_timeout(deadline - now);
    }
}

/// `bar_due` until the wait's first frame: a frame drawn again after a printed line, such as a
/// test result, goes right under it, so no bar is left between two of them. False when the
/// frame could not be drawn.
fn draw(frame: &str, label: &str, bar_due: bool, elapsed: Duration, style: Style, rich: bool) -> bool {
    let target = target_of(rich);
    if !in_foreground(target) {
        return false;
    }
    // A line as wide as the terminal wraps, and the erase would only clear its last row.
    let columns = terminal_width(target).saturating_sub(1);
    let activity = activity_lock().clone();
    let shown = shown_label(label, activity.as_deref(), rich, style);
    let line = frame_text(frame, &shown, rich, elapsed, columns, style);
    let mut view = view_lock();
    let mut text = String::new();
    let after_bar = view.last == Last::Bar;
    let needs_bar = bar_due && !after_bar;
    if needs_bar {
        let bar = paint(symbols(style).bar, Color::Gray, style.color);
        push_line(&mut text, &bar);
        view.last = Last::Bar;
    }
    text.push_str(ERASE_LINE);
    text.push_str(&line);
    write_out(target, &text);
    view.frame_on = Some(target);
    true
}

/// On the rail the session's label stays and its activity follows; the plain spinner has only
/// "Claude is working", which the activity replaces.
fn shown_label(label: &str, activity: Option<&str>, rich: bool, style: Style) -> String {
    let Some(activity) = activity else {
        return label.to_string();
    };
    if !rich {
        return activity.to_string();
    }
    let dot = symbols(style).dot;
    format!("{label} {dot} {activity}")
}

/// The time always shows: the label, with its activity at the end, is what gets cut.
fn frame_text(frame: &str, label: &str, rich: bool, elapsed: Duration, columns: usize, style: Style) -> String {
    if !rich {
        let elapsed_text = elapsed_text(elapsed);
        let around = frame.chars().count() + elapsed_text.chars().count() + 5;
        let label_room = columns.saturating_sub(around);
        let fitted = cut_to_width(label, label_room);
        return format!("  {frame} {fitted}, {elapsed_text}");
    }
    let timer = timer_text(elapsed);
    // The visible text is fitted first, then colored, so no escape code is ever cut.
    let around = frame.chars().count() + timer.chars().count() + 3;
    let label_room = columns.saturating_sub(around);
    let fitted = cut_to_width(label, label_room);
    let painted = paint(frame, Color::Claude, style.color);
    format!("{painted}  {fitted} {timer}")
}

/// After Ctrl-Z and `bg`, the run keeps going in the background and must not draw over the shell.
fn in_foreground(target: Target) -> bool {
    let fd = fd_of(target);
    // SAFETY: tcgetpgrp only reads the terminal's foreground group; the fd is a terminal.
    let terminal_group = unsafe { libc::tcgetpgrp(fd) };
    // SAFETY: getpgrp cannot fail.
    let own_group = unsafe { libc::getpgrp() };
    terminal_group == own_group
}

fn terminal_width(target: Target) -> usize {
    let embedded = embedded_columns().filter(|_| target == Target::Stdout);
    if let Some(columns) = embedded {
        return columns;
    }
    let fd = fd_of(target);
    let mut size = libc::winsize { ws_row: 0, ws_col: 0, ws_xpixel: 0, ws_ypixel: 0 };
    let size_pointer: *mut libc::winsize = &mut size;
    // SAFETY: TIOCGWINSZ writes one winsize through the pointer, which outlives the call.
    let answer = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, size_pointer) };
    let known = answer == 0 && size.ws_col > 0;
    if !known {
        return FALLBACK_WIDTH;
    }
    usize::from(size.ws_col)
}

fn fd_of(target: Target) -> libc::c_int {
    match target {
        Target::Stdout => libc::STDOUT_FILENO,
        Target::Stderr => libc::STDERR_FILENO,
    }
}

/// One write, then a flush: stdout holds text until a newline, and a frame has none.
fn write_out(target: Target, text: &str) {
    match target {
        Target::Stdout => {
            let mut out = io::stdout().lock();
            let _ = out.write_all(text.as_bytes());
            let _ = out.flush();
        }
        Target::Stderr => {
            let _ = io::stderr().write_all(text.as_bytes());
        }
    }
}

fn erase_frame(view: &mut MutexGuard<'static, View>) {
    let Some(target) = view.frame_on.take() else {
        return;
    };
    write_out(target, ERASE_LINE);
}

/// A panic while printing must not stop every later line from printing.
fn view_lock() -> MutexGuard<'static, View> {
    VIEW.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn activity_lock() -> MutexGuard<'static, Option<String>> {
    ACTIVITY.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let upper: String = first.to_uppercase().collect();
    format!("{upper}{}", chars.as_str())
}

/// A character outside ASCII counts as two columns, which is the most a terminal gives one: the
/// cut may come early, but a wide character never makes the line wrap.
fn cut_to_width(line: &str, columns: usize) -> String {
    let mut used = 0;
    let mut kept = String::new();
    for character in line.chars() {
        let width = columns_of(character);
        if used + width > columns {
            break;
        }
        used += width;
        kept.push(character);
    }
    kept
}

fn columns_of(character: char) -> usize {
    if character.is_ascii() {
        return 1;
    }
    2
}

/// Model-written text goes into a frame erased with a carriage return: a newline would break
/// the erase, and an escape code would reach the terminal.
fn one_line(text: &str) -> String {
    let head = text.chars().take(ACTIVITY_CHARS);
    let spaced: String = head.map(visible_or_space).collect();
    let words: Vec<&str> = spaced.split_whitespace().collect();
    words.join(" ")
}

fn visible_or_space(character: char) -> char {
    if character.is_control() {
        return ' ';
    }
    character
}

/// clack's timer indicator: "[5s]", then "[1m 5s]".
fn timer_text(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    let minutes = seconds / 60;
    let rest = seconds % 60;
    if minutes > 0 {
        return format!("[{minutes}m {rest}s]");
    }
    format!("[{rest}s]")
}

fn elapsed_text(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    if seconds < 60 {
        return format!("{seconds}s");
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        let rest = seconds % 60;
        return format!("{minutes}m {rest:02}s");
    }
    let hours = minutes / 60;
    let rest = minutes % 60;
    format!("{hours}h {rest:02}m")
}

#[cfg(test)]
mod tests {
    use super::*;

    const RICH: Style = Style { rich: true, color: false, unicode: true };
    const COLORED: Style = Style { rich: true, color: true, unicode: true };
    const ASCII: Style = Style { rich: true, color: false, unicode: false };

    #[test]
    fn elapsed_text_grows_from_seconds_to_hours() {
        assert_eq!(elapsed_text(Duration::from_secs(0)), "0s");
        assert_eq!(elapsed_text(Duration::from_millis(59_999)), "59s");
        assert_eq!(elapsed_text(Duration::from_secs(60)), "1m 00s");
        assert_eq!(elapsed_text(Duration::from_secs(65)), "1m 05s");
        assert_eq!(elapsed_text(Duration::from_secs(3599)), "59m 59s");
        assert_eq!(elapsed_text(Duration::from_secs(3600)), "1h 00m");
        assert_eq!(elapsed_text(Duration::from_secs(3720)), "1h 02m");
    }

    #[test]
    fn timer_text_matches_clack() {
        assert_eq!(timer_text(Duration::from_secs(5)), "[5s]");
        assert_eq!(timer_text(Duration::from_secs(65)), "[1m 5s]");
        assert_eq!(timer_text(Duration::from_secs(3725)), "[62m 5s]");
    }

    #[test]
    fn plain_frame_names_the_wait_and_its_time() {
        let line = frame_text("⠋", "Claude is working", false, Duration::from_secs(65), 80, RICH);
        assert_eq!(line, "  ⠋ Claude is working, 1m 05s");
    }

    #[test]
    fn plain_frame_keeps_the_time_when_the_label_is_cut() {
        let line = frame_text("⠋", "Claude is working", false, Duration::from_secs(12), 12, RICH);
        assert_eq!(line, "  ⠋ Cla, 12s");
    }

    #[test]
    fn the_activity_follows_the_label_on_the_rail_and_replaces_it_elsewhere() {
        let label = "Build session 1: haiku, effort low";
        let rich = shown_label(label, Some("Reading src/main.rs"), true, RICH);
        assert_eq!(rich, "Build session 1: haiku, effort low · Reading src/main.rs");
        let ascii = shown_label(label, Some("Reading src/main.rs"), true, ASCII);
        assert_eq!(ascii, "Build session 1: haiku, effort low - Reading src/main.rs");
        let plain = shown_label("Claude is working", Some("Reading src/main.rs"), false, RICH);
        assert_eq!(plain, "Reading src/main.rs");
        assert_eq!(shown_label(label, None, true, RICH), label);
    }

    #[test]
    fn a_long_activity_is_cut_before_the_timer() {
        let shown = shown_label("Build session 1: haiku, effort low", Some("Running cargo test -q"), true, RICH);
        let line = frame_text("◒", &shown, true, Duration::from_secs(65), 52, RICH);
        assert_eq!(line, "◒  Build session 1: haiku, effort low · Run [1m 5s]");
    }

    #[test]
    fn a_character_outside_ascii_counts_as_two_columns() {
        assert_eq!(cut_to_width("añb", 3), "añ");
        assert_eq!(cut_to_width("日本語", 5), "日本");
        assert_eq!(cut_to_width("abc", 5), "abc");
    }

    #[test]
    fn an_activity_becomes_one_line_without_control_characters() {
        assert_eq!(one_line("cat <<EOF\n  x\tdone\r\nEOF"), "cat <<EOF x done EOF");
        assert_eq!(one_line("echo \u{1b}[31mred\u{7}"), "echo [31mred");
        let long = "x".repeat(1000);
        assert_eq!(one_line(&long).chars().count(), ACTIVITY_CHARS);
    }

    #[test]
    fn rich_frame_keeps_the_timer_when_the_label_is_cut() {
        let label = "Build session 1: haiku, effort low";
        let full = frame_text("◒", label, true, Duration::from_secs(65), 80, RICH);
        assert_eq!(full, "◒  Build session 1: haiku, effort low [1m 5s]");
        let narrow = frame_text("◒", label, true, Duration::from_secs(65), 24, RICH);
        assert_eq!(narrow, "◒  Build session [1m 5s]");
        assert_eq!(narrow.chars().count(), 24);
    }

    #[test]
    fn rich_frame_colors_only_the_frame() {
        let line = frame_text("◒", "Plan", true, Duration::from_secs(2), 80, COLORED);
        assert_eq!(line, "\x1b[38;5;173m◒\x1b[39m  Plan [2s]");
    }

    #[test]
    fn text_lines_follow_one_bar_line() {
        let (block, last) = text_block("Plan: add a page\nSmall plan.", Last::Mark, RICH);
        assert_eq!(block, "│\n│  Plan: add a page\n│  Small plan.\n");
        assert_eq!(last, Last::Text);
        let (more, _) = text_block("Next line", Last::Text, RICH);
        assert_eq!(more, "│  Next line\n");
    }

    #[test]
    fn an_empty_line_is_a_bare_bar() {
        let (block, last) = text_block("", Last::Text, RICH);
        assert_eq!(block, "│\n");
        assert_eq!(last, Last::Bar);
        let (inner, _) = text_block("a\n\nb", Last::Bar, RICH);
        assert_eq!(inner, "│  a\n│\n│  b\n");
    }

    #[test]
    fn a_mark_takes_the_place_of_the_bar() {
        let (block, last) = mark_block("▲", Color::Yellow, "Warning: one\nsecond line", Last::Text, RICH);
        assert_eq!(block, "│\n▲  Warning: one\n│  second line\n");
        assert_eq!(last, Last::Mark);
        let (after_bar, _) = mark_block("◇", Color::Green, "Plan [2s]", Last::Bar, RICH);
        assert_eq!(after_bar, "◇  Plan [2s]\n");
    }

    #[test]
    fn colors_reset_inside_each_symbol() {
        let (block, _) = mark_block("◇", Color::Green, "Plan [2s]", Last::Mark, COLORED);
        assert_eq!(block, "\x1b[90m│\x1b[39m\n\x1b[32m◇\x1b[39m  Plan [2s]\n");
    }

    #[test]
    fn the_linux_console_gets_clack_fallbacks() {
        let (block, _) = render(Kind::Step, "Plan [2s]", Last::Mark, ASCII);
        assert_eq!(block, "|\no  Plan [2s]\n");
        let (frames, tick) = frames_of(true, ASCII);
        assert_eq!(frames, ["•", "o", "O", "0"]);
        assert_eq!(tick, Duration::from_millis(120));
    }

    #[test]
    fn the_intro_shows_the_logo_only_when_it_fits() {
        let wide = intro_block(80, RICH);
        assert!(wide.starts_with("\n█▀▀ █   █▀█ █ █ █▀▄ █▀▀   █▀▀ █ █ ▀█▀"));
        assert!(wide.ends_with("\n\n┌   claude-shield \n"));
        let tiny = intro_block(20, RICH);
        assert_eq!(tiny, "\n┌   claude-shield \n");
    }

    fn logo_widths(width: usize) -> Vec<usize> {
        logo_lines(width).iter().map(|(line, _)| line.chars().count()).collect()
    }

    #[test]
    fn the_logo_stays_on_one_line_down_to_fifty_columns() {
        assert_eq!(logo_widths(95), [94; 6]);
        assert_eq!(logo_widths(94), [49; 3]);
        assert_eq!(logo_widths(50), [49; 3]);
        assert_eq!(logo_widths(49), [23; 6]);
        assert_eq!(logo_widths(24), [23; 6]);
        assert!(logo_widths(23).is_empty());
    }

    #[test]
    fn the_logo_reads_claude_then_shield_in_orange_shades() {
        let big = logo_lines(120);
        assert!(big[0].0.starts_with(" ██████╗██╗      █████╗"));
        assert!(big[0].0.ends_with("███████╗  ███████╗██╗  ██╗██╗███████╗██╗     ██████╗ "));
        let shades: Vec<u8> = big.iter().map(|(_, shade)| *shade).collect();
        assert_eq!(shades, BIG_SHADES);
        let stacked = logo_lines(30);
        assert_eq!(stacked[0].0, SMALL_CLAUDE[0]);
        assert_eq!(stacked[3].0, SMALL_SHIELD[0]);
        assert_eq!(stacked[3].1, SMALL_SHADES[0]);
    }

    #[test]
    fn the_outro_closes_with_next_or_done() {
        let stored = Some("Next: type /code-review.".to_string());
        let next = outro_message(stored, None, 2, RICH);
        assert_eq!(outro_block(&next, Last::Text, RICH), "│\n└  Next: type /code-review.\n\n");
        let done = outro_message(None, None, 0, RICH);
        assert_eq!(outro_block(&done, Last::Bar, RICH), "└  Done!\n\n");
        let stopped = outro_message(None, None, 1, RICH);
        let hinted = Some("Done!  Open a new session.".to_string());
        assert_eq!(outro_message(None, hinted.clone(), 0, RICH), "Done!  Open a new session.");
        assert_eq!(outro_message(None, hinted, 1, RICH), "");
        assert_eq!(outro_block(&stopped, Last::Mark, RICH), "│\n└\n\n");
    }

    #[test]
    fn a_question_leaves_the_cursor_behind_the_bar() {
        let prompt = question_block("Type \"go\" to build it: ", Last::Text, RICH);
        assert_eq!(prompt, "│\n◆  Type \"go\" to build it:\n│  ");
    }

    fn report_text(text: &str, columns: usize) -> String {
        let report = Report::of(text);
        let (block, _) = report_block(&report, Last::Mark, columns, RICH);
        block
    }

    #[test]
    fn a_report_splits_into_title_body_warnings_and_next() {
        let report = Report::of("Result: it works.\nWarning: old file\n- a\n- b\nNext: run doctor.\n");
        assert_eq!(report.title.as_deref(), Some("It works."));
        assert!(!report.stopped);
        assert_eq!(report.body, ["- a", "- b"]);
        assert_eq!(report.warnings, ["old file"]);
        assert_eq!(report.next.as_deref(), Some("Next: run doctor."));
    }

    #[test]
    fn indented_lines_after_a_warning_stay_with_it() {
        let text = "Result: claude-shield 0.1.0 is installed.\nWarning: not in PATH.\n  Run this once:\n  echo x\n- Hooks: five";
        let report = Report::of(text);
        assert_eq!(report.title.as_deref(), Some("claude-shield 0.1.0 is installed."));
        assert_eq!(report.warnings, ["not in PATH.\n  Run this once:\n  echo x"]);
        assert_eq!(report.body, ["- Hooks: five"]);
    }

    #[test]
    fn the_result_lines_become_a_clack_note() {
        let block = report_text("Result: done\n- a longer line\nWarning: careful", 80);
        let expected = "│\n◇  Done ────────────╮\n│                   │\n│  - a longer line  │\n│                   │\n├───────────────────╯\n│\n▲  careful\n";
        assert_eq!(block, expected);
    }

    #[test]
    fn every_note_row_has_the_same_width() {
        let block = report_text("Result: claude-shield is installed.\n- Settings backup: /Users/someone/.claude-shield/backups/settings.20261128-044614.json\n- Hooks: one, two", 50);
        let rows: Vec<&str> = block.lines().skip(1).collect();
        for row in &rows {
            assert_eq!(row.chars().count(), 50, "{row:?}");
        }
        assert!(block.contains("│  - Settings backup:"));
    }

    #[test]
    fn a_title_too_wide_for_a_note_gets_a_mark_line() {
        let block = report_text("Result: a title much wider than this narrow terminal\n- a", 30);
        assert_eq!(block, "│\n◇  A title much wider than this narrow terminal\n│  - a\n");
    }

    #[test]
    fn a_stopped_result_is_an_error_and_a_lone_result_a_step() {
        let stopped = report_text("Result: stopped. no git here.\n- why", 80);
        assert_eq!(stopped, "│\n■  Stopped. no git here.\n│  - why\n");
        let lone = report_text("Result: nothing to archive.", 80);
        assert_eq!(lone, "│\n◇  Nothing to archive.\n");
        let untitled = report_text("No saving this week.\nTotal $0.00", 80);
        assert_eq!(untitled, "│\n│  No saving this week.\n│  Total $0.00\n");
    }

    #[test]
    fn notes_wrap_at_spaces_and_break_only_long_words() {
        assert_eq!(wrapped("one two three", 7), ["one two", "three"]);
        assert_eq!(wrapped("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(wrapped("  indented", 20), ["  indented"]);
        assert_eq!(wrapped("", 5), [""]);
    }

    fn install_summary() -> Summary {
        let program = Item {
            icon: None,
            state: State::Done,
            name: "~/.claude-shield/bin/claude-shield".to_string(),
            detail: String::new(),
            lines: vec![Line::labeled("profile", "max100")],
        };
        let rtk = Item { icon: Some("❯"), state: State::Done, name: "rtk".to_string(), detail: "already installed".to_string(), lines: Vec::new() };
        let caveman = Item {
            icon: Some("♣"),
            state: State::Off,
            name: "caveman".to_string(),
            detail: "left out, as you answered".to_string(),
            lines: vec![Line::note("To add it later: npm install -g @caveman-ai/cli")],
        };
        Summary {
            title: "Installed claude-shield 0.1.0".to_string(),
            items: vec![program, rtk, caveman],
            warnings: vec!["not in PATH".to_string()],
            hint: "Open a new Claude session to use it.".to_string(),
        }
    }

    fn without_escapes(text: &str) -> String {
        let mut kept = String::new();
        let mut in_escape = false;
        for character in text.chars() {
            if character == '\x1b' {
                in_escape = true;
                continue;
            }
            if in_escape {
                in_escape = character != 'm';
                continue;
            }
            kept.push(character);
        }
        kept
    }

    fn boxed_rows(block: &str) -> Vec<String> {
        let visible = without_escapes(block);
        visible.lines().filter(|line| line.starts_with("│  ")).map(str::to_string).collect()
    }

    #[test]
    fn a_summary_lists_each_item_with_its_mark_like_the_skills_cli() {
        let (block, last) = summary_block(&install_summary(), Last::Mark, 80, RICH);
        assert!(block.starts_with("│\n◇  Installed claude-shield 0.1.0 ─"), "{block}");
        for row in ["│  ✓ ~/.claude-shield/bin/claude-shield", "│    profile: max100", "│  ❯ rtk already installed"] {
            assert!(block.contains(row), "{row} in {block}");
        }
        assert!(block.contains("│  ♣ caveman left out, as you answered"), "{block}");
        assert!(block.contains("│    To add it later: npm install -g @caveman-ai/cli"), "{block}");
        assert!(block.ends_with("╯\n│\n▲  not in PATH\n"), "{block}");
        assert_eq!(last, Last::Mark);
        let widths: Vec<usize> = boxed_rows(&block).iter().map(|row| row.chars().count()).collect();
        assert!(widths.iter().all(|width| *width == widths[0]), "{widths:?}");
    }

    #[test]
    fn colors_show_the_state_and_keep_the_box_straight() {
        let (block, _) = summary_block(&install_summary(), Last::Mark, 80, COLORED);
        assert!(block.contains("\x1b[32m❯\x1b[39m rtk \x1b[2malready installed\x1b[22m"), "{block:?}");
        assert!(block.contains("\x1b[2m♣\x1b[22m caveman"), "{block:?}");
        assert!(block.contains("  \x1b[2mprofile:\x1b[22m max100"), "{block:?}");
        let widths: Vec<usize> = boxed_rows(&block).iter().map(|row| row.chars().count()).collect();
        assert!(widths.iter().all(|width| *width == widths[0]), "{widths:?}");
    }

    #[test]
    fn the_linux_console_shows_state_marks_instead_of_icons() {
        let (block, _) = summary_block(&install_summary(), Last::Mark, 80, ASCII);
        assert!(block.contains("|  + rtk already installed"), "{block}");
        assert!(block.contains("|  - caveman left out"), "{block}");
        assert!(block.contains("|  + ~/.claude-shield/bin/claude-shield"), "{block}");
    }

    #[test]
    fn a_long_detail_wraps_under_its_own_start() {
        let item = Item {
            icon: Some("❯"),
            state: State::Done,
            name: "rtk".to_string(),
            detail: "hook added to Claude Code (rtk init --global)".to_string(),
            lines: Vec::new(),
        };
        let summary = Summary { title: "T".to_string(), items: vec![item], warnings: Vec::new(), hint: String::new() };
        let (block, _) = summary_block(&summary, Last::Bar, 30, RICH);
        let rows = boxed_rows(&block);
        assert_eq!(rows[1].trim_end_matches('│').trim_end(), "│  ❯ rtk hook added to");
        assert_eq!(rows[2].trim_end_matches('│').trim_end(), "│        Claude Code (rtk");
        assert_eq!(rows[3].trim_end_matches('│').trim_end(), "│        init --global)");
    }

    #[test]
    fn a_title_too_wide_for_a_note_keeps_the_items_behind_the_bar() {
        let (block, _) = summary_block(&install_summary(), Last::Mark, 30, RICH);
        assert!(block.starts_with("│\n◇  Installed claude-shield 0.1.0\n│  ✓ ~/.claude-shield/bin/claude-shield\n"), "{block}");
        assert!(block.contains("│  ❯ rtk already installed\n"), "{block}");
    }

    #[test]
    fn an_item_too_wide_for_a_note_keeps_the_items_behind_the_bar() {
        let (block, _) = summary_block(&install_summary(), Last::Mark, 40, RICH);
        assert!(block.starts_with("│\n◇  Installed claude-shield 0.1.0\n│  ✓ ~/.claude-shield/bin/claude-shield\n"), "{block}");
    }

    #[test]
    fn a_path_too_wide_for_a_note_stays_whole_behind_the_bar() {
        let backup = "~/.claude-shield/backups/settings.20261128-095432.json";
        let mut summary = install_summary();
        summary.items[0].lines.push(Line::labeled("backup", backup));
        let (narrow, _) = summary_block(&summary, Last::Mark, 64, RICH);
        assert!(narrow.starts_with("│\n◇  Installed claude-shield 0.1.0\n"), "{narrow}");
        assert!(narrow.contains(&format!("│    backup: {backup}\n")), "{narrow}");
        let (wide, _) = summary_block(&summary, Last::Mark, 80, RICH);
        assert!(wide.contains("╯"), "{wide}");
        assert!(wide.contains(&format!("│    backup: {backup}")), "{wide}");
    }

    #[test]
    fn a_long_warning_wraps_to_the_terminal() {
        let report = Report::of("Result: done\nWarning: a warning far too long for this narrow terminal\n  echo x");
        let (block, _) = report_block(&report, Last::Mark, 30, RICH);
        assert!(block.ends_with("▲  a warning far too long for\n│  this narrow terminal\n│    echo x\n"), "{block}");
    }

    #[test]
    fn a_command_in_a_warning_is_never_cut() {
        let command = "  echo 'export PATH=\"$HOME/.local/bin:$PATH\"' >> ~/.zshrc";
        let report = Report::of(&format!("Result: done\nWarning: not in PATH\n{command}"));
        let (block, _) = report_block(&report, Last::Mark, 30, RICH);
        assert!(block.ends_with(&format!("▲  not in PATH\n│  {command}\n")), "{block}");
    }

    #[test]
    fn doctor_rows_get_the_skills_check_marks() {
        let text = "Result: claude-shield works, with 1 warning(s).\n[OK] Claude Code 2.1.\n[WARN] Sessions start at about 113k tokens before you type.\n[FAIL] rtk missing.";
        let block = checklist_block(text, 40, RICH);
        let expected = "\nclaude-shield works, with 1 warning(s).\n\n✓ Claude Code 2.1.\n▲ Sessions start at about 113k tokens\n  before you type.\n✗ rtk missing.\n\n";
        assert_eq!(block, expected);
        let colored = checklist_block("Result: everything is in place.\n[OK] a", 40, COLORED);
        assert_eq!(colored, "\n\x1b[32mEverything is in place.\x1b[39m\n\n\x1b[32m✓\x1b[39m a\n\n");
    }

    #[test]
    fn a_result_reads_like_the_end_of_skills_init() {
        let text = "Result: task memory archived to x.\n- Code map: up to date.\nWarning: leftovers:\n    a.log\nNext: start the next task.";
        let block = result_block(text, true, 80, RICH);
        let expected = "\nTask memory archived to x.\n\n  - Code map: up to date.\n▲ leftovers:\n      a.log\n\nNext: start the next task.\n\n";
        assert_eq!(block, expected);
        let colored = result_block("Result: stopped. no plan.\nNext: run it again.", false, 80, COLORED);
        assert_eq!(colored, "\n\x1b[31mStopped. no plan.\x1b[39m\n\n\x1b[2mNext:\x1b[22m run it again.\n\n");
    }

    #[test]
    fn a_result_never_cuts_a_path_or_a_command() {
        let path = "- Folder: /private/tmp/a-folder-name-far-too-long-for-the-room";
        assert_eq!(result_block(&format!("Result: done\n{path}"), true, 30, RICH), format!("\nDone\n\n  {path}\n\n"));
        let next = "Next: run `claude-shield done --force` now.";
        assert_eq!(result_block(&format!("Result: done\n{next}"), true, 30, RICH), format!("\nDone\n\n{next}\n\n"));
        let spaced = "Next: run `claude-shield resume`, or wait.";
        assert_eq!(result_block(&format!("Result: done\n{spaced}"), true, 36, RICH), "\nDone\n\nNext: run `claude-shield resume`,\nor wait.\n\n");
    }

    #[test]
    fn a_long_result_line_wraps_under_its_bullet() {
        let block = result_block("Result: done\n- one two three four", true, 15, RICH);
        assert_eq!(block, "\nDone\n\n  - one two\n    three four\n\n");
    }

    #[test]
    fn a_refusal_gets_the_red_mark() {
        let mut report = Report::of("Result: this install has no checkout to update from.");
        report.stopped = true;
        let (block, _) = report_block(&report, Last::Mark, 80, RICH);
        assert_eq!(block, "│\n■  This install has no checkout to update from.\n");
    }

    #[test]
    fn the_outro_says_done_then_the_hint() {
        assert_eq!(done_message("Open a new Claude session.", RICH), "Done!  Open a new Claude session.");
        assert_eq!(done_message("", RICH), "Done!");
        assert_eq!(done_message("Hint", COLORED), "\x1b[32mDone!\x1b[39m\x1b[2m  Hint\x1b[22m");
    }

    #[test]
    fn capitalized_changes_the_first_letter_only() {
        assert_eq!(capitalized("build session 1: haiku"), "Build session 1: haiku");
        assert_eq!(capitalized(""), "");
    }
}
