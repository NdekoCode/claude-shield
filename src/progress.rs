//! What a run shows while it works. On a terminal, a run is drawn the way the skills CLI
//! (vercel-labs/skills, built on @clack/prompts) draws its steps: a rail, one mark per step and
//! a spinner with a timer while a session or a test run goes on. A headless session writes
//! nothing to the terminal itself, so the spinner also shows what its last event says it does.
//! In a pipe, a file or the test suite, the plain lines stay as they were, with a spinner on
//! stderr when only stderr is a terminal.

use std::collections::VecDeque;
use std::env;
use std::io::{self, IsTerminal, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::FileTypeExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::dialogue::Question;
use crate::stream::{Running, Said, Tally};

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
    /// Claude Code's marks: its words, and an agent at work.
    message: &'static str,
    agent: &'static str,
    /// Before a token count: Claude Code's arrow for what the model wrote.
    down: &'static str,
    more: &'static str,
    /// Claude Code's input prompt, before what the owner types.
    prompt: &'static str,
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
    message: "⏺",
    agent: "◯",
    down: "↓ ",
    more: "…",
    prompt: "❯",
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
    message: "*",
    agent: "o",
    down: "",
    more: "...",
    prompt: ">",
};

const PLAIN_UNICODE_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const PLAIN_ASCII_FRAMES: [&str; 4] = ["-", "\\", "|", "/"];
const PLAIN_TICK: Duration = Duration::from_millis(80);

/// How the owner answers a session's question, under its choices.
const ONE_ANSWER_HINT: &str = "Type a number, or your own answer";
const MANY_ANSWERS_HINT: &str = "Type a number, several such as 1,3, or your own answer";
const NO_CHOICE_HINT: &str = "Type your answer";
/// Under the live area while the owner can type to the session.
const INPUT_HINT: &str = "Type a message for Claude, Enter sends it";
/// The hint while no session takes the line, such as during the final review.
const IDLE_HINT: &str = "No session is listening right now";
/// Back to the column after the prompt and its space, where the owner types over the hint.
const INPUT_CURSOR: &str = "\r\x1b[2C";
/// A wait shorter than this draws nothing, so quick steps do not flicker.
const FIRST_FRAME_AFTER: Duration = Duration::from_millis(500);
const FALLBACK_WIDTH: usize = 80;
/// More than any terminal shows: the rest of a long command is never drawn.
const ACTIVITY_CHARS: usize = 400;
const ERASE_LINE: &str = "\r\x1b[2K";
/// Claude's words past this many rows are counted, not drawn: the live view must stay in sight.
const MESSAGE_ROWS: usize = 12;
/// Agents past this many share one "+2 more" row.
const AGENT_ROWS: usize = 4;
/// What a session settled while nothing could draw it, such as a paused terminal. Past this, the
/// oldest blocks go and get counted, so the thread that reads the session never waits.
const PENDING_BLOCKS: usize = 200;
const ERASE_DOWN: &str = "\r\x1b[J";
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
    /// Claude's words, which the tools line after them sits right under.
    Message,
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
    /// The widths of the live area's lines on screen, to climb back over them.
    live_widths: Vec<usize>,
    /// A session's question is on screen: the live area waits under the owner's answer.
    paused: bool,
}

/// Drawing and printing both hold it, so a printed line never lands in the middle of a frame.
static VIEW: Mutex<View> =
    Mutex::new(View { open: false, last: Last::Mark, frame_on: None, next: None, done: None, live_widths: Vec::new(), paused: false });
/// What the running session settled and how it stands, for the live area. Apart from VIEW for
/// the reason ACTIVITY is.
static SESSION: Mutex<Following> = Mutex::new(Following::new());
/// What the running session does now. Apart from VIEW: the thread that reads the session sets it
/// for every event, and VIEW can be held by a write to a paused terminal (Ctrl-S, a stalled SSH
/// link). Waiting there would stop the reading, and the session would block on its full pipe.
static ACTIVITY: Mutex<Option<String>> = Mutex::new(None);
static STYLE: OnceLock<Style> = OnceLock::new();
/// A key the owner typed asks the spinner thread for a frame now, so it shows at once. That
/// thread stays the only one that draws the live area.
static REDRAW: AtomicBool = AtomicBool::new(false);
/// A live session takes the lines the owner sends, so the typing line's hint says Enter sends.
static HEARD: AtomicBool = AtomicBool::new(false);
static SPINNER: Mutex<Option<thread::Thread>> = Mutex::new(None);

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
    let columns = terminal_width(Target::Stdout);
    let block = outro_block(&message, view.last, columns, style);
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
    let columns = terminal_width(Target::Stdout);
    let prompt = question_block(text, view.last, columns, style);
    view.last = Last::Text;
    prompt
}

/// One of the run's own questions: what it asks in words, how to answer it, and the line that
/// asks it off the rail, as before.
pub struct RunQuestion<'a> {
    pub title: &'a str,
    pub hint: &'a str,
    pub plain: &'a str,
}

/// On the rail ◆ the question, how to answer it dim under it, then the cursor behind the bar.
pub fn run_question(question: &RunQuestion) -> String {
    let style = style();
    let mut view = view_lock();
    if !rich_view(&view, style) {
        return question.plain.to_string();
    }
    erase_frame(&mut view);
    let columns = terminal_width(Target::Stdout);
    let prompt = question_view(question, view.last, columns, style);
    view.last = Last::Text;
    prompt
}

/// A session's question to the owner, drawn the way Claude Code draws it: ◆ its header, the
/// question, the choices numbered with their descriptions dim under them, then how to answer.
/// The cursor waits behind the bar, and the live area stays erased until `resume`.
pub fn ask_owner(question: &Question, place: &str) -> String {
    let style = style();
    let mut view = view_lock();
    // What the session said before asking goes above the question, in the order it came: the
    // spinner may not have drawn it yet.
    let (queued, dropped) = session_lock().pending.take();
    erase_frame(&mut view);
    view.paused = true;
    let columns = terminal_width(Target::Stdout);
    let (settled, last) = settled_text(&queued, dropped, view.last, columns, style);
    let block = owner_question(question, place, last, columns, style);
    view.last = Last::Text;
    format!("{settled}{block}")
}

/// The prompt again, after an empty answer.
pub fn answer_prompt() -> String {
    let style = style();
    let view = view_lock();
    if !rich_view(&view, style) {
        return String::new();
    }
    let bar = paint(symbols(style).bar, Color::Gray, style.color);
    format!("{bar}  ")
}

/// The live area comes back from its next frame on.
pub fn resume() {
    view_lock().paused = false;
}

/// The typing line under the live area, from the next frame on, or gone.
pub fn typing(on: bool) {
    let mut input = None;
    if on {
        input = Some(String::new());
    }
    session_lock().input = input;
    wake_spinner();
}

/// The line as the owner types it, drawn at once.
pub fn typed(text: &str) {
    {
        let mut following = session_lock();
        if following.input.is_none() {
            return;
        }
        following.input = Some(text.to_string());
    }
    wake_spinner();
}

/// A line the owner sent goes above the live area, ❯ before it; one sent too late, after the
/// session had finished, as a warning.
pub fn typed_line(text: &str, sent: bool) {
    let mut said = Said::Typed(text.to_string());
    if !sent {
        said = Said::NotSent(text.to_string());
    }
    tell(said);
}

/// Whether a session takes the lines the owner sends, from the next frame on.
pub fn heard(on: bool) {
    HEARD.store(on, Ordering::SeqCst);
    wake_spinner();
}

/// A line the owner sent while no session listened, as a warning.
pub fn unheard(text: &str) {
    tell(Said::Unheard(text.to_string()));
}

/// A question Claude asked although `--yes` is on, as a warning: nobody answers it.
pub fn unasked(question: &str) {
    tell(Said::Unasked(question.to_string()));
}

/// The running spinner draws the line above the live area. With none, it goes out at once: the
/// next wait starts clean and would drop it. The line is queued under the spinner's lock, so a
/// wait that ends meanwhile still finds it when it draws what is queued.
fn tell(said: Said) {
    let style = style();
    {
        let spinner = spinner_lock();
        if let Some(thread) = spinner.as_ref() {
            session_lock().pending.push(said, style);
            REDRAW.store(true, Ordering::SeqCst);
            thread.unpark();
            return;
        }
    }
    draw_settled(&[said], 0, style);
}

/// Lines drawn now, where the live area was: a wait that just stopped may still show its frame.
fn draw_settled(blocks: &[Said], dropped: usize, style: Style) {
    let mut view = view_lock();
    if !rich_view(&view, style) {
        return;
    }
    erase_frame(&mut view);
    let columns = terminal_width(Target::Stdout);
    let (block, last) = settled_text(blocks, dropped, view.last, columns, style);
    write_out(Target::Stdout, &block);
    view.last = last;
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

/// What the reading thread learned from one event: the lines it settled and the session's state.
/// It only fills memory, so a paused terminal never stops the reading.
pub fn follow(tally: &Tally, said: Vec<Said>) {
    let style = style();
    let now = Instant::now();
    if let Some(text) = tally.activity() {
        activity(&text);
    }
    let mut following = session_lock();
    for item in said {
        following.pending.push(item, style);
    }
    following.tokens = tally.tokens();
    following.agents = tally.agents(now);
    following.agents_at = Some(now);
    following.footer = footer_text(tally.mode(), tally.background_tasks(), style);
}

/// Where the run stands, under the live area from the next session on: "Task 2 of 6 · 1 of 5 steps done".
pub fn position(parts: &[String]) {
    let dot = symbols(style()).dot;
    let separator = format!(" {dot} ");
    let text = parts.join(&separator);
    session_lock().position = one_line(&text);
}

/// Claude's words marked ⏺, on the rail only: off it, the run says what it needs as before.
pub fn message(text: &str) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    let style = style();
    let mut view = view_lock();
    if !rich_view(&view, style) {
        return;
    }
    erase_frame(&mut view);
    let columns = terminal_width(Target::Stdout);
    let said = Said::Message(trimmed.to_string());
    let (block, last) = said_block(&said, view.last, columns, style);
    write_out(Target::Stdout, &block);
    view.last = last;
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
    pub fn done(self, ok: bool) {
        self.finish(ok, 0);
    }

    /// Stops the spinner; on the rail, draws what the session settled and has not drawn yet, then
    /// the step's line with its time and the tokens it wrote.
    pub fn finish(mut self, ok: bool, tokens: u64) {
        self.halt();
        if !self.rich {
            return;
        }
        let style = style();
        let timer = timer_with_tokens(self.started.elapsed(), tokens, style);
        let mut label = &self.done_label;
        if !ok {
            label = &self.label;
        }
        let line = format!("{label} {timer}");
        let (queued, dropped) = session_lock().pending.take();
        let mut view = view_lock();
        erase_frame(&mut view);
        if !rich_view(&view, style) {
            println!("{line}");
            return;
        }
        let columns = terminal_width(Target::Stdout);
        let (block, last) = done_block(&queued, dropped, &line, ok, view.last, columns, style);
        write_out(Target::Stdout, &block);
        view.last = last;
    }

    fn halt(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        *spinner_lock() = None;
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
    /// A wait dropped without `done`, as the test waits are, still draws what was queued: the next
    /// wait starts clean and would drop a line the owner sent.
    fn drop(&mut self) {
        self.halt();
        if !self.rich {
            return;
        }
        let (queued, dropped) = session_lock().pending.take();
        let nothing = queued.is_empty() && dropped == 0;
        if nothing {
            return;
        }
        draw_settled(&queued, dropped, style());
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
    // A line wider than the terminal would wrap on its own, its rest under the bar's column.
    let room = terminal_width(Target::Stdout).saturating_sub(3);
    let rows = fitted_text(text, room);
    let (block, last) = render(kind, &rows, view.last, style);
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
/// So does a word longer than the room, such as a path or a link. The terminal wraps them on its
/// own, as it does off the rail.
fn fitted_text(text: &str, room: usize) -> String {
    let mut rows = Vec::new();
    for line in text.split('\n') {
        let indented = line.starts_with(' ');
        if indented {
            rows.push(line.to_string());
            continue;
        }
        rows.extend(wrapped_at_spaces(line, room));
    }
    rows.join("\n")
}

/// `wrapped` without its break of a word longer than the room: that word keeps a row of its own.
fn wrapped_at_spaces(line: &str, room: usize) -> Vec<String> {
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
        row = word.to_string();
    }
    rows.push(row);
    rows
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
    // Model-written text, such as a plan's summary, marks bold with **, which the rail does not draw.
    let unmarked = text.replace("**", "");
    for line in unmarked.split('\n') {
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

fn owner_question(question: &Question, place: &str, last: Last, columns: usize, style: Style) -> String {
    let room = columns.saturating_sub(3);
    let rows = owner_question_rows(question, place, room, style);
    if !style.rich {
        let mut text = rows.join("\n");
        text.push('\n');
        return text;
    }
    let symbols = symbols(style);
    let bar = paint(symbols.bar, Color::Gray, style.color);
    let mark = paint(symbols.active, Color::Claude, style.color);
    let mut block = String::new();
    if last != Last::Bar {
        push_line(&mut block, &bar);
    }
    for (index, row) in rows.iter().enumerate() {
        let mut prefix = bar.as_str();
        if index == 0 {
            prefix = mark.as_str();
        }
        let railed = rail_line(prefix, row);
        push_line(&mut block, &railed);
    }
    block.push_str(&bar);
    block.push_str("  ");
    block
}

fn owner_question_rows(question: &Question, place: &str, room: usize, style: Style) -> Vec<String> {
    let mut rows = Vec::new();
    let title = question_title(&question.header, place, style);
    if !title.is_empty() {
        rows.extend(wrapped(&title, room));
    }
    for line in question.text.trim().lines() {
        rows.extend(wrapped(line, room));
    }
    for (index, choice) in question.choices.iter().enumerate() {
        let number = format!("{}.", index + 1);
        let indent = " ".repeat(number.len() + 1);
        let inner = room.saturating_sub(indent.len());
        let label = one_line(&choice.label);
        for (row_index, row) in wrapped(&label, inner).iter().enumerate() {
            let mut lead = indent.clone();
            if row_index == 0 {
                lead = format!("{number} ");
            }
            rows.push(format!("{lead}{row}"));
        }
        let description = one_line(&choice.description);
        if description.is_empty() {
            continue;
        }
        for row in wrapped(&description, inner) {
            let dim = paint(&row, Color::Dim, style.color);
            rows.push(format!("{indent}{dim}"));
        }
    }
    let hint = answer_hint(question);
    for row in wrapped(hint, room) {
        rows.push(paint(&row, Color::Dim, style.color));
    }
    rows
}

/// "Color · 1 of 2": the question's header and its place when the session asks several.
fn question_title(header: &str, place: &str, style: Style) -> String {
    let header = one_line(header);
    if place.is_empty() {
        return header;
    }
    if header.is_empty() {
        return place.to_string();
    }
    let dot = symbols(style).dot;
    format!("{header} {dot} {place}")
}

fn answer_hint(question: &Question) -> &'static str {
    if question.choices.is_empty() {
        return NO_CHOICE_HINT;
    }
    if question.many {
        return MANY_ANSWERS_HINT;
    }
    ONE_ANSWER_HINT
}

fn question_block(text: &str, last: Last, columns: usize, style: Style) -> String {
    let symbols = symbols(style);
    let rows = fitted_text(text.trim_end(), columns.saturating_sub(3));
    let (mut block, _) = mark_block(symbols.active, Color::Claude, &rows, last, style);
    let bar = paint(symbols.bar, Color::Gray, style.color);
    block.push_str(&bar);
    block.push_str("  ");
    block
}

fn question_view(question: &RunQuestion, last: Last, columns: usize, style: Style) -> String {
    if !style.rich {
        return question.plain.to_string();
    }
    let room = columns.saturating_sub(3);
    let mut rows = wrapped_at_spaces(question.title, room);
    for row in wrapped_at_spaces(question.hint, room) {
        rows.push(paint(&row, Color::Dim, style.color));
    }
    let symbols = symbols(style);
    let (mut block, _) = mark_block(symbols.active, Color::Claude, &rows.join("\n"), last, style);
    let bar = paint(symbols.bar, Color::Gray, style.color);
    block.push_str(&bar);
    block.push_str("  ");
    block
}

/// What a session settled, drawn above its live view: Claude's words behind its mark, the tools
/// line dim right under them, an agent's end as a step.
fn said_block(said: &Said, last: Last, columns: usize, style: Style) -> (String, Last) {
    let symbols = symbols(style);
    match said {
        Said::Message(text) => message_block(text, last, columns, style),
        Said::Tools(text) => tools_block(text, last, columns, style),
        Said::AgentDone { description, ok, elapsed, tokens, reason } => {
            let timer = timer_with_tokens(*elapsed, *tokens, style);
            let name = one_line(description);
            let room = columns.saturating_sub(3);
            if *ok {
                let line = format!("Agent \"{name}\" finished {timer}");
                let rows = timed_rows(&line, &timer, room);
                return mark_block(symbols.step, Color::Green, &rows, last, style);
            }
            let mut line = format!("Agent \"{name}\" stopped {timer}");
            if let Some(reason) = reason {
                line = format!("Agent \"{name}\" failed {timer}: {}", one_line(reason));
            }
            let rows = timed_rows(&line, &timer, room);
            mark_block(symbols.warn, Color::Yellow, &rows, last, style)
        }
        Said::TaskDone { text, ok } => {
            let line = one_line(text);
            let rows = fitted_text(&line, columns.saturating_sub(3));
            if *ok {
                return mark_block(symbols.step, Color::Green, &rows, last, style);
            }
            mark_block(symbols.warn, Color::Yellow, &rows, last, style)
        }
        Said::Refused { tool } => {
            let line = format!("Refused {}: this run does not allow it.", one_line(tool));
            let rows = fitted_text(&line, columns.saturating_sub(3));
            mark_block(symbols.warn, Color::Yellow, &rows, last, style)
        }
        Said::Typed(text) => {
            let rows = typed_rows(text, columns.saturating_sub(3));
            mark_block(symbols.prompt, Color::Claude, &rows, last, style)
        }
        Said::NotSent(text) => {
            let line = format!("Not sent, the session had already finished: {}", one_line(text));
            let rows = fitted_text(&line, columns.saturating_sub(3));
            mark_block(symbols.warn, Color::Yellow, &rows, last, style)
        }
        Said::Unheard(text) => {
            let line = format!("Not sent, no session was listening: {}", one_line(text));
            let rows = fitted_text(&line, columns.saturating_sub(3));
            mark_block(symbols.warn, Color::Yellow, &rows, last, style)
        }
        Said::Unasked(text) => {
            let line = format!("Not asked, --yes is on: {}", one_line(text));
            let rows = fitted_text(&line, columns.saturating_sub(3));
            mark_block(symbols.warn, Color::Yellow, &rows, last, style)
        }
    }
}

/// What the owner sent, line by line as pasted, each wrapped to the rail, at most as many rows
/// as Claude's words get.
fn typed_rows(text: &str, room: usize) -> String {
    let mut rows = Vec::new();
    for line in text.lines() {
        let flat: String = line.chars().map(visible_or_space).collect();
        rows.extend(wrapped(&flat, room));
    }
    let hidden = rows.len().saturating_sub(MESSAGE_ROWS);
    rows.truncate(MESSAGE_ROWS);
    if hidden > 0 {
        rows.push(format!("+{hidden} more"));
    }
    rows.join("\n")
}

/// A line wrapped behind the bar with its timer kept on one row: "[8s · ↓ 15k tokens]" split
/// in two reads as two things.
fn timed_rows(line: &str, timer: &str, room: usize) -> String {
    let glued = timer.replace(' ', "\u{a0}");
    let joined = line.replacen(timer, &glued, 1);
    let rows = fitted_text(&joined, room);
    rows.replace('\u{a0}', " ")
}

fn message_block(text: &str, last: Last, columns: usize, style: Style) -> (String, Last) {
    let symbols = symbols(style);
    let bar = paint(symbols.bar, Color::Gray, style.color);
    let room = columns.saturating_sub(3);
    let mut rows = Vec::new();
    for line in message_lines(text) {
        rows.extend(wrapped(&line, room));
    }
    let hidden = rows.len().saturating_sub(MESSAGE_ROWS);
    rows.truncate(MESSAGE_ROWS);
    if hidden > 0 {
        let mut lines = "lines";
        if hidden == 1 {
            lines = "line";
        }
        rows.push(format!("{} {hidden} more {lines}", symbols.more));
    }
    let mut block = String::new();
    if last != Last::Bar {
        push_line(&mut block, &bar);
    }
    for (index, row) in rows.iter().enumerate() {
        let mut prefix = bar.as_str();
        if index == 0 {
            prefix = symbols.message;
        }
        let railed = rail_line(prefix, row);
        push_line(&mut block, &railed);
    }
    (block, Last::Message)
}

/// Claude's words as lines without control characters, which would reach the terminal as escape
/// codes; one blank line at most between paragraphs.
fn message_lines(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for line in text.split('\n') {
        let unmarked = line.replace("**", "");
        let spaced: String = unmarked.chars().map(visible_or_space).collect();
        let words: Vec<&str> = spaced.split_whitespace().collect();
        let cleaned = words.join(" ");
        let after_blank = lines.last().is_some_and(String::is_empty);
        let at_start_or_after_blank = lines.is_empty() || after_blank;
        let is_extra_blank = cleaned.is_empty() && at_start_or_after_blank;
        if !is_extra_blank {
            lines.push(cleaned);
        }
    }
    let ends_blank = lines.last().is_some_and(String::is_empty);
    if ends_blank {
        lines.pop();
    }
    lines
}

/// Right under Claude's words the tools line joins their block; elsewhere it opens its own.
fn tools_block(text: &str, last: Last, columns: usize, style: Style) -> (String, Last) {
    let bar = paint(symbols(style).bar, Color::Gray, style.color);
    let under_message = last == Last::Message;
    let after_bar = last == Last::Bar;
    let mut block = String::new();
    if !under_message && !after_bar {
        push_line(&mut block, &bar);
    }
    let room = columns.saturating_sub(3);
    // The tally joins the failed count with Claude Code's dot, which ASCII has not.
    let separator = format!(" {} ", symbols(style).dot);
    let shown = one_line(text).replace(" · ", &separator);
    for row in wrapped(&shown, room) {
        let dim = paint(&row, Color::Dim, style.color);
        let railed = rail_line(&bar, &dim);
        push_line(&mut block, &railed);
    }
    (block, Last::Text)
}

/// Claude Code's token counts: 850, 3.2k, 598.9k, 1.2M. The tenth is cut, never rounded up, so a
/// count never reads "1000k".
fn tokens_text(tokens: u64) -> String {
    if tokens < 1_000 {
        return tokens.to_string();
    }
    let mut unit = "k";
    let mut tenths = tokens / 100;
    if tokens >= 1_000_000 {
        unit = "M";
        tenths = tokens / 100_000;
    }
    let whole = tenths / 10;
    let tenth = tenths % 10;
    if tenth == 0 {
        return format!("{whole}{unit}");
    }
    format!("{whole}.{tenth}{unit}")
}

/// clack's timer with Claude Code's token count after it: "[1m 5s · ↓ 12.3k tokens]".
fn timer_with_tokens(elapsed: Duration, tokens: u64, style: Style) -> String {
    let clock = clock_text(elapsed);
    if tokens == 0 {
        return format!("[{clock}]");
    }
    let symbols = symbols(style);
    let count = tokens_text(tokens);
    format!("[{clock} {} {}{count} tokens]", symbols.dot, symbols.down)
}

/// What the live area shows of a session at work.
struct Live<'a> {
    label: &'a str,
    /// What the session does now, after the label while both fit, alone when not.
    activity: Option<&'a str>,
    elapsed: Duration,
    tokens: u64,
    agents: &'a [Running],
    position: &'a str,
    /// The mode and the background tasks, as `footer_text` writes them; empty for none.
    footer: &'a str,
    /// What the owner is typing, while the run holds the keys.
    input: Option<&'a str>,
    /// A session takes the line the owner sends.
    heard: bool,
}

/// The live area under the rail: the session's status, one row per agent at work, then where the
/// run stands. Each line stays narrower than the terminal: a full line wraps, and the erase
/// would miss its first row.
fn live_lines(frame: &str, live: &Live, columns: usize, style: Style) -> Vec<String> {
    let symbols = symbols(style);
    let room = columns.saturating_sub(1);
    let mut lines = Vec::new();
    let timer = timer_with_tokens(live.elapsed, live.tokens, style);
    let lead = format!("{frame}  ");
    let painted_lead = format!("{}  ", paint(frame, Color::Claude, style.color));
    let separator = format!(" {} ", symbols.dot);
    let label_room = text_room(&lead, &timer, room);
    let label = both_or_last(live.label, &separator, live.activity, label_room);
    let status = timed_line(&lead, &painted_lead, &label, &timer, room, symbols.more);
    lines.push(status);
    let shown_agents = live.agents.iter().take(AGENT_ROWS);
    for agent in shown_agents {
        let lead = format!("   {} ", symbols.agent);
        let painted_lead = format!("   {} ", paint(symbols.agent, Color::Claude, style.color));
        let kind = one_line(&agent.kind);
        let activity = one_line(&agent.activity);
        let mut doing = None;
        if !activity.is_empty() {
            doing = Some(activity.as_str());
        }
        let timer = timer_with_tokens(agent.elapsed, agent.tokens, style);
        let kind_room = text_room(&lead, &timer, room);
        let text = both_or_last(&kind, "  ", doing, kind_room);
        lines.push(timed_line(&lead, &painted_lead, &text, &timer, room, symbols.more));
    }
    let hidden = live.agents.len().saturating_sub(AGENT_ROWS);
    if hidden > 0 {
        lines.push(format!("   +{hidden} more"));
    }
    for extra in [live.position, live.footer] {
        if extra.is_empty() {
            continue;
        }
        let fitted = fit_with_more(extra, room.saturating_sub(3), symbols.more);
        let dim = paint(&fitted, Color::Dim, style.color);
        lines.push(format!("   {dim}"));
    }
    if let Some(typed) = live.input {
        let mut hint = INPUT_HINT;
        if !live.heard {
            hint = IDLE_HINT;
        }
        lines.push(input_line(typed, hint, room, style));
    }
    lines
}

/// "❯ what the owner types", its end in view when it is longer than the row; a dim hint while
/// the line is empty. The cursor waits on this row, the live area's last.
fn input_line(typed: &str, hint: &str, room: usize, style: Style) -> String {
    let symbols = symbols(style);
    let prompt = paint(symbols.prompt, Color::Claude, style.color);
    let text_room = room.saturating_sub(2);
    if typed.is_empty() {
        let hint = fit_with_more(hint, text_room, symbols.more);
        let dim = paint(&hint, Color::Dim, style.color);
        return format!("{prompt} {dim}");
    }
    let flat: String = typed.chars().map(visible_or_space).collect();
    let shown = end_to_width(&flat, text_room, symbols.more);
    format!("{prompt} {shown}")
}

/// The end of `text` in `columns`, after `more` when its start is cut. A character outside
/// ASCII counts as two columns, as in `cut_to_width`.
fn end_to_width(text: &str, columns: usize, more: &str) -> String {
    let width: usize = text.chars().map(columns_of).sum();
    if width <= columns {
        return text.to_string();
    }
    let more_width: usize = more.chars().map(columns_of).sum();
    let room = columns.saturating_sub(more_width);
    let mut used = 0;
    let mut kept = Vec::new();
    for character in text.chars().rev() {
        let character_width = columns_of(character);
        if used + character_width > room {
            break;
        }
        used += character_width;
        kept.push(character);
    }
    kept.reverse();
    let tail: String = kept.into_iter().collect();
    format!("{more}{tail}")
}

/// Claude Code's footer: "⏵⏵ auto mode on · 3 background tasks". The default mode shows nothing,
/// as there.
fn footer_text(mode: Option<&str>, background: usize, style: Style) -> String {
    let mut parts = Vec::new();
    let unicode = style.unicode;
    let shown_mode = match mode {
        Some("auto") => Some(("⏵⏵", ">>", "auto mode on")),
        Some("acceptEdits") => Some(("⏵⏵", ">>", "accept edits on")),
        Some("bypassPermissions") => Some(("⏵⏵", ">>", "bypass permissions on")),
        Some("plan") => Some(("⏸", "||", "plan mode on")),
        _ => None,
    };
    if let Some((mark, ascii_mark, words)) = shown_mode {
        let mut shown_mark = ascii_mark;
        if unicode {
            shown_mark = mark;
        }
        parts.push(format!("{shown_mark} {words}"));
    }
    if background > 0 {
        let mut tasks = "background tasks";
        if background == 1 {
            tasks = "background task";
        }
        parts.push(format!("{background} {tasks}"));
    }
    let dot = format!(" {} ", symbols(style).dot);
    parts.join(&dot)
}

/// The lead, the text cut to the room left, then the timer, which always shows. The visible text
/// is fitted first, then colored, so no escape code is ever cut.
fn timed_line(lead: &str, painted_lead: &str, text: &str, timer: &str, room: usize, more: &str) -> String {
    let fitted = fit_with_more(text, text_room(lead, timer, room), more);
    format!("{painted_lead}{fitted} {timer}")
}

/// The room a row's text has between its lead and its timer.
fn text_room(lead: &str, timer: &str, room: usize) -> usize {
    let around = lead.chars().count() + timer.chars().count() + 1;
    room.saturating_sub(around)
}

/// "first · last" while it fits, else only `last`: what the session or agent does matters more
/// than its name, and Claude Code shows only that.
fn both_or_last(first: &str, separator: &str, last: Option<&str>, room: usize) -> String {
    let Some(last) = last else {
        return first.to_string();
    };
    let both = format!("{first}{separator}{last}");
    let width: usize = both.chars().map(columns_of).sum();
    if width <= room {
        return both;
    }
    last.to_string()
}

/// A text cut to the room ends with `more`, as Claude Code cuts its rows, so a cut word never
/// reads as a typo.
fn fit_with_more(text: &str, room: usize, more: &str) -> String {
    let width: usize = text.chars().map(columns_of).sum();
    if width <= room {
        return text.to_string();
    }
    let more_width: usize = more.chars().map(columns_of).sum();
    let kept_room = room.saturating_sub(more_width);
    let kept = cut_to_width(text, kept_room);
    let trimmed = kept.trim_end();
    format!("{trimmed}{more}")
}

/// Climbs back over the rows the live area took, then erases them and everything under them.
/// A row as wide as the terminal or wider took several rows once the terminal got narrower.
fn erase_text(widths: &[usize], columns: usize) -> String {
    if widths.is_empty() {
        return String::new();
    }
    let rows: usize = widths.iter().map(|width| rows_of(*width, columns)).sum();
    let climb = rows - 1;
    if climb == 0 {
        return ERASE_LINE.to_string();
    }
    format!("\x1b[{climb}A{ERASE_DOWN}")
}

fn rows_of(width: usize, columns: usize) -> usize {
    let no_wrap = columns == 0 || width == 0;
    if no_wrap {
        return 1;
    }
    width.div_ceil(columns)
}

/// The columns a drawn line takes: its characters without their color codes. A wide character
/// counts as one, so a wrong guess leaves a row behind instead of erasing a line above.
fn shown_width(line: &str) -> usize {
    let mut width = 0;
    let mut in_code = false;
    for character in line.chars() {
        if character == '\x1b' {
            in_code = true;
            continue;
        }
        if in_code {
            in_code = character != 'm';
            continue;
        }
        width += 1;
    }
    width
}

/// What a session settled, kept for the drawing code. The thread that reads the session fills
/// it and never writes to the terminal, which a paused terminal would block.
#[derive(Debug, Default)]
struct Pending {
    blocks: VecDeque<Said>,
    dropped: usize,
}

impl Pending {
    /// Off the rail nothing gets drawn, so nothing is kept.
    fn push(&mut self, said: Said, style: Style) {
        if !style.rich {
            return;
        }
        let full = self.blocks.len() == PENDING_BLOCKS;
        if full {
            self.blocks.pop_front();
            self.dropped += 1;
        }
        self.blocks.push_back(said);
    }

    fn take(&mut self) -> (Vec<Said>, usize) {
        let blocks = self.blocks.drain(..).collect();
        let dropped = std::mem::take(&mut self.dropped);
        (blocks, dropped)
    }
}

/// The blocks a session settled, oldest first, after a line for those the queue had to drop.
fn settled_text(blocks: &[Said], dropped: usize, last: Last, columns: usize, style: Style) -> (String, Last) {
    let mut text = String::new();
    let mut last = last;
    if dropped > 0 {
        let notice = format!("{} {dropped} lines not shown", symbols(style).more);
        let (block, after) = text_block(&notice, last, style);
        text.push_str(&block);
        last = after;
    }
    for said in blocks {
        let (block, after) = said_block(said, last, columns, style);
        text.push_str(&block);
        last = after;
    }
    (text, last)
}

/// A session's end: what it settled and nothing drew yet, then its step line, ◇ or a red ▲.
fn done_block(queued: &[Said], dropped: usize, line: &str, ok: bool, last: Last, columns: usize, style: Style) -> (String, Last) {
    let (mut text, last) = settled_text(queued, dropped, last, columns, style);
    let mut kind = Kind::Step;
    if !ok {
        kind = Kind::Failed;
    }
    let bracket = line.rfind(" [");
    let timer_at = bracket.map_or(line.len(), |at| at + 1);
    let timer = &line[timer_at..];
    let rows = timed_rows(line, timer, columns.saturating_sub(3));
    let (block, after) = render(kind, &rows, last, style);
    text.push_str(&block);
    (text, after)
}

/// What the reading thread hands to the drawing side.
#[derive(Debug)]
struct Following {
    pending: Pending,
    tokens: u64,
    agents: Vec<Running>,
    /// When `agents` was taken: their timers go on from there between events.
    agents_at: Option<Instant>,
    footer: String,
    position: String,
    /// What the owner is typing to the session, while it can: the live area's last row.
    input: Option<String>,
}

impl Following {
    const fn new() -> Self {
        let pending = Pending { blocks: VecDeque::new(), dropped: 0 };
        Following {
            pending,
            tokens: 0,
            agents: Vec::new(),
            agents_at: None,
            footer: String::new(),
            position: String::new(),
            input: None,
        }
    }

    /// A new wait starts clean; where the run stands and the typing line stay, as the run set
    /// them before.
    fn reset(&mut self) {
        let position = std::mem::take(&mut self.position);
        let input = self.input.take();
        *self = Following::new();
        self.position = position;
        self.input = input;
    }

    fn aged_agents(&self, now: Instant) -> Vec<Running> {
        let Some(taken) = self.agents_at else {
            return self.agents.clone();
        };
        let since = now.saturating_duration_since(taken);
        let mut agents = self.agents.clone();
        for agent in &mut agents {
            agent.elapsed += since;
        }
        agents
    }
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
/// clack's outro: └ and the message, its next rows under the message's start.
fn outro_block(message: &str, last: Last, columns: usize, style: Style) -> String {
    let symbols = symbols(style);
    let bar = paint(symbols.bar, Color::Gray, style.color);
    let end = paint(symbols.end, Color::Gray, style.color);
    let mut block = String::new();
    if last != Last::Bar {
        push_line(&mut block, &bar);
    }
    let rows = fitted_text(message, columns.saturating_sub(3));
    for (index, row) in rows.split('\n').enumerate() {
        let mut prefix = " ".repeat(shown_width(&end));
        if index == 0 {
            prefix = end.clone();
        }
        let closing = rail_line(&prefix, row);
        push_line(&mut block, &closing);
    }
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
    session_lock().reset();
    view_lock().paused = false;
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
    if let Some(spinner) = &thread {
        *spinner_lock() = Some(spinner.thread().clone());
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

/// The frame follows the clock, so a frame drawn early for a key the owner typed does not
/// speed the spinner up.
fn draw_until_stopped(label: &str, rich: bool, started: Instant, style: Style, stop: &AtomicBool) {
    wait_for(FIRST_FRAME_AFTER, stop);
    let (frames, tick) = frames_of(rich, style);
    let mut bar_due = rich;
    while !stop.load(Ordering::SeqCst) {
        let elapsed = started.elapsed();
        let index = frame_index(elapsed, tick, frames.len());
        let frame = frames[index];
        let drawn = draw(frame, label, bar_due, elapsed, style, rich);
        if drawn {
            bar_due = false;
        }
        wait_for(tick, stop);
    }
}

fn frame_index(elapsed: Duration, tick: Duration, count: usize) -> usize {
    let tick_millis = tick.as_millis().max(1);
    let ticks = elapsed.as_millis() / tick_millis;
    let count = u128::try_from(count.max(1)).unwrap_or(1);
    let index = ticks % count;
    usize::try_from(index).unwrap_or(0)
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

/// park_timeout can wake early, so the deadline, the stop flag and a key the owner typed decide.
fn wait_for(duration: Duration, stop: &AtomicBool) {
    let deadline = Instant::now() + duration;
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        if REDRAW.swap(false, Ordering::SeqCst) {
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
    if rich {
        return draw_live(frame, label, bar_due, elapsed, style);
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

/// The rail at work: what the session settled goes above for good, then the live area is drawn
/// again, all in one write so nothing flickers. A bar line comes before the first frame and after
/// settled blocks, as `bar_due` says for the spinner. Nothing is drawn while a question waits
/// for the owner: the pause is read under the lock that every printed line takes, before what
/// the session settled is taken.
fn draw_live(frame: &str, label: &str, bar_due: bool, elapsed: Duration, style: Style) -> bool {
    let target = Target::Stdout;
    let columns = terminal_width(target);
    let mut view = view_lock();
    if view.paused {
        return false;
    }
    let activity = activity_lock().clone();
    let now = Instant::now();
    let (blocks, dropped, tokens, agents, footer, position, input) = {
        let mut following = session_lock();
        let (blocks, dropped) = following.pending.take();
        let agents = following.aged_agents(now);
        let input = following.input.clone();
        (blocks, dropped, following.tokens, agents, following.footer.clone(), following.position.clone(), input)
    };
    let live = Live {
        label,
        activity: activity.as_deref(),
        elapsed,
        tokens,
        agents: &agents,
        position: &position,
        footer: &footer,
        input: input.as_deref(),
        heard: HEARD.load(Ordering::SeqCst),
    };
    let lines = live_lines(frame, &live, columns, style);
    let mut text = live_erase(&mut view, columns);
    let (settled, last) = settled_text(&blocks, dropped, view.last, columns, style);
    let settled_now = !settled.is_empty();
    text.push_str(&settled);
    view.last = last;
    let bar_wanted = bar_due || settled_now;
    let after_bar = view.last == Last::Bar;
    if bar_wanted && !after_bar {
        let bar = paint(symbols(style).bar, Color::Gray, style.color);
        push_line(&mut text, &bar);
        view.last = Last::Bar;
    }
    text.push_str(&lines.join("\n"));
    let hint_shown = input.as_deref() == Some("");
    if hint_shown {
        text.push_str(INPUT_CURSOR);
    }
    view.live_widths = lines.iter().map(|line| shown_width(line)).collect();
    write_out(target, &text);
    view.frame_on = Some(target);
    true
}

/// What erases the frame on screen: the rows of the live area, or the one line of a spinner.
fn live_erase(view: &mut MutexGuard<'static, View>, columns: usize) -> String {
    if view.frame_on.take().is_none() {
        return String::new();
    }
    let widths = std::mem::take(&mut view.live_widths);
    let erase = erase_text(&widths, columns);
    if erase.is_empty() {
        return ERASE_LINE.to_string();
    }
    erase
}

fn erase_frame(view: &mut MutexGuard<'static, View>) {
    let Some(target) = view.frame_on else {
        return;
    };
    let columns = terminal_width(target);
    let erase = live_erase(view, columns);
    write_out(target, &erase);
}

fn spinner_lock() -> MutexGuard<'static, Option<thread::Thread>> {
    SPINNER.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The spinner thread draws a frame now instead of at its next tick.
fn wake_spinner() {
    REDRAW.store(true, Ordering::SeqCst);
    if let Some(spinner) = spinner_lock().as_ref() {
        spinner.unpark();
    }
}

fn session_lock() -> MutexGuard<'static, Following> {
    SESSION.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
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
    let clock = clock_text(elapsed);
    format!("[{clock}]")
}

fn clock_text(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    let minutes = seconds / 60;
    let rest = seconds % 60;
    if minutes > 0 {
        return format!("{minutes}m {rest}s");
    }
    format!("{rest}s")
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
        assert_eq!(outro_block(&next, Last::Text, 80, RICH), "│\n└  Next: type /code-review.\n\n");
        let done = outro_message(None, None, 0, RICH);
        assert_eq!(outro_block(&done, Last::Bar, 80, RICH), "└  Done!\n\n");
        let stopped = outro_message(None, None, 1, RICH);
        let hinted = Some("Done!  Open a new session.".to_string());
        assert_eq!(outro_message(None, hinted.clone(), 0, RICH), "Done!  Open a new session.");
        assert_eq!(outro_message(None, hinted, 1, RICH), "");
        assert_eq!(outro_block(&stopped, Last::Mark, 80, RICH), "│\n└\n\n");
    }

    #[test]
    fn a_long_closing_line_wraps_under_its_start() {
        let next = "Next: type /code-review in Claude, then /ship when the branch is ready.";
        let block = outro_block(next, Last::Bar, 44, RICH);
        assert_eq!(block, "└  Next: type /code-review in Claude, then\n   /ship when the branch is ready.\n\n");
    }

    #[test]
    fn bold_marks_do_not_show_in_a_plain_block_on_the_rail() {
        let (block, _) = text_block("Plan: 3 steps. **Recommendation**: build it.", Last::Text, RICH);
        assert_eq!(block, "│  Plan: 3 steps. Recommendation: build it.\n");
    }

    #[test]
    fn claudes_bold_marks_do_not_show() {
        let said = Said::Message("The **header** reads the theme.".to_string());
        let (block, _) = said_block(&said, Last::Bar, 80, RICH);
        assert_eq!(block, "⏺  The header reads the theme.\n");
    }

    #[test]
    fn a_question_leaves_the_cursor_behind_the_bar() {
        let prompt = question_block("Type \"go\" to build it: ", Last::Text, 80, RICH);
        assert_eq!(prompt, "│\n◆  Type \"go\" to build it:\n│  ");
    }

    #[test]
    fn a_long_question_wraps_behind_the_bar() {
        let text = "Which profile? pro20 is made for Claude Pro ($20), max100 for Claude Max ($100). [pro20/max100, default pro20] ";
        let prompt = question_block(text, Last::Bar, 64, RICH);
        assert_eq!(
            prompt,
            "◆  Which profile? pro20 is made for Claude Pro ($20), max100 for\n│  Claude Max ($100). [pro20/max100, default pro20]\n│  "
        );
    }

    fn approval() -> RunQuestion<'static> {
        RunQuestion {
            title: "Build this plan?",
            hint: "go to build it, your changes to adjust it, q to stop",
            plain: "Type \"go\" to build it, write changes to adjust the plan, or \"q\" to stop: ",
        }
    }

    #[test]
    fn a_run_question_says_what_it_asks_then_how_to_answer() {
        let shown = question_view(&approval(), Last::Text, 80, RICH);
        assert_eq!(shown, "│\n◆  Build this plan?\n│  go to build it, your changes to adjust it, q to stop\n│  ");
        let colored = question_view(&approval(), Last::Text, 80, COLORED);
        assert!(colored.contains("\x1b[38;5;173m◆\x1b[39m  Build this plan?\n"), "{colored:?}");
        assert!(colored.contains("\x1b[2mgo to build it, your changes to adjust it, q to stop\x1b[22m\n"), "{colored:?}");
    }

    #[test]
    fn off_a_terminal_a_run_question_reads_as_before() {
        let shown = question_view(&approval(), Last::Text, 80, PLAIN);
        assert_eq!(shown, approval().plain);
    }

    #[test]
    fn a_run_question_wraps_its_title_and_hint() {
        let shown = question_view(&approval(), Last::Bar, 40, RICH);
        assert_eq!(shown, "◆  Build this plan?\n│  go to build it, your changes to\n│  adjust it, q to stop\n│  ");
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

    const PLAIN: Style = Style { rich: false, color: false, unicode: true };

    fn scout() -> Running {
        Running {
            kind: "shield-scout".to_string(),
            activity: "Reading src/stream.rs".to_string(),
            elapsed: Duration::from_secs(32),
            tokens: 1_100,
        }
    }

    fn live<'a>(label: &'a str, agents: &'a [Running], position: &'a str) -> Live<'a> {
        Live { label, activity: None, elapsed: Duration::from_secs(245), tokens: 12_300, agents, position, footer: "", input: None, heard: true }
    }

    #[test]
    fn a_message_gets_claudes_mark_and_wraps_behind_the_bar() {
        let said = Said::Message("The toggle needs the theme in two places. I start with the header.".to_string());
        let (block, last) = said_block(&said, Last::Mark, 40, RICH);
        assert_eq!(block, "│\n⏺  The toggle needs the theme in two\n│  places. I start with the header.\n");
        assert_eq!(last, Last::Message);
        let (ascii, _) = said_block(&said, Last::Bar, 80, ASCII);
        assert_eq!(ascii, "*  The toggle needs the theme in two places. I start with the header.\n");
        let escaped = Said::Message("red \u{1b}[31mtext\u{7}\tend".to_string());
        let (clean, _) = said_block(&escaped, Last::Bar, 80, RICH);
        assert_eq!(clean, "⏺  red [31mtext end\n");
        let lines: Vec<String> = (1..=15).map(|number| format!("line {number}")).collect();
        let long = Said::Message(lines.join("\n"));
        let (capped, _) = said_block(&long, Last::Bar, 80, RICH);
        assert!(capped.ends_with("│  line 12\n│  … 3 more lines\n"), "{capped}");
    }

    #[test]
    fn the_tools_line_is_dim_under_its_message() {
        let said = Said::Tools("Read 4 files, searched for 1 pattern".to_string());
        let (under, last) = said_block(&said, Last::Message, 80, COLORED);
        assert_eq!(under, "\x1b[90m│\x1b[39m  \x1b[2mRead 4 files, searched for 1 pattern\x1b[22m\n");
        assert_eq!(last, Last::Text);
        let (alone, _) = said_block(&said, Last::Mark, 80, RICH);
        assert_eq!(alone, "│\n│  Read 4 files, searched for 1 pattern\n");
        let failed = Said::Tools("Ran 2 shell commands · 1 failed".to_string());
        let (ascii, _) = said_block(&failed, Last::Message, 80, ASCII);
        assert_eq!(ascii, "|  Ran 2 shell commands - 1 failed\n");
    }

    #[test]
    fn token_counts_read_like_claude_code() {
        assert_eq!(tokens_text(850), "850");
        assert_eq!(tokens_text(1_000), "1k");
        assert_eq!(tokens_text(3_240), "3.2k");
        assert_eq!(tokens_text(598_900), "598.9k");
        assert_eq!(tokens_text(1_234_567), "1.2M");
    }

    #[test]
    fn the_done_line_carries_time_and_tokens() {
        assert_eq!(timer_with_tokens(Duration::from_secs(65), 12_300, RICH), "[1m 5s · ↓ 12.3k tokens]");
        assert_eq!(timer_with_tokens(Duration::from_secs(65), 12_300, ASCII), "[1m 5s - 12.3k tokens]");
        assert_eq!(timer_with_tokens(Duration::from_secs(4), 0, RICH), "[4s]");
        let description = "map the theme code".to_string();
        let done = Said::AgentDone { description, ok: true, elapsed: Duration::from_secs(32), tokens: 1_100, reason: None };
        let (block, _) = said_block(&done, Last::Text, 80, RICH);
        assert_eq!(block, "│\n◇  Agent \"map the theme code\" finished [32s · ↓ 1.1k tokens]\n");
        let description = "check the docs".to_string();
        let stopped = Said::AgentDone { description, ok: false, elapsed: Duration::from_secs(70), tokens: 0, reason: None };
        let (block, _) = said_block(&stopped, Last::Text, 80, RICH);
        assert_eq!(block, "│\n▲  Agent \"check the docs\" stopped [1m 10s]\n");
        let reason = Some("Agent terminated early due to an API error: 502".to_string());
        let description = "plan the day".to_string();
        let failed = Said::AgentDone { description, ok: false, elapsed: Duration::from_secs(9), tokens: 0, reason };
        let (block, _) = said_block(&failed, Last::Bar, 120, RICH);
        assert_eq!(block, "▲  Agent \"plan the day\" failed [9s]: Agent terminated early due to an API error: 502\n");
        let text = "Background command \"wait two seconds\" completed (exit code 0)".to_string();
        let (block, _) = said_block(&Said::TaskDone { text, ok: true }, Last::Bar, 120, RICH);
        assert_eq!(block, "◇  Background command \"wait two seconds\" completed (exit code 0)\n");
    }

    #[test]
    fn the_live_area_lists_agents_under_the_status_line() {
        let one = [scout()];
        let lines = live_lines("◒", &live("Build session 1 · Waiting for 1 agent to finish", &one, ""), 100, RICH);
        let status = "◒  Build session 1 · Waiting for 1 agent to finish [4m 5s · ↓ 12.3k tokens]";
        let agent = "   ◯ shield-scout  Reading src/stream.rs [32s · ↓ 1.1k tokens]";
        assert_eq!(lines, vec![status.to_string(), agent.to_string()]);
        let six = vec![scout(); 6];
        let lines = live_lines("◒", &live("Build session 1", &six, ""), 100, RICH);
        assert_eq!(lines.len(), 6, "{lines:?}");
        assert_eq!(lines[5], "   +2 more");
        let ascii = live_lines("•", &live("Build session 1", &one, ""), 100, ASCII);
        assert!(ascii[1].starts_with("   o shield-scout  "), "{ascii:?}");
    }

    #[test]
    fn every_live_line_fits_the_terminal_and_keeps_its_time() {
        let one = [scout()];
        let label = "Build session 1: sonnet, effort medium · Editing src/components/theme-toggle.tsx";
        let lines = live_lines("◒", &live(label, &one, "Task 2 of 6 · 1 of 5 steps done"), 40, RICH);
        for line in &lines {
            assert!(line.chars().count() < 40, "{line}");
        }
        assert!(lines[0].ends_with("[4m 5s · ↓ 12.3k tokens]"), "{lines:?}");
        assert!(lines[1].ends_with("tokens]"), "{lines:?}");
    }

    #[test]
    fn a_long_rail_line_wraps_behind_the_bar() {
        let warning = "Warning: the quick step asked for haiku but Claude Code ran claude-sonnet-4-6; its cost is that model's.";
        let rows = fitted_text(warning, 61);
        assert_eq!(rows, "Warning: the quick step asked for haiku but Claude Code ran\nclaude-sonnet-4-6; its cost is that model's.");
        let (block, _) = render(Kind::Warn, &rows, Last::Bar, RICH);
        assert_eq!(block, "▲  Warning: the quick step asked for haiku but Claude Code ran\n│  claude-sonnet-4-6; its cost is that model's.\n");
        assert_eq!(fitted_text("Cost per session:\n\n- quick: $0.12", 61), "Cost per session:\n\n- quick: $0.12");
    }

    #[test]
    fn a_rail_line_never_cuts_what_is_copied() {
        let hint = "Continue later with `claude-shield resume`, or open this session with `claude --resume 0b9c7f8e-1d2a-4c3b-9e8f-7a6b5c4d3e2f`.";
        let rows = fitted_text(hint, 41);
        assert_eq!(rows, "Continue later with `claude-shield\nresume`, or open this session with\n`claude --resume\n0b9c7f8e-1d2a-4c3b-9e8f-7a6b5c4d3e2f`.");
        let path = "Wrote /Users/someone/Documents/projects/shop/.claude-shield/runs/2026-11-28.json";
        assert_eq!(fitted_text(path, 41), "Wrote\n/Users/someone/Documents/projects/shop/.claude-shield/runs/2026-11-28.json");
    }

    #[test]
    fn a_narrow_live_area_keeps_what_is_being_done() {
        let tester = Running { kind: "general-purpose".to_string(), activity: "Running npm test".to_string(), elapsed: Duration::from_secs(7), tokens: 9_100 };
        let agents = [tester];
        let shown = Live { activity: Some("Waiting for 2 agents to finish"), ..live("Quick: haiku, effort low", &agents, "") };
        let narrow = live_lines("◒", &shown, 64, RICH);
        assert_eq!(narrow[0], "◒  Waiting for 2 agents to finish [4m 5s · ↓ 12.3k tokens]");
        assert_eq!(narrow[1], "   ◯ general-purpose  Running npm test [7s · ↓ 9.1k tokens]");
        let narrower = live_lines("◒", &shown, 44, RICH);
        assert_eq!(narrower[1], "   ◯ Running npm test [7s · ↓ 9.1k tokens]");
        let wide = live_lines("◒", &shown, 100, RICH);
        assert_eq!(wide[0], "◒  Quick: haiku, effort low · Waiting for 2 agents to finish [4m 5s · ↓ 12.3k tokens]");
    }

    #[test]
    fn an_end_line_keeps_its_timer_on_one_row() {
        let done = Said::AgentDone { description: "Check the settings tests".to_string(), ok: true, elapsed: Duration::from_secs(8), tokens: 15_000, reason: None };
        let (block, _) = said_block(&done, Last::Bar, 44, RICH);
        assert_eq!(block, "◇  Agent \"Check the settings tests\" finished\n│  [8s · ↓ 15k tokens]\n");
        let (block, _) = done_block(&[], 0, "Quick: haiku, effort low [11s · ↓ 1.8k tokens]", true, Last::Bar, 44, RICH);
        assert_eq!(block, "◇  Quick: haiku, effort low\n│  [11s · ↓ 1.8k tokens]\n");
    }

    #[test]
    fn a_cut_row_ends_with_an_ellipsis() {
        let label = "Quick: haiku, effort low · Waiting for 2 agents to finish";
        let lines = live_lines("◒", &live(label, &[], "Task 2 of 6 · 1 of 5 steps done"), 66, RICH);
        assert_eq!(lines[0], "◒  Quick: haiku, effort low · Waiting… [4m 5s · ↓ 12.3k tokens]");
        assert_eq!(lines[1], "   Task 2 of 6 · 1 of 5 steps done");
        let ascii = live_lines("*", &live(label, &[], ""), 66, ASCII);
        assert_eq!(ascii[0], "*  Quick: haiku, effort low · Waiting... [4m 5s - 12.3k tokens]");
    }

    #[test]
    fn erasing_the_live_area_climbs_the_rows_it_took() {
        assert_eq!(erase_text(&[], 80), "");
        assert_eq!(erase_text(&[50], 80), "\r\x1b[2K");
        assert_eq!(erase_text(&[50, 30], 80), "\x1b[1A\r\x1b[J");
        // After the terminal got narrower, the first row wrapped onto two.
        assert_eq!(erase_text(&[50, 30], 40), "\x1b[2A\r\x1b[J");
        assert_eq!(erase_text(&[50], 40), "\x1b[1A\r\x1b[J");
    }

    #[test]
    fn the_footer_shows_the_mode_and_the_background_tasks() {
        assert_eq!(footer_text(Some("auto"), 3, RICH), "⏵⏵ auto mode on · 3 background tasks");
        assert_eq!(footer_text(Some("acceptEdits"), 0, RICH), "⏵⏵ accept edits on");
        assert_eq!(footer_text(Some("plan"), 1, ASCII), "|| plan mode on - 1 background task");
        assert_eq!(footer_text(Some("default"), 0, RICH), "");
        assert_eq!(footer_text(None, 2, RICH), "2 background tasks");
        let position = "Task 2 of 6";
        let footer = footer_text(Some("auto"), 1, RICH);
        let shown = Live { footer: &footer, ..live("Build session 1", &[], position) };
        let lines = live_lines("◒", &shown, 80, RICH);
        assert_eq!(lines[1..], ["   Task 2 of 6".to_string(), "   ⏵⏵ auto mode on · 1 background task".to_string()]);
    }

    #[test]
    fn a_drawn_line_is_as_wide_as_its_text_without_colors() {
        let one = [scout()];
        let rich = live_lines("◒", &live("Build session 1", &one, "Task 2 of 6"), 80, RICH);
        let colored = live_lines("◒", &live("Build session 1", &one, "Task 2 of 6"), 80, COLORED);
        for (plain, painted) in rich.iter().zip(&colored) {
            assert_eq!(shown_width(painted), plain.chars().count(), "{painted:?}");
        }
    }

    #[test]
    fn off_a_terminal_messages_and_tools_print_nothing() {
        let mut pending = Pending::default();
        pending.push(Said::Message("Hello.".to_string()), PLAIN);
        pending.push(Said::Tools("Read 1 file".to_string()), PLAIN);
        assert_eq!(pending.take(), (Vec::new(), 0));
    }

    #[test]
    fn the_queue_keeps_the_newest_blocks_when_it_fills() {
        let mut pending = Pending::default();
        for number in 0..205 {
            pending.push(Said::Tools(format!("Ran {number} shell commands")), RICH);
        }
        let (blocks, dropped) = pending.take();
        assert_eq!(dropped, 5);
        assert_eq!(blocks.len(), 200);
        assert_eq!(blocks[0], Said::Tools("Ran 5 shell commands".to_string()));
        assert_eq!(pending.take(), (Vec::new(), 0));
    }

    #[test]
    fn a_failure_draws_the_queued_blocks_before_its_line() {
        let queued = [Said::Message("The tests fail on the header.".to_string())];
        let (block, _) = done_block(&queued, 0, "Build session 1: sonnet, effort medium [5s]", false, Last::Bar, 80, RICH);
        assert_eq!(block, "⏺  The tests fail on the header.\n│\n▲  Build session 1: sonnet, effort medium [5s]\n");
        let (block, _) = done_block(&[], 3, "Build session 1 [5s]", true, Last::Bar, 80, RICH);
        assert_eq!(block, "│  … 3 lines not shown\n│\n◇  Build session 1 [5s]\n");
    }

    #[test]
    fn the_live_area_ends_with_where_the_run_is() {
        let position = "Task 2 of 6 · 1 of 5 steps done";
        let lines = live_lines("◒", &live("Build session 1", &[], position), 80, RICH);
        assert_eq!(lines, vec!["◒  Build session 1 [4m 5s · ↓ 12.3k tokens]".to_string(), format!("   {position}")]);
        let colored = live_lines("◒", &live("Build session 1", &[], position), 80, COLORED);
        assert_eq!(colored[1], format!("   \x1b[2m{position}\x1b[22m"));
    }

    fn color_question(many: bool, description: &str) -> Question {
        let choice = |label: &str, description: &str| crate::dialogue::Choice {
            label: label.to_string(),
            description: description.to_string(),
        };
        Question {
            text: "Which color do you prefer?".to_string(),
            header: "Color".to_string(),
            choices: vec![choice("red", description), choice("blue", "Cool")],
            many,
        }
    }

    #[test]
    fn a_session_question_lists_its_choices_like_claude_code() {
        let question = color_question(false, "Warm");
        let block = owner_question(&question, "", Last::Text, 100, RICH);
        let expected = [
            "│",
            "◆  Color",
            "│  Which color do you prefer?",
            "│  1. red",
            "│     Warm",
            "│  2. blue",
            "│     Cool",
            "│  Type a number, or your own answer",
            "│  ",
        ];
        assert_eq!(block, expected.join("\n"));
    }

    #[test]
    fn a_question_says_its_place_and_how_to_pick_several() {
        let question = color_question(true, "Warm");
        let block = owner_question(&question, "1 of 2", Last::Bar, 64, RICH);
        assert!(block.starts_with("◆  Color · 1 of 2\n│  Which color"), "{block}");
        assert!(block.contains("\n│  Type a number, several such as 1,3, or your own answer\n"), "{block}");
        let ascii = owner_question(&question, "1 of 2", Last::Bar, 64, ASCII);
        assert!(ascii.starts_with("*  Color - 1 of 2\n|  Which color"), "{ascii}");
    }

    #[test]
    fn a_narrow_question_wraps_its_descriptions_under_their_choice() {
        let long = "Warm and loud, for the buttons that start something";
        let question = color_question(false, long);
        let block = owner_question(&question, "", Last::Bar, 44, RICH);
        let rows: Vec<&str> = block.lines().collect();
        for row in &rows {
            assert!(shown_width(row) <= 44, "{row:?} in {block}");
        }
        let at = rows.iter().position(|row| *row == "│  1. red").unwrap();
        assert_eq!(rows[at + 1], "│     Warm and loud, for the buttons that");
        assert_eq!(rows[at + 2], "│     start something");
    }

    #[test]
    fn a_question_without_a_header_or_choices_asks_on_the_mark_line() {
        let question = Question { text: "What should the toggle say?".to_string(), header: String::new(), choices: Vec::new(), many: false };
        let block = owner_question(&question, "", Last::Bar, 80, RICH);
        assert_eq!(block, "◆  What should the toggle say?\n│  Type your answer\n│  ");
    }

    #[test]
    fn a_question_paints_its_mark_and_dims_the_help() {
        let question = color_question(false, "Warm");
        let block = owner_question(&question, "", Last::Bar, 80, COLORED);
        assert!(block.starts_with("\x1b[38;5;173m◆\x1b[39m  Color\n"), "{block:?}");
        assert!(block.contains("   \x1b[2mWarm\x1b[22m\n"), "{block:?}");
        assert!(block.contains("\x1b[2mType a number, or your own answer\x1b[22m\n"), "{block:?}");
        let plain = owner_question(&question, "", Last::Bar, 80, PLAIN);
        assert!(plain.starts_with("Color\nWhich color do you prefer?\n1. red\n   Warm\n"), "{plain}");
        assert!(plain.ends_with("Type a number, or your own answer\n"), "{plain}");
    }

    #[test]
    fn the_typing_line_comes_last_with_a_hint_while_empty() {
        let shown = Live { input: Some(""), ..live("Build session 1", &[], "Task 2 of 6") };
        let lines = live_lines("◒", &shown, 80, RICH);
        assert_eq!(lines.last().unwrap(), "❯ Type a message for Claude, Enter sends it");
        assert_eq!(lines[lines.len() - 2], "   Task 2 of 6");
        let ascii = live_lines("*", &shown, 80, ASCII);
        assert_eq!(ascii.last().unwrap(), "> Type a message for Claude, Enter sends it");
        let colored = input_line("", INPUT_HINT, 79, COLORED);
        assert_eq!(colored, "\x1b[38;5;173m❯\x1b[39m \x1b[2mType a message for Claude, Enter sends it\x1b[22m");
        let idle = Live { input: Some(""), heard: false, ..live("Final review", &[], "") };
        let idle_lines = live_lines("◒", &idle, 80, RICH);
        assert_eq!(idle_lines.last().unwrap(), "❯ No session is listening right now");
        let without = live_lines("◒", &live("Build session 1", &[], ""), 80, RICH);
        assert!(!without.iter().any(|line| line.starts_with('❯')), "{without:?}");
    }

    #[test]
    fn a_long_typed_line_shows_its_end() {
        let typed = "please also add a test for the empty case and one for the long name";
        let line = input_line(typed, INPUT_HINT, 43, RICH);
        assert_eq!(line, "❯ …he empty case and one for the long name");
        assert!(shown_width(&line) <= 43, "{line}");
        let short = input_line("go on", INPUT_HINT, 43, RICH);
        assert_eq!(short, "❯ go on");
    }

    #[test]
    fn wide_characters_count_two_columns_in_the_typing_line() {
        let typed = "日本語のテキストをもっと長く書いてみます";
        let line = input_line(typed, INPUT_HINT, 23, RICH);
        assert_eq!(line, "❯ …と長く書いてみます");
        let pasted = input_line("first\nsecond", INPUT_HINT, 43, RICH);
        assert_eq!(pasted, "❯ first second");
    }

    #[test]
    fn a_sent_line_goes_on_the_rail_behind_the_prompt() {
        let said = Said::Typed("also cover the dark mode".to_string());
        let (block, last) = said_block(&said, Last::Mark, 80, RICH);
        assert_eq!(block, "│\n❯  also cover the dark mode\n");
        assert_eq!(last, Last::Mark);
        let pasted = Said::Typed("first line\nsecond line".to_string());
        let (block, _) = said_block(&pasted, Last::Bar, 80, RICH);
        assert_eq!(block, "❯  first line\n│  second line\n");
        let late = Said::NotSent("too late".to_string());
        let (block, _) = said_block(&late, Last::Bar, 80, RICH);
        assert_eq!(block, "▲  Not sent, the session had already finished: too late\n");
        let unheard = Said::Unheard("between steps".to_string());
        let (block, _) = said_block(&unheard, Last::Bar, 80, RICH);
        assert_eq!(block, "▲  Not sent, no session was listening: between steps\n");
        let unasked = Said::Unasked("Which migration do we keep?".to_string());
        let (block, _) = said_block(&unasked, Last::Bar, 80, RICH);
        assert_eq!(block, "▲  Not asked, --yes is on: Which migration do we keep?\n");
    }

    #[test]
    fn the_typing_line_survives_a_new_session_frame() {
        let mut following = Following::new();
        following.input = Some("half a thought".to_string());
        following.tokens = 12;
        following.reset();
        assert_eq!(following.input.as_deref(), Some("half a thought"));
        assert_eq!(following.tokens, 0);
    }

    #[test]
    fn the_spinner_frame_follows_the_clock() {
        let tick = Duration::from_millis(80);
        assert_eq!(frame_index(Duration::from_millis(0), tick, 4), 0);
        assert_eq!(frame_index(Duration::from_millis(170), tick, 4), 2);
        assert_eq!(frame_index(Duration::from_millis(330), tick, 4), 0);
    }
}
