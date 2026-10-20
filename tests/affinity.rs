use cpu::{
    AffinityMask, cpu_affinity, cpu_affinity_mask, current_thread_id, set_cpu_affinity,
    set_cpu_affinity_mask,
};
use std::{io, sync::mpsc, thread};

#[test]
fn slice_and_prepared_masks_round_trip_on_disposable_worker() {
    let allowed = cpu_affinity(0).unwrap();
    thread::spawn(move || -> io::Result<()> {
        let first = allowed[0];
        set_cpu_affinity(0, &[first, first])?;
        assert_eq!(cpu_affinity(0)?, [first]);
        assert_eq!(cpu_affinity(current_thread_id())?, [first]);

        let chosen = &allowed[..allowed.len().min(2)];
        let mut mask = AffinityMask::new();
        for &cpu in chosen {
            mask.insert(cpu);
        }
        set_cpu_affinity_mask(0, &mask)?;
        assert_eq!(mask.iter().collect::<Vec<_>>(), chosen);

        // Refill a mask containing stale high bits: successful libc queries must
        // clear unused output, including any tail beyond the kernel mask size.
        let mut queried = AffinityMask::new();
        for id in 0..libc::CPU_SETSIZE as usize {
            queried.insert(cpu::CpuId::new(id)?);
        }
        cpu_affinity_mask(0, &mut queried)?;
        assert_eq!(queried.iter().collect::<Vec<_>>(), chosen);
        assert_eq!(cpu_affinity(0)?, chosen);
        assert_eq!(
            set_cpu_affinity(0, &[]).unwrap_err().raw_os_error(),
            Some(libc::EINVAL)
        );
        assert_eq!(cpu_affinity(0)?, chosen);
        Ok(())
    })
    .join()
    .unwrap()
    .unwrap();
}

#[test]
fn remote_thread_lifetime_is_held_until_affinity_is_queried() {
    let cpu = cpu_affinity(0).unwrap()[0];
    let (tid_sender, tid_receiver) = mpsc::sync_channel(1);
    let (release_sender, release_receiver) = mpsc::sync_channel::<()>(1);
    let worker = thread::spawn(move || {
        tid_sender.send(current_thread_id()).unwrap();
        let _ = release_receiver.recv();
    });
    let tid = tid_receiver.recv().unwrap();
    assert_ne!(tid, current_thread_id());
    let outcome = (|| -> io::Result<()> {
        set_cpu_affinity(tid, &[cpu])?;
        assert_eq!(cpu_affinity(tid)?, [cpu]);
        Ok(())
    })();
    drop(release_sender);
    worker.join().unwrap();
    outcome.unwrap();
}

#[test]
fn kernel_errors_are_preserved() {
    let cpu = cpu_affinity(0).unwrap()[0];
    let mut mask = AffinityMask::new();
    mask.insert(cpu);
    assert_eq!(
        set_cpu_affinity_mask(-1, &mask).unwrap_err().raw_os_error(),
        Some(libc::ESRCH)
    );
    assert_eq!(
        set_cpu_affinity(-1, &[cpu]).unwrap_err().raw_os_error(),
        Some(libc::ESRCH)
    );
    assert_eq!(
        cpu_affinity_mask(-1, &mut mask).unwrap_err().raw_os_error(),
        Some(libc::ESRCH)
    );
}

#[test]
fn live_topology_covers_selected_and_online_cpus() {
    for cpus in [cpu_affinity(0).unwrap(), cpu::online_cpus().unwrap()] {
        assert!(cpus.windows(2).all(|pair| pair[0] < pair[1]));
        let topology = cpu::discover_topology(&cpus).unwrap();
        assert!(
            topology
                .cpus()
                .iter()
                .map(cpu::CpuTopology::cpu_id)
                .eq(cpus.iter().copied())
        );
        for cpu in &cpus {
            let record = topology.cpu(*cpu).unwrap();
            assert!(record.core_cpus().contains(cpu));
            assert!(record.package_cpus().contains(cpu));
        }
    }
}
