//! cargo run --example plan_workers -- topology|amd|intel [COUNT] [--pin]
//! Optional: --device /sys/class/net/IFACE/device (strict known NUMA locality).
//! Defaults: read-only topology plan for two cooperating physical cores.
use cpu::{
    AffinityMask,
    performance::{PreferredCoreOptions, PriorityPolicy, discover_preferred_cores},
    placement::{MissingHintPolicy, NumaConstraint, PlanRequest, plan_workers},
};
use std::{error::Error, path::PathBuf};

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap_or_else(|| "topology".into());
    let policy = match mode.as_str() {
        "topology" | "amd" => PriorityPolicy::AmdCachedOnly,
        "intel" => PriorityPolicy::IntelCppcThenHwp,
        _ => return Err("expected topology, amd or intel".into()),
    };
    let mut count = 2;
    let mut pin = false;
    let mut device: Option<PathBuf> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--pin" => pin = true,
            "--device" => device = Some(args.next().ok_or("missing device path")?.into()),
            _ => count = arg.parse()?,
        }
    }
    // Capture once before narrowing the example thread.
    let candidates = cpu::cpu_affinity(0)?;
    let topology = cpu::discover_topology(&candidates)?;
    // Topology-only selection needs no performance files at all.
    let hints = discover_preferred_cores(
        if mode == "topology" { &[] } else { &candidates },
        &PreferredCoreOptions::new(policy),
    )?;
    let empty = AffinityMask::new();
    let mut request = PlanRequest::new(count, &candidates, &empty);
    if mode == "topology" {
        request.hints = MissingHintPolicy::TopologyOnly;
    }
    if let Some(device) = device {
        request.numa = NumaConstraint::Device(cpu::device::device_numa_node(&device)?);
    }
    let plan = plan_workers(&topology, &hints, &request)?;
    for (role, binding) in plan.bindings().iter().enumerate() {
        println!(
            "role {role}: CPU {}, core {:?}, NUMA {:?}, hint {:?}, LLC {:?}",
            binding.cpu().get(),
            binding.core_cpus(),
            binding.numa_node_id(),
            binding.hint(),
            binding.llc_cpus()
        );
    }
    println!(
        "protected physical cores: {:?}; ranked={}",
        plan.reserved_cores(),
        plan.is_ranked()
    );
    if pin {
        cpu::set_cpu_affinity_mask(0, plan.bindings()[0].mask())?;
        println!("pinned this example thread to role 0");
    }
    Ok(())
}
