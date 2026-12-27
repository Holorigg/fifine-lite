//! User-initiated A9 button observations. No output, feature or control requests.
use std::{
    fmt::Write,
    time::{Duration, Instant},
};

fn eligible(vid: u16, pid: u16, _interface: i32, page: u16, usage: u16) -> bool {
    vid == 0x3142 && pid == 0x01a9 && (matches!((page, usage), (0x0b, 5) | (0x0c, 1)) || page >= 0xff00)
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" ")
}

const PHASES: [(&str, &str); 5] = [
    ("idle", "Wait"),
    ("mute", "Press mute"),
    ("pattern", "Switch pickup pattern"),
    ("lighting", "Tap lighting if present"),
    ("idle", "Wait"),
];

fn differences(previous: &[u8], current: &[u8]) -> String {
    if previous.len() != current.len() {
        return "length changed".into();
    }
    let changes = previous
        .iter()
        .zip(current)
        .enumerate()
        .filter(|(_, (a, b))| a != b)
        .map(|(i, (a, b))| format!("[{i}] {a:02X}>{b:02X}"))
        .collect::<Vec<_>>();
    if changes.is_empty() {
        "unchanged".into()
    } else {
        changes.join(", ")
    }
}

/// Passive telephony, consumer and vendor HID input. Never open audio.
pub fn observe(mut prompt: impl FnMut(String)) -> String {
    let mut out = String::from("\n[A9 3142:01A9 passive input]\n");
    let Ok(api) = hidapi::HidApi::new() else {
        return out + "HID enumeration failed\n";
    };
    let mut paths = std::collections::HashSet::new();
    let mut sources = Vec::new();
    for dev in api.device_list().filter(|d| {
        eligible(
            d.vendor_id(),
            d.product_id(),
            d.interface_number(),
            d.usage_page(),
            d.usage(),
        )
    }) {
        if !paths.insert(dev.path().to_owned()) {
            continue;
        }
        let id = paths.len();
        let _ = writeln!(
            out,
            "Source {id}: interface={} {:04X}:{:04X}",
            dev.interface_number(),
            dev.usage_page(),
            dev.usage()
        );
        match api.open_path(dev.path()) {
            Ok(hid) => {
                let mut buf = [0u8; 4096];
                match hid.get_report_descriptor(&mut buf) {
                    Ok(n) if (1..=buf.len()).contains(&n) => {
                        let source = if cfg!(windows) {
                            "Windows reconstruction"
                        } else {
                            "hidapi"
                        };
                        let _ = writeln!(out, "Report descriptor ({source}, {n} bytes): {}", hex(&buf[..n]));
                    }
                    _ => out.push_str("Report descriptor unavailable via hidapi\n"),
                }
                sources.push((id, hid));
            }
            Err(_) => out.push_str("Could not open this collection\n"),
        }
    }
    if sources.is_empty() {
        return out + "No matching A9 input source available\n";
    }
    let mut skipped = 0;
    let start = Instant::now();
    let mut last_second = None;
    let mut previous = std::collections::BTreeMap::<(usize, u8), Vec<u8>>::new();
    let mut count = 0;
    let mut packet = [0u8; 1024];
    while start.elapsed() < Duration::from_secs(15) && !sources.is_empty() {
        let second = start.elapsed().as_secs().min(14);
        if last_second != Some(second) {
            last_second = Some(second);
            let (phase, instruction) = PHASES[second as usize / 3];
            if second.is_multiple_of(3) {
                let _ = writeln!(out, "+{} ms prompt: {phase}", start.elapsed().as_millis());
            }
            prompt(format!(
                "{} / 5   {}   ({} s)",
                second / 3 + 1,
                instruction,
                3 - second % 3
            ));
        }
        sources.retain(|(id, hid)| match hid.read_timeout(&mut packet, 20) {
            Ok(0) => true,
            Ok(n) if n <= packet.len() => {
                count += 1;
                if previous.get(&(*id, packet[0])).is_some_and(|p| p == &packet[..n]) || out.len() > 512 * 1024 {
                    skipped += 1;
                    return true;
                }
                let _ = writeln!(
                    out,
                    "+{} ms source={id} bytes={n}: {}",
                    start.elapsed().as_millis(),
                    hex(&packet[..n])
                );
                if let Some(old) = previous.insert((*id, packet[0]), packet[..n].to_vec()) {
                    let _ = writeln!(out, "  Delta: {}", differences(&old, &packet[..n]));
                }
                true
            }
            _ => {
                let _ = writeln!(out, "Source {id}: input read stopped");
                false
            }
        });
    }
    let _ = writeln!(
        out,
        "{count} reports in {} ms, {skipped} duplicates or excess packets omitted.",
        start.elapsed().as_millis()
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn trace_delta_includes_id_in_offsets() {
        assert_eq!(differences(&[1, 0, 0], &[1, 0, 4]), "[2] 00>04");
        assert_eq!(differences(&[2], &[2, 0]), "length changed");
        assert_eq!(differences(&[1, 0], &[1, 0]), "unchanged");
    }

    #[test]
    fn only_known_collections() {
        assert!(eligible(0x3142, 0x01a9, 4, 0xff00, 0x55aa));
        assert!(eligible(0x3142, 0x01a9, -1, 12, 1));
        assert!(eligible(0x3142, 0x01a9, 3, 11, 5));
        assert!(eligible(0x3142, 0x01a9, 3, 12, 1));
        for (vid, pid, mi, page, usage) in [
            (0x3142, 0x02a9, 3, 12, 1),
            (0x3142, 0x01a9, 4, 1, 2),
            (0x3142, 0x01a9, 3, 1, 6),
            (0x1234, 0x01a9, 3, 12, 1),
        ] {
            assert!(!eligible(vid, pid, mi, page, usage));
        }
    }
}
