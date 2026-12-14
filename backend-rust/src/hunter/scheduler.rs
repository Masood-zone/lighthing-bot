//! Start-to-start scan pacing with server-driven backoff, ported from
//! `backend/src/services/visaApi/scanScheduler.js`.

use std::time::{Duration, Instant};

const FAILURE_BACKOFF_MS: [u64; 5] = [1000, 2000, 4000, 8000, 15000];
const RATE_LIMIT_BACKOFF_MS: [u64; 5] = [5000, 10000, 20000, 40000, 60000];

pub struct ScanScheduler {
    cadence_ms: u64,
    jitter_ms: u64,
    failure_streak: usize,
    rate_limit_streak: usize,
    random: Box<dyn FnMut() -> f64 + Send>,
}

impl ScanScheduler {
    pub fn new(cadence_ms: u64, jitter_ms: u64) -> Self {
        Self::with_random(cadence_ms, jitter_ms, Box::new(rand::random::<f64>))
    }

    pub fn with_random(cadence_ms: u64, jitter_ms: u64, random: Box<dyn FnMut() -> f64 + Send>) -> Self {
        Self { cadence_ms, jitter_ms, failure_streak: 0, rate_limit_streak: 0, random }
    }

    fn jitter(&mut self) -> u64 {
        ((self.random)() * (self.jitter_ms as f64 + 1.0)).floor() as u64
    }

    pub fn throttle_state(&self) -> String {
        if self.rate_limit_streak > 0 {
            format!("rate_limited:{}", self.rate_limit_streak)
        } else if self.failure_streak > 0 {
            format!("backoff:{}", self.failure_streak)
        } else {
            "normal".into()
        }
    }

    /// A 2xx response (with or without dates) clears every penalty.
    pub fn on_success(&mut self) {
        self.failure_streak = 0;
        self.rate_limit_streak = 0;
    }

    /// Delay until the next scan should start, measured from the start of the
    /// previous one.
    pub fn delay_until_next_scan(&mut self, scan_started: Instant) -> Duration {
        let elapsed = scan_started.elapsed().as_millis() as u64;
        Duration::from_millis(self.cadence_ms.saturating_sub(elapsed) + self.jitter())
    }

    /// Network errors and 5xx: 1, 2, 4, 8, then 15 seconds.
    pub fn on_failure(&mut self) -> Duration {
        let base = FAILURE_BACKOFF_MS[self.failure_streak.min(FAILURE_BACKOFF_MS.len() - 1)];
        self.failure_streak += 1;
        Duration::from_millis(base + self.jitter())
    }

    /// 429: honor Retry-After, otherwise 5, 10, 20, 40, then 60 seconds.
    pub fn on_rate_limited(&mut self, retry_after_ms: Option<u64>) -> Duration {
        let base = RATE_LIMIT_BACKOFF_MS[self.rate_limit_streak.min(RATE_LIMIT_BACKOFF_MS.len() - 1)];
        self.rate_limit_streak += 1;
        match retry_after_ms {
            Some(ms) if ms > 0 => Duration::from_millis(ms),
            _ => Duration::from_millis(base + self.jitter()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed() -> ScanScheduler {
        ScanScheduler::with_random(750, 100, Box::new(|| 0.0))
    }

    #[test]
    fn failure_backoff_grows_and_resets() {
        let mut s = fixed();
        let delays: Vec<u64> = (0..6).map(|_| s.on_failure().as_millis() as u64).collect();
        assert_eq!(delays, vec![1000, 2000, 4000, 8000, 15000, 15000]);
        assert_eq!(s.throttle_state(), "backoff:6");
        s.on_success();
        assert_eq!(s.throttle_state(), "normal");
        assert_eq!(s.on_failure().as_millis(), 1000);
    }

    #[test]
    fn rate_limit_honors_retry_after() {
        let mut s = fixed();
        assert_eq!(s.on_rate_limited(Some(7000)).as_millis(), 7000);
        assert_eq!(s.on_rate_limited(None).as_millis(), 10000);
        assert_eq!(s.throttle_state(), "rate_limited:2");
    }

    #[test]
    fn cadence_is_start_to_start() {
        let mut s = fixed();
        let delay = s.delay_until_next_scan(Instant::now());
        assert!(delay.as_millis() <= 750 && delay.as_millis() >= 700);
        let old = Instant::now() - Duration::from_secs(2);
        assert_eq!(s.delay_until_next_scan(old).as_millis(), 0);
    }
}
