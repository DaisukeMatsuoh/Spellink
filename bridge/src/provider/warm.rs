//! Keeps one AI process started before its question exists (docs/spec/ai-warm.md, ADR 0023).
//!
//! The slot is the state machine of that document: its table is generated into `warm_table.rs`
//! and every move here goes through `cell`. The process type is a parameter, so the table is
//! tested without a real CLI; dropping a `P` is how it is stopped (the real one stops its whole
//! process group when dropped, W-I3).

use super::warm_table::{Cell, WarmAction, WarmEvent, WarmState, cell};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long a process is kept for a question that has not come (the spec's 30 seconds).
pub const TTL: Duration = Duration::from_secs(30);

pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

struct Held<P> {
    /// The system prompt it was started with (before the date and the owner's instructions).
    base: String,
    /// Tells this process from an earlier one: a timer of a process that is gone must do nothing.
    generation: u64,
    process: P,
}

struct Inner<P> {
    state: WarmState,
    held: Option<Held<P>>,
    next_generation: u64,
}

/// What `take` found.
pub enum Taken<P> {
    /// The process, started for exactly this system prompt, to be given the question (W3).
    Warm(P),
    /// None to use: answer the usual way (W4, W5).
    Without,
}

pub struct Slot<P: Send + 'static> {
    inner: Arc<Mutex<Inner<P>>>,
    ttl: Duration,
}

impl<P: Send + 'static> Slot<P> {
    pub fn new(ttl: Duration) -> Slot<P> {
        Slot { inner: Arc::new(Mutex::new(Inner { state: WarmState::Empty, held: None, next_generation: 1 })), ttl }
    }

    pub fn state(&self) -> WarmState {
        self.inner.lock().unwrap().state
    }

    /// The move the table makes for `event`; `None` when the cell does nothing. Cells that cannot
    /// happen are recorded: they would mean a caller made an event it must not.
    fn step(inner: &mut Inner<P>, event: WarmEvent, log: &Log) -> Option<WarmAction> {
        match cell(inner.state, event) {
            Cell::Never(note) => {
                log(&format!("warm start: {:?} cannot happen in {} (note {note})", event, inner.state.name()));
                None
            }
            Cell::Ignore(_) => None,
            Cell::IgnoreDo(action) => Some(action),
            Cell::Do { action, next } => {
                inner.state = next;
                Some(action)
            }
            Cell::Guard { .. } => None, // the table has no guarded cell
        }
    }

    /// A held process that ended by itself is not one to wait for: W7 turns warm start off.
    fn check_dead(inner: &mut Inner<P>, is_dead: &dyn Fn(&mut P) -> Option<String>, log: &Log) {
        let reason = match (inner.state, inner.held.as_mut()) {
            (WarmState::Ready, Some(h)) => is_dead(&mut h.process),
            _ => None,
        };
        if let Some(reason) = reason {
            if let Some(WarmAction::W7) = Self::step(inner, WarmEvent::ProcessDies, log) {
                inner.held = None;
                log(&format!("warm start is off until the bridge restarts: the process ended before it was used ({reason})"));
            }
        }
    }

    /// `prepare` arrived: keep a process started with `spawn` for the system prompt `base`.
    /// A start that fails keeps nothing (the usual start will meet the same failure and say it).
    pub fn prepare(&self, base: &str, spawn: impl FnOnce() -> Result<P, String>, is_dead: &dyn Fn(&mut P) -> Option<String>, log: &Log) {
        let mut g = self.inner.lock().unwrap();
        Self::check_dead(&mut g, is_dead, log);
        let event = match &g.held {
            Some(h) if h.base == base => WarmEvent::PrepareAgain,
            _ => WarmEvent::Prepare,
        };
        match Self::step(&mut g, event, log) {
            Some(WarmAction::W1) | Some(WarmAction::W2) => {
                g.held = None; // W2 stops the old one (dropping it does)
                match spawn() {
                    Ok(process) => {
                        let generation = g.next_generation;
                        g.next_generation += 1;
                        g.held = Some(Held { base: base.to_string(), generation, process });
                        self.start_timer(generation, log.clone());
                    }
                    Err(e) => {
                        g.state = WarmState::Empty;
                        log(&format!("warm start: could not start the process: {e}"));
                    }
                }
            }
            _ => {}
        }
    }

    /// An `ask` for the system prompt `base` arrived: the held process if it is the right one.
    pub fn take(&self, base: &str, is_dead: &dyn Fn(&mut P) -> Option<String>, log: &Log) -> Taken<P> {
        let mut g = self.inner.lock().unwrap();
        Self::check_dead(&mut g, is_dead, log);
        let event = match &g.held {
            None => WarmEvent::AskWithout,
            Some(h) if h.base == base => WarmEvent::AskMatches,
            Some(_) => WarmEvent::AskDiffers,
        };
        match Self::step(&mut g, event, log) {
            Some(WarmAction::W3) => g.held.take().map_or(Taken::Without, |h| Taken::Warm(h.process)),
            Some(WarmAction::W5) => {
                g.held = None; // stopped by the drop
                Taken::Without
            }
            _ => Taken::Without,
        }
    }

    /// The time for a process ran out; a timer of an earlier process is dropped here.
    fn expire(inner: &Mutex<Inner<P>>, generation: u64, log: &Log) {
        let mut g = inner.lock().unwrap();
        if g.held.as_ref().is_none_or(|h| h.generation != generation) {
            return;
        }
        if let Some(WarmAction::W6) = Self::step(&mut g, WarmEvent::Expires, log) {
            g.held = None;
        }
    }

    fn start_timer(&self, generation: u64, log: Log) {
        let (inner, ttl) = (self.inner.clone(), self.ttl);
        tokio::spawn(async move {
            tokio::time::sleep(ttl).await;
            Self::expire(&inner, generation, &log);
        });
    }
}

impl<P: Send + 'static> Drop for Slot<P> {
    fn drop(&mut self) {
        let mut g = self.inner.lock().unwrap();
        let quiet: Log = Arc::new(|_| {});
        if let Some(WarmAction::W6) = Self::step(&mut g, WarmEvent::Shutdown, &quiet) {
            g.held = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// A process that counts how many are alive, and can be told it has ended.
    struct Fake {
        alive: Arc<AtomicUsize>,
        dead: Arc<AtomicBool>,
        id: usize,
    }
    impl Drop for Fake {
        fn drop(&mut self) {
            self.alive.fetch_sub(1, Ordering::SeqCst);
        }
    }

    struct Harness {
        slot: Slot<Fake>,
        alive: Arc<AtomicUsize>,
        started: Arc<AtomicUsize>,
        logs: Arc<Mutex<Vec<String>>>,
        log: Log,
        dead: Arc<AtomicBool>,
    }

    fn harness(ttl: Duration) -> Harness {
        let logs = Arc::new(Mutex::new(Vec::new()));
        let l = logs.clone();
        Harness {
            slot: Slot::new(ttl),
            alive: Arc::new(AtomicUsize::new(0)),
            started: Arc::new(AtomicUsize::new(0)),
            logs,
            log: Arc::new(move |s| l.lock().unwrap().push(s.to_string())),
            dead: Arc::new(AtomicBool::new(false)),
        }
    }

    impl Harness {
        fn prepare(&self, base: &str) {
            let (alive, started, dead) = (self.alive.clone(), self.started.clone(), self.dead.clone());
            self.slot.prepare(
                base,
                move || {
                    alive.fetch_add(1, Ordering::SeqCst);
                    let id = started.fetch_add(1, Ordering::SeqCst) + 1;
                    Ok(Fake { alive, dead, id })
                },
                &|p: &mut Fake| p.dead.load(Ordering::SeqCst).then(|| "exit status 2".to_string()),
                &self.log,
            );
        }
        fn take(&self, base: &str) -> Taken<Fake> {
            self.slot.take(base, &|p: &mut Fake| p.dead.load(Ordering::SeqCst).then(|| "exit status 2".to_string()), &self.log)
        }
        fn alive(&self) -> usize {
            self.alive.load(Ordering::SeqCst)
        }
        fn started(&self) -> usize {
            self.started.load(Ordering::SeqCst)
        }
    }

    const LONG: Duration = Duration::from_secs(60);

    #[tokio::test]
    async fn empty_prepare_starts_one_and_waits() {
        let h = harness(LONG);
        h.prepare("a");
        assert_eq!((h.slot.state(), h.started(), h.alive()), (WarmState::Ready, 1, 1));
    }

    #[tokio::test]
    async fn ready_prepare_again_keeps_the_same_process() {
        let h = harness(LONG);
        h.prepare("a");
        h.prepare("a");
        assert_eq!((h.slot.state(), h.started(), h.alive()), (WarmState::Ready, 1, 1), "W-I1: not a second process");
    }

    #[tokio::test]
    async fn ready_prepare_with_another_prompt_replaces_it() {
        let h = harness(LONG);
        h.prepare("a");
        h.prepare("b");
        assert_eq!((h.slot.state(), h.started(), h.alive()), (WarmState::Ready, 2, 1), "the old one is stopped");
        match h.take("b") {
            Taken::Warm(p) => assert_eq!(p.id, 2),
            Taken::Without => panic!("the replacement was not used"),
        }
    }

    #[tokio::test]
    async fn ready_ask_that_matches_takes_the_process_once() {
        let h = harness(LONG);
        h.prepare("a");
        assert!(matches!(h.take("a"), Taken::Warm(_)));
        assert_eq!(h.slot.state(), WarmState::Empty, "W-I1: a used process is not held");
        assert!(matches!(h.take("a"), Taken::Without), "W-I2: the question is passed once");
    }

    #[tokio::test]
    async fn ready_ask_that_differs_stops_it_and_answers_the_usual_way() {
        let h = harness(LONG);
        h.prepare("ja");
        assert!(matches!(h.take("en"), Taken::Without));
        assert_eq!((h.slot.state(), h.alive()), (WarmState::Empty, 0));
    }

    #[tokio::test]
    async fn empty_ask_answers_the_usual_way() {
        let h = harness(LONG);
        assert!(matches!(h.take("a"), Taken::Without));
        assert_eq!(h.slot.state(), WarmState::Empty);
        assert!(h.logs.lock().unwrap().is_empty(), "nothing odd happened");
    }

    #[tokio::test(start_paused = true)]
    async fn the_process_is_stopped_when_no_question_comes() {
        let h = harness(Duration::from_secs(30));
        h.prepare("a");
        tokio::time::sleep(Duration::from_secs(29)).await;
        assert_eq!(h.alive(), 1);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!((h.slot.state(), h.alive()), (WarmState::Empty, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn the_timer_of_a_replaced_process_does_not_stop_the_new_one() {
        let h = harness(Duration::from_secs(30));
        h.prepare("a");
        tokio::time::sleep(Duration::from_secs(20)).await;
        h.prepare("b"); // its own 30 seconds start now
        tokio::time::sleep(Duration::from_secs(15)).await; // the first one's timer has passed
        assert_eq!((h.slot.state(), h.alive()), (WarmState::Ready, 1), "the generation number tells them apart");
    }

    #[tokio::test(start_paused = true)]
    async fn the_timer_of_a_used_process_does_not_stop_the_next_one() {
        let h = harness(Duration::from_secs(30));
        h.prepare("a");
        assert!(matches!(h.take("a"), Taken::Warm(_)));
        tokio::time::sleep(Duration::from_secs(10)).await;
        h.prepare("a");
        tokio::time::sleep(Duration::from_secs(25)).await; // 35 s after the first, 25 s after the second
        assert_eq!(h.slot.state(), WarmState::Ready);
    }

    #[tokio::test]
    async fn a_process_that_ended_by_itself_turns_warm_start_off() {
        let h = harness(LONG);
        h.prepare("a");
        h.dead.store(true, Ordering::SeqCst);
        assert!(matches!(h.take("a"), Taken::Without), "the question goes the usual way");
        assert_eq!((h.slot.state(), h.alive()), (WarmState::Off, 0));
        let logs = h.logs.lock().unwrap().clone();
        assert_eq!(logs.iter().filter(|l| l.contains("warm start is off")).count(), 1, "said once: {logs:?}");
    }

    #[tokio::test]
    async fn when_off_prepare_is_ignored_and_asks_go_the_usual_way() {
        let h = harness(LONG);
        h.prepare("a");
        h.dead.store(true, Ordering::SeqCst);
        let _ = h.take("a");
        let started = h.started();
        h.prepare("a");
        assert_eq!((h.slot.state(), h.started()), (WarmState::Off, started), "no new process");
        assert!(matches!(h.take("a"), Taken::Without));
        assert_eq!(h.slot.state(), WarmState::Off);
    }

    #[tokio::test]
    async fn a_process_that_ended_is_found_by_the_next_prepare_too() {
        let h = harness(LONG);
        h.prepare("a");
        h.dead.store(true, Ordering::SeqCst);
        h.prepare("b");
        assert_eq!((h.slot.state(), h.alive()), (WarmState::Off, 0));
    }

    #[tokio::test]
    async fn a_start_that_fails_keeps_nothing() {
        let h = harness(LONG);
        h.slot.prepare("a", || Err("no such file".to_string()), &|_: &mut Fake| None, &h.log);
        assert_eq!(h.slot.state(), WarmState::Empty);
        assert!(h.logs.lock().unwrap().iter().any(|l| l.contains("no such file")));
        h.prepare("a"); // and the next prepare may try again
        assert_eq!(h.slot.state(), WarmState::Ready);
    }

    #[tokio::test]
    async fn shutdown_stops_what_is_held_and_is_harmless_when_nothing_is() {
        let h = harness(LONG);
        let alive = h.alive.clone();
        h.prepare("a");
        assert_eq!(alive.load(Ordering::SeqCst), 1);
        drop(h);
        assert_eq!(alive.load(Ordering::SeqCst), 0);
        drop(harness(LONG)); // Empty × Shutdown
    }
}
