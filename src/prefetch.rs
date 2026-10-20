// cpu prefetch intrinsics for x86_64
// use for optimizing memory access patterns in latency-sensitive code

use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};

/// prefetches memory for read access into L1 cache.
///
/// use this for data that will be read soon and accessed multiple times.
///
/// # Safety
///
/// the pointer should be derived from a valid allocation or object. On x86_64
/// the prefetch instruction is only a cache hint and generally does not fault,
/// but callers should still avoid fabricating invalid provenance.
#[inline(always)]
pub unsafe fn prefetch_read<T>(ptr: *const T) {
    unsafe { _mm_prefetch(ptr as *const i8, _MM_HINT_T0) }
}
