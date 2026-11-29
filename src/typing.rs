//! The run's typing line: one keyboard listener from the start of a run to its end. A line the
//! owner sends goes to the live session that listens, shows as Not sent when none does, and never
//! reaches the shell once the run exits.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

use crate::keyboard::Listener;
use crate::progress;

/// Hands a line the owner sent to a live session.
pub type Session = Box<dyn Fn(String) + Send>;

/// The live session that takes the owner's lines now, if any. It has a lock of its own: the
/// keyboard thread takes it for each line, so nothing that waits for that thread may hold it.
pub struct Route {
    session: Mutex<Option<Session>>,
}

impl Route {
    const fn new() -> Route {
        Route { session: Mutex::new(None) }
    }

    fn set(&self, session: Option<Session>) {
        *locked(&self.session) = session;
    }

    /// The line goes to the session that listens; it comes back when none does.
    fn deliver(&self, line: String) -> Option<String> {
        let session = locked(&self.session);
        let Some(send) = session.as_ref() else {
            return Some(line);
        };
        send(line);
        None
    }
}

static ROUTE: Route = Route::new();
static LISTENER: Mutex<Option<Listener>> = Mutex::new(None);
/// True while a run holds its `Typing`: only then may a listener start.
static ARMED: AtomicBool = AtomicBool::new(false);

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The run's typing line, from `start` until it drops. Off a terminal, or with the rail closed,
/// no listener starts and nothing changes.
pub struct Typing {
    _held: (),
}

impl Typing {
    pub fn start() -> Typing {
        ARMED.store(true, Ordering::SeqCst);
        listen();
        Typing { _held: () }
    }
}

impl Drop for Typing {
    fn drop(&mut self) {
        ARMED.store(false, Ordering::SeqCst);
        ROUTE.set(None);
        // Out of the lock first: finishing waits for the keyboard thread.
        let listener = locked(&LISTENER).take();
        if let Some(listener) = listener {
            close(listener);
        }
    }
}

/// Stops the listener and puts the terminal back: the text left on its line shows as Not sent,
/// and the line goes.
fn close(listener: Listener) {
    let left = listener.finish();
    let left = left.trim();
    if !left.is_empty() {
        progress::unheard(left);
    }
    progress::typing(false);
}

/// Whether the typing line listens, starting it when the run holds its `Typing` and none runs
/// yet: a run that started in the background gets its line once it comes to the front, and a
/// listener whose thread ended by itself gets replaced.
pub fn listen() -> bool {
    if !ARMED.load(Ordering::SeqCst) {
        return false;
    }
    if let Some(stopped) = take_stopped() {
        close(stopped);
    }
    let mut listener = locked(&LISTENER);
    if listener.is_some() {
        return true;
    }
    if !progress::is_open() {
        return false;
    }
    *listener = Listener::start(progress::typed, hand_on);
    let started = listener.is_some();
    if started {
        progress::typing(true);
    }
    started
}

fn take_stopped() -> Option<Listener> {
    let mut listener = locked(&LISTENER);
    let stopped = listener.as_ref().is_some_and(Listener::stopped);
    if !stopped {
        return None;
    }
    listener.take()
}

fn hand_on(line: String) {
    let Some(line) = ROUTE.deliver(line) else {
        return;
    };
    progress::unheard(&line);
}

/// The owner's lines go to one live session while this lives.
pub struct Routed {
    _held: (),
}

pub fn route(session: Session) -> Routed {
    ROUTE.set(Some(session));
    progress::heard(true);
    Routed { _held: () }
}

impl Drop for Routed {
    fn drop(&mut self) {
        ROUTE.set(None);
        progress::heard(false);
    }
}

/// The keys go to one of the run's questions while this lives: the typing line stops reading
/// and the terminal echoes again. Nothing changes when no typing line runs.
pub struct Paused {
    _held: (),
}

/// The keyboard thread never takes the listener's lock, so holding it while the thread steps
/// aside cannot block that thread.
pub fn paused() -> Paused {
    if let Some(listener) = locked(&LISTENER).as_ref() {
        listener.pause();
    }
    Paused { _held: () }
}

impl Drop for Paused {
    fn drop(&mut self) {
        if let Some(listener) = locked(&LISTENER).as_ref() {
            listener.resume();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn a_line_with_no_session_listening_is_not_sent() {
        let route = Route::new();
        assert_eq!(route.deliver("hello".to_string()), Some("hello".to_string()));
    }

    #[test]
    fn a_line_reaches_the_session_that_listens() {
        let route = Route::new();
        let (sender, receiver) = mpsc::channel();
        route.set(Some(Box::new(move |line| {
            let _ = sender.send(line);
        })));
        assert_eq!(route.deliver("hello".to_string()), None);
        assert_eq!(receiver.try_recv().as_deref(), Ok("hello"));
        route.set(None);
        assert_eq!(route.deliver("late".to_string()), Some("late".to_string()));
    }
}
