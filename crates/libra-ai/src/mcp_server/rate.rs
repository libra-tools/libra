//! Transport-agnostic process-level rate limiter for MCP `tools/call`
//! (plan-20261019 MC-21).
//!
//! All MCP transports (stdio and future Streamable HTTP) share the same
//! process-wide token bucket: 10 calls/s steady refill, 20-call burst capacity.
//! Exceeding the bucket returns tool error `LBR-AGENT-029` (`retryable: true`)
//! without executing the tool. Non-tool-call methods (`ping`, `tools/list`,
//! `initialize`, `server/discover`) do not consume tokens.

use std::{
    sync::{Mutex, OnceLock},
    time::Instant,
};

/// Steady-state refill rate for `tools/call` (tokens per second).
pub const TOOL_CALL_REFILL_PER_SEC: u64 = 10;

/// Maximum burst capacity for `tools/call` (tokens).
pub const TOOL_CALL_BURST_CAPACITY: u64 = 20;

const NANOS_PER_SEC: u128 = 1_000_000_000;

/// Exact integer-nanosecond token bucket with monotonic refill.
#[derive(Debug)]
pub struct TokenBucket {
    capacity: u64,
    token_cost_ns: u128,
    available_ns: u128,
    last_refill: Instant,
}

impl TokenBucket {
    /// Construct a full bucket at `Instant::now()`.
    pub fn new(capacity: u64, refill_per_sec: u64) -> Self {
        Self::with_start(capacity, refill_per_sec, Instant::now())
    }

    /// Construct a full bucket anchored at `now` (useful for deterministic tests).
    pub fn with_start(capacity: u64, refill_per_sec: u64, now: Instant) -> Self {
        let rate = refill_per_sec.max(1);
        let token_cost_ns = NANOS_PER_SEC / u128::from(rate);
        let available_ns = u128::from(capacity).saturating_mul(token_cost_ns);
        Self {
            capacity,
            token_cost_ns,
            available_ns,
            last_refill: now,
        }
    }

    /// Attempt to consume one token at `Instant::now()`.
    pub fn try_take(&mut self) -> bool {
        self.try_take_at(Instant::now())
    }

    /// Attempt to consume one token at `now`, refilling elapsed time first.
    pub fn try_take_at(&mut self, now: Instant) -> bool {
        let elapsed_ns = now.saturating_duration_since(self.last_refill).as_nanos();
        let max_ns = u128::from(self.capacity).saturating_mul(self.token_cost_ns);
        if elapsed_ns > 0 {
            self.available_ns = self.available_ns.saturating_add(elapsed_ns).min(max_ns);
            self.last_refill = now;
        }
        if self.available_ns >= self.token_cost_ns {
            self.available_ns -= self.token_cost_ns;
            true
        } else {
            false
        }
    }
}

fn effective_burst_capacity() -> u64 {
    #[cfg(debug_assertions)]
    if std::env::var("LIBRA_TEST").ok().as_deref() == Some("1")
        && let Ok(raw) = std::env::var("LIBRA_MCP_TEST_RATE_CAPACITY")
        && let Ok(cap) = raw.parse::<u64>()
        && cap > 0
    {
        return cap;
    }
    TOOL_CALL_BURST_CAPACITY
}

fn process_limiter() -> &'static Mutex<TokenBucket> {
    static TOOL_CALL_LIMITER: OnceLock<Mutex<TokenBucket>> = OnceLock::new();
    TOOL_CALL_LIMITER.get_or_init(|| {
        Mutex::new(TokenBucket::new(
            effective_burst_capacity(),
            TOOL_CALL_REFILL_PER_SEC,
        ))
    })
}

/// Attempt to consume one `tools/call` token from the process-level limiter.
pub fn try_acquire_tool_call() -> bool {
    let mut bucket = process_limiter()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    bucket.try_take()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn burst_allows_exact_capacity_then_denies() {
        let start = Instant::now();
        let mut bucket =
            TokenBucket::with_start(TOOL_CALL_BURST_CAPACITY, TOOL_CALL_REFILL_PER_SEC, start);
        for _ in 0..TOOL_CALL_BURST_CAPACITY {
            assert!(bucket.try_take_at(start));
        }
        assert!(!bucket.try_take_at(start));
    }

    #[test]
    fn refills_at_ten_per_second_and_caps_at_burst() {
        let start = Instant::now();
        let mut bucket =
            TokenBucket::with_start(TOOL_CALL_BURST_CAPACITY, TOOL_CALL_REFILL_PER_SEC, start);
        for _ in 0..TOOL_CALL_BURST_CAPACITY {
            assert!(bucket.try_take_at(start));
        }
        assert!(!bucket.try_take_at(start + Duration::from_millis(99)));
        assert!(bucket.try_take_at(start + Duration::from_millis(100)));
        assert!(!bucket.try_take_at(start + Duration::from_millis(100)));

        // After 3 seconds of idle time, tokens cap at 20 (not 30).
        let after_idle = start + Duration::from_secs(3) + Duration::from_millis(100);
        for _ in 0..TOOL_CALL_BURST_CAPACITY {
            assert!(bucket.try_take_at(after_idle));
        }
        assert!(!bucket.try_take_at(after_idle));
    }

    #[test]
    fn sustained_fifty_per_second_for_five_seconds_is_bounded() {
        let start = Instant::now();
        let mut bucket =
            TokenBucket::with_start(TOOL_CALL_BURST_CAPACITY, TOOL_CALL_REFILL_PER_SEC, start);
        let mut succeeded = 0usize;
        let mut denied_in_sec = [0usize; 5];
        for (sec, denied_count) in denied_in_sec.iter_mut().enumerate() {
            for tick in 0..50usize {
                let now = start + Duration::from_millis((sec * 1000 + tick * 20) as u64);
                if bucket.try_take_at(now) {
                    succeeded += 1;
                } else {
                    *denied_count += 1;
                }
            }
        }
        // Ticks run from t = 0 ms through t = 4980 ms: 20 initial + 49 refilled = 69.
        assert_eq!(succeeded, 69);
        assert!(succeeded <= 80);
        for (idx, count) in denied_in_sec.iter().enumerate().skip(1) {
            assert!(*count > 0, "second {} must observe rate limiting", idx + 1);
        }
    }
}
