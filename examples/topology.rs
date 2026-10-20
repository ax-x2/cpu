use cpu::{cpu_affinity, discover_topology};
use std::io;

fn main() -> io::Result<()> {
    let allowed = cpu_affinity(0)?;
    let topology = discover_topology(&allowed)?;
    println!(
        "{} selected logical CPUs on {} physical cores",
        topology.cpus().len(),
        topology.physical_core_count()
    );
    for record in topology.cpus() {
        let cpu = record.cpu_id();
        println!(
            "CPU {}: core {:?}, package {:?}, die {:?}, NUMA {:?}",
            cpu.get(),
            record.core_cpus(),
            record.package_cpus(),
            record.die_cpus(),
            record.numa_node_id()
        );
        for cache in topology.caches_for(cpu).unwrap() {
            println!(
                "  L{} {:?}: id {:?}, bytes {:?}, shared {:?}",
                cache.level(),
                cache.cache_type(),
                cache.id(),
                cache.size_bytes(),
                cache.shared_cpus()
            );
        }
        println!(
            "  data LLC: {:?}",
            topology
                .data_llc(cpu)
                .map(|cache| (cache.level(), cache.id()))
        );
    }
    for node in topology.numa_nodes() {
        println!(
            "node {}: CPUs {:?}, distances {:?}",
            node.id(),
            node.cpus(),
            node.distances().collect::<Vec<_>>()
        );
    }
    Ok(())
}
