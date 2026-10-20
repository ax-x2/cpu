use cpu::{AffinityMask, cpu_affinity_mask, current_thread_id, set_cpu_affinity};
use std::io;

fn main() -> io::Result<()> {
    let mut allowed = AffinityMask::new();
    cpu_affinity_mask(0, &mut allowed)?;
    let cpu = allowed
        .iter()
        .next()
        .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
    set_cpu_affinity(0, &[cpu])?;
    println!(
        "pinned current thread {} to CPU {}",
        current_thread_id(),
        cpu.get()
    );
    Ok(())
}
