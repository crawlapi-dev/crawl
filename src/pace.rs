//! How fast and how far a run of many pages may go: the account's requests a minute as a token
//! bucket kept in step with the api's `RateLimit` headers, requests at once halved on a 429 and
//! grown back slowly, and a credit cap past which no page starts.

use std::time::{Duration, Instant};

use crate::quota::RateQuota;

/// Every successful page costs one credit: a page joins others in flight while the cap holds
/// one credit for each.
pub const MAX_PAGE_CREDITS: u64 = 1;
const SUCCESSES_PER_STEP: u32 = 10;
const SECONDS_PER_MINUTE: f64 = 60.0;

#[derive(Debug)]
pub struct Pace {
    per_minute: f64,
    tokens: f64,
    updated: Instant,
    limit: usize,
    ceiling: usize,
    successes: u32,
    paused_until: Option<Instant>,
}

impl Pace {
    pub fn new(per_minute: u32, ceiling: usize, now: Instant) -> Pace {
        let per_minute = f64::from(per_minute.max(1));
        Pace {
            per_minute,
            tokens: per_minute,
            updated: now,
            limit: ceiling.max(1),
            ceiling: ceiling.max(1),
            successes: 0,
            paused_until: None,
        }
    }

    /// Requests that may run at once right now.
    pub fn limit(&self) -> usize {
        self.limit
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.updated).as_secs_f64();
        self.tokens =
            (self.tokens + elapsed * self.per_minute / SECONDS_PER_MINUTE).min(self.per_minute);
        self.updated = now;
    }

    /// When the next request may start; `None` means now.
    pub fn ready_at(&mut self, now: Instant) -> Option<Instant> {
        self.refill(now);
        let paused = self.paused_until.filter(|until| *until > now);
        let bucket = (self.tokens < 1.0).then(|| {
            now + Duration::from_secs_f64(
                (1.0 - self.tokens) * SECONDS_PER_MINUTE / self.per_minute,
            )
        });
        paused.into_iter().chain(bucket).max()
    }

    pub fn take(&mut self, now: Instant) {
        self.refill(now);
        self.tokens -= 1.0;
    }

    pub fn succeeded(&mut self) {
        self.successes += 1;
        if self.successes >= SUCCESSES_PER_STEP {
            self.successes = 0;
            self.limit = (self.limit + 1).min(self.ceiling);
        }
    }

    pub fn rate_limited(&mut self, now: Instant, wait: Duration) {
        self.limit = (self.limit / 2).max(1);
        self.successes = 0;
        let until = now + wait;
        self.paused_until = Some(self.paused_until.map_or(until, |paused| paused.max(until)));
    }

    /// The api counts every key of the account, so its word wins over ours.
    pub fn sync(&mut self, quota: &RateQuota, now: Instant) {
        self.refill(now);
        if let Some(per_minute) = quota.per_minute.filter(|value| *value > 0) {
            self.per_minute = f64::from(per_minute);
        }
        if let Some(remaining) = quota.remaining {
            self.tokens = self.tokens.min(f64::from(remaining));
        }
        if let Some(at_once) = quota.concurrency.filter(|value| *value > 0) {
            self.ceiling = self.ceiling.min(at_once as usize).max(1);
            self.limit = self.limit.min(self.ceiling);
        }
    }
}

#[derive(Debug, Default)]
pub struct Budget {
    pub max: Option<u64>,
    pub spent: u64,
}

impl Budget {
    /// Whether one more page may start with `in_flight` already running. Below the cap a page
    /// always starts alone; it joins others only while the cap holds the dearest price for each,
    /// so a run goes over by at most one page's price, and only on the page that reaches it.
    pub fn allows(&self, in_flight: usize) -> bool {
        self.max.is_none_or(|max| {
            if self.spent >= max {
                return false;
            }
            if in_flight == 0 {
                return true;
            }
            let reserved = MAX_PAGE_CREDITS.saturating_mul(in_flight as u64 + 1);
            self.spent.saturating_add(reserved) <= max
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_minute_of_requests_is_spread_after_the_first_full_bucket() {
        let start = Instant::now();
        let mut pace = Pace::new(60, 5, start);
        for _ in 0..60 {
            assert_eq!(pace.ready_at(start), None);
            pace.take(start);
        }

        let next = pace.ready_at(start).unwrap();

        assert_eq!(next.duration_since(start).as_secs(), 1);
        assert_eq!(pace.ready_at(start + Duration::from_secs(1)), None);
    }

    #[test]
    fn the_api_remaining_count_wins_and_an_empty_minute_waits_one_token() {
        let start = Instant::now();
        let mut pace = Pace::new(600, 5, start);

        pace.sync(
            &RateQuota {
                per_minute: Some(600),
                remaining: Some(0),
                ..RateQuota::default()
            },
            start,
        );

        let until = pace.ready_at(start).unwrap();
        assert_eq!(until.duration_since(start).as_millis(), 100);
    }

    #[test]
    fn a_429_halves_the_requests_at_once_and_ten_successes_add_one_back() {
        let start = Instant::now();
        let mut pace = Pace::new(100, 8, start);

        pace.rate_limited(start, Duration::from_secs(2));
        assert_eq!(pace.limit(), 4);
        assert!(pace.ready_at(start).unwrap() >= start + Duration::from_secs(2));
        pace.rate_limited(start, Duration::from_secs(1));
        pace.rate_limited(start, Duration::from_secs(1));
        pace.rate_limited(start, Duration::from_secs(1));
        assert_eq!(pace.limit(), 1);
        for _ in 0..10 {
            pace.succeeded();
        }
        assert_eq!(pace.limit(), 2);
        for _ in 0..1000 {
            pace.succeeded();
        }
        assert_eq!(pace.limit(), 8);
    }

    #[test]
    fn the_account_concurrency_header_lowers_the_ceiling() {
        let start = Instant::now();
        let mut pace = Pace::new(100, 10, start);

        pace.sync(
            &RateQuota {
                concurrency: Some(3),
                ..RateQuota::default()
            },
            start,
        );

        assert_eq!(pace.limit(), 3);
    }

    #[test]
    fn pages_run_together_only_while_the_cap_holds_a_credit_for_each() {
        let budget = Budget {
            max: Some(12),
            spent: 10,
        };

        assert!(budget.allows(0));
        assert!(budget.allows(1));
        assert!(!budget.allows(2));
        assert!(Budget::default().allows(10_000));
    }

    #[test]
    fn below_the_cap_a_page_starts_alone_and_at_the_cap_none_does() {
        let at = |max, spent| Budget {
            max: Some(max),
            spent,
        };

        assert!(at(1, 0).allows(0));
        assert!(!at(1, 0).allows(1));
        assert!(at(15, 14).allows(0));
        assert!(!at(15, 14).allows(1));
        assert!(!at(15, 15).allows(0));
        assert!(!at(25, 26).allows(0));
        assert!(at(25, 0).allows(24));
        assert!(!at(25, 0).allows(25));
    }

    #[test]
    fn a_cap_is_spent_exact_at_one_credit_per_page() {
        let read = |max: u64, at_once: usize| {
            let mut budget = Budget {
                max: Some(max),
                spent: 0,
            };
            let mut pages = 0;
            loop {
                let mut in_flight = 0;
                while in_flight < at_once && budget.allows(in_flight) {
                    in_flight += 1;
                }
                if in_flight == 0 {
                    return (pages, budget.spent);
                }
                pages += in_flight as u64;
                budget.spent += MAX_PAGE_CREDITS * in_flight as u64;
            }
        };

        assert_eq!(read(15, 10), (15, 15));
        assert_eq!(read(25, 10), (25, 25));
        assert_eq!(read(300, 10), (300, 300));
    }
}
