use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::Mutex;
use tokio::time::{sleep, Duration};

/// Token-bucket bandwidth rate limiter for asynchronous I/O streams.
#[derive(Clone)]
pub struct BandwidthLimiter {
    bytes_per_sec: Arc<AtomicU64>,
    state: Arc<Mutex<LimiterState>>,
}

struct LimiterState {
    tokens: f64,
    last_update: Instant,
}

impl BandwidthLimiter {
    pub fn new(kb_per_sec: Option<u64>) -> Self {
        let bps = kb_per_sec.unwrap_or(0).saturating_mul(1024);
        Self {
            bytes_per_sec: Arc::new(AtomicU64::new(bps)),
            state: Arc::new(Mutex::new(LimiterState {
                tokens: bps as f64,
                last_update: Instant::now(),
            })),
        }
    }

    pub fn set_limit_kb(&self, kb_per_sec: Option<u64>) {
        let bps = kb_per_sec.unwrap_or(0).saturating_mul(1024);
        self.bytes_per_sec.store(bps, Ordering::Relaxed);
    }

    /// Consumes byte tokens in bucket-bounded slices, sleeping asynchronously if the rate limit
    /// bucket is depleted. Requests larger than the burst capacity (`max_rate * 2`) are drained
    /// across multiple slices so large chunks can never stall forever.
    pub async fn consume(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }

        let mut remaining = bytes as f64;

        while remaining > 0.0 {
            let max_rate = self.bytes_per_sec.load(Ordering::Relaxed);
            if max_rate == 0 {
                return; // Bandwidth throttling is disabled when limit is 0
            }

            let max_rate_f = max_rate as f64;
            let max_burst = (max_rate_f * 2.0).max(1.0);
            let slice = remaining.min(max_burst);

            let sleep_duration = {
                let mut state = self.state.lock().await;
                let now = Instant::now();
                let elapsed = now.duration_since(state.last_update).as_secs_f64();
                state.last_update = now;

                // Replenish available tokens based on elapsed duration, capped at bucket burst
                state.tokens = (state.tokens + elapsed * max_rate_f).min(max_burst);

                if state.tokens >= slice {
                    state.tokens -= slice;
                    remaining -= slice;
                    None
                } else {
                    let needed = slice - state.tokens;
                    let wait_secs = needed / max_rate_f;
                    Some(Duration::from_secs_f64(wait_secs.min(1.0)))
                }
            };

            if let Some(dur) = sleep_duration {
                sleep(dur).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_unlimited_limiter() {
        let limiter = BandwidthLimiter::new(None);
        let start = Instant::now();
        limiter.consume(1_000_000).await;
        assert!(start.elapsed() < Duration::from_millis(50));
    }

    #[tokio::test]
    async fn test_consume_larger_than_burst_does_not_stall() {
        // 2,000 KB/s (~2 MB/s) -> burst cap is 4,096,000 bytes.
        // Requesting 4,500,000 bytes (> burst cap) previously deadlocked forever.
        let limiter = BandwidthLimiter::new(Some(2_000));
        let res = tokio::time::timeout(Duration::from_secs(3), limiter.consume(4_500_000)).await;
        assert!(
            res.is_ok(),
            "consume() stalled when requested bytes exceeded bucket burst capacity"
        );
    }

    #[test]
    fn test_saturating_mul_prevents_overflow() {
        let limiter = BandwidthLimiter::new(Some(u64::MAX));
        assert_eq!(limiter.bytes_per_sec.load(Ordering::Relaxed), u64::MAX);
        limiter.set_limit_kb(Some(u64::MAX));
        assert_eq!(limiter.bytes_per_sec.load(Ordering::Relaxed), u64::MAX);
    }
}
