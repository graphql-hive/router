//! Caps how many operations execute at once, with a limit that grows while latency allows.
//!
//! The limit never drops below the configured floor, which costs nothing when subgraphs are
//! fast. When operations wait here and runs take about as long as the fastest runs lately, the
//! subgraphs have room, so the limit grows. When runs get slower than `TOLERANCE` times that,
//! more runs would only queue further down (host slots, subgraphs) while holding memory, so the
//! limit shrinks back.
//!
//! The baseline is the fastest reading over the last 10-20 s (two buckets), and only readings
//! taken with nobody waiting count, so a long burst can't drag it up to its own queueing latency.
//!
//! When nobody waits, the limit drifts back toward the floor, and after `IDLE` without any
//! operation it starts over at the floor, so a limit one burst left behind doesn't let the next
//! burst in all at once.
//!
//! An operation over the limit waits in a FIFO line, within the configured bounds, or is
//! rejected. A rejection says when to retry: about when the current line will have drained,
//! see `retry_after`.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tokio::sync::{Semaphore, SemaphorePermit};

use crate::config::traffic_shaping::ConcurrencyLimitConfig;

/// How much slower than the baseline runs may get before the limit shrinks
const TOLERANCE: f64 = 5.0;
const MAX_LIMIT: f64 = 100_000.0;
/// Runs averaged into one reading
const READING: u32 = 32;
const BUCKET: Duration = Duration::from_secs(10);
/// No operation for this long: the limit starts over at the floor
const IDLE: Duration = Duration::from_secs(5);
/// Longest `Retry-After` before jitter, in seconds
const MAX_RETRY_AFTER: u64 = 30;

pub struct Limiter {
    // FIFO, so a waiter can't be overtaken by later arrivals
    sem: Semaphore,
    floor: f64,
    max_wait: Option<Duration>,
    max_queue: usize,
    // permits that exist (held + available); shrinking forgets permits as they come back
    total: AtomicUsize,
    debt: AtomicUsize,
    blocked: AtomicBool,
    waiting: AtomicUsize,
    running: AtomicUsize,
    // when the last operation finished, in ms since `epoch`
    last_done: AtomicU64,
    epoch: Instant,
    state: Mutex<State>,
}

struct State {
    limit: f64,
    sum: f64,
    n: u32,
    // fastest reading in the current and the previous bucket
    min_now: f64,
    min_prev: f64,
    bucket_start: Instant,
    // the latest reading, for `Retry-After`
    last: f64,
}

/// The operation was turned away; retry in `retry_after` seconds
pub struct Rejected {
    pub retry_after: u64,
}

pub struct Permit<'a> {
    limiter: &'a Limiter,
    permit: Option<SemaphorePermit<'a>>,
    started: Instant,
}

impl Limiter {
    /// `None` when `min` is 0, which means no limit at all
    pub fn new(config: &ConcurrencyLimitConfig) -> Option<Self> {
        let floor = config.min;
        if floor == 0 {
            return None;
        }
        let (max_wait, max_queue) = config.queue.bounds();
        Some(Limiter {
            sem: Semaphore::new(floor),
            floor: floor as f64,
            max_wait,
            max_queue,
            total: AtomicUsize::new(floor),
            debt: AtomicUsize::new(0),
            blocked: AtomicBool::new(false),
            waiting: AtomicUsize::new(0),
            running: AtomicUsize::new(0),
            last_done: AtomicU64::new(0),
            epoch: Instant::now(),
            state: Mutex::new(State {
                limit: floor as f64,
                sum: 0.0,
                n: 0,
                min_now: f64::MAX,
                min_prev: f64::MAX,
                bucket_start: Instant::now(),
                last: 0.0,
            }),
        })
    }

    /// Rejected when the line is full or the operation waited `max_wait`
    pub async fn acquire(&self) -> Result<Permit<'_>, Rejected> {
        if self.running.load(Ordering::Relaxed) == 0 {
            self.restart_if_idle(self.now_ms());
        }
        if self.sem.available_permits() == 0 {
            self.blocked.store(true, Ordering::Relaxed);
        }
        let permit = match self.sem.try_acquire() {
            Ok(permit) => permit,
            Err(_) => self.wait().await?,
        };
        self.running.fetch_add(1, Ordering::Relaxed);
        Ok(Permit {
            limiter: self,
            permit: Some(permit),
            started: Instant::now(),
        })
    }

    async fn wait(&self) -> Result<SemaphorePermit<'_>, Rejected> {
        if self.waiting.fetch_add(1, Ordering::Relaxed) >= self.max_queue {
            self.waiting.fetch_sub(1, Ordering::Relaxed);
            return Err(self.rejected(Duration::ZERO));
        }
        // counts down on drop too, when the client leaves or `request_timeout` hits
        let _waiting = Waiting(&self.waiting);
        let acquire = self.sem.acquire();
        let permit = match self.max_wait {
            Some(max_wait) => match tokio::time::timeout(max_wait, acquire).await {
                Ok(permit) => permit,
                Err(_) => return Err(self.rejected(max_wait)),
            },
            None => acquire.await,
        };
        Ok(permit.expect("never closed"))
    }

    fn rejected(&self, waited: Duration) -> Rejected {
        let (limit, reading) = {
            let s = self.state.lock().unwrap();
            (s.limit, s.last)
        };
        let waiting = self.waiting.load(Ordering::Relaxed);
        let secs = retry_after(waiting, reading, limit, waited);
        // between the estimate and twice it, so everyone rejected in the same moment doesn't
        // come back in the same moment
        Rejected {
            retry_after: rand::random_range(secs..=secs * 2),
        }
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    /// Back to the floor when nothing ran for `IDLE`: the latency the limit was grown on is
    /// stale by then, like a TCP window after an idle connection
    fn restart_if_idle(&self, now_ms: u64) {
        let last = self.last_done.load(Ordering::Relaxed);
        if now_ms.saturating_sub(last) < IDLE.as_millis() as u64 {
            return;
        }
        let mut s = self.state.lock().unwrap();
        if s.limit <= self.floor {
            return;
        }
        s.limit = self.floor;
        s.sum = 0.0;
        s.n = 0;
        self.set_limit(self.floor as usize);
        // nothing runs, so the permits over the floor are all free: take them now, or the
        // next burst gets them before any comes back
        let debt = self.debt.load(Ordering::Relaxed);
        let taken = self.sem.forget_permits(debt);
        self.debt.fetch_sub(taken, Ordering::Relaxed);
    }

    /// Adds or takes away permits; called with the state lock held, so changes don't interleave
    fn set_limit(&self, limit: usize) {
        let total = self.total.swap(limit, Ordering::AcqRel);
        if limit > total {
            // pay off debt first, add the rest
            let grow = limit - total;
            let paid = self.debt.load(Ordering::Relaxed).min(grow);
            self.debt.fetch_sub(paid, Ordering::Relaxed);
            self.sem.add_permits(grow - paid);
        } else if limit < total {
            // permits go as they come back, so a brief dip doesn't stall what's in line
            self.debt.fetch_add(total - limit, Ordering::Relaxed);
        }
    }

    fn release(&self, permit: SemaphorePermit<'_>, rtt: Duration) {
        self.running.fetch_sub(1, Ordering::Relaxed);
        self.last_done.store(self.now_ms(), Ordering::Relaxed);
        {
            let mut s = self.state.lock().unwrap();
            if let Some(limit) = self.sample(&mut s, rtt.as_secs_f64()) {
                self.set_limit(limit);
            }
        }
        let debt = self.debt.load(Ordering::Relaxed);
        if debt > 0
            && self
                .debt
                .compare_exchange(debt, debt - 1, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            permit.forget();
        }
    }

    /// Adds one run's latency; every `READING` runs, returns the new limit if it changed
    fn sample(&self, s: &mut State, rtt: f64) -> Option<usize> {
        s.sum += rtt;
        s.n += 1;
        if s.n < READING {
            return None;
        }
        let reading = s.sum / s.n as f64;
        s.last = reading;
        s.sum = 0.0;
        s.n = 0;

        let blocked = self.blocked.swap(false, Ordering::Relaxed);
        if !blocked {
            if s.bucket_start.elapsed() >= BUCKET && s.min_now < f64::MAX {
                s.min_prev = s.min_now;
                s.min_now = f64::MAX;
                s.bucket_start = Instant::now();
            }
            s.min_now = s.min_now.min(reading);
        }
        let base = s.min_now.min(s.min_prev);
        if base == f64::MAX {
            return None; // blocked since start, nothing to compare against yet
        }
        if reading > TOLERANCE * base {
            // queueing further down: shrink toward where latency was fine, blended so one
            // noisy reading can't throw the limit away
            let target = s.limit * TOLERANCE * base / reading;
            s.limit = (s.limit * 0.8 + target * 0.2).max(self.floor);
        } else if blocked {
            // operations wait here while subgraphs keep up: let more in, at most double per
            // reading, so a burst at slow subgraphs isn't held back for seconds but one good
            // reading can't let a whole burst in
            let waiting = self.waiting.load(Ordering::Relaxed) as f64;
            s.limit = (s.limit + waiting.max(s.limit / 4.0))
                .min(s.limit * 2.0)
                .min(MAX_LIMIT);
        } else {
            // nobody waited: drift back toward the floor, but never below twice what runs
            // now, so steady load isn't squeezed
            let running = self.running.load(Ordering::Relaxed) as f64;
            let target = (s.limit * 0.9 + self.floor * 0.1)
                .max(2.0 * running)
                .max(self.floor);
            if target >= s.limit {
                return None;
            }
            s.limit = target;
        }
        Some(s.limit as usize)
    }
}

/// Seconds until the line has drained: `limit` runs finish every `reading` seconds, so
/// `waiting` operations take `waiting × reading / limit`. Never less than what the rejected
/// operation already waited, since the line just proved slower than that. 1 to
/// `MAX_RETRY_AFTER`, since the header only takes whole seconds.
fn retry_after(waiting: usize, reading: f64, limit: f64, waited: Duration) -> u64 {
    let drain = waiting as f64 * reading / limit;
    let secs = drain.max(waited.as_secs_f64()).ceil() as u64;
    secs.clamp(1, MAX_RETRY_AFTER)
}

struct Waiting<'a>(&'a AtomicUsize);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        if let Some(permit) = self.permit.take() {
            self.limiter.release(permit, self.started.elapsed());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limiter(json: &str) -> Option<Limiter> {
        Limiter::new(&serde_json::from_str(json).unwrap())
    }

    impl Limiter {
        fn feed(&self, rtt: f64) -> Option<usize> {
            let mut s = self.state.lock().unwrap();
            let limit = self.sample(&mut s, rtt);
            if let Some(limit) = limit {
                self.set_limit(limit);
            }
            limit
        }

        /// one full reading of `rtt`
        fn reading(&self, rtt: f64) -> Option<usize> {
            for _ in 0..READING - 1 {
                assert_eq!(self.feed(rtt), None);
            }
            self.feed(rtt)
        }

        fn limit(&self) -> usize {
            self.total.load(Ordering::Relaxed)
        }

        fn grow_to_at_least(&self, n: usize) {
            self.reading(0.001); // baseline
            while self.limit() < n {
                self.blocked.store(true, Ordering::Relaxed);
                self.reading(0.001);
            }
        }
    }

    #[test]
    fn decays_toward_min_when_nobody_waits_but_keeps_room_for_what_runs() {
        let l = limiter(r#"{"min": 4}"#).unwrap();
        l.grow_to_at_least(100);
        let grown = l.limit();
        assert_eq!(l.sem.available_permits(), grown);

        l.running.store(20, Ordering::Relaxed);
        for _ in 0..100 {
            l.reading(0.001);
        }
        assert_eq!(l.limit(), 40, "twice what runs");

        l.running.store(0, Ordering::Relaxed);
        for _ in 0..100 {
            l.reading(0.001);
        }
        assert_eq!(l.limit(), 4);
    }

    #[test]
    fn starts_over_at_min_after_idle() {
        let l = limiter(r#"{"min": 4}"#).unwrap();
        l.grow_to_at_least(100);
        let idle_ms = IDLE.as_millis() as u64;
        l.restart_if_idle(idle_ms - 1);
        assert!(l.limit() >= 100, "not idle long enough");
        l.restart_if_idle(idle_ms);
        assert_eq!(l.limit(), 4);
        assert_eq!(l.sem.available_permits(), 4);
    }

    #[test]
    fn zero_min_means_no_limit() {
        assert!(limiter(r#"{"min": 0}"#).is_none());
    }

    #[ntex::test]
    async fn queue_false_rejects_right_away() {
        let l = limiter(r#"{"min": 1, "queue": false}"#).unwrap();
        let _held = l.acquire().await.ok().unwrap();
        let rejected = l.acquire().await.err().unwrap();
        assert!((1..=2).contains(&rejected.retry_after));
        assert_eq!(l.waiting.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn retry_after_is_when_the_line_drains() {
        // short spike: under a second rounds up to 1
        assert_eq!(retry_after(500, 0.020, 256.0, Duration::ZERO), 1);
        // slow subgraphs, long line
        assert_eq!(retry_after(5_000, 0.4, 200.0, Duration::ZERO), 10);
        // nobody waits
        assert_eq!(retry_after(0, 0.4, 200.0, Duration::ZERO), 1);
        // waited max_wait: at least that
        assert_eq!(retry_after(10, 0.020, 64.0, Duration::from_secs(5)), 5);
        // capped
        assert_eq!(
            retry_after(1_000_000, 1.0, 64.0, Duration::ZERO),
            MAX_RETRY_AFTER
        );
    }

    #[ntex::test]
    async fn max_wait_rejects_and_leaves_no_waiter_behind() {
        let l = limiter(r#"{"min": 1, "queue": {"max_wait": "20ms"}}"#).unwrap();
        let _held = l.acquire().await.ok().unwrap();
        assert!(l.acquire().await.is_err());
        assert_eq!(l.waiting.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn queue_takes_false_or_bounds_but_not_true() {
        assert!(limiter(r#"{"queue": false}"#).is_some());
        assert!(limiter(r#"{"queue": {"max_size": 10}}"#).is_some());
        assert!(serde_json::from_str::<ConcurrencyLimitConfig>(r#"{"queue": true}"#).is_err());
    }

    #[test]
    fn reject_status_takes_only_503_or_429() {
        assert!(limiter(r#"{"reject_status": 429}"#).is_some());
        assert!(
            serde_json::from_str::<ConcurrencyLimitConfig>(r#"{"reject_status": 500}"#).is_err()
        );
    }

    #[test]
    fn grows_while_waiting_and_fast_then_shrinks_when_slow() {
        let l = limiter(r#"{"min": 4}"#).unwrap();
        // fast readings with nobody waiting set the baseline
        assert_eq!(l.reading(0.001), None);
        // waiting + fast: grows
        l.blocked.store(true, Ordering::Relaxed);
        assert_eq!(l.reading(0.001), Some(5));
        // far slower than the baseline: shrinks, never below the floor
        assert_eq!(l.reading(0.1), Some(4));
    }
}
