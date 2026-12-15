//! The clock every `now` and every wait reads: `SystemClock`, `FakeClock` for tests, and `FixedClock` for a harness
//! that freezes time (`VIGIE_NOW`, read by [`clock_from_env`]).
//!
//! New in the Rust port: TS reads `Date.now()`, `performance.now()` and `Bun.sleep` directly; here they go through one
//! injected [`Clock`], so a test moves time instead of waiting for it.

use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::state::TEST_MARK;
use crate::{Env, Error};

#[cfg(feature = "rt")]
use std::pin::Pin;

/// Wall time, a monotonic time, and (under `rt`) a sleep on that monotonic time.
pub trait Clock: Send + Sync + std::fmt::Debug {
    /// Epoch seconds, fraction kept (`Date.now() / 1000`).
    fn now(&self) -> f64;
    /// Time since an arbitrary fixed origin (`performance.now()`).
    fn monotonic(&self) -> Duration;
    /// Resolves once `d` has passed on [`Clock::monotonic`].
    #[cfg(feature = "rt")]
    fn sleep(&self, d: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>>;
}

/// The machine's clocks; `sleep` is `tokio::time::sleep`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> f64 {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(since) => since.as_secs_f64(),
            Err(before) => -before.duration().as_secs_f64(),
        }
    }

    fn monotonic(&self) -> Duration {
        static ORIGIN: LazyLock<Instant> = LazyLock::new(Instant::now);
        ORIGIN.elapsed()
    }

    #[cfg(feature = "rt")]
    fn sleep(&self, d: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        Box::pin(tokio::time::sleep(d))
    }
}

/// `Date.now()` under Bun's `setSystemTime`: `now` frozen at one instant, so two reads agree; `monotonic` and `sleep`
/// are the system's, as Bun's timers and `performance.now()` keep running while `Date` is frozen.
#[derive(Debug, Clone, Copy)]
pub struct FixedClock {
    now: f64,
}

impl FixedClock {
    /// A clock reading `now` epoch seconds forever.
    pub fn new(now: f64) -> FixedClock {
        FixedClock { now }
    }
}

impl Clock for FixedClock {
    fn now(&self) -> f64 {
        self.now
    }

    fn monotonic(&self) -> Duration {
        SystemClock.monotonic()
    }

    #[cfg(feature = "rt")]
    fn sleep(&self, d: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        SystemClock.sleep(d)
    }
}

/// The clock a process runs on: a [`FixedClock`] at `$VIGIE_NOW` (epoch seconds, fraction allowed) when
/// `$VIGIE_UNDER_TEST` is set, which is how an integrator's harness freezes time; else
/// [`SystemClock`]. Outside a test, `VIGIE_NOW` is ignored. Under test, a value that is not a finite number is an
/// error, never a silent fall-back to the real clock.
pub fn clock_from_env(env: &Env) -> Result<Arc<dyn Clock>, Error> {
    let frozen = env.get(TEST_MARK).and(env.get("VIGIE_NOW"));
    let Some(value) = frozen else {
        return Ok(Arc::new(SystemClock));
    };
    match value.trim().parse::<f64>() {
        Ok(now) if now.is_finite() => Ok(Arc::new(FixedClock::new(now))),
        _ => Err(Error::internal(format!(
            "VIGIE_NOW={value}: not epoch seconds"
        ))),
    }
}

/// A clock that moves only when a test calls [`FakeClock::advance`]. Clones share one time.
#[derive(Debug, Clone)]
pub struct FakeClock {
    state: Arc<Mutex<FakeState>>,
}

#[derive(Debug)]
struct FakeState {
    /// `now()` at monotonic 0.
    start: f64,
    monotonic: Duration,
    /// Pending sleeps: the monotonic deadline and the sender that releases the sleep.
    #[cfg(feature = "rt")]
    sleepers: Vec<(Duration, tokio::sync::oneshot::Sender<()>)>,
}

impl FakeClock {
    /// A clock reading `now` epoch seconds, monotonic 0.
    pub fn new(now: f64) -> FakeClock {
        FakeClock {
            state: Arc::new(Mutex::new(FakeState {
                start: now,
                monotonic: Duration::ZERO,
                #[cfg(feature = "rt")]
                sleepers: Vec::new(),
            })),
        }
    }

    fn state(&self) -> MutexGuard<'_, FakeState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Moves `now` and `monotonic` by `d`, and releases every sleep whose deadline has passed.
    pub fn advance(&self, d: Duration) {
        let mut state = self.state();
        state.monotonic = state.monotonic.saturating_add(d);
        #[cfg(feature = "rt")]
        {
            let reached = state.monotonic;
            let (due, pending) = std::mem::take(&mut state.sleepers)
                .into_iter()
                .partition(|(deadline, _)| *deadline <= reached);
            state.sleepers = pending;
            for (_, release) in due {
                // A dropped sleep has no receiver left: nothing to release.
                let _ = release.send(());
            }
        }
    }

    /// The sleeps not yet released whose future is still alive: a test waits for one before it advances.
    pub fn sleepers(&self) -> usize {
        #[cfg(feature = "rt")]
        {
            self.state()
                .sleepers
                .iter()
                .filter(|(_, release)| !release.is_closed())
                .count()
        }
        #[cfg(not(feature = "rt"))]
        {
            0
        }
    }
}

impl Clock for FakeClock {
    fn now(&self) -> f64 {
        let state = self.state();
        state.start + state.monotonic.as_secs_f64()
    }

    fn monotonic(&self) -> Duration {
        self.state().monotonic
    }

    #[cfg(feature = "rt")]
    fn sleep(&self, d: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        if d.is_zero() {
            return Box::pin(std::future::ready(()));
        }
        let (release, released) = tokio::sync::oneshot::channel();
        let mut state = self.state();
        let deadline = state.monotonic.saturating_add(d);
        state.sleepers.push((deadline, release));
        Box::pin(async move {
            // Err: the clock is gone, so no advance will ever come; the sleep ends rather than hang.
            let _ = released.await;
        })
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    //! New tests (no TS counterpart): `SystemClock` and `FakeClock`.

    use super::{Clock, FakeClock, FixedClock, SystemClock, clock_from_env};
    use crate::Env;
    use std::time::Duration;

    #[test]
    fn fixed_clock_never_moves() {
        let clock = FixedClock::new(1_764_000_000.25);
        assert!((clock.now() - 1_764_000_000.25).abs() < f64::EPSILON);
        assert!((clock.now() - 1_764_000_000.25).abs() < f64::EPSILON);
    }

    #[test]
    fn clock_from_env_is_fixed_only_under_test() {
        let frozen = Env::empty().with("VIGIE_NOW", "1764000000");
        let under_test = frozen.clone().with("VIGIE_UNDER_TEST", "1");
        assert!(
            (clock_from_env(&under_test).unwrap().now() - 1_764_000_000.0).abs() < f64::EPSILON
        );
        let real = SystemClock.now();
        assert!((clock_from_env(&frozen).unwrap().now() - real).abs() < 60.0);
        let no_now = Env::empty().with("VIGIE_UNDER_TEST", "1");
        assert!((clock_from_env(&no_now).unwrap().now() - real).abs() < 60.0);
        let bad = under_test.with("VIGIE_NOW", "soon");
        let err = clock_from_env(&bad).unwrap_err();
        assert!(err.message().contains("VIGIE_NOW"), "{}", err.message());
    }

    #[test]
    fn system_clock_reads_the_epoch_and_never_goes_back() {
        let clock = SystemClock;
        assert!(clock.now() > 1_700_000_000.0);
        let first = clock.monotonic();
        assert!(clock.monotonic() >= first);
    }

    #[test]
    fn fake_clock_moves_only_when_advanced() {
        let clock = FakeClock::new(1_000.5);
        assert!((clock.now() - 1_000.5).abs() < f64::EPSILON);
        assert_eq!(clock.monotonic(), Duration::ZERO);
        let shared = clock.clone();
        shared.advance(Duration::from_millis(1_500));
        assert!((clock.now() - 1_002.0).abs() < f64::EPSILON);
        assert_eq!(clock.monotonic(), Duration::from_millis(1_500));
    }

    #[cfg(feature = "rt")]
    #[test]
    fn a_fake_sleep_is_pending_until_advanced_past_its_deadline() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let clock = FakeClock::new(1_000.0);
            let slept = tokio::spawn(clock.sleep(Duration::from_secs(10)));
            while clock.sleepers() == 0 {
                tokio::task::yield_now().await;
            }
            assert_eq!(clock.sleepers(), 1);
            clock.advance(Duration::from_secs(9));
            tokio::task::yield_now().await;
            assert!(!slept.is_finished());
            assert_eq!(clock.sleepers(), 1);
            clock.advance(Duration::from_secs(1));
            slept.await.unwrap();
            assert_eq!(clock.sleepers(), 0);
            assert!((clock.now() - 1_010.0).abs() < f64::EPSILON);
        });
    }

    #[cfg(feature = "rt")]
    #[test]
    fn a_zero_fake_sleep_resolves_at_once_and_a_dropped_one_is_not_counted() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let clock = FakeClock::new(0.0);
            clock.sleep(Duration::ZERO).await;
            assert_eq!(clock.sleepers(), 0);
            drop(clock.sleep(Duration::from_secs(1)));
            assert_eq!(clock.sleepers(), 0);
            clock.advance(Duration::from_secs(1));
        });
    }
}
