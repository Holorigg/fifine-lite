//! Deterministic, strictly-English diagnostic report formatter and technical card builder.
//!
//! Preview, clipboard copy, and file save all use [`format_report`] so the exported
//! text is guaranteed identical across every output channel.
use crate::device::{B5ProbeOutcome, ExchangeStage, OpenOutcome};
use crate::diagnostics::{
    DeviceStatusKind, DiagnosticsMode, DiagnosticsReport, HidInterfaceDiagnostic,
    LinuxUdevSummary, UsbDeviceDiagnostic,
};
use crate::profile::ProfileMatch;
use std::fmt::Write;

/// Read-only technical summary for the connected device page.
/// Keeps `bcd_device` (USB release) strictly separate from firmware version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceTechnicalCard {
    pub model_name: String,
    pub product_id_hex: String,
    pub usb_release_bcd: String,
    pub firmware_version: String,
    pub available_features: Vec<&'static str>,
}

/// Builds the strictly-English technical card for a detected device.
/// Never substitutes `bcdDevice` for the firmware version.
pub fn technical_card_for_device(device: &UsbDeviceDiagnostic) -> DeviceTechnicalCard {
    let model_name = match device.profile_match {
        ProfileMatch::Exact(profile) => profile.name.to_owned(),
        ProfileMatch::Alias(profile) => format!("{} (unconfirmed revision)", profile.name),
        ProfileMatch::Unknown => "Unknown FIFINE device".to_owned(),
    };
    let usb_release_bcd = format_bcd_device(device.bcd_device);
    let firmware_version = match device.exchange.b5 {
        B5ProbeOutcome::Verified { version: [a, b, c], .. }
        | B5ProbeOutcome::UnsupportedVersion { version: [a, b, c], .. }
        | B5ProbeOutcome::UnverifiedBuild { version: [a, b, c], .. } => format!("B5 {a}.{b}.{c}"),
        B5ProbeOutcome::NotTested => "unknown".to_owned(),
        _ => "unknown (probe failed)".to_owned(),
    };

    let mut features = Vec::new();
    if let Some(profile) = device.profile() {
        if !device.profile_match.is_confirmed_revision() {
            features.push("Diagnostics only");
        } else if profile.is_am8() {
            if device.exchange.b5.version().is_some() {
                features.push("DSP inspection in Studio on MI_04");
            }
            if device.exchange.b5.lighting_allowed() {
                features.push("RGB lighting");
            } else if device.status == DeviceStatusKind::ControlNodeMissing {
                features.push("RGB control interface unavailable");
            } else {
                features.push("RGB lighting unavailable on this firmware");
            }
        } else {
            if profile.leds > 0 {
                features.push("RGB lighting");
            }
            if profile.patterns > 0 {
                features.push("Built-in lighting effects");
            }
            if profile.codes.mute.is_some() {
                features.push("Mute");
            }
            if profile.codes.input_volume.is_some() {
                features.push("Input volume");
            }
            if profile.codes.headphone_volume.is_some() {
                features.push("Headphone volume");
            }
            if profile.codes.monitor_mix.is_some() {
                features.push("Monitor mix");
            }
            if profile.codes.noise.is_some() {
                features.push("Noise suppression");
            }
            if profile.codes.voice.is_some() {
                features.push("Voice effects");
            }
            if profile.codes.pickup.is_some() {
                features.push("Pickup pattern");
            }
            if profile.has_eq {
                features.push("Equalizer");
            }
            if profile.has_reset {
                features.push("Factory reset");
            }
        }
    }
    if features.is_empty() {
        features.push("None");
    }

    DeviceTechnicalCard {
        model_name,
        product_id_hex: format!("{:04X}", device.product_id),
        usb_release_bcd,
        firmware_version,
        available_features: features,
    }
}

/// Formats a [`DiagnosticsReport`] into the canonical English INI-style plain text.
pub fn format_report(report: &DiagnosticsReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "FIFINE Lite Diagnostics");
    let _ = writeln!(out, "App: {}", report.system.app_version);
    let _ = writeln!(out, "Mode: {}", report.mode.as_english());
    if let Some(distro) = &report.system.linux_distro {
        let _ = writeln!(out, "OS: {distro} {}", report.system.arch);
    } else {
        let _ = writeln!(out, "OS: {} {}", report.system.os_name, report.system.arch);
    }
    if let Some(kernel) = &report.system.linux_kernel {
        let _ = writeln!(out, "Kernel: {kernel}");
    }
    if let Some(session) = &report.system.session_type {
        let _ = writeln!(out, "Session: {session}");
    }
    if let Some(install) = report.system.linux_install_kind {
        let _ = writeln!(out, "Package: {}", install.as_english());
    }
    if !report.hidapi_available {
        let reason = report
            .hidapi_error
            .map_or("unknown", |category| category.as_english());
        let _ = writeln!(out, "HIDAPI: unavailable ({reason})");
    }

    if let Some(udev) = &report.linux_udev {
        write_linux_udev_section(&mut out, udev);
    }

    if report.devices.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "[USB Devices]");
        let _ = writeln!(out, "Found: none (VID 3142)");
        return out;
    }

    let include_b5_build = report.mode == DiagnosticsMode::Extended;
    for device in &report.devices {
        write_device_section(&mut out, device, include_b5_build);
    }

    out
}

fn write_linux_udev_section(out: &mut String, udev: &LinuxUdevSummary) {
    let _ = writeln!(out);
    let _ = writeln!(out, "[Linux udev]");
    let _ = writeln!(
        out,
        "Package rule (/usr/lib/udev/rules.d): {}",
        if !udev.usr_lib_dir_checked {
            "unknown"
        } else if udev.package_rule_present {
            "present"
        } else {
            "missing"
        }
    );
    let _ = writeln!(
        out,
        "Manual override (/etc/udev/rules.d): {}",
        if !udev.etc_dir_checked {
            "unknown"
        } else if udev.shadowed_by_etc_rule {
            "overrides package rule"
        } else if udev
            .rules
            .iter()
            .any(|rule| rule.scope == crate::diagnostics::UdevRuleScope::EtcRulesD)
        {
            "present"
        } else {
            "none"
        }
    );
    if udev.rules.is_empty() {
        let _ = writeln!(out, "FIFINE rules: none found");
    } else {
        for (idx, rule) in udev.rules.iter().enumerate() {
            let name = rule.known_rule_name.unwrap_or("custom rule");
            let mut flags = Vec::new();
            if rule.covers_detected_pids {
                flags.push("covers detected PID");
            } else {
                flags.push("does not cover detected PID");
            }
            if rule.am8_usb_uaccess {
                flags.push("AM8 USB device uaccess");
            }
            if rule.grants_uaccess {
                flags.push("uaccess");
            }
            if rule.grants_mode_or_group {
                flags.push("mode/group");
            }
            if rule.shadows_package_rule {
                flags.push("shadows package rule");
            }
            let _ = writeln!(
                out,
                "Rule {}: {} ({}) [{}]",
                idx + 1,
                rule.scope.as_english(),
                name,
                flags.join(", ")
            );
        }
    }
    if let Some(hint) = &udev.hint {
        let _ = writeln!(out, "Hint: {hint}");
    }
}

fn write_device_section(out: &mut String, device: &UsbDeviceDiagnostic, include_b5_build: bool) {
    let _ = writeln!(out);
    let _ = writeln!(out, "[USB Device {}]", device.temp_index);
    let _ = writeln!(
        out,
        "VID:PID: {:04X}:{:04X}",
        device.vendor_id, device.product_id
    );
    let _ = writeln!(out, "USB release: {}", format_bcd_device(device.bcd_device));
    let _ = writeln!(
        out,
        "Manufacturer: {}",
        device.manufacturer.as_deref().unwrap_or("unknown")
    );
    let _ = writeln!(
        out,
        "Product: {}",
        device.product.as_deref().unwrap_or("unknown")
    );
    let _ = writeln!(out, "Profile: {}", format_profile_match(device.profile_match));
    let _ = writeln!(out, "Audio input: {}", device.audio_input.as_report_str());
    let _ = writeln!(out, "Status: {}", device.status.as_english());

    if !device.usb_interfaces.is_empty() {
        let interfaces: Vec<String> = device
            .usb_interfaces
            .iter()
            .map(|iface| {
                let num = iface
                    .interface_number
                    .map_or_else(|| "unknown".to_owned(), |n| format!("MI_{n:02}"));
                match &iface.driver_label {
                    Some(driver) => format!("{num} ({}, {driver})", iface.class_label),
                    None => format!("{num} ({})", iface.class_label),
                }
            })
            .collect();
        let _ = writeln!(out, "USB interfaces: {}", interfaces.join(", "));
        for iface in &device.usb_interfaces {
            if let (Some(n), Some(count)) = (iface.interface_number, iface.endpoints) {
                let _ = writeln!(
                    out,
                    "MI_{n:02}: endpoints={count}, driver={}, HID child={}",
                    iface.driver_label.as_deref().unwrap_or("unbound"),
                    if iface.has_hid_child { "yes" } else { "no" }
                );
            }
            if let Some(access) = iface.usbfs {
                let _ = writeln!(
                    out,
                    "AM8 MI_04: USB device (usbfs) user rw={}, open/claim/descriptor={}",
                    access.user_rw.format_english(),
                    iface.usbfs_open.format_english()
                );
            }
        }
    }

    if device.hid_interfaces.is_empty() {
        let _ = writeln!(out, "HID interfaces: none detected");
    } else {
        for hid in &device.hid_interfaces {
            write_hid_section(out, hid, device, include_b5_build);
        }
    }

    if device.exchange.stage != ExchangeStage::None
        || device.exchange.b5 != B5ProbeOutcome::NotTested
    {
        let _ = writeln!(out);
        let _ = writeln!(out, "[Exchange]");
        let _ = writeln!(out, "Last stage: {}", device.exchange.stage.as_english());
        let _ = writeln!(
            out,
            "Timeout: {}",
            if device.exchange.timed_out { "yes" } else { "no" }
        );
        let _ = writeln!(
            out,
            "Response length: {}",
            device
                .exchange
                .response_len
                .map_or_else(|| "unknown".to_owned(), |n| format!("{n} bytes"))
        );
        if let Some(err) = device.exchange.error {
            match device.exchange.os_code {
                Some(code) => {
                    let _ = writeln!(out, "Error: {} (code {code})", err.as_english());
                }
                None => {
                    let _ = writeln!(out, "Error: {}", err.as_english());
                }
            }
        }
        if device.profile().is_some_and(|profile| profile.is_am8())
            || device.exchange.b5 != B5ProbeOutcome::NotTested
        {
            let _ = writeln!(
                out,
                "Firmware: {}",
                device.exchange.b5.format_english(include_b5_build)
            );
        }
    }

    let _ = writeln!(out);
    if include_b5_build && device.product_id == 0xa010 {
        if let Some([a, b, c, d, e, f]) = device.exchange.b5.build_bytes() {
            let _ = writeln!(
                out,
                "B5 library: {a}.{b}.{c} | engine: {d}.{e}.{f} (inferred from build bytes)"
            );
            let _ = writeln!(
                out,
                "RGB allowed: {}. DSP writes require a separate layout check.",
                if device.exchange.b5.lighting_allowed() {
                    "yes"
                } else {
                    "no"
                }
            );
        }
    }
    if include_b5_build && device.product_id == 0x01a9 {
        let _ = writeln!(out, "A9 01A9: unconfirmed revision. No Genie control writes or probes.");
        if device
            .hid_interfaces
            .iter()
            .any(|h| h.usage_page == Some(0x0c) && h.usage == Some(1) && h.report_lengths.output == Some(16))
        {
            let _ = writeln!(
                out,
                "Consumer Control: 16-byte maximum Output report. Function unknown; not evidence of RGB support."
            );
        }
    }
    if include_b5_build && device.product_id == 0xa008 {
        let _ = writeln!(
            out,
            "AM8 A008: older USB variant. A010 DSP and lighting commands are not used."
        );
    }
    let _ = writeln!(out, "Result: {}", device.result_summary);
    if let Some(hint) = &device.next_step_hint {
        let _ = writeln!(out, "Next step: {hint}");
    }
}

fn write_hid_section(
    out: &mut String,
    hid: &HidInterfaceDiagnostic,
    device: &UsbDeviceDiagnostic,
    include_b5_build: bool,
) {
    let _ = writeln!(out);
    match hid.interface_number {
        Some(n) if n >= 0 => {
            let _ = writeln!(out, "[HID Interface {n}]");
        }
        _ => {
            let _ = writeln!(out, "[HID Interface unknown]");
        }
    }
    match (hid.usage_page, hid.usage) {
        (Some(page), Some(usage)) => {
            let _ = writeln!(out, "Usage: {:04X}:{:04X}", page, usage);
        }
        (Some(page), None) => {
            let _ = writeln!(out, "Usage: {:04X}:unknown", page);
        }
        _ => {
            let _ = writeln!(out, "Usage: unknown");
        }
    }
    let lengths = &hid.report_lengths;
    if lengths.is_known() {
        let fmt = |v: Option<u16>| v.map_or_else(|| "unknown".to_owned(), |n| n.to_string());
        let _ = writeln!(
            out,
            "Report lengths: input={} output={} feature={} ({})",
            fmt(lengths.input),
            fmt(lengths.output),
            fmt(lengths.feature),
            lengths.unit.as_english()
        );
    } else {
        let _ = writeln!(out, "Report lengths: unknown");
    }
    let _ = writeln!(out, "Report IDs: {}", lengths.report_ids.format_english());
    if include_b5_build {
        for field in &lengths.fields {
            let _ = writeln!(out, "  {field}");
        }
    }
    let sources = match (hid.in_system_enum, hid.in_hidapi_enum) {
        (true, true) => "system, hidapi",
        (true, false) => "system only (not listed by hidapi)",
        (false, true) => "hidapi only",
        (false, false) => "unknown",
    };
    let _ = writeln!(out, "Enumerated by: {sources}");

    if let Some(access) = &hid.linux_access {
        let mode = access
            .mode_octal
            .map_or_else(|| "unknown".to_owned(), |m| format!("{m:04o}"));
        let acl = match access.has_acl {
            Some(true) => "present",
            Some(false) => "none",
            None => "unknown",
        };
        let _ = writeln!(
            out,
            "Access: hidraw {}, mode {}, acl {}, user rw={}",
            if access.node_present { "present" } else { "missing" },
            mode,
            acl,
            access.user_rw.format_english()
        );
    }

    let _ = writeln!(out, "Selection: {}", hid.selection.format_english());
    if hid.open != OpenOutcome::NotTested || hid.selection.is_selected() {
        let _ = writeln!(out, "Open: {}", hid.open.format_english());
    }
    if let Some(latency_ms) = hid.probe_latency_ms {
        let _ = writeln!(out, "Probe latency: {latency_ms} ms");
    }
    if hid.selection.is_selected() && device.profile().is_some_and(|profile| profile.is_am8()) {
        let _ = writeln!(
            out,
            "Firmware: {}",
            device.exchange.b5.format_english(include_b5_build)
        );
    }
    if hid.selection.is_selected() && device.status == DeviceStatusKind::FirmwareLimitation {
        let _ = writeln!(out, "Note: RGB control is restricted on this firmware");
    }
}

fn format_bcd_device(bcd: Option<u16>) -> String {
    match bcd {
        Some(value) => format!("{value:04X}"),
        None => "unknown".to_owned(),
    }
}

fn format_profile_match(profile_match: ProfileMatch) -> String {
    match profile_match {
        ProfileMatch::Exact(profile) => format!("{} (exact)", profile.name),
        ProfileMatch::Alias(profile) => format!("{} (fallback alias, unconfirmed revision)", profile.name),
        ProfileMatch::Unknown => "unknown (no matching profile)".to_owned(),
    }
}
