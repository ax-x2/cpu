//! Memory-ordering fences and CPU spin-loop hints.
// memory fence operations
//
// notes:
// - fences constrain reordering and participate in happens-before rules
// - on x86/x86_64, acquire/release/acqrel fences compile to no cpu barrier (but still compiler fence)
// - fence synchronization: release fence A syncs with acquire fence B if atomic ops X and Y exist
//   on same object where A is sequenced-before X, Y is sequenced-before B, and Y observes X

use core::sync::atomic::{Ordering, fence};

/// Acquire fence; requires a matching atomic synchronization protocol.
#[inline(always)]
pub fn fence_acquire() {
    fence(Ordering::Acquire);
}

/// Release fence; requires a matching atomic synchronization protocol.
#[inline(always)]
pub fn fence_release() {
    fence(Ordering::Release);
}

/// Acquire/release fence, participating in Rust's atomic synchronization rules.
#[inline(always)]
pub fn fence_acq_rel() {
    fence(Ordering::AcqRel);
}

/// CPU spin-loop hint (PAUSE on x86); does not establish memory ordering.
#[inline(always)]
pub fn cpu_pause() {
    core::hint::spin_loop();
}
