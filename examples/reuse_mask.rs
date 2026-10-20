use cpu::{AffinityMask, cpu_affinity_mask, set_cpu_affinity_mask};
use std::io;

fn main() -> io::Result<()> {
    let mut original = AffinityMask::new();
    cpu_affinity_mask(0, &mut original)?;
    let cpu = original.iter().next().unwrap();
    let mut selected = AffinityMask::new();
    selected.insert(cpu);
    set_cpu_affinity_mask(0, &selected)?;
    // Reapplying this borrowed mask performs no construction or heap allocation.
    set_cpu_affinity_mask(0, &selected)?;
    let mut effective = AffinityMask::new();
    cpu_affinity_mask(0, &mut effective)?;
    println!("effective mask: {effective:?}");
    set_cpu_affinity_mask(0, &original)
}
