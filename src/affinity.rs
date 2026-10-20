//! Linux thread affinity. Availability and permissions are enforced by the kernel.

use std::{fmt, io, mem};

pub(crate) const CPU_SETSIZE: usize = libc::CPU_SETSIZE as usize;
// Some older musl headers report a smaller CPU_SETSIZE than the Rust libc
// struct's storage. Pass only the advertised capacity, so getaffinity cannot
// succeed with high bits that CpuId/iter would otherwise be unable to represent.
const MASK_BYTES: usize = CPU_SETSIZE.div_ceil(8);
const _: () = assert!(MASK_BYTES <= mem::size_of::<libc::cpu_set_t>());

/// A Linux thread ID. Zero addresses the calling thread in affinity operations.
pub type ThreadId = libc::pid_t;

/// A logical CPU ID representable by this target's fixed libc affinity mask.
///
/// Construction checks representation only; the CPU need not be online or allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct CpuId(pub(crate) usize);

impl CpuId {
    /// Checks the mask capacity once, without querying the operating system.
    #[inline]
    pub fn new(cpu: usize) -> io::Result<Self> {
        if cpu < CPU_SETSIZE {
            Ok(Self(cpu))
        } else {
            Err(io::Error::from_raw_os_error(libc::EINVAL))
        }
    }

    /// Returns the kernel-assigned logical CPU number.
    #[inline]
    pub const fn get(self) -> usize {
        self.0
    }
}

/// Reusable, fixed-size Linux affinity mask with no heap storage.
///
/// Capacity is `libc::CPU_SETSIZE`, which depends on the target libc. Building a
/// mask is explicit; setting an already prepared mask does not rebuild or copy it.
#[derive(Clone, Copy)]
#[repr(transparent)]
pub struct AffinityMask(libc::cpu_set_t);

impl AffinityMask {
    /// Creates an empty mask. Linux rejects it when used to set affinity.
    #[inline]
    pub const fn new() -> Self {
        // SAFETY: cpu_set_t is an integer bitset; all-zero means no CPUs.
        Self(unsafe { mem::zeroed() })
    }

    /// Sets a CPU bit. Inserting the same CPU again has no additional effect.
    #[inline]
    pub fn insert(&mut self, cpu: CpuId) {
        // SAFETY: CpuId is only constructed for indices below CPU_SETSIZE.
        unsafe { libc::CPU_SET(cpu.0, &mut self.0) };
    }

    /// Tests one validated CPU bit without allocation or a syscall.
    #[inline]
    pub fn contains(&self, cpu: CpuId) -> bool {
        // SAFETY: CpuId is representable by this mask.
        unsafe { libc::CPU_ISSET(cpu.0, &self.0) }
    }

    /// Borrows the set CPU IDs in ascending order without allocation.
    ///
    /// On 64-bit Linux this skips empty native words and visits set bits only;
    /// other targets examine at most `libc::CPU_SETSIZE` bits.
    #[inline]
    #[cfg(target_pointer_width = "64")]
    pub fn iter(&self) -> impl Iterator<Item = CpuId> + '_ {
        const _: () = assert!(CPU_SETSIZE.is_multiple_of(64));
        const _: () = assert!(mem::align_of::<libc::cpu_set_t>() >= mem::align_of::<u64>());
        // SAFETY: on 64-bit Linux cpu_set_t is a native u64 word array (GNU,
        // musl, and uClibc). The initialized mask outlives this shared word view;
        // its advertised capacity fits the storage. Native word order also
        // matches CPU_SET on big-endian 64-bit Linux. No mask copy is performed.
        let words = unsafe {
            std::slice::from_raw_parts(
                (&self.0 as *const libc::cpu_set_t).cast::<u64>(),
                CPU_SETSIZE / 64,
            )
        };
        words.iter().enumerate().flat_map(|(index, &word)| {
            let mut bits = word;
            std::iter::from_fn(move || {
                if bits == 0 {
                    return None;
                }
                let bit = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                Some(CpuId(index * 64 + bit))
            })
        })
    }

    /// Borrows set CPU IDs in ascending order without allocation.
    #[inline]
    #[cfg(not(target_pointer_width = "64"))]
    pub fn iter(&self) -> impl Iterator<Item = CpuId> + '_ {
        (0..CPU_SETSIZE).filter_map(|cpu| {
            // SAFETY: the loop bounds guarantee a representable index.
            unsafe { libc::CPU_ISSET(cpu, &self.0) }.then_some(CpuId(cpu))
        })
    }
}

impl Default for AffinityMask {
    fn default() -> Self {
        Self::new()
    }
}

impl PartialEq for AffinityMask {
    fn eq(&self, other: &Self) -> bool {
        self.iter().eq(other.iter())
    }
}

impl Eq for AffinityMask {}

impl fmt::Debug for AffinityMask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.iter()).finish()
    }
}

/// Returns the calling thread's Linux TID with one `gettid` syscall.
///
/// Linux gettid does not ordinarily fail. The deployment must permit this syscall.
/// Affinity operations on the calling thread use zero and do not need this call.
#[inline]
pub fn current_thread_id() -> ThreadId {
    // SAFETY: gettid takes no arguments and returns the caller's pid_t.
    unsafe { libc::syscall(libc::SYS_gettid) as ThreadId }
}

/// Sets affinity from logical CPU IDs using a stack mask and one syscall.
///
/// `thread_id == 0` selects the calling thread. Duplicate CPU IDs are harmless.
/// Empty masks and availability, cpuset, permission, and TID errors are handled
/// by Linux. Success can leave an effective subset of the requested mask.
/// No sysfs reads, preflight calls, verification, or retries are performed.
///
/// ```no_run
/// use cpu::{CpuId, set_cpu_affinity};
/// # fn main() -> std::io::Result<()> {
/// set_cpu_affinity(0, &[CpuId::new(2)?])?;
/// # Ok(())
/// # }
/// ```
#[inline]
pub fn set_cpu_affinity(thread_id: ThreadId, cpus: &[CpuId]) -> io::Result<()> {
    let mut mask = AffinityMask::new();
    for &cpu in cpus {
        mask.insert(cpu);
    }
    set_cpu_affinity_mask(thread_id, &mask)
}

/// Applies a prepared mask with one syscall, without allocation or rebuilding it.
///
/// Uses the same kernel semantics as [`set_cpu_affinity`]. The mask is borrowed
/// and is not modified. Keep a remote target thread alive until the call returns.
#[inline]
pub fn set_cpu_affinity_mask(thread_id: ThreadId, mask: &AffinityMask) -> io::Result<()> {
    // SAFETY: the initialized mask is valid for its exact byte size.
    let result = unsafe { libc::sched_setaffinity(thread_id, MASK_BYTES, &mask.0) };
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Reads affinity into caller-owned storage with one syscall and no allocation.
///
/// Zero selects the calling thread. Inspect the output only after success;
/// contents are unspecified after failure. A kernel mask larger than the fixed
/// storage returns Linux's `EINVAL`; there is no automatic buffer growth/probing.
#[inline]
pub fn cpu_affinity_mask(thread_id: ThreadId, mask: &mut AffinityMask) -> io::Result<()> {
    // SAFETY: libc writes at most the supplied size and initializes the returned
    // affinity mask, including clearing unused trailing bytes on success.
    let result = unsafe { libc::sched_getaffinity(thread_id, MASK_BYTES, &mut mask.0) };
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Returns the thread's current effective affinity in ascending order.
///
/// Capture before narrowing a worker. This is not every CPU to which the
/// thread could expand its mask within its cpuset.
/// This startup convenience allocates a vector. Use [`cpu_affinity_mask`] when
/// querying repeatedly or when caller-owned output storage is required.
pub fn cpu_affinity(thread_id: ThreadId) -> io::Result<Vec<CpuId>> {
    let mut mask = AffinityMask::new();
    cpu_affinity_mask(thread_id, &mut mask)?;
    // SAFETY: every byte of the mask is initialized.
    let count = unsafe { libc::CPU_COUNT(&mask.0) } as usize;
    let mut cpus = Vec::with_capacity(count);
    cpus.extend(mask.iter());
    Ok(cpus)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_id_checks_only_representation() {
        assert_eq!(CpuId::new(CPU_SETSIZE - 1).unwrap().get(), CPU_SETSIZE - 1);
        for id in [CPU_SETSIZE, usize::MAX] {
            assert_eq!(
                CpuId::new(id).unwrap_err().raw_os_error(),
                Some(libc::EINVAL)
            );
        }
    }

    #[test]
    fn mask_iteration_is_sorted_and_duplicates_are_idempotent() {
        let mut mask = AffinityMask::new();
        for id in [CPU_SETSIZE - 1, 1, 0, 1] {
            mask.insert(CpuId::new(id).unwrap());
        }
        assert_eq!(
            mask.iter().map(CpuId::get).collect::<Vec<_>>(),
            [0, 1, CPU_SETSIZE - 1]
        );
        assert_eq!(AffinityMask::new().iter().count(), 0);
    }

    #[test]
    fn word_iteration_matches_libc_at_word_boundaries_and_for_dense_masks() {
        for stride in [1, 2, 3, 63, 64, 65] {
            let mut mask = AffinityMask::new();
            for id in (0..CPU_SETSIZE).step_by(stride) {
                mask.insert(CpuId::new(id).unwrap());
            }
            mask.insert(CpuId::new(CPU_SETSIZE - 1).unwrap());
            let expected = (0..CPU_SETSIZE)
                .filter(|&id| unsafe { libc::CPU_ISSET(id, &mask.0) })
                .map(CpuId)
                .collect::<Vec<_>>();
            assert_eq!(mask.iter().collect::<Vec<_>>(), expected);
        }
    }
}
