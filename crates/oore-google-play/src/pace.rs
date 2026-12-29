use std::collections::VecDeque;
use std::time::Duration;

use tokio::sync::Mutex;
use tokio::time::{Instant, sleep_until};

/// Keeps callers under a store's quota: at most `calls` of them start within
/// any `window`. The others wait for their turn, in the order they came.
pub struct Pace {
    calls: usize,
    window: Duration,
    /// When the latest calls started, oldest first.
    starts: Mutex<VecDeque<Instant>>,
}

impl Pace {
    pub fn new(calls: usize, window: Duration) -> Self {
        Self {
            calls,
            window,
            starts: Mutex::default(),
        }
    }

    /// Waits until one more call may start. A caller that stops waiting uses
    /// up no turn.
    pub async fn turn(&self) {
        let mut starts = self.starts.lock().await;
        if starts.len() >= self.calls {
            sleep_until(starts[0] + self.window).await;
            starts.pop_front();
        }
        starts.push_back(Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn no_window_holds_more_calls_than_allowed() {
        let window = Duration::from_secs(1);
        let pace = Pace::new(3, window);
        let begin = Instant::now();
        // One turn long before the rest gives the rest no extra ones.
        pace.turn().await;
        tokio::time::sleep(window * 5).await;
        let mut starts = Vec::new();
        for call in 0..10 {
            pace.turn().await;
            starts.push(Instant::now());
            tokio::time::sleep(Duration::from_millis(call * 40)).await;
        }
        for four in starts.windows(4) {
            assert!(four[3] - four[0] >= window, "{:?}", four[0] - begin);
        }
        assert_eq!(starts[0] - begin, window * 5);
        assert!(starts[2] - starts[0] < window);
    }

    #[tokio::test(start_paused = true)]
    async fn a_caller_that_gives_up_takes_no_turn() {
        let window = Duration::from_secs(1);
        let pace = Pace::new(1, window);
        let begin = Instant::now();
        pace.turn().await;
        let gave_up = tokio::time::timeout(window / 2, pace.turn()).await;
        assert!(gave_up.is_err());
        pace.turn().await;
        assert_eq!(begin.elapsed(), window);
    }
}
