//! Diagnostic: opens the detected FIFINE microphone's capture and prints the peak level.
use fifine_lite::{
    device::{WriteCommand, spawn_device},
    level::{Consumer, LevelMonitor},
};
use std::{thread, time::Duration};

fn main() {
    let level = LevelMonitor::spawn();
    let (writer, worker) = spawn_device(level.clone(), |_| {});
    level.set_wanted(Consumer::Meter, true);
    for _ in 0..12 {
        thread::sleep(Duration::from_millis(250));
        println!("capturing={} peak={:.1} dBFS", level.capturing(), level.peak_db());
    }
    level.set_wanted(Consumer::Meter, false);
    thread::sleep(Duration::from_millis(300));
    println!("after release: capturing={}", level.capturing());
    let _ = writer.send(WriteCommand::Quit(None));
    let _ = worker.join();
}
