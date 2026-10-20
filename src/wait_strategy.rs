//! Explicit blocking policies for sequence coordination.
//!
//! Every `wait_for` may wait indefinitely if the producer stops. Yielding enters
//! the scheduler and has no wall-clock completion bound. For finite work, poll
//! the cursor within the application's scheduling budget instead. Spin policy
//! performance depends on the CPU, SMT placement, and workload.

use core::hint;
use std::sync::atomic::{AtomicI64, Ordering};

/// Initial sequence before any event is published.
pub const INITIAL_SEQUENCE: i64 = -1;

/// Blocking sequence wait policy. No timeout, cancellation, or queue is implied.
pub trait WaitStrategy: Send + Sync {
    /// Acquires and returns a sequence at least `target`, potentially indefinitely.
    /// Signed comparisons require the caller to avoid sequence exhaustion.
    fn wait_for(&self, target: i64, cursor: &AtomicI64) -> i64;

    /// Optional progress signal; the provided polling strategies need none.
    #[inline]
    fn signal(&self) {}
}

/// Continuously polls with acquire loads, without pause instructions or yielding.
#[derive(Debug, Clone, Copy, Default)]
pub struct BusySpinWait;

impl WaitStrategy for BusySpinWait {
    #[inline]
    fn wait_for(&self, target: i64, cursor: &AtomicI64) -> i64 {
        loop {
            let current = cursor.load(Ordering::Acquire);
            if current >= target {
                return current;
            }
            // pure busy spin - no hint, no yield
        }
    }
}

/// Polls with acquire loads and a CPU spin-loop hint after each unsuccessful load.
#[derive(Debug, Clone, Copy, Default)]
pub struct SpinLoopHintWait;

impl WaitStrategy for SpinLoopHintWait {
    #[inline]
    fn wait_for(&self, target: i64, cursor: &AtomicI64) -> i64 {
        loop {
            let current = cursor.load(Ordering::Acquire);
            if current >= target {
                return current;
            }
            hint::spin_loop();
        }
    }
}

/// Spins for a configured number of attempts between explicit scheduler yields.
#[derive(Debug, Clone, Copy)]
pub struct YieldingWait {
    // number of spin iterations before yielding
    spin_tries: u32,
}

impl YieldingWait {
    /// Creates a policy with this many spin hints between yields.
    /// Zero yields after every unsuccessful load.
    #[inline]
    pub const fn new(spin_tries: u32) -> Self {
        Self { spin_tries }
    }
}

impl Default for YieldingWait {
    // default to 100 spin iterations before yielding
    fn default() -> Self {
        Self::new(100)
    }
}

impl WaitStrategy for YieldingWait {
    fn wait_for(&self, target: i64, cursor: &AtomicI64) -> i64 {
        let mut spins = 0u32;
        loop {
            let current = cursor.load(Ordering::Acquire);
            if current >= target {
                return current;
            }

            if spins < self.spin_tries {
                hint::spin_loop();
                spins += 1;
            } else {
                std::thread::yield_now();
                spins = 0;
            }
        }
    }
}

/// Exponentially increases spin rounds to a fixed maximum, then yields each round.
#[derive(Debug, Clone, Copy)]
pub struct BackoffWait {
    // initial number of spin iterations
    initial_spins: u32,
    // maximum number of spin iterations before yielding
    max_spins: u32,
}

impl BackoffWait {
    /// Normalizes zero parameters to one and caps initial spins at the maximum.
    /// Configuration is normalized once here, outside the wait path.
    #[inline]
    pub const fn new(initial_spins: u32, max_spins: u32) -> Self {
        let max_spins = if max_spins == 0 { 1 } else { max_spins };
        let initial_spins = if initial_spins == 0 {
            1
        } else if initial_spins > max_spins {
            max_spins
        } else {
            initial_spins
        };
        Self {
            initial_spins,
            max_spins,
        }
    }
}

impl Default for BackoffWait {
    // default to 10 initial spins, 1000 max spins
    fn default() -> Self {
        Self::new(10, 1000)
    }
}

impl WaitStrategy for BackoffWait {
    fn wait_for(&self, target: i64, cursor: &AtomicI64) -> i64 {
        let max_spins = self.max_spins;
        let mut spins = self.initial_spins;

        loop {
            // spin for current iteration count
            for _ in 0..spins {
                let current = cursor.load(Ordering::Acquire);
                if current >= target {
                    return current;
                }
                hint::spin_loop();
            }

            if spins >= max_spins {
                std::thread::yield_now();
            } else {
                spins = spins.saturating_mul(2).min(max_spins);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{BackoffWait, BusySpinWait, SpinLoopHintWait, WaitStrategy, YieldingWait};
    use std::sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    };
    use std::thread;

    #[test]
    fn wait_strategies_return_when_target_is_already_visible() {
        let cursor = AtomicI64::new(3);

        assert_eq!(BusySpinWait.wait_for(2, &cursor), 3);
        assert_eq!(SpinLoopHintWait.wait_for(2, &cursor), 3);
        assert_eq!(YieldingWait::new(0).wait_for(2, &cursor), 3);
        assert_eq!(BackoffWait::new(0, 8).wait_for(2, &cursor), 3);
    }

    #[test]
    fn backoff_normalizes_zero_and_extreme_configuration_once() {
        const ZERO: BackoffWait = BackoffWait::new(0, 0);
        assert_eq!((ZERO.initial_spins, ZERO.max_spins), (1, 1));
        let capped = BackoffWait::new(u32::MAX, 2);
        assert_eq!((capped.initial_spins, capped.max_spins), (2, 2));
        let large = BackoffWait::new(0, u32::MAX);
        assert_eq!((large.initial_spins, large.max_spins), (1, u32::MAX));
    }

    #[test]
    fn backoff_with_zero_initial_spins_observes_progress() {
        let cursor = Arc::new(AtomicI64::new(0));
        let waiter_cursor = Arc::clone(&cursor);

        let waiter = thread::spawn(move || BackoffWait::new(0, 8).wait_for(1, &waiter_cursor));

        cursor.store(1, Ordering::Release);

        assert_eq!(waiter.join().unwrap(), 1);
    }
}
