//! Run this binary separately if adding tests: measurement is scoped to one thread.
use cpu::{
    AffinityMask, BackoffWait, BusySpinWait, CachePadded, Cursor, SpinLoopHintWait, WaitStrategy,
    YieldingWait,
};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    hint::black_box,
};

struct CountingAllocator;
thread_local! {
    static ENABLED: Cell<bool> = const { Cell::new(false) };
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

fn record_allocation() {
    if ENABLED.try_with(Cell::get).unwrap_or(false) {
        let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
    }
}

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_allocation();
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record_allocation();
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record_allocation();
        unsafe { System.realloc(ptr, layout, size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn assert_no_allocations<T>(operation: impl FnOnce() -> T) -> T {
    ALLOCATIONS.set(0);
    ENABLED.set(true);
    let output = operation();
    ENABLED.set(false);
    assert_eq!(ALLOCATIONS.get(), 0);
    output
}

#[test]
fn affinity_queries_and_coordination_use_no_heap_in_the_measured_paths() {
    // Changing affinity in this disposable worker does not affect the harness.
    std::thread::spawn(|| {
        let allowed = cpu::cpu_affinity(0).unwrap();
        let topology = cpu::discover_topology(&allowed).unwrap();
        let hints = cpu::performance::discover_preferred_cores(
            &allowed,
            &cpu::performance::PreferredCoreOptions::new(
                cpu::performance::PriorityPolicy::AmdCachedOnly,
            ),
        )
        .unwrap();
        let raw = cpu::performance::discover_cpu_performance(
            &allowed,
            cpu::performance::CpuPerformanceSource::CpuCapacity,
        )
        .unwrap();
        let no_reservations = AffinityMask::new();
        let mut request = cpu::placement::PlanRequest::new(1, &allowed, &no_reservations);
        request.hints = cpu::placement::MissingHintPolicy::TopologyOnly;
        // Scope this portable test to one explicitly anchored package.
        request.package_anchor = Some(allowed[0]);
        let plan = cpu::placement::plan_workers(&topology, &hints, &request).unwrap();
        let irq_snapshot = cpu::irq::discover_irqs(
            &[u32::MAX],
            cpu::irq::IrqFields::default(),
            cpu::DiscoveryLimits::default(),
        )
        .unwrap();
        let fixture = tempfile::tempdir().unwrap();
        let device_path = fixture.path().join("0000:01:00.0");
        std::fs::create_dir_all(device_path.join("msi_irqs")).unwrap();
        for (field, value) in [
            ("vendor", "0x1234"),
            ("device", "0x5678"),
            ("numa_node", "-1"),
            ("local_cpulist", "0"),
            ("msi_irqs/11", "msix"),
        ] {
            std::fs::write(device_path.join(field), value).unwrap();
        }
        let device = cpu::device::discover_pci_device(
            &device_path,
            cpu::device::DeviceFields {
                numa: true,
                local_cpus: true,
                irqs: true,
            },
            cpu::DiscoveryLimits::default(),
        )
        .unwrap();
        let selected = [allowed[0], allowed[0]];
        let mut mask = AffinityMask::new();
        mask.insert(allowed[0]);
        let mut output = AffinityMask::new();

        assert_no_allocations(|| cpu::set_cpu_affinity(0, &selected)).unwrap();
        assert_no_allocations(|| cpu::set_cpu_affinity_mask(0, &mask)).unwrap();
        assert_no_allocations(|| cpu::cpu_affinity_mask(0, &mut output)).unwrap();
        assert_no_allocations(|| black_box(output.iter().map(cpu::CpuId::get).sum::<usize>()));
        assert_eq!(
            assert_no_allocations(|| cpu::set_cpu_affinity(0, &[]))
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EINVAL)
        );
        assert_eq!(
            assert_no_allocations(|| cpu::set_cpu_affinity(-1, &selected))
                .unwrap_err()
                .raw_os_error(),
            Some(libc::ESRCH)
        );

        assert_no_allocations(|| {
            black_box(hints.policy());
            for row in hints.cpus() {
                black_box(hints.priority(row.cpu));
                black_box(row.selected);
                black_box(row.cppc.value());
            }
            black_box(raw.source());
            black_box(raw.values());
            black_box(irq_snapshot.irqs());
            black_box(irq_snapshot.irq(999));
            for row in irq_snapshot.irqs() {
                black_box(row.requested.value());
                black_box(row.effective.value());
            }
            black_box(device.identity().path());
            black_box(device.identity().bdf());
            black_box(device.identity().vendor());
            black_box(device.identity().device());
            black_box(device.identity().driver());
            black_box(device.numa_node.value());
            black_box(device.local_cpus.value());
            black_box(device.vectors.value());
            black_box(plan.is_ranked());
            black_box(plan.reserved_cores());
            for binding in plan.bindings() {
                black_box(binding.cpu());
                black_box(binding.mask());
                black_box(binding.core_cpus());
                black_box(binding.hint());
                black_box(binding.numa_node_id());
                black_box(binding.llc_cpus());
                black_box(binding.mask().contains(binding.cpu()));
            }
            for &id in &allowed {
                let record = topology.cpu(black_box(id)).unwrap();
                black_box(record.cpu_id());
                black_box(record.core_cpus());
                black_box(record.package_cpus());
                black_box(record.die_cpus());
                black_box(record.numa_node_id());
                black_box(topology.data_llc(id));
                for cache in topology.caches_for(id).unwrap() {
                    black_box((
                        cache.id(),
                        cache.level(),
                        cache.cache_type(),
                        cache.shared_cpus(),
                        cache.size_bytes(),
                    ));
                }
            }
            black_box(topology.physical_core_count());
            black_box(topology.cpus());
            black_box(topology.caches());
            for node in topology.numa_nodes() {
                black_box(topology.numa_node(node.id()));
                black_box(node.cpus());
                for (id, _) in node.distances() {
                    black_box(node.distance_to(id));
                }
            }
            let cursor = Cursor::new();
            cursor.set(1);
            cursor.increment();
            cursor.add(1);
            black_box(cursor.value());
            black_box(cursor.value_relaxed());
            let _ = black_box(cursor.compare_exchange(3, 4));
            let _ = black_box(cursor.compare_exchange_weak(4, 5));
            let sequence = cursor.as_atomic();
            black_box(BusySpinWait.wait_for(0, sequence));
            black_box(SpinLoopHintWait.wait_for(0, sequence));
            black_box(YieldingWait::default().wait_for(0, sequence));
            black_box(BackoffWait::default().wait_for(0, sequence));
            black_box(CachePadded::new(1u64));
            cpu::fence_acquire();
            cpu::fence_release();
            cpu::fence_acq_rel();
            cpu::cpu_pause();
            #[cfg(target_arch = "x86_64")]
            unsafe {
                cpu::prefetch_read(&selected as *const _)
            };
        });
    })
    .join()
    .unwrap();
}
