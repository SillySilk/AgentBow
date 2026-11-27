//! Idle tracking for BOW_IDLE_EXIT_SECS: Bow exits once nothing has used it for
//! that long, so an agent add-on can start it on demand without it staying
//! resident. "In use" = an open WebSocket connection or a running agent/scrape.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static ACTIVE: AtomicUsize = AtomicUsize::new(0);
static LAST: AtomicU64 = AtomicU64::new(0);

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Record activity now.
pub fn touch() {
    LAST.store(now(), Ordering::Relaxed);
}

/// Held while something is using Bow; dropping it records the end as activity.
pub struct Busy;

impl Busy {
    pub fn new() -> Self {
        ACTIVE.fetch_add(1, Ordering::Relaxed);
        touch();
        Busy
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::Relaxed);
        touch();
    }
}

/// Seconds since the last activity, or `None` while something is in use.
pub fn idle_for() -> Option<u64> {
    if ACTIVE.load(Ordering::Relaxed) > 0 {
        None
    } else {
        Some(now().saturating_sub(LAST.load(Ordering::Relaxed)))
    }
}

/// BOW_IDLE_EXIT_SECS as a positive number of seconds, if set.
pub fn exit_after() -> Option<u64> {
    std::env::var("BOW_IDLE_EXIT_SECS").ok()?.trim().parse::<u64>().ok().filter(|s| *s > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_holds_off_idle_and_release_restarts_the_clock() {
        touch();
        let b = Busy::new();
        assert_eq!(idle_for(), None);
        drop(b);
        assert!(idle_for().unwrap() <= 1);
    }
}
