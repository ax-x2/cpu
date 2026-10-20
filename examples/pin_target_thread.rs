use cpu::{cpu_affinity, current_thread_id, set_cpu_affinity};
use std::{io, sync::mpsc, thread};

fn main() -> io::Result<()> {
    let allowed = cpu_affinity(0)?;
    let cpu = allowed[0];
    let (tid_sender, tid_receiver) = mpsc::sync_channel(1);
    let (release_sender, release_receiver) = mpsc::sync_channel::<()>(1);
    let worker = thread::spawn(move || {
        tid_sender.send(current_thread_id()).unwrap();
        let _ = release_receiver.recv();
    });
    let tid = tid_receiver.recv().unwrap();
    let result = set_cpu_affinity(tid, &[cpu]);
    // Release and join on success or error, keeping the TID alive during pinning.
    drop(release_sender);
    worker.join().unwrap();
    result?;
    println!("pinned target thread {tid} to CPU {}", cpu.get());
    Ok(())
}
