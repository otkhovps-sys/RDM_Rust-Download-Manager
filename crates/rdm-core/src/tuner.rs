//! Picks the number of connections for a download by itself.
//!
//! It starts with a few connections and doubles them while every step makes
//! the download clearly faster. When a step gains nothing, it goes back to
//! the previous number and stays there; after a while it tries one more step,
//! in case the network got better. A server that answers "too many requests"
//! halves the number at once, and the download never goes above it again.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Connections an automatic download starts with.
const START: usize = 4;
/// New connections first need a moment to connect and speed up.
const WARMUP: Duration = Duration::from_secs(1);
/// How long the speed is measured before deciding.
const MEASURE: Duration = Duration::from_secs(3);
/// A step must make the download this much faster to be kept.
const GAIN: f64 = 1.15;
/// How long a settled number is kept before trying one more step.
const REPROBE: Duration = Duration::from_secs(30);

/// How many connections a download uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Connections {
    /// Exactly this many (the user's setting, used for direct files).
    Fixed(usize),
    /// RDM finds the best number by itself, at most `max`.
    Auto { max: usize },
}

/// Shared by the control loop of a download and its connections.
pub(crate) struct Tuner {
    auto: bool,
    max: usize,
    /// Connections wanted now.
    target: AtomicUsize,
    /// Connections running now.
    alive: AtomicUsize,
    /// The server asked for fewer connections since the last check.
    throttled: AtomicBool,
    state: Mutex<State>,
}

struct State {
    /// Start of the current measurement: time and bytes downloaded then.
    since: Option<(Instant, u64)>,
    /// No measuring before this moment (new connections still warm up).
    warm_at: Option<Instant>,
    /// The number of connections before the last step, and its speed.
    previous: Option<(usize, f64)>,
    /// Never more connections than this (the server pushed back).
    ceiling: usize,
    /// The number is settled since then; `None` while still growing.
    settled_at: Option<Instant>,
}

impl Tuner {
    pub fn new(connections: Connections) -> Self {
        let (auto, max, start) = match connections {
            Connections::Fixed(n) => (false, n.max(1), n.max(1)),
            Connections::Auto { max } => (true, max.max(1), START.min(max.max(1))),
        };
        Self {
            auto,
            max,
            target: AtomicUsize::new(start),
            alive: AtomicUsize::new(0),
            throttled: AtomicBool::new(false),
            state: Mutex::new(State {
                since: None,
                warm_at: None,
                previous: None,
                ceiling: max,
                settled_at: None,
            }),
        }
    }

    pub fn is_auto(&self) -> bool {
        self.auto
    }

    pub fn target(&self) -> usize {
        self.target.load(Ordering::Relaxed)
    }

    pub fn alive(&self) -> usize {
        self.alive.load(Ordering::Relaxed)
    }

    /// A connection starts.
    pub fn join(&self) {
        self.alive.fetch_add(1, Ordering::Relaxed);
    }

    /// A connection ends.
    pub fn leave(&self) {
        self.alive.fetch_sub(1, Ordering::Relaxed);
    }

    /// Ends one connection when there are more than wanted. Returns `true`
    /// when the caller was chosen; it has already been counted as gone.
    pub fn retire(&self) -> bool {
        let target = self.target();
        let mut alive = self.alive.load(Ordering::Relaxed);
        while alive > target {
            match self.alive.compare_exchange_weak(
                alive,
                alive - 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(now) => alive = now,
            }
        }
        false
    }

    /// The server answered "too many requests" or similar.
    pub fn throttled(&self) {
        if self.auto {
            self.throttled.store(true, Ordering::Relaxed);
        }
    }

    /// Called about once a second with the bytes downloaded so far and the
    /// speed limit (`0` = none). Returns the number of connections wanted.
    pub fn adjust(&self, now: Instant, downloaded: u64, limit: u64) -> usize {
        if !self.auto {
            return self.target();
        }
        let mut s = self.state.lock().unwrap();
        let target = self.target();

        if self.throttled.swap(false, Ordering::Relaxed) {
            let fewer = (target / 2).max(1);
            s.ceiling = fewer;
            s.previous = None;
            s.settled_at = Some(now);
            return self.set(&mut s, now, fewer);
        }
        if s.warm_at.is_some_and(|at| now < at) {
            return target;
        }
        let Some((start, bytes)) = s.since else {
            s.since = Some((now, downloaded));
            return target;
        };
        let elapsed = now.duration_since(start);
        if elapsed < MEASURE {
            return target;
        }
        let speed = downloaded.saturating_sub(bytes) as f64 / elapsed.as_secs_f64();
        s.since = Some((now, downloaded));

        // At the speed limit more connections cannot help.
        let at_limit = limit > 0 && speed >= limit as f64 * 0.9;
        if let Some(settled) = s.settled_at {
            if at_limit || now.duration_since(settled) < REPROBE {
                return target;
            }
            s.settled_at = None;
            s.previous = Some((target, speed));
            return self.grow(&mut s, now, target);
        }
        match s.previous {
            Some((before, before_speed)) if speed < before_speed * GAIN => {
                // The last step did not pay off: go back and stay there.
                s.settled_at = Some(now);
                s.previous = None;
                self.set(&mut s, now, before)
            }
            _ if at_limit => {
                s.settled_at = Some(now);
                target
            }
            _ => {
                s.previous = Some((target, speed));
                self.grow(&mut s, now, target)
            }
        }
    }

    fn grow(&self, s: &mut State, now: Instant, target: usize) -> usize {
        let top = s.ceiling.min(self.max);
        if target >= top {
            s.settled_at = Some(now);
            s.previous = None;
            return target;
        }
        self.set(s, now, (target * 2).min(top))
    }

    fn set(&self, s: &mut State, now: Instant, target: usize) -> usize {
        if target != self.target() {
            s.warm_at = Some(now + WARMUP);
            s.since = None;
        }
        self.target.store(target, Ordering::Relaxed);
        target
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds the tuner a network whose speed depends on the connections.
    fn run(tuner: &Tuner, seconds: u64, speed: impl Fn(usize) -> f64) -> usize {
        let start = Instant::now();
        let mut bytes = 0.0;
        for second in 0..seconds {
            bytes += speed(tuner.target());
            tuner.adjust(start + Duration::from_secs(second), bytes as u64, 0);
        }
        tuner.target()
    }

    #[test]
    fn fixed_never_changes() {
        let tuner = Tuner::new(Connections::Fixed(16));
        assert_eq!(run(&tuner, 60, |n| n as f64 * 1e6), 16);
        assert!(!tuner.is_auto());
    }

    #[test]
    fn grows_while_it_helps() {
        // Every connection adds 1 MB/s, up to 20 connections.
        let tuner = Tuner::new(Connections::Auto { max: 64 });
        assert_eq!(tuner.target(), START);
        // 4 -> 8 -> 16 -> 32 each help (32 gives 20 MB/s instead of 16),
        // 64 gains nothing, so it goes back to 32 and stays.
        assert_eq!(run(&tuner, 40, |n| n.min(20) as f64 * 1e6), 32);
    }

    #[test]
    fn steps_back_when_more_does_not_help() {
        // The line is full at 8 MB/s whatever the number of connections.
        let tuner = Tuner::new(Connections::Auto { max: 64 });
        let n = run(&tuner, 25, |n| (n as f64 * 2e6).min(8e6));
        assert_eq!(n, 4);
    }

    #[test]
    fn respects_max() {
        let tuner = Tuner::new(Connections::Auto { max: 8 });
        assert_eq!(run(&tuner, 60, |n| n as f64 * 1e6), 8);
        let tuner = Tuner::new(Connections::Auto { max: 2 });
        assert_eq!(tuner.target(), 2);
    }

    #[test]
    fn backs_off_when_throttled() {
        let tuner = Tuner::new(Connections::Auto { max: 64 });
        let n = run(&tuner, 20, |n| n as f64 * 1e6);
        assert!(n >= 16, "{n}");
        tuner.throttled();
        let now = Instant::now() + Duration::from_secs(100);
        assert_eq!(tuner.adjust(now, 0, 0), n / 2);
        // It never grows past the new ceiling again.
        assert_eq!(run(&tuner, 120, |n| n as f64 * 1e6), n / 2);
    }

    #[test]
    fn retires_extra_connections() {
        let tuner = Tuner::new(Connections::Fixed(2));
        tuner.join();
        tuner.join();
        assert!(!tuner.retire());
        tuner.target.store(1, Ordering::Relaxed);
        assert!(tuner.retire());
        assert!(!tuner.retire());
        assert_eq!(tuner.alive(), 1);
    }
}
