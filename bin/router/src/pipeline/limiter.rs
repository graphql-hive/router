//! Caps how many operations execute at once, with a limit that grows while latency allows.
//!
//! The limit never drops below the configured floor, which costs nothing when subgraphs are
//! fast. When operations wait here and runs take about as long as the fastest runs lately, the
//! subgraphs have room, so the limit grows. When runs get slower than `TOLERANCE` times that,
//! more runs would only queue further down (host slots, subgraphs) while holding memory, so the
//! limit shrinks back.
//!
//! The baseline is the fastest reading in two 10 s buckets. Only readings taken with nobody
//! waiting count (see `sample` for the exceptions), so a long burst can't drag it up to its own
//! queueing latency. A bucket moves on only once a newer one has a reading, so while the router
//! stays busy above the floor the older one can be kept for longer than 20 s.
//!
//! Only runs that finish are timed: one cut short (`request_timeout`, the client left) would
//! look fast and let the limit grow under overload.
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

use http::StatusCode;

use crate::config::traffic_shaping::ConcurrencyLimitConfig;

/// How much slower than the baseline runs may get before the limit shrinks
const TOLERANCE: f64 = 5.0;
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
    // in permits, as an integer: `MAX_PERMITS as f64` rounds up past it
    ceiling: usize,
    max_wait: Option<Duration>,
    max_queue: usize,
    reject_status: StatusCode,
    // the limit in permits: available + held - debt
    total: AtomicUsize,
    // held permits over the limit, forgotten as they come back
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
    reading: Reading,
    baseline: Baseline,
    // the latest reading, for `Retry-After`
    last: f64,
}

/// Run times on their way to the next reading
#[derive(Default)]
struct Reading {
    sum: f64,
    n: u32,
}

impl Reading {
    /// The average, once `READING` runs are in
    fn push(&mut self, rtt: f64) -> Option<f64> {
        self.sum += rtt;
        self.n += 1;
        if self.n < READING {
            return None;
        }
        let average = self.sum / self.n as f64;
        *self = Self::default();
        Some(average)
    }
}

/// The fastest reading in the current and the previous bucket
struct Baseline {
    now: Option<f64>,
    prev: Option<f64>,
    started: Instant,
}

impl Baseline {
    fn new() -> Self {
        Baseline {
            now: None,
            prev: None,
            started: Instant::now(),
        }
    }

    /// By the clock, so a baseline from an earlier burst ages out. An empty bucket waits for
    /// its first reading, so the baseline never goes blank.
    fn rotate(&mut self) {
        if self.started.elapsed() < BUCKET {
            return;
        }
        let Some(now) = self.now.take() else {
            return;
        };
        self.prev = Some(now);
        self.started = Instant::now();
    }

    fn get(&self) -> Option<f64> {
        match (self.now, self.prev) {
            (Some(now), Some(prev)) => Some(now.min(prev)),
            (now, prev) => now.or(prev),
        }
    }

    /// Takes the reading in and returns the baseline
    fn record(&mut self, reading: f64) -> f64 {
        let now = self.now.map_or(reading, |now| now.min(reading));
        self.now = Some(now);
        self.prev.map_or(now, |prev| prev.min(now))
    }
}

/// The operation was turned away with `status`; retry in `retry_after` seconds
pub struct Rejected {
    pub status: StatusCode,
    pub retry_after: u64,
}

/// Call `finish` once the run is done, so its time counts; dropped without it, the permit
/// goes back untimed
pub struct Permit<'a> {
    limiter: &'a Limiter,
    permit: Option<SemaphorePermit<'a>>,
    started: Instant,
}

impl Permit<'_> {
    pub fn finish(mut self) {
        if let Some(permit) = self.permit.take() {
            self.limiter.release(permit, Some(self.started.elapsed()));
        }
    }
}

impl Limiter {
    /// `None` when `min` is 0, which means no limit at all
    pub fn new(config: &ConcurrencyLimitConfig) -> Option<Self> {
        let floor = config.min.min(Semaphore::MAX_PERMITS);
        if floor == 0 {
            return None;
        }
        let (max_wait, max_queue) = match config.queue.enabled_config() {
            None => (None, 0),
            Some(b) => (b.max_wait, b.max_size.unwrap_or(usize::MAX)),
        };
        Some(Limiter {
            sem: Semaphore::new(floor),
            floor: floor as f64,
            ceiling: config
                .max
                .unwrap_or(usize::MAX)
                .clamp(floor, Semaphore::MAX_PERMITS),
            max_wait,
            max_queue,
            reject_status: config.reject_status.status_code(),
            total: AtomicUsize::new(floor),
            debt: AtomicUsize::new(0),
            blocked: AtomicBool::new(false),
            waiting: AtomicUsize::new(0),
            running: AtomicUsize::new(0),
            last_done: AtomicU64::new(0),
            epoch: Instant::now(),
            state: Mutex::new(State {
                limit: floor as f64,
                reading: Reading::default(),
                baseline: Baseline::new(),
                last: 0.0,
            }),
        })
    }

    /// Rejected when the line is full or the operation waited `max_wait`
    pub async fn acquire(&self) -> Result<Permit<'_>, Rejected> {
        if self.running.load(Ordering::Acquire) == 0 {
            self.restart_if_idle(self.now_ms());
        }
        let permit = match self.sem.try_acquire() {
            Ok(permit) => permit,
            Err(_) => {
                // demand, whether it waits or is turned away
                self.blocked.store(true, Ordering::Relaxed);
                self.wait().await?
            }
        };
        self.running.fetch_add(1, Ordering::Relaxed);
        Ok(Permit {
            limiter: self,
            permit: Some(permit),
            started: Instant::now(),
        })
    }

    async fn wait(&self) -> Result<SemaphorePermit<'_>, Rejected> {
        // a spot in line is taken in one step, so a rejected arrival never holds one
        let max_queue = self.max_queue;
        if self
            .waiting
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |w| {
                (w < max_queue).then_some(w + 1)
            })
            .is_err()
        {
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
            status: self.reject_status,
            retry_after: rand::random_range(secs..=secs * 2),
        }
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    /// Back to the floor when nothing ran for `IDLE`: the latency the limit was grown on is
    /// stale by then, like a TCP window after an idle connection
    fn restart_if_idle(&self, now_ms: u64) {
        if !self.idle(now_ms) {
            return;
        }
        let mut s = self.state.lock().unwrap();
        // again under the lock: an operation may have started or finished meanwhile
        if !self.idle(now_ms) {
            return;
        }
        // the next burst learns its own baseline, from its own timings only
        s.reading = Reading::default();
        s.baseline = Baseline::new();
        s.limit = self.floor;
        self.set_limit(self.floor as usize);
    }

    fn idle(&self, now_ms: u64) -> bool {
        let last = self.last_done.load(Ordering::Acquire);
        self.running.load(Ordering::Acquire) == 0
            && now_ms.saturating_sub(last) >= IDLE.as_millis() as u64
    }

    /// Adds or takes away permits; called with the state lock held, so changes don't interleave
    fn set_limit(&self, limit: usize) {
        let total = self.total.swap(limit, Ordering::AcqRel);
        if limit > total {
            // pay off debt first, add the rest
            let grow = limit - total;
            // in one step: `release` takes from the debt without the lock
            let owed = self
                .debt
                .update(Ordering::AcqRel, Ordering::Relaxed, |d| d - d.min(grow));
            self.sem.add_permits(grow - owed.min(grow));
        } else if limit < total {
            // free permits go now, or the next arrivals still get the old limit; held ones go
            // as they come back
            let cut = total - limit;
            let taken = self.sem.forget_permits(cut);
            self.debt.fetch_add(cut - taken, Ordering::AcqRel);
        }
    }

    /// `rtt` is `None` for a run cut short, which isn't timed
    fn release(&self, permit: SemaphorePermit<'_>, rtt: Option<Duration>) {
        // before `running` drops, so `idle` never sees nothing running with an old `last_done`
        self.last_done.store(self.now_ms(), Ordering::Release);
        self.running.fetch_sub(1, Ordering::Release);
        if let Some(rtt) = rtt {
            let mut s = self.state.lock().unwrap();
            if let Some(limit) = self.sample(&mut s, rtt.as_secs_f64()) {
                self.set_limit(limit);
            }
        }
        if self
            .debt
            .try_update(Ordering::AcqRel, Ordering::Relaxed, |d| d.checked_sub(1))
            .is_ok()
        {
            permit.forget();
        }
    }

    /// Adds one run's latency; every `READING` runs, returns the new limit if it changed
    fn sample(&self, s: &mut State, rtt: f64) -> Option<usize> {
        let reading = s.reading.push(rtt)?;
        s.last = reading;
        // someone was turned away or waited since the last reading, or still waits: a burst
        // that arrived all at once keeps counting as busy until its line is gone
        let blocked =
            self.blocked.swap(false, Ordering::Relaxed) || self.waiting.load(Ordering::Relaxed) > 0;
        s.baseline.rotate();
        // the run time starts once the permit is in hand, so waiting in line isn't in it and a
        // reading taken while others wait can start a baseline: when there's none yet (a router
        // busy from its first request would never learn one), or when the limit is down at the
        // floor (the latency at the fewest operations we allow, so an old, faster baseline can't
        // hold the limit there). Not above the floor: there the latency it sees comes partly
        // from the extra operations, and taking it as the baseline would let the limit ratchet up.
        let counts = !blocked || (s.limit <= self.floor && s.baseline.now.is_none());
        let base = match s.baseline.get() {
            Some(base) if !counts => base,
            _ => s.baseline.record(reading),
        };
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
                .min(self.ceiling as f64);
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
        Some((s.limit as usize).min(self.ceiling))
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
            self.limiter.release(permit, None);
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

        /// a reading while operations wait, in a bucket that's due to rotate
        fn busy_reading(&self, rtt: f64) -> Option<usize> {
            self.blocked.store(true, Ordering::Relaxed);
            self.state.lock().unwrap().baseline.started = Instant::now() - BUCKET;
            self.reading(rtt)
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
        // nothing is held, so the permits over the limit are gone right away
        assert_eq!(l.sem.available_permits(), 40);

        l.running.store(0, Ordering::Relaxed);
        for _ in 0..100 {
            l.reading(0.001);
        }
        assert_eq!(l.limit(), 4);
        assert_eq!(l.sem.available_permits(), 4);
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

    #[ntex::test]
    async fn queue_false_rejects_right_away() {
        let l = limiter(r#"{"min": 1, "queue": false}"#).unwrap();
        let _held = l.acquire().await.ok().unwrap();
        let rejected = l.acquire().await.err().unwrap();
        assert!((1..=2).contains(&rejected.retry_after));
        assert_eq!(l.waiting.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn off_by_default() {
        assert!(limiter("{}").is_none());
    }

    #[test]
    fn a_huge_min_is_capped_instead_of_panicking() {
        let l = limiter(&format!(r#"{{"min": {}}}"#, usize::MAX)).unwrap();
        assert_eq!(l.limit(), Semaphore::MAX_PERMITS);
    }

    #[test]
    fn never_grows_past_max() {
        let l = limiter(r#"{"min": 4, "max": 10}"#).unwrap();
        l.reading(0.001);
        for _ in 0..10 {
            l.blocked.store(true, Ordering::Relaxed);
            l.reading(0.001);
        }
        assert_eq!(l.limit(), 10);
    }

    #[ntex::test]
    async fn only_a_finished_run_is_timed() {
        let l = limiter(r#"{"min": 4}"#).unwrap();
        // cut short: untimed
        drop(l.acquire().await.ok().unwrap());
        assert_eq!(l.state.lock().unwrap().reading.n, 0);
        l.acquire().await.ok().unwrap().finish();
        assert_eq!(l.state.lock().unwrap().reading.n, 1);
        assert_eq!(l.running.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn busy_while_a_line_remains_even_with_no_new_arrivals() {
        let l = limiter(r#"{"min": 4}"#).unwrap();
        l.reading(0.001);
        // a burst arrived earlier and still waits, but nobody arrived since the last reading
        l.waiting.store(100, Ordering::Relaxed);
        assert!(l.reading(0.001).is_some_and(|limit| limit > 4));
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
    fn reject_status_takes_only_503_or_429() {
        assert!(limiter(r#"{"min": 1, "reject_status": 429}"#).is_some());
        assert!(
            serde_json::from_str::<ConcurrencyLimitConfig>(r#"{"reject_status": 500}"#).is_err()
        );
    }

    #[test]
    fn debt_stays_in_step_with_permits_while_releases_race_limit_changes() {
        let l = limiter(r#"{"min": 4}"#).unwrap();
        l.grow_to_at_least(64);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..200_000 {
                        if let Ok(permit) = l.sem.try_acquire() {
                            l.running.fetch_add(1, Ordering::Relaxed);
                            l.release(permit, Some(Duration::from_millis(1)));
                        }
                    }
                });
            }
            scope.spawn(|| {
                for i in 0..200_000 {
                    let _s = l.state.lock().unwrap();
                    l.set_limit(if i % 2 == 0 { 8 } else { 64 });
                }
            });
        });
        let debt = l.debt.load(Ordering::Relaxed);
        assert!(debt <= 64, "debt wrapped: {debt}");
        // every permit is back: the ones over the limit are exactly the debt
        assert_eq!(l.sem.available_permits(), l.limit() + debt);
    }

    #[test]
    fn a_faster_baseline_from_an_earlier_burst_ages_out() {
        let l = limiter(r#"{"min": 4}"#).unwrap();
        l.reading(0.001);
        // busy at 8 ms from now on: more than 5x the old baseline, held at the floor at first
        l.busy_reading(0.008);
        assert_eq!(l.limit(), 4);
        for _ in 0..3 {
            l.busy_reading(0.008);
        }
        assert!(l.limit() > 4, "stuck at {}", l.limit());
    }

    #[test]
    fn busy_above_the_floor_keeps_the_baseline_it_has() {
        let l = limiter(r#"{"min": 4}"#).unwrap();
        l.grow_to_at_least(100);
        // slower but within tolerance while busy: grows, and doesn't become the new baseline
        for _ in 0..5 {
            l.busy_reading(0.004);
        }
        let grown = l.limit();
        // past 5x the 1 ms baseline: shrinks, so the 4 ms readings didn't move it
        l.busy_reading(0.006);
        assert!(l.limit() < grown);
    }

    #[test]
    fn idle_starts_over_with_no_baseline_and_no_half_reading() {
        let l = limiter(r#"{"min": 4}"#).unwrap();
        // a 1 ms baseline and half a reading, all at the floor
        l.reading(0.001);
        for _ in 0..10 {
            l.feed(1.0);
        }
        l.restart_if_idle(IDLE.as_millis() as u64);
        // busy from the start at 50 ms: a fresh baseline, so it grows (`reading` checks no old
        // runs are mixed in, and a busy router learns a baseline from its first reading)
        l.blocked.store(true, Ordering::Relaxed);
        assert_eq!(l.reading(0.05), Some(5));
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
