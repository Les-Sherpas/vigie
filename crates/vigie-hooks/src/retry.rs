//! How long the webhook channel waits before retry `n` of one event: the configured [`Backoff`].

use vigie_core::config::{Backoff, BackoffStrategy};

/// The wait in seconds before retry `retry` (1 for the first retry). `unit` is a number in `[0, 1)` read only by the
/// jittered strategy, so a test picks the draw.
///
/// - `fixed`: `base_seconds` every time.
/// - `exponential`: `base_seconds * 2^(retry-1)`, at most `max_seconds`.
/// - `exponential_jitter`: `unit` times the exponential wait ("full jitter").
pub fn delay_seconds(backoff: &Backoff, retry: i64, unit: f64) -> f64 {
    // A zero base or a max under the base would retry in a tight loop: the wait is at least one second.
    let base =
        u32::try_from(backoff.base_seconds.clamp(1, u64::from(u32::MAX))).unwrap_or(u32::MAX);
    let max = u32::try_from(backoff.max_seconds.clamp(1, u64::from(u32::MAX)))
        .unwrap_or(u32::MAX)
        .max(base);
    let doublings = u32::try_from(retry.saturating_sub(1).clamp(0, 32)).unwrap_or(32);
    let exponential = (f64::from(base) * 2_f64.powf(f64::from(doublings))).min(f64::from(max));
    match backoff.strategy {
        BackoffStrategy::Fixed => f64::from(base).min(f64::from(max)),
        BackoffStrategy::Exponential => exponential,
        BackoffStrategy::ExponentialJitter => exponential * unit.clamp(0.0, 1.0),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use vigie_core::config::{Backoff, BackoffStrategy};

    use super::delay_seconds;

    fn backoff(strategy: BackoffStrategy, base_seconds: u64, max_seconds: u64) -> Backoff {
        Backoff {
            strategy,
            base_seconds,
            max_seconds,
        }
    }

    #[test]
    fn exponential_doubles_from_the_base_up_to_the_max() {
        let b = backoff(BackoffStrategy::Exponential, 1, 300);
        let waits: Vec<f64> = (1..=12).map(|n| delay_seconds(&b, n, 0.5)).collect();
        assert_eq!(
            waits,
            [
                1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0, 128.0, 256.0, 300.0, 300.0, 300.0
            ]
        );
        assert!((delay_seconds(&b, 1_000_000, 0.0) - 300.0).abs() < f64::EPSILON);
    }

    #[test]
    fn fixed_is_the_base_every_time() {
        let b = backoff(BackoffStrategy::Fixed, 5, 300);
        assert!((delay_seconds(&b, 1, 0.9) - 5.0).abs() < f64::EPSILON);
        assert!((delay_seconds(&b, 9, 0.1) - 5.0).abs() < f64::EPSILON);
    }

    #[test]
    fn jitter_is_the_draw_times_the_exponential_wait() {
        let b = backoff(BackoffStrategy::ExponentialJitter, 2, 100);
        assert!((delay_seconds(&b, 3, 0.5) - 4.0).abs() < f64::EPSILON);
        assert!((delay_seconds(&b, 3, 0.0)).abs() < f64::EPSILON);
        assert!((delay_seconds(&b, 20, 0.25) - 25.0).abs() < f64::EPSILON);
    }
}
