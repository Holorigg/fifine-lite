//! Diagnostic: lists the recognized FIFINE devices that are plugged in and prints
//! what the first one reports.
use fifine_lite::{
    device::{DeviceEvent, WriteCommand, spawn_device},
    level::LevelMonitor,
};
use std::{sync::mpsc, time::Duration};

fn main() {
    let (events, received) = mpsc::channel();
    let (commands, thread) = spawn_device(LevelMonitor::spawn(), move |event| {
        let _ = events.send(event);
    });
    let mut reports = 0;
    let mut boom_arm = false;
    while let Ok(event) = received.recv_timeout(Duration::from_secs(5)) {
        match event {
            DeviceEvent::Devices(devices) => {
                for device in devices {
                    println!("found {} ({})", device.profile.name, device.key);
                }
            }
            DeviceEvent::Connected(device) => {
                boom_arm = device.profile.is_boom_arm() || device.profile.is_am8();
                if let Some([a,b,c]) = device.b5 { println!("B5 {a}.{b}.{c}"); }
                println!("connected to {}", device.profile.name);
            }
            DeviceEvent::Unsupported(device) => {
                println!("{} detected, lighting unavailable (B5 {:?})", device.profile.name, device.b5);
                break;
            }
            DeviceEvent::Dsp(_, _) => {}
            DeviceEvent::State(state) => {
                if boom_arm {
                    println!("lighting only");
                    break;
                }
                println!("{state:?}");
                reports += 1;
                if reports == 2 {
                    break;
                }
            }
            DeviceEvent::Disconnected(problem) | DeviceEvent::Rejected(problem) => eprintln!("{problem:?}"),
        }
    }
    let _ = commands.send(WriteCommand::Quit(None));
    let _ = thread.join();
}
