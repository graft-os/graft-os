//! Crash-loop protection for supervised services.
//!
//! A service may restart immediately a few times within a window; after that each further
//! restart is delayed exponentially (1s, 2s, 4s, ... up to `max_delay`). A service that keeps
//! crashing for `give_up_after` consecutive backoff rounds is marked failed. Running stably for
//! longer than `window` resets its history.

use std::collections::HashMap;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct RestartTracker {
    pub burst: usize,
    pub window: Duration,
    pub max_delay: Duration,
    pub give_up_after: u32,
    history: HashMap<String, History>,
}

#[derive(Debug, Clone, Default)]
struct History {
    recent: Vec<Instant>,
    backoff_rounds: u32,
}

impl Default for RestartTracker {
    fn default() -> Self {
        RestartTracker {
            burst: 5,
            window: Duration::from_secs(10),
            max_delay: Duration::from_secs(60),
            give_up_after: 10,
            history: HashMap::new(),
        }
    }
}

impl RestartTracker {
    /// Records an unexpected exit at `now`. Returns the delay before the next restart, or
    /// `None` when the service should be given up on.
    pub fn record_exit(&mut self, name: &str, now: Instant) -> Option<Duration> {
        let window = self.window;
        let h = self.history.entry(name.to_string()).or_default();
        // A long stable run since the last exit resets the crash-loop state.
        if let Some(last) = h.recent.last() {
            if now.duration_since(*last) > window * 3 {
                *h = History::default();
            }
        }
        h.recent.retain(|t| now.duration_since(*t) <= window);
        h.recent.push(now);
        if h.recent.len() <= self.burst {
            return Some(Duration::ZERO);
        }
        h.backoff_rounds += 1;
        if h.backoff_rounds > self.give_up_after {
            return None;
        }
        let secs = 1u64 << (h.backoff_rounds - 1).min(16);
        Some(Duration::from_secs(secs).min(self.max_delay))
    }

    /// Forget a service's history (explicit `graft-ctl start/restart`).
    pub fn reset(&mut self, name: &str) {
        self.history.remove(name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn burst_restarts_are_immediate_then_back_off_exponentially() {
        let mut t = RestartTracker::default();
        let t0 = Instant::now();
        for i in 0..5 {
            assert_eq!(
                t.record_exit("web", t0 + Duration::from_millis(i * 10)),
                Some(Duration::ZERO)
            );
        }
        let at = t0 + Duration::from_millis(60);
        assert_eq!(t.record_exit("web", at), Some(Duration::from_secs(1)));
        assert_eq!(t.record_exit("web", at), Some(Duration::from_secs(2)));
        assert_eq!(t.record_exit("web", at), Some(Duration::from_secs(4)));
    }

    #[test]
    fn delay_is_capped_and_eventually_gives_up() {
        let mut t = RestartTracker {
            burst: 0,
            give_up_after: 8,
            ..Default::default()
        };
        let now = Instant::now();
        let mut last = Some(Duration::ZERO);
        for _ in 0..8 {
            last = t.record_exit("db", now);
            assert!(last.is_some());
        }
        assert_eq!(last, Some(Duration::from_secs(60)));
        assert_eq!(t.record_exit("db", now), None);
    }

    #[test]
    fn stable_run_and_reset_clear_history() {
        let mut t = RestartTracker {
            burst: 1,
            ..Default::default()
        };
        let t0 = Instant::now();
        assert_eq!(t.record_exit("a", t0), Some(Duration::ZERO));
        assert_eq!(t.record_exit("a", t0), Some(Duration::from_secs(1)));
        // Ran fine for a long time: back to immediate restarts.
        let later = t0 + Duration::from_secs(120);
        assert_eq!(t.record_exit("a", later), Some(Duration::ZERO));
        assert_eq!(t.record_exit("a", later), Some(Duration::from_secs(1)));
        t.reset("a");
        assert_eq!(t.record_exit("a", later), Some(Duration::ZERO));
        // Services are tracked independently.
        assert_eq!(t.record_exit("b", later), Some(Duration::ZERO));
    }
}
