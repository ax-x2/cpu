# cpu

Linux thread affinity, immutable topology, preferred-core placement and explicit
IRQ discovery/control for Rust.
Requires Rust 1.87 or newer. The only runtime dependency is `libc` (0.2.190 or newer).

## Affinity

Set the calling thread with TID zero. Linux enforces availability, cpusets,
permissions, empty masks, and target-thread existence. Setters use one kernel
call with no sysfs reads, availability preflight, verification call, or retry.

```no_run
use cpu::{cpu_affinity, set_cpu_affinity};

fn main() -> std::io::Result<()> {
    let allowed = cpu_affinity(0)?; // Capture current affinity before narrowing it.
    set_cpu_affinity(0, &[allowed[0]])?;
    Ok(())
}
```

`CpuId::new(id)` checks only whether an ID fits this target's libc mask. It does
not query Linux. Remote pinning uses `set_cpu_affinity(tid, &cpus)`; the caller
keeps that thread alive while using its Linux TID. `current_thread_id()` is an
explicit gettid syscall and is unnecessary for self-pinning.

Use a prepared mask for repeated operations and caller-owned storage for queries:

```no_run
use cpu::{AffinityMask, cpu_affinity_mask, set_cpu_affinity_mask};

fn main() -> std::io::Result<()> {
    let mut original = AffinityMask::new();
    cpu_affinity_mask(0, &mut original)?;
    let mut selected = AffinityMask::new();
    selected.insert(original.iter().next().unwrap());
    set_cpu_affinity_mask(0, &selected)?; // Borrows the mask, without rebuilding it.
    let mut effective = AffinityMask::new();
    cpu_affinity_mask(0, &mut effective)?; // No allocation or hidden buffer growth.
    for cpu in effective.iter() {
        println!("effective CPU {}", cpu.get()); // Explicit caller-side output.
    }
    set_cpu_affinity_mask(0, &original)?;
    Ok(())
}
```

Success follows Linux semantics: an effective mask can be a subset of the
requested mask. Query explicitly if that information is needed. Inspect getter
output only after success. Errors are ordinary `std::io::Error` values.

## Topology

```no_run
fn main() -> std::io::Result<()> {
    let allowed = cpu::cpu_affinity(0)?;
    let topology = cpu::discover_topology(&allowed)?;
    println!("{} selected physical cores", topology.physical_core_count());
    for record in topology.cpus() {
        let id = record.cpu_id();
        println!("CPU {}: core {:?}, NUMA {:?}", id.get(), record.core_cpus(), record.numa_node_id());
        for cache in topology.caches_for(id).unwrap() {
            println!("L{} {:?}: {:?} bytes", cache.level(), cache.cache_type(), cache.size_bytes());
        }
        let _llc = topology.data_llc(id);
    }
    Ok(())
}
```

Discovery performs blocking sysfs I/O and heap allocation during initialization.
Snapshot queries borrow immutable storage without allocation, I/O, locks, or
reference-count operations. Shared memberships are stored once; LLC and selected
physical-core counts are computed during discovery. Cloning the whole snapshot
is an allocating setup operation.

`cpu_affinity(0)` reports the calling thread's current effective affinity;
`online_cpus()` reports machine-wide online CPUs. The effective mask is not every
CPU to which the thread could expand within its cpuset. Choose scope explicitly.
CPU records preserve selection order, but membership slices contain the complete
kernel domain, including CPUs outside the selection. Empty selection still reads
all online NUMA nodes. Duplicate discovery IDs return `EINVAL`.

Discovery requires canonical Linux `core_cpus_list` and `package_cpus_list`.
There are no legacy alias retries or numeric-ID/count guesses. Missing die,
cache ID/size, or NUMA-root attributes retain their optional meanings; other
required-read errors propagate. An LLC query returns `None` if absent, unknown,
or ambiguous between distinct highest-level data caches. Instruction-only caches
do not count as data LLCs.

## Preferred cores and worker placement

Discover explicitly during setup, select with existing topology, then use the
existing setter. This AMD example reads only cached ranks by default:

```no_run
use cpu::{AffinityMask, performance::{PreferredCoreOptions, PriorityPolicy,
    discover_preferred_cores}, placement::{PlanRequest, plan_workers}};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let candidates = cpu::cpu_affinity(0)?;
    let topology = cpu::discover_topology(&candidates)?;
    let options = PreferredCoreOptions::new(PriorityPolicy::AmdCachedOnly);
    let hints = discover_preferred_cores(&candidates, &options)?;
    let reserved = AffinityMask::new();
    let request = PlanRequest::new(2, &candidates, &reserved);
    let plan = plan_workers(&topology, &hints, &request)?;
    // Each worker applies its own role's prepared mask during startup.
    cpu::set_cpu_affinity_mask(0, plan.bindings()[0].mask())?;
    Ok(())
}
```

`performance` separates cached AMD rank, fresh CPPC and optional MSR input
reconstruction from directly observed signed x86 scheduler priorities. Intel's
`IntelCppcThenHwp` policy preserves successful non-255 CPPC values; fallback needs
explicit `read_msr = true`. MSR access and diagnostic comparisons default to off.
An inaccessible userspace CPPC file does not prove Linux's internal query failed.
Hints never claim to be live scheduler history or a measured application score.

Raw `discover_cpu_performance` reads one explicitly selected sysfs source:
AMD preferred rank, scheduler capacity, or CPPC highest performance. On x86,
`discover_x86_core_priorities` reads a caller-selected debugfs x86 directory once;
it never mounts debugfs or falls back to another source. AMD normalized highest
performance is only diagnostic data. Equal scores remain ties; score spacing is
not a speedup ratio.

Placement is pure bounded setup work: distinct physical cores, full sibling
reservations, one explicit package scope, and known same-LLC grouping by default
for cooperating workers. Groups are compared lexicographically by ordinal hints,
with CPU IDs used only for deterministic ties. `AnyLlc` and `TopologyOnly` are
explicit policies; neither is a silent fallback. Strict device NUMA filtering
preserves unknown locality as an error. The plan does not reserve CPUs against
other processes or interrupts. It owns its binding facts; ordinary borrowed
queries allocate nothing and perform no I/O, locks or reference-count increments.

## Devices, IRQs and network observations

The small `device::device_numa_node(path)` reads only `numa_node`; missing/-1
remains unknown. `discover_pci_device` captures one explicit PCI identity and
requested field groups. `inspect_interface` observes requested RPS/RFS/XPS and
threaded settings. XPS RX-queue bitmaps and CPU masks have different types.

`irq::discover_irqs` reads explicit vectors. Requested affinity, effective routing,
advisory hint and action metadata remain separate observations. MSI filenames
are IRQ identities, not RX queue IDs. Missing fields preserve status/errno;
discovery never rewrites routing. Whole-host `audit_irqs` and counter snapshots
are separately requested bounded operations, not part of CPU discovery.

Pure `plan_irqs` accepts explicit assignments, IRQ target CPUs and protected full
worker cores. It initially plans only positively mapped MSI/MSI-X vectors. Explicit
`apply_irq_change` checks detectable identity/baseline conflicts, writes one vector
once, and reads requested/effective routing once. Linux decides movability and
permission/online errors. No retries, automatic rollback, service management or
Drop writes occur. Errors after possible mutation retain an `IrqReceipt`, including
partial read-back. `recheck_irq` and conditional `restore_irq` are explicit.
Read-back is an observation at that time, not sustained isolation or atomic CAS.
`IrqApplyFailure` distinguishes precheck reads, identity changes, baseline
conflicts, write errors and read-back errors without parsing error strings.

`DiscoveryLimits` bounds explicitly requested scan records/file bytes. An optional
field exceeding a limit reports `UnavailableReason::LimitExceeded`; required
inputs fail rather than truncate. Linux's canonical output is parsed directly.
These bounds do not make filesystem/firmware calls real-time operations.

CPU pinning does not steer queues, move populated memory, or determine the fastest 
packet-processing placement.

## Examples

```text
cargo run --example preferred_cores -- amd
cargo run --example preferred_cores -- intel --msr
cargo run --example plan_workers -- topology 2
cargo run --example plan_workers -- amd 2 --pin
cargo run --example inspect_device -- /sys/class/net/IFACE/device IFACE
cargo run --example inspect_irqs -- IRQ
cargo run --example plan_irq -- /sys/class/net/IFACE/device IRQ TARGET_CPU
cargo run --example irq_counters -- 100 IRQ
```

Discovery and planning examples are read-only by default. `--pin` pins the example
thread; `plan_irq --apply` changes the selected IRQ and optional `--restore`
explicitly requests restoration. Default tests use fixtures for IRQ mutation.
Applications own explicit rebuilding and worker reconfiguration.

## Supported targets and costs

Linux only. Masks use `libc::cpu_set_t` with capacity `libc::CPU_SETSIZE`, which
varies with the target libc (commonly 1024 CPU IDs). Larger IDs fail construction;
a kernel affinity mask larger than the getter buffer returns Linux's `EINVAL`.
There is no silent truncation or automatic allocation/probing for larger systems.

`prefetch_read` is available on Linux x86_64. Padding is a fixed
alignment of at least 64 bytes, preserving greater inner-type alignment.
Cursor release/acquire operations support caller-owned publication protocols;
RMW reservation alone does not publish a future payload. Arithmetic wraps
explicitly, while signed sequence protocols must reset before exhaustion.

Every `WaitStrategy::wait_for` is explicitly blocking and can wait indefinitely.
Yielding strategies call the scheduler. For finite hot-loop work, poll existing
cursor loads within your application's budget. No per-poll counter or timeout
has been added to these helpers.

## Examples and validation

```text
cargo run --example pin_current_thread
cargo run --example pin_target_thread
cargo run --example reuse_mask
cargo run --example topology
cargo test --all-targets
cargo test --release --all-targets
cargo test --doc
```
