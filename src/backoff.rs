//! Doubling delays up to a cap, for every retry loop of the supervisor.

use std::time::Duration;

/// The delays of the container's restarts and of a failed pull: one second,
/// doubling, up to five minutes.
pub const START: Duration = Duration::from_secs(1);
pub const MAX: Duration = Duration::from_secs(300);

#[derive(Debug)]
pub struct Backoff {
    start: Duration,
    next: Duration,
    max: Duration,
}

impl Backoff {
    pub fn new(start: Duration, max: Duration) -> Self {
        Backoff {
            start,
            next: start,
            max,
        }
    }

    /// The backoff of restarts and pulls: [`START`] to [`MAX`].
    pub fn standard() -> Self {
        Self::new(START, MAX)
    }

    /// The delay to wait now; the one after it is twice as long, up to the cap.
    pub fn next_delay(&mut self) -> Duration {
        let delay = self.next;
        self.next = (self.next * 2).min(self.max);
        delay
    }

    /// Starts over: the next delay is the first one again.
    pub fn reset(&mut self) {
        self.next = self.start;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doubles_up_to_the_cap() {
        let mut backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(5));
        let delays: Vec<u64> = (0..5).map(|_| backoff.next_delay().as_secs()).collect();
        assert_eq!(delays, [1, 2, 4, 5, 5]);
    }

    #[test]
    fn the_standard_one_runs_from_one_second_to_five_minutes() {
        let mut backoff = Backoff::standard();
        let delays: Vec<u64> = (0..11).map(|_| backoff.next_delay().as_secs()).collect();
        assert_eq!(delays, [1, 2, 4, 8, 16, 32, 64, 128, 256, 300, 300]);
    }

    #[test]
    fn a_reset_starts_over() {
        let mut backoff = Backoff::standard();
        backoff.next_delay();
        backoff.next_delay();
        backoff.reset();
        assert_eq!(backoff.next_delay().as_secs(), 1);
        assert_eq!(backoff.next_delay().as_secs(), 2);
    }
}
