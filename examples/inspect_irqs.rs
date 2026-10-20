//! cargo run --example inspect_irqs -- IRQ [IRQ...]
//! Read-only targeted discovery; no whole-host scan or traffic generation.
use cpu::{
    DiscoveryLimits,
    irq::{IrqFields, discover_irqs},
};
use std::error::Error;

fn main() -> Result<(), Box<dyn Error>> {
    let ids = std::env::args()
        .skip(1)
        .map(|arg| arg.parse())
        .collect::<Result<Vec<u32>, _>>()?;
    if ids.is_empty() {
        eprintln!("usage: inspect_irqs IRQ [IRQ...]");
        return Ok(());
    }
    let snapshot = discover_irqs(
        &ids,
        IrqFields {
            effective: true,
            hint: true,
            node: true,
            actions: true,
        },
        DiscoveryLimits::default(),
    )?;
    for row in snapshot.irqs() {
        println!(
            "IRQ {}: requested={:?}, effective={:?}, hint={:?}, node={:?}, actions={:?}",
            row.irq, row.requested, row.effective, row.hint, row.node, row.actions
        );
    }
    Ok(())
}
