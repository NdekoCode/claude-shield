//! Typing to a live session while it works: the terminal in raw mode, a one-line editor, and the
//! thread that reads the keys and hands each line on.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Bracketed paste: a terminal then wraps what the owner pastes, so its newlines stay in the
/// line instead of sending it.
const PASTE_ON: &str = "\x1b[?2004h";
const PASTE_OFF: &str = "\x1b[?2004l";
const PASTE_START: &str = "200~";
const PASTE_END: &str = "201~";
/// How long the reading thread waits for a key before it looks at its flags again.
const POLL_MS: libc::c_int = 50;
const IDLE: Duration = Duration::from_millis(10);
/// A question waits this long at most for the reading thread to step aside.
const PAUSE_LIMIT: Duration = Duration::from_secs(2);
/// An escape sequence longer than this is no key a terminal sends.
const ESCAPE_LIMIT: usize = 16;
const READ_BYTES: usize = 1024;

const DELETE: u8 = 0x7f;
const BACKSPACE: u8 = 0x08;
const ERASE_LINE: u8 = 0x15;
const ESCAPE: u8 = 0x1b;

/// The terminal's own settings, kept from the first switch to raw mode, and the raw ones made
/// from them. The signal handlers read them, so they never change once set.
static COOKED: OnceLock<libc::termios> = OnceLock::new();
static RAW: OnceLock<libc::termios> = OnceLock::new();
/// Set while a listener runs, so the signal handlers know the terminal is in raw mode.
static LISTENING: AtomicBool = AtomicBool::new(false);
/// Set while one of the run's questions reads the owner's answer: the terminal echoes then,
/// even after Ctrl-Z and `fg`.
static ASKING: AtomicBool = AtomicBool::new(false);
static PANIC_HOOK: Once = Once::new();

/// The line the owner is typing, fed with the bytes the terminal sends.
#[derive(Debug, Default)]
pub struct Editor {
    text: String,
    /// The first bytes of a character that a read cut in two.
    partial: Vec<u8>,
    escape: Escape,
    pasting: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
enum Escape {
    #[default]
    None,
    /// ESC came; the next byte says what kind of sequence follows.
    Started,
    /// ESC [ and the bytes after it so far.
    Csi(String),
    /// ESC O: one byte more.
    Ss3,
}

impl Editor {
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The lines Enter sent, in order. An arrow or another key with no text changes nothing.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<String> {
        let mut sent = Vec::new();
        for byte in bytes {
            if let Some(line) = self.take(*byte) {
                sent.push(line);
            }
        }
        sent
    }

    fn take(&mut self, byte: u8) -> Option<String> {
        if self.escape != Escape::None {
            return self.escaped(byte);
        }
        let in_character = !self.partial.is_empty();
        if byte.is_ascii() && in_character {
            self.partial.clear();
        }
        if !byte.is_ascii() {
            self.continue_character(byte);
            return None;
        }
        self.key(byte)
    }

    fn key(&mut self, byte: u8) -> Option<String> {
        match byte {
            ESCAPE => {
                self.escape = Escape::Started;
                None
            }
            b'\r' | b'\n' => self.enter(),
            DELETE | BACKSPACE => {
                self.text.pop();
                None
            }
            ERASE_LINE => {
                self.text.clear();
                None
            }
            b'\t' => {
                self.text.push(' ');
                None
            }
            _ if byte.is_ascii_control() => None,
            _ => {
                self.text.push(char::from(byte));
                None
            }
        }
    }

    /// Enter sends the line, except inside a paste, where it is one of the pasted newlines.
    fn enter(&mut self) -> Option<String> {
        if self.pasting {
            self.text.push('\n');
            return None;
        }
        let line = self.text.trim().to_string();
        self.text.clear();
        if line.is_empty() {
            return None;
        }
        Some(line)
    }

    fn continue_character(&mut self, byte: u8) {
        self.partial.push(byte);
        match std::str::from_utf8(&self.partial) {
            Ok(character) => {
                self.text.push_str(character);
                self.partial.clear();
            }
            Err(error) => {
                let invalid = error.error_len().is_some();
                if invalid {
                    self.partial.clear();
                }
            }
        }
    }

    /// Arrows, function keys and the paste marks: only the paste marks change something.
    fn escaped(&mut self, byte: u8) -> Option<String> {
        let escape = std::mem::take(&mut self.escape);
        match escape {
            Escape::None => None,
            Escape::Started => match byte {
                b'[' => {
                    self.escape = Escape::Csi(String::new());
                    None
                }
                b'O' => {
                    self.escape = Escape::Ss3;
                    None
                }
                ESCAPE => {
                    self.escape = Escape::Started;
                    None
                }
                // Alt and a key: the key alone.
                _ => self.key(byte),
            },
            Escape::Csi(mut sequence) => {
                sequence.push(char::from(byte));
                let ends = (0x40..=0x7e).contains(&byte);
                if ends {
                    self.paste_mark(&sequence);
                    return None;
                }
                let too_long = sequence.len() > ESCAPE_LIMIT;
                if !too_long {
                    self.escape = Escape::Csi(sequence);
                }
                None
            }
            Escape::Ss3 => None,
        }
    }

    fn paste_mark(&mut self, sequence: &str) {
        if sequence == PASTE_START {
            self.pasting = true;
        }
        if sequence == PASTE_END {
            self.pasting = false;
        }
    }
}

/// The thread that reads the owner's keys while a session works, and the terminal in raw mode
/// for it. Dropping it stops the thread and puts the terminal back.
pub struct Listener {
    stop: Arc<AtomicBool>,
    pause_wanted: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    /// Gives back the text left on the line when it stops.
    thread: Option<JoinHandle<String>>,
}

impl Listener {
    /// None when stdin or stdout is no terminal, or the run is in the background: the owner
    /// then has nothing to type into. `text` gets the line after each key, `line` each line
    /// Enter sent.
    pub fn start<T, L>(text: T, line: L) -> Option<Listener>
    where
        T: Fn(&str) + Send + 'static,
        L: Fn(String) + Send + 'static,
    {
        let terminals = is_terminal(libc::STDIN_FILENO) && is_terminal(libc::STDOUT_FILENO);
        if !terminals {
            return None;
        }
        if !enter_raw() {
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let pause_wanted = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let flags = Flags { stop: Arc::clone(&stop), pause_wanted: Arc::clone(&pause_wanted), paused: Arc::clone(&paused) };
        let builder = thread::Builder::new().name("keyboard".to_string());
        let spawned = builder.spawn(move || read_keys(&flags, &text, &line));
        let Ok(thread) = spawned else {
            leave_raw();
            return None;
        };
        Some(Listener { stop, pause_wanted, paused, thread: Some(thread) })
    }

    /// Before a question: the thread stops reading, so the answer goes to the question, and the
    /// terminal echoes again. What the owner typed so far stays in the line.
    pub fn pause(&self) {
        ASKING.store(true, Ordering::SeqCst);
        self.pause_wanted.store(true, Ordering::SeqCst);
        let started = Instant::now();
        while !self.paused.load(Ordering::SeqCst) {
            let ended = self.thread.as_ref().is_none_or(JoinHandle::is_finished);
            let too_long = started.elapsed() > PAUSE_LIMIT;
            if ended || too_long {
                break;
            }
            thread::sleep(IDLE);
        }
        set_cooked();
    }

    pub fn resume(&self) {
        ASKING.store(false, Ordering::SeqCst);
        set_raw();
        self.pause_wanted.store(false, Ordering::SeqCst);
    }

    /// The thread ended by itself, on a hung-up or failing terminal: nothing reads the keys.
    pub fn stopped(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Stops reading and puts the terminal back. The text left on the line comes back, keys
    /// typed since the last read included; any input still unread is thrown away, so it never
    /// reaches the shell.
    pub fn finish(mut self) -> String {
        self.stop_reading()
    }

    fn stop_reading(&mut self) -> String {
        self.stop.store(true, Ordering::SeqCst);
        let Some(thread) = self.thread.take() else {
            return String::new();
        };
        let left = thread.join().unwrap_or_default();
        discard_unread();
        leave_raw();
        left
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop_reading();
    }
}

struct Flags {
    stop: Arc<AtomicBool>,
    pause_wanted: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
}

/// The reading thread. It never reads while the run is in the background, where a read would
/// stop it, nor while a question wants the keys. A hung-up terminal ends it. It returns the text
/// left on the line.
fn read_keys(flags: &Flags, text: &dyn Fn(&str), line: &dyn Fn(String)) -> String {
    let mut editor = Editor::default();
    let mut buffer = [0_u8; READ_BYTES];
    loop {
        if flags.stop.load(Ordering::SeqCst) {
            read_last_keys(&mut editor, &mut buffer, text, line);
            return editor.text().to_string();
        }
        if flags.pause_wanted.load(Ordering::SeqCst) {
            flags.paused.store(true, Ordering::SeqCst);
            thread::sleep(IDLE);
            continue;
        }
        flags.paused.store(false, Ordering::SeqCst);
        if !in_foreground() {
            thread::sleep(Duration::from_millis(POLL_MS.unsigned_abs().into()));
            continue;
        }
        // zsh puts back the settings it saved at the Ctrl-Z when `fg` brings back a job that `bg`
        // already restarted, and no SIGCONT comes to undo that.
        if raw_lost() {
            set_raw();
        }
        let Some(ready) = wait_for_key(POLL_MS) else {
            return editor.text().to_string();
        };
        let question_came = flags.pause_wanted.load(Ordering::SeqCst);
        if !ready || question_came {
            continue;
        }
        // A Ctrl-Z and a `bg` can land during the poll, and the shell's own input then shows as ready.
        if !in_foreground() {
            continue;
        }
        let read = read_keys_once(&mut editor, &mut buffer, text, line);
        if read == Read::Gone {
            return editor.text().to_string();
        }
    }
}

#[derive(PartialEq, Eq)]
enum Read {
    Keys,
    Interrupted,
    Gone,
}

/// One read of what the terminal holds, fed to the editor: each line Enter sent goes on.
fn read_keys_once(editor: &mut Editor, buffer: &mut [u8; READ_BYTES], text: &dyn Fn(&str), line: &dyn Fn(String)) -> Read {
    // SAFETY: read writes at most buffer.len() bytes into the buffer, which outlives the call.
    let count = unsafe { libc::read(libc::STDIN_FILENO, buffer.as_mut_ptr().cast(), buffer.len()) };
    if count == 0 {
        return Read::Gone;
    }
    let Ok(count) = usize::try_from(count) else {
        if interrupted() {
            return Read::Interrupted;
        }
        return Read::Gone;
    };
    let sent = editor.feed(&buffer[..count]);
    text(editor.text());
    for each in sent {
        line(each);
    }
    Read::Keys
}

/// The keys typed since the last read, before the reading stops: in the foreground only, where
/// a read cannot stop the run.
fn read_last_keys(editor: &mut Editor, buffer: &mut [u8; READ_BYTES], text: &dyn Fn(&str), line: &dyn Fn(String)) {
    while in_foreground() && wait_for_key(0) == Some(true) {
        let read = read_keys_once(editor, buffer, text, line);
        if read != Read::Keys {
            return;
        }
    }
}

/// Some(true) when a key waits, Some(false) after `timeout` milliseconds, None for a terminal
/// gone.
fn wait_for_key(timeout: libc::c_int) -> Option<bool> {
    let mut poll = libc::pollfd { fd: libc::STDIN_FILENO, events: libc::POLLIN, revents: 0 };
    // SAFETY: poll reads and writes one pollfd, which outlives the call.
    let ready = unsafe { libc::poll(&mut poll, 1, timeout) };
    if ready < 0 {
        if interrupted() {
            return Some(false);
        }
        return None;
    }
    if ready == 0 {
        return Some(false);
    }
    let readable = poll.revents & libc::POLLIN != 0;
    if readable {
        return Some(true);
    }
    None
}

/// Whether the terminal echoes or waits for whole lines again, while the typing line wants keys.
fn raw_lost() -> bool {
    // SAFETY: termios is plain data, and tcgetattr fills all of it before it is read.
    let mut current: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: tcgetattr writes one termios through the pointer, which outlives the call.
    let read = unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut current) };
    if read != 0 {
        return false;
    }
    let lines = current.c_lflag & libc::ICANON != 0;
    let echo = current.c_lflag & libc::ECHO != 0;
    lines || echo
}

fn interrupted() -> bool {
    std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
}

fn is_terminal(fd: libc::c_int) -> bool {
    // SAFETY: isatty only looks at the descriptor.
    unsafe { libc::isatty(fd) == 1 }
}

/// The terminal's foreground group is the run's own. Async-signal-safe: tcgetpgrp and getpgrp.
fn in_foreground() -> bool {
    // SAFETY: tcgetpgrp only reads the terminal's foreground group.
    let terminal_group = unsafe { libc::tcgetpgrp(libc::STDIN_FILENO) };
    // SAFETY: getpgrp cannot fail.
    let own_group = unsafe { libc::getpgrp() };
    terminal_group == own_group
}

/// Keys come one by one and nothing echoes; Ctrl-C and Ctrl-Z still raise their signals, so the
/// handlers in cli.rs stop the run as before, and put the terminal back first.
fn enter_raw() -> bool {
    if !in_foreground() {
        return false;
    }
    // SAFETY: termios is plain data, and tcgetattr fills all of it before it is read.
    let mut current: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: tcgetattr writes one termios through the pointer, which outlives the call.
    let read = unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut current) };
    if read != 0 {
        return false;
    }
    let cooked = *COOKED.get_or_init(|| current);
    RAW.get_or_init(|| raw_of(cooked));
    PANIC_HOOK.call_once(restore_on_panic);
    LISTENING.store(true, Ordering::SeqCst);
    set_raw();
    true
}

fn raw_of(cooked: libc::termios) -> libc::termios {
    let mut raw = cooked;
    raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::IEXTEN);
    raw.c_cc[libc::VMIN] = 1;
    raw.c_cc[libc::VTIME] = 0;
    raw
}

/// What the owner typed after the last read and before the terminal echoes again. Only in the
/// foreground: in the background the shell owns the terminal and its input.
fn discard_unread() {
    if !in_foreground() {
        return;
    }
    // SAFETY: tcflush only drops the terminal's queued input.
    unsafe {
        libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH);
    }
}

fn leave_raw() {
    set_cooked();
    LISTENING.store(false, Ordering::SeqCst);
    ASKING.store(false, Ordering::SeqCst);
}

fn set_raw() {
    if let Some(raw) = RAW.get() {
        set_terminal(raw, PASTE_ON);
    }
}

fn set_cooked() {
    if let Some(cooked) = COOKED.get() {
        set_terminal(cooked, PASTE_OFF);
    }
}

/// Only in the foreground: in the background the shell owns the terminal, and the terminal was
/// put back when the run stopped. Async-signal-safe: tcgetpgrp, getpgrp, tcsetattr and write.
fn set_terminal(settings: &libc::termios, paste: &str) {
    if !in_foreground() {
        return;
    }
    // TCSANOW keeps what the owner typed ahead, which TCSAFLUSH would throw away.
    // SAFETY: tcsetattr reads one termios, which outlives the call; write reads paste's bytes.
    unsafe {
        libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, settings);
        libc::write(libc::STDOUT_FILENO, paste.as_ptr().cast(), paste.len());
    }
}

/// For the signal handlers, before the run exits or stops: the terminal as the owner had it.
/// Only atomics, tcgetpgrp, getpgrp, tcsetattr and write: async-signal-safe.
pub fn restore_for_signal() {
    if !LISTENING.load(Ordering::SeqCst) {
        return;
    }
    set_cooked();
}

/// For the handler of SIGCONT: raw mode again when the run comes back to the foreground with a
/// listener still running, unless a question has the keys. Async-signal-safe as
/// `restore_for_signal`.
pub fn raw_again_for_signal() {
    let listening = LISTENING.load(Ordering::SeqCst);
    let asking = ASKING.load(Ordering::SeqCst);
    if !raw_after_continue(listening, asking) {
        return;
    }
    set_raw();
}

const fn raw_after_continue(listening: bool, asking: bool) -> bool {
    listening && !asking
}

/// A panic in any thread puts the terminal back before the message prints.
fn restore_on_panic() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_for_signal();
        previous(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(chunks: &[&[u8]]) -> (Vec<String>, String) {
        let mut editor = Editor::default();
        let mut sent = Vec::new();
        for chunk in chunks {
            sent.extend(editor.feed(chunk));
        }
        (sent, editor.text().to_string())
    }

    #[test]
    fn enter_sends_the_typed_line() {
        let (sent, left) = typed(&[b"also add tests", b"\r"]);
        assert_eq!(sent, ["also add tests"]);
        assert_eq!(left, "");
    }

    #[test]
    fn an_empty_line_sends_nothing() {
        let (sent, left) = typed(&[b"   \r\r"]);
        assert!(sent.is_empty(), "{sent:?}");
        assert_eq!(left, "");
    }

    #[test]
    fn backspace_takes_back_one_character_even_a_wide_one() {
        let (sent, left) = typed(&["ok 日本".as_bytes(), &[DELETE], b"x", &[BACKSPACE, BACKSPACE]]);
        assert!(sent.is_empty());
        assert_eq!(left, "ok ");
    }

    #[test]
    fn ctrl_u_clears_the_line() {
        let (_, left) = typed(&[b"wrong words", &[ERASE_LINE], b"right"]);
        assert_eq!(left, "right");
    }

    #[test]
    fn a_character_split_between_two_reads_arrives_whole() {
        let bytes = "é".as_bytes();
        let (_, left) = typed(&[b"caf", &bytes[..1], &bytes[1..]]);
        assert_eq!(left, "café");
    }

    #[test]
    fn arrows_and_function_keys_type_nothing() {
        let (sent, left) = typed(&[b"go", b"\x1b[A", b"\x1b[1;5C", b"\x1bOP", b"!"]);
        assert!(sent.is_empty());
        assert_eq!(left, "go!");
    }

    #[test]
    fn a_paste_keeps_its_newlines_in_the_line() {
        let (sent, left) = typed(&[b"\x1b[200~first\rsecond\x1b[201~", b"\r"]);
        assert_eq!(sent, ["first\nsecond"]);
        assert_eq!(left, "");
    }

    #[test]
    fn several_lines_typed_at_once_go_one_by_one() {
        let (sent, left) = typed(&[b"one\rtwo\rthr"]);
        assert_eq!(sent, ["one", "two"]);
        assert_eq!(left, "thr");
    }

    #[test]
    fn other_control_keys_type_nothing() {
        let (_, left) = typed(&[b"a\x04b\x01c\td"]);
        assert_eq!(left, "abc d");
    }

    #[test]
    fn raw_mode_waits_while_a_question_has_the_keys() {
        assert!(raw_after_continue(true, false));
        assert!(!raw_after_continue(true, true));
        assert!(!raw_after_continue(false, false));
    }

    #[test]
    fn raw_mode_keeps_the_signals_and_output() {
        // SAFETY: termios is plain data.
        let mut cooked: libc::termios = unsafe { std::mem::zeroed() };
        cooked.c_lflag = libc::ICANON | libc::ECHO | libc::ISIG | libc::IEXTEN;
        cooked.c_oflag = libc::OPOST;
        let raw = raw_of(cooked);
        assert_eq!(raw.c_lflag & libc::ISIG, libc::ISIG);
        assert_eq!(raw.c_lflag & (libc::ICANON | libc::ECHO | libc::IEXTEN), 0);
        assert_eq!(raw.c_oflag, libc::OPOST);
        assert_eq!(raw.c_cc[libc::VMIN], 1);
    }
}
