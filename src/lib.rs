#![doc = include_str!("../README.md")]
#![warn(missing_docs)]

#[cfg(not(target_os = "linux"))]
compile_error!("cpu supports Linux only");

mod affinity;
mod cache_padded;
mod cursor;
pub mod device;
pub mod fence;
pub mod irq;
mod linux_io;
pub mod performance;
pub mod placement;
#[cfg(target_arch = "x86_64")]
mod prefetch;
mod topology;
pub mod wait_strategy;

pub use {
    affinity::{
        AffinityMask, CpuId, ThreadId, cpu_affinity, cpu_affinity_mask, current_thread_id,
        set_cpu_affinity, set_cpu_affinity_mask,
    },
    cache_padded::{CACHE_LINE_SIZE, CachePadded},
    cursor::{Cursor, INITIAL_CURSOR_VALUE},
    fence::{cpu_pause, fence_acq_rel, fence_acquire, fence_release},
    linux_io::{DiscoveryLimits, Observation, Unavailable, UnavailableReason},
    topology::{
        CacheTopology, CacheType, CpuTopology, NumaNode, SystemTopology, discover_topology,
        online_cpus,
    },
    wait_strategy::{BackoffWait, BusySpinWait, SpinLoopHintWait, WaitStrategy, YieldingWait},
};

#[cfg(target_arch = "x86_64")]
pub use prefetch::prefetch_read;

#[cfg(doctest)]
#[doc = include_str!("../MIGRATION.md")]
mod migration {}
