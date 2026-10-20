//! cargo run --example inspect_device -- /sys/class/net/IFACE/device [IFACE]
//! Read-only; optional interface argument explicitly requests queue steering.
use cpu::{
    DiscoveryLimits,
    device::{DeviceFields, InterfaceFields, discover_pci_device, inspect_interface},
};
use std::{error::Error, path::Path};

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let Some(path) = args.next() else {
        eprintln!("usage: inspect_device SYSFS_DEVICE_PATH [INTERFACE]");
        return Ok(());
    };
    let limits = DiscoveryLimits::default();
    let device = discover_pci_device(
        Path::new(&path),
        DeviceFields {
            numa: true,
            local_cpus: true,
            irqs: true,
        },
        limits,
    )?;
    println!("{:?}", device.identity());
    println!(
        "node={:?}; reported local CPUs={:?}",
        device.numa_node, device.local_cpus
    );
    println!(
        "vectors={:?}; legacy/first-MSI observation={:?}",
        device.vectors, device.legacy_irq
    );
    if let Some(interface) = args.next() {
        let steering = inspect_interface(
            &interface,
            InterfaceFields {
                rx: true,
                tx: true,
                threaded: true,
            },
            limits,
        )?;
        println!(
            "interface {} index {} threaded={:?}",
            steering.interface, steering.ifindex, steering.threaded
        );
        for queue in steering.rx() {
            println!(
                "RX {}: RPS={:?} RFS={:?}",
                queue.id, queue.cpus, queue.rfs_flow_count
            );
        }
        for queue in steering.tx() {
            println!(
                "TX {}: XPS CPUs={:?} XPS RX-queues={:?}",
                queue.id, queue.cpus, queue.rx_queues
            );
        }
    }
    println!("Queue/NAPI/IRQ associations were not inferred from vector order or names.");
    Ok(())
}
