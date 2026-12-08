//! Spacing requests out, so a service sees at most one request per interval from the
//! whole app, however many callers share it.

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

/// Hands out request slots at least `interval` apart.
///
/// Each [`wait`](Self::wait) reserves the next free slot and sleeps until it, so
/// concurrent callers queue up in order rather than all firing when a timer expires.
/// A caller that gives up while waiting still uses its slot, which errs on the polite
/// side.
#[derive(Debug)]
pub struct RateLimiter {
    interval: Duration,
    next: Mutex<Option<Instant>>,
}

impl RateLimiter {
    /// A limiter allowing one request per `interval`.
    #[must_use]
    pub fn new(interval: Duration) -> Self {
        Self {
            interval,
            next: Mutex::new(None),
        }
    }

    /// The time between requests.
    #[must_use]
    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// Wait for this caller's turn.
    pub async fn wait(&self) {
        let slot = {
            let mut next = self.next.lock().unwrap_or_else(PoisonError::into_inner);
            let now = Instant::now();
            let slot = next.map_or(now, |n| n.max(now));
            *next = Some(slot + self.interval);
            slot
        };
        tokio::time::sleep_until(slot).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn slots_are_an_interval_apart() {
        let limiter = RateLimiter::new(Duration::from_secs(1));
        let start = Instant::now();
        limiter.wait().await;
        assert_eq!(
            start.elapsed(),
            Duration::ZERO,
            "the first request goes at once"
        );
        limiter.wait().await;
        limiter.wait().await;
        assert_eq!(start.elapsed(), Duration::from_secs(2));

        // After a quiet spell the next request goes at once again; slots don't pile up.
        tokio::time::sleep(Duration::from_secs(10)).await;
        let later = Instant::now();
        limiter.wait().await;
        assert_eq!(later.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_callers_queue() {
        let limiter = RateLimiter::new(Duration::from_millis(500));
        let start = Instant::now();
        let (a, b, c) = tokio::join!(
            async {
                limiter.wait().await;
                start.elapsed()
            },
            async {
                limiter.wait().await;
                start.elapsed()
            },
            async {
                limiter.wait().await;
                start.elapsed()
            },
        );
        let mut times = [a, b, c];
        times.sort();
        assert_eq!(
            times,
            [
                Duration::ZERO,
                Duration::from_millis(500),
                Duration::from_millis(1000)
            ]
        );
    }
}
