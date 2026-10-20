//! cargo run --example preferred_cores -- amd [--diagnostics] [--msr]
//! Policies: amd (cache only), amd-fallback, intel. No host configuration writes.
use cpu::performance::{PreferredCoreOptions, PriorityPolicy, discover_preferred_cores};
use std::error::Error;

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let policy = match args.next().as_deref() {
        Some("amd") => PriorityPolicy::AmdCachedOnly,
        Some("amd-fallback") => PriorityPolicy::AmdCachedThenCppc,
        Some("intel") => PriorityPolicy::IntelCppcThenHwp,
        _ => {
            eprintln!("usage: preferred_cores amd|amd-fallback|intel [--diagnostics] [--msr]");
            return Ok(());
        }
    };
    let mut options = PreferredCoreOptions::new(policy);
    for arg in args {
        match arg.as_str() {
            "--diagnostics" => options.diagnostics = true,
            "--msr" => options.read_msr = true,
            _ => return Err("unknown option".into()),
        }
    }
    let candidates = cpu::cpu_affinity(0)?;
    let hints = discover_preferred_cores(&candidates, &options)?;
    for row in hints.cpus() {
        println!("CPU {}: {:?}", row.cpu.get(), row.selected);
        if options.diagnostics {
            println!(
                "  cache={:?} CPPC={:?} normalized={:?} MSR={:?}",
                row.amd_cached, row.cppc, row.amd_normalized, row.msr
            );
        }
    }
    println!(
        "Advertised snapshot; stored scheduler priorities and workload speed were not measured."
    );
    Ok(())
}
