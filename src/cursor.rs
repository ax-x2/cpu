// atomic sequence cursor for ring buffer coordination
//
// tracks position in ring buffer using monotonically increasing sequence number
// used by producers to publish events and consumers to track consumption
//
// sequence numbers:
// - initial: -1 (nothing published)
// - first event: 0
// - monotonically increasing
//
// memory ordering:
// - value(): acquire - ensures visibility of writes before this sequence
// - set(): release - ensures our writes are visible before this sequence
// - value_relaxed(): no ordering - for polling where eventual consistency ok

use crate::cache_padded::CachePadded;
use core::sync::atomic::{AtomicI64, Ordering};

/// Initial sequence before any event is published.
pub const INITIAL_CURSOR_VALUE: i64 = -1;

/// Cache-padded atomic sequence for caller-owned ring coordination.
///
/// A single writer can publish payloads with [`Self::set`]; readers acquire them
/// with [`Self::value`]. RMW claims do not publish payloads written afterward.
/// Multi-producer completion and queue capacity belong to the caller.
/// Arithmetic wraps explicitly, but signed sequence comparisons are not
/// wrap-aware: reset while quiescent before exhausting the sequence space.
#[repr(C)]
pub struct Cursor {
    sequence: CachePadded<AtomicI64>,
}

impl Cursor {
    /// Creates a cursor before its first published event (-1).
    #[inline]
    pub const fn new() -> Self {
        Self {
            sequence: CachePadded::new(AtomicI64::new(INITIAL_CURSOR_VALUE)),
        }
    }

    /// Creates a cursor at a caller-selected sequence.
    #[inline]
    pub const fn with_value(sequence: i64) -> Self {
        Self {
            sequence: CachePadded::new(AtomicI64::new(sequence)),
        }
    }

    /// Loads with acquire ordering for release/acquire publication.
    #[inline(always)]
    pub fn value(&self) -> i64 {
        self.sequence.load(Ordering::Acquire)
    }

    /// Publishes a sequence with release ordering, after writing its payload.
    #[inline(always)]
    pub fn set(&self, sequence: i64) {
        self.sequence.store(sequence, Ordering::Release);
    }

    /// Adds one with AcqRel ordering and returns the wrapping result.
    /// This is an RMW claim, not publication of a future payload.
    #[inline(always)]
    pub fn increment(&self) -> i64 {
        self.sequence.fetch_add(1, Ordering::AcqRel).wrapping_add(1)
    }

    /// Adds a delta with AcqRel ordering and returns the wrapping result.
    #[inline(always)]
    pub fn add(&self, delta: i64) -> i64 {
        self.sequence
            .fetch_add(delta, Ordering::AcqRel)
            .wrapping_add(delta)
    }

    /// Compares/exchanges with AcqRel success and acquire failure ordering.
    #[inline(always)]
    pub fn compare_exchange(&self, current: i64, new: i64) -> Result<i64, i64> {
        self.sequence
            .compare_exchange(current, new, Ordering::AcqRel, Ordering::Acquire)
    }

    /// Weak compare/exchange with AcqRel/acquire ordering; may fail spuriously.
    #[inline(always)]
    pub fn compare_exchange_weak(&self, current: i64, new: i64) -> Result<i64, i64> {
        self.sequence
            .compare_exchange_weak(current, new, Ordering::AcqRel, Ordering::Acquire)
    }

    /// Loads relaxed, without establishing visibility of a published payload.
    #[inline(always)]
    pub fn value_relaxed(&self) -> i64 {
        self.sequence.load(Ordering::Relaxed)
    }

    /// Stores relaxed, without publishing a payload to acquire readers.
    #[inline(always)]
    pub fn set_relaxed(&self, sequence: i64) {
        self.sequence.store(sequence, Ordering::Relaxed);
    }

    /// Borrows the atomic for caller-owned coordination or wait strategies.
    #[inline]
    pub fn as_atomic(&self) -> &AtomicI64 {
        &self.sequence
    }
}

impl Default for Cursor {
    fn default() -> Self {
        Self::new()
    }
}

impl core::fmt::Debug for Cursor {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Cursor")
            .field("sequence", &self.value_relaxed())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::{Cursor, INITIAL_CURSOR_VALUE};
    use core::sync::atomic::Ordering;

    #[test]
    fn starts_at_initial_value() {
        let cursor = Cursor::new();
        assert_eq!(cursor.value(), INITIAL_CURSOR_VALUE);
    }

    #[test]
    fn increments_and_adds_sequences() {
        let cursor = Cursor::with_value(0);
        assert_eq!(cursor.increment(), 1);
        assert_eq!(cursor.add(4), 5);
        assert_eq!(cursor.value(), 5);
    }

    #[test]
    fn compare_exchange_reports_actual_value() {
        let cursor = Cursor::with_value(7);

        assert_eq!(cursor.compare_exchange(6, 8), Err(7));
        assert_eq!(cursor.compare_exchange(7, 8), Ok(7));
        assert_eq!(cursor.value(), 8);
    }

    #[test]
    fn exposes_underlying_atomic() {
        let cursor = Cursor::new();
        cursor.as_atomic().store(42, Ordering::Release);
        assert_eq!(cursor.value(), 42);
    }

    #[test]
    fn arithmetic_return_and_atomic_wrap_together() {
        let cursor = Cursor::with_value(i64::MAX);
        assert_eq!(cursor.increment(), i64::MIN);
        assert_eq!(cursor.value(), i64::MIN);
        assert_eq!(cursor.add(-1), i64::MAX);
        assert_eq!(cursor.value(), i64::MAX);
        assert_eq!(cursor.add(i64::MAX), -2);
        assert_eq!(cursor.value(), -2);
    }

    #[test]
    fn release_acquire_publishes_prior_writes() {
        use std::{
            sync::{Arc, atomic::AtomicUsize},
            thread,
        };
        let state = Arc::new((Cursor::new(), AtomicUsize::new(0)));
        let writer_state = state.clone();
        let writer = thread::spawn(move || {
            writer_state.1.store(42, Ordering::Relaxed);
            writer_state.0.set(0);
        });
        while state.0.value() < 0 {
            std::hint::spin_loop();
        }
        assert_eq!(state.1.load(Ordering::Relaxed), 42);
        writer.join().unwrap();
    }
}
