//! cargo run --example irq_counters -- INTERVAL_MS IRQ [IRQ...]
//! The example explicitly sleeps; the library performs only requested captures.
//! Counts are arrivals, not CPU execution time or proof of isolation.
use cpu::{
    DiscoveryLimits,
    irq::{CounterOptions, diff_irq_counters, read_irq_counters},
};
use std::{error::Error, time::Duration};

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let Some(interval) = args.next() else {
        eprintln!("usage: irq_counters INTERVAL_MS IRQ [IRQ...]");
        return Ok(());
    };
    let interval: u64 = interval.parse()?;
    let ids = args
        .map(|arg| arg.parse())
        .collect::<Result<Vec<u32>, _>>()?;
    if ids.is_empty() {
        return Err("at least one explicit IRQ is required".into());
    }
    let options = CounterOptions {
        irqs: &ids,
        summaries: false,
        softirqs: false,
    };
    let before = read_irq_counters(&options, DiscoveryLimits::default())?;
    std::thread::sleep(Duration::from_millis(interval));
    let after = read_irq_counters(&options, DiscoveryLimits::default())?;
    let report = diff_irq_counters(&before, &after)?;
    println!(
        "capture starts {:?} apart; CPU columns {:?}",
        report.elapsed, before.interrupts.cpus
    );
    for row in &report.rows {
        println!("{:?}: {:?} {:?}", row.id, row.state, row.counts);
    }
    Ok(())
}
