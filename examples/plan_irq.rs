//! cargo run --example plan_irq -- DEVICE_PATH IRQ TARGET_CPU [--apply] [--restore]
//! Default prints one plan only. --apply changes ONE host IRQ; --restore
//! explicitly requests restoration afterwards. No privilege escalation or retry.
use cpu::{
    AffinityMask, CpuId, DiscoveryLimits,
    device::{DeviceFields, discover_pci_device},
    irq::{
        IrqAssignment, IrqFields, IrqPlanRequest, apply_irq_change, discover_irqs, plan_irqs,
        restore_irq,
    },
};
use std::{error::Error, path::Path};

fn main() -> Result<(), Box<dyn Error>> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if args.len() < 3 {
        eprintln!("usage: plan_irq DEVICE_PATH IRQ TARGET_CPU [--apply] [--restore]");
        return Ok(());
    }
    let irq = args[1].parse()?;
    let target = CpuId::new(args[2].parse()?)?;
    let mut apply = false;
    let mut restore = false;
    for flag in &args[3..] {
        match flag.as_str() {
            "--apply" => apply = true,
            "--restore" => restore = true,
            _ => return Err("unknown option".into()),
        }
    }
    if restore && !apply {
        return Err("--restore requires --apply".into());
    }
    let limits = DiscoveryLimits::default();
    let device = discover_pci_device(
        Path::new(&args[0]),
        DeviceFields {
            irqs: true,
            ..DeviceFields::default()
        },
        limits,
    )?;
    let irqs = discover_irqs(
        &[irq],
        IrqFields {
            effective: true,
            actions: true,
            ..IrqFields::default()
        },
        limits,
    )?;
    // This minimal example has no worker group. In an application, pass its
    // PlacementPlan::reserved_cores() here to protect ALL worker SMT siblings.
    let protected = AffinityMask::new();
    let mut targets = AffinityMask::new();
    targets.insert(target);
    let assignments = [IrqAssignment { irq, target }];
    let plan = plan_irqs(
        &device,
        &irqs,
        &IrqPlanRequest {
            assignments: &assignments,
            targets: &targets,
            protected_cores: &protected,
        },
    )?;
    let change = &plan.changes()[0];
    println!(
        "{} IRQ {}: {:?} -> {:?}",
        change.device().bdf(),
        change.irq(),
        change.original_requested(),
        change.target()
    );
    if apply {
        let receipt = match apply_irq_change(change) {
            Ok(receipt) => receipt,
            Err(error) => {
                eprintln!("write/read-back error and retained receipt: {error:?}");
                return Err(error.into());
            }
        };
        println!(
            "write={:?}, read-back={:?}",
            receipt.write, receipt.verification
        );
        if restore {
            match restore_irq(&receipt) {
                Ok(restored) => {
                    println!("restored requested baseline: {:?}", restored.verification)
                }
                Err(error) => {
                    eprintln!("restore error and retained receipt: {error:?}");
                    return Err(error.into());
                }
            }
        }
    }
    Ok(())
}
