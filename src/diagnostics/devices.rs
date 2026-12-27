//! Cross-platform device correlation, HID report descriptor parsing, and hidapi enumeration.
use crate::device::{
    B5ProbeOutcome, ExchangeStage, InterfaceCandidate, IoErrorCategory, OpenOutcome,
    RuntimeDeviceRecord, RuntimeDiagnosticsSnapshot, SelectionDecision, evaluate_candidates,
    probe_am8_detailed,
};
use crate::diagnostics::privacy::{classify_hid_error, opaque_path_token, sanitize_usb_string};
use crate::diagnostics::{
    DeviceStatusKind, DiagnosticsMode, DiagnosticsReport, ExchangeDiagnostic,
    HidInterfaceDiagnostic, LengthUnit, LinuxNodeAccess, LinuxUdevSummary, ReportIdInfo,
    ReportLengthInfo, SystemInfo, UsbDeviceDiagnostic, UsbInterfaceSummary,
};
use crate::level::{AudioInputInventory, AudioMatchStatus, match_audio_input};
use crate::profile::{self, ProfileMatch, VENDOR_ID};
use hidapi::HidApi;
use std::collections::BTreeSet;
use std::time::Instant;

/// OS-level USB device record returned by the Windows or Linux system adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemUsbDevice {
    /// Non-reversible in-memory group token for one physical USB device.
    pub group_token: u64,
    pub vendor_id: u16,
    pub product_id: u16,
    pub bcd_device: Option<u16>,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    pub usb_interfaces: Vec<UsbInterfaceSummary>,
    pub hid_interfaces: Vec<SystemHidInterface>,
}

/// OS-level HID collection / interface record attached to a [`SystemUsbDevice`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemHidInterface {
    /// Non-reversible token derived from the OS HID device path for correlation only.
    pub path_token: Option<u64>,
    pub interface_number: Option<i32>,
    pub usage_page: Option<u16>,
    pub usage: Option<u16>,
    pub report_lengths: ReportLengthInfo,
    pub open: OpenOutcome,
    pub linux_access: Option<LinuxNodeAccess>,
}

/// Sanitized snapshot of one `hidapi` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HidApiDeviceEntry {
    pub path_token: u64,
    pub vendor_id: u16,
    pub product_id: u16,
    pub bcd_device: Option<u16>,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    pub interface_number: i32,
    pub usage_page: u16,
    pub usage: u16,
    /// Opaque unit token used only in memory for fallback deduplication.
    pub unit_token: String,
    pub extended_open: OpenOutcome,
    pub extended_b5: B5ProbeOutcome,
    pub probe_latency_ms: Option<u64>,
}

/// Snapshot of `hidapi` enumeration results.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HidApiSnapshot {
    pub available: bool,
    pub error: Option<IoErrorCategory>,
    pub devices: Vec<HidApiDeviceEntry>,
}

/// One top-level HID collection parsed from a raw USB HID Report Descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHidCollection {
    pub usage_page: u16,
    pub usage: u16,
    pub report_lengths: ReportLengthInfo,
}

/// Parses top-level HID Application collections, report bit lengths, and Report IDs
/// from a standard USB HID 1.11 Report Descriptor byte stream.
pub fn parse_hid_report_descriptor(bytes: &[u8]) -> Vec<ParsedHidCollection> {
    #[derive(Clone, Default)]
    struct GlobalState {
        usage_page: u16,
        report_size: u32,
        report_count: u32,
        report_id: Option<u8>,
    }

    #[derive(Default)]
    struct ActiveCollection {
        usage_page: u16,
        usage: u16,
        depth: usize,
        input_bits: std::collections::BTreeMap<u8, u32>,
        output_bits: std::collections::BTreeMap<u8, u32>,
        feature_bits: std::collections::BTreeMap<u8, u32>,
        report_ids: BTreeSet<u8>,
    }

    let mut collections = Vec::new();
    let mut active: Option<ActiveCollection> = None;
    let mut global = GlobalState::default();
    let mut stack: Vec<GlobalState> = Vec::new();
    let mut local_usages: Vec<u32> = Vec::new();
    let mut local_usage_min: Option<u32> = None;

    let mut index = 0;
    while index < bytes.len() {
        let prefix = bytes[index];
        index += 1;

        // Long item (0xFE)
        if prefix == 0xfe {
            if index + 2 > bytes.len() {
                break;
            }
            let data_size = usize::from(bytes[index]);
            index = index.saturating_add(2 + data_size);
            continue;
        }

        let size_code = prefix & 0x03;
        let data_len: usize = match size_code {
            0 => 0,
            1 => 1,
            2 => 2,
            3 => 4,
            _ => unreachable!(),
        };
        if index + data_len > bytes.len() {
            break;
        }
        let mut value: u32 = 0;
        for (shift, byte) in bytes[index..index + data_len].iter().enumerate() {
            value |= u32::from(*byte) << (shift * 8);
        }
        index += data_len;

        let item_type = (prefix >> 2) & 0x03;
        let tag = (prefix >> 4) & 0x0f;

        match item_type {
            // Main items
            0 => {
                match tag {
                    // Input (0x8), Output (0x9), Feature (0xB)
                    0x8 | 0x9 | 0xb => {
                        let bits = global.report_size.saturating_mul(global.report_count);
                        if let Some(col) = active.as_mut() {
                            let id = global.report_id.unwrap_or(0);
                            if let Some(explicit) = global.report_id {
                                col.report_ids.insert(explicit);
                            }
                            let target = match tag {
                                0x8 => &mut col.input_bits,
                                0x9 => &mut col.output_bits,
                                _ => &mut col.feature_bits,
                            };
                            *target.entry(id).or_insert(0) =
                                target.get(&id).copied().unwrap_or(0).saturating_add(bits);
                        }
                    }
                    // Collection (0xA)
                    0xa => {
                        if let Some(col) = active.as_mut() {
                            col.depth += 1;
                        } else {
                            let raw_usage = local_usages.first().copied().or(local_usage_min).unwrap_or(0);
                            let (usage_page, usage) = if raw_usage > 0xffff {
                                ((raw_usage >> 16) as u16, (raw_usage & 0xffff) as u16)
                            } else {
                                (global.usage_page, raw_usage as u16)
                            };
                            active = Some(ActiveCollection {
                                usage_page,
                                usage,
                                depth: 1,
                                ..ActiveCollection::default()
                            });
                        }
                    }
                    // End Collection (0xC)
                    0xc => {
                        if let Some(mut col) = active.take() {
                            col.depth = col.depth.saturating_sub(1);
                            if col.depth == 0 {
                                let max_bytes = |map: &std::collections::BTreeMap<u8, u32>| -> Option<u16> {
                                    let max_bits = map.values().copied().max()?;
                                    if max_bits == 0 {
                                        return Some(0);
                                    }
                                    let bytes = max_bits.div_ceil(8);
                                    Some(bytes.min(u32::from(u16::MAX)) as u16)
                                };
                                let report_ids = if col.report_ids.is_empty() {
                                    ReportIdInfo::None
                                } else {
                                    ReportIdInfo::Present(col.report_ids.into_iter().collect())
                                };
                                let mut fields = Vec::new();
                                for (kind, bits) in [
                                    ("Input", &col.input_bits),
                                    ("Output", &col.output_bits),
                                    ("Feature", &col.feature_bits),
                                ] {
                                    for (id, count) in bits {
                                        fields.push(format!("{kind} ID=0x{id:02X} payload_bits={count}"));
                                    }
                                }
                                if collections.is_empty() {
                                    let hex = bytes
                                        .iter()
                                        .take(4096)
                                        .map(|b| format!("{b:02X}"))
                                        .collect::<Vec<_>>()
                                        .join(" ");
                                    fields.push(format!(
                                        "HID report descriptor (sysfs, {} bytes{}): {hex}",
                                        bytes.len(),
                                        if bytes.len() > 4096 { ", first 4096" } else { "" }
                                    ));
                                }
                                collections.push(ParsedHidCollection {
                                    usage_page: col.usage_page,
                                    usage: col.usage,
                                    report_lengths: ReportLengthInfo {
                                        input: max_bytes(&col.input_bits),
                                        output: max_bytes(&col.output_bits),
                                        feature: max_bytes(&col.feature_bits),
                                        report_ids,
                                        fields,
                                        unit: LengthUnit::BytesPayloadOnly,
                                    },
                                });
                            } else {
                                active = Some(col);
                            }
                        }
                    }
                    _ => {}
                }
                // Local state resets after every Main item per HID 1.11 spec.
                local_usages.clear();
                local_usage_min = None;
            }
            // Global items
            1 => match tag {
                0x0 => global.usage_page = (value & 0xffff) as u16,
                0x7 => global.report_size = value,
                0x8 => global.report_id = Some((value & 0xff) as u8),
                0x9 => global.report_count = value,
                0xa => stack.push(global.clone()),
                0xb => {
                    if let Some(prev) = stack.pop() {
                        global = prev;
                    }
                }
                _ => {}
            },
            // Local items
            2 => match tag {
                0x0 => local_usages.push(value),
                0x1 => local_usage_min = Some(value),
                _ => {}
            },
            _ => {}
        }
    }

    collections
}

/// Enumerates VID 3142 devices through `hidapi`.
///
/// In [`DiagnosticsMode::Standard`], performs zero `open_path` or HID transfers.
/// In [`DiagnosticsMode::Extended`], tests `open_path` on interfaces not currently held
/// by the worker thread, and runs read-only B5 identification only on confirmed AM8 profiles.
pub fn collect_hidapi_snapshot(
    mode: DiagnosticsMode,
    runtime: &RuntimeDiagnosticsSnapshot,
) -> HidApiSnapshot {
    let api = match HidApi::new() {
        Ok(api) => api,
        Err(err) => {
            let (category, _) = classify_hid_error(&err);
            return HidApiSnapshot {
                available: false,
                error: Some(category),
                devices: Vec::new(),
            };
        }
    };

    let mut entries = Vec::new();
    for dev in api.device_list().filter(|d| d.vendor_id() == VENDOR_ID) {
        let path_str = dev.path().to_string_lossy();
        let path_token = opaque_path_token(&path_str);
        let unit_token = match dev.serial_number() {
            Some(serial) if !serial.is_empty() => format!("s:{:016x}", opaque_path_token(serial)),
            _ => format!("p:{:016x}", path_token),
        };
        let profile_match = profile::match_product_id(dev.product_id());
        let already_connected = runtime
            .records
            .iter()
            .any(|rec| rec.path_token == path_token && rec.connected);

        let mut extended_open = OpenOutcome::NotTested;
        let mut extended_b5 = B5ProbeOutcome::NotTested;
        let mut probe_latency_ms = None;

        if mode == DiagnosticsMode::Extended {
            if already_connected {
                // Never open a competing handle on an already-connected device.
                extended_open = OpenOutcome::Success;
            } else {
                let start = Instant::now();
                match api.open_path(dev.path()) {
                    Ok(hid) => {
                        extended_open = OpenOutcome::Success;
                        // Confirmed profiles only: AM8 read-only B5 version query.
                        // Unconfirmed revisions (e.g. A9 01A9) and unknown PIDs stop at open check.
                        if profile_match.is_confirmed_revision()
                            && profile_match.profile().is_some_and(|p| p.is_am8())
                            && dev.usage_page() == profile::USAGE_PAGE
                            && dev.usage() == profile::USAGE
                        {
                            extended_b5 = probe_am8_detailed(&crate::transport::Transport::Hid(hid));
                        }
                        probe_latency_ms = Some(start.elapsed().as_millis() as u64);
                    }
                    Err(err) => {
                        let (category, os_code) = classify_hid_error(&err);
                        extended_open = OpenOutcome::Failed { category, os_code };
                        probe_latency_ms = Some(start.elapsed().as_millis() as u64);
                    }
                }
            }
        }

        entries.push(HidApiDeviceEntry {
            path_token,
            vendor_id: dev.vendor_id(),
            product_id: dev.product_id(),
            bcd_device: Some(dev.release_number()),
            manufacturer: sanitize_usb_string(dev.manufacturer_string()),
            product: sanitize_usb_string(dev.product_string()),
            interface_number: dev.interface_number(),
            usage_page: dev.usage_page(),
            usage: dev.usage(),
            unit_token,
            extended_open,
            extended_b5,
            probe_latency_ms,
        });
    }

    HidApiSnapshot {
        available: true,
        error: None,
        devices: entries,
    }
}

/// Correlates OS USB/HID enumeration, `hidapi` enumeration, Lite filter decisions,
/// audio input inventory, runtime open/exchange memory, and Linux udev findings.
pub fn correlate_diagnostics(
    mode: DiagnosticsMode,
    system: SystemInfo,
    system_usb: Vec<SystemUsbDevice>,
    hidapi_snapshot: HidApiSnapshot,
    audio_inventory: Option<&AudioInputInventory>,
    runtime: &RuntimeDiagnosticsSnapshot,
    linux_udev: Option<LinuxUdevSummary>,
) -> DiagnosticsReport {
    // 1. Evaluate Lite's working filter over all hidapi candidates first (exact match with scan()).
    let hidapi_candidates: Vec<InterfaceCandidate> = hidapi_snapshot
        .devices
        .iter()
        .map(|entry| InterfaceCandidate {
            product_id: entry.product_id,
            usage_page: entry.usage_page,
            usage: entry.usage,
            interface_number: entry.interface_number,
            unit_token: entry.unit_token.clone(),
        })
        .collect();
    let hidapi_evals = evaluate_candidates(&hidapi_candidates);

    let mut matched_hidapi = vec![false; hidapi_snapshot.devices.len()];
    let mut devices = Vec::new();

    // 2. Build diagnostics for every OS-enumerated USB device (independent of HID presence).
    let total_system_mics = system_usb
        .iter()
        .filter(|dev| !profile::match_product_id(dev.product_id).profile().is_some_and(|p| p.is_boom_arm()))
        .count();

    for mut sys_dev in system_usb {
        let profile_match = profile::match_product_id(sys_dev.product_id);
        let mut manufacturer = sys_dev.manufacturer.clone();
        let mut product = sys_dev.product.clone();
        let mut bcd_device = sys_dev.bcd_device;
        let mut hid_diags = Vec::new();
        let mut device_exchange = ExchangeDiagnostic::default();
        let mut any_connected = false;

        // First attach system-enumerated HID interfaces and correlate each to hidapi.
        let sys_only_candidates: Vec<InterfaceCandidate> = sys_dev
            .hid_interfaces
            .iter()
            .map(|h| InterfaceCandidate {
                product_id: sys_dev.product_id,
                usage_page: h.usage_page.unwrap_or(0),
                usage: h.usage.unwrap_or(0),
                interface_number: h.interface_number.unwrap_or(-1),
                unit_token: format!("sys:{:016x}", sys_dev.group_token),
            })
            .collect();
        let sys_fallback_evals = evaluate_candidates(&sys_only_candidates);

        for (idx, sys_hid) in sys_dev.hid_interfaces.iter().enumerate() {
            let hidapi_idx = find_matching_hidapi_entry(
                sys_dev.product_id,
                sys_hid,
                &hidapi_snapshot.devices,
                &matched_hidapi,
            );

            let (in_hidapi, selection, mut open, probe_latency_ms, mut runtime_rec) =
                if let Some(h_idx) = hidapi_idx {
                    matched_hidapi[h_idx] = true;
                    let h = &hidapi_snapshot.devices[h_idx];
                    if manufacturer.is_none() {
                        manufacturer = h.manufacturer.clone();
                    }
                    if product.is_none() {
                        product = h.product.clone();
                    }
                    if bcd_device.is_none() {
                        bcd_device = h.bcd_device;
                    }
                    let rec = find_runtime_record(runtime, Some(h.path_token), h.product_id, h.interface_number, h.usage_page, h.usage);
                    let open = pick_open_outcome(h.extended_open, sys_hid.open, rec);
                    if h.extended_b5 != B5ProbeOutcome::NotTested {
                        device_exchange.b5 = h.extended_b5;
                    }
                    (true, hidapi_evals[h_idx].1, open, h.probe_latency_ms, rec)
                } else {
                    let rec = find_runtime_record(
                        runtime,
                        sys_hid.path_token,
                        sys_dev.product_id,
                        sys_hid.interface_number.unwrap_or(-1),
                        sys_hid.usage_page.unwrap_or(0),
                        sys_hid.usage.unwrap_or(0),
                    );
                    let open = pick_open_outcome(OpenOutcome::NotTested, sys_hid.open, rec);
                    (false, sys_fallback_evals[idx].1, open, None, rec)
                };

            if let Some(rec) = runtime_rec.take() {
                if rec.connected {
                    any_connected = true;
                }
                if open == OpenOutcome::NotTested {
                    open = rec.open;
                }
                merge_runtime_exchange(&mut device_exchange, rec);
            }

            let usage_page = sys_hid
                .usage_page
                .or_else(|| hidapi_idx.map(|i| hidapi_snapshot.devices[i].usage_page));
            let usage = sys_hid
                .usage
                .or_else(|| hidapi_idx.map(|i| hidapi_snapshot.devices[i].usage));
            let interface_number = sys_hid
                .interface_number
                .or_else(|| hidapi_idx.map(|i| hidapi_snapshot.devices[i].interface_number));

            hid_diags.push(HidInterfaceDiagnostic {
                interface_number,
                usage_page,
                usage,
                report_lengths: sys_hid.report_lengths.clone(),
                in_system_enum: true,
                in_hidapi_enum: in_hidapi,
                selection,
                open,
                linux_access: sys_hid.linux_access,
                probe_latency_ms,
            });
        }

        // Attach any unmatched hidapi entries with the same PID if this is the only device of that PID
        // or if the system adapter didn't find HID children under this USB device.
        let pid_count_in_system = 1usize; // conservative: handled below if still unmatched
        let _ = pid_count_in_system;

        let single_mic = total_system_mics <= 1;
        let audio_input = match_audio_input(profile_match.profile(), single_mic, audio_inventory);
        let direct = if sys_dev.product_id == 0xa010
            && system.linux_install_kind.is_some()
            && !hid_diags.iter().any(|h| h.selection.is_selected())
        {
            sys_dev
                .usb_interfaces
                .iter_mut()
                .find(|i| i.interface_number == Some(4) && i.class_label == "HID")
        } else {
            None
        };
        let (status, result_summary, next_step_hint) = if let Some(iface) = direct {
            if let Some(rec) = runtime.records.iter().find(|rec| {
                rec.path_token == sys_dev.group_token && rec.product_id == 0xa010 && rec.interface_number == 4
            }) {
                merge_runtime_exchange(&mut device_exchange, rec);
                iface.usbfs_open = rec.open;
                any_connected |= rec.connected;
            }
            classify_usb_control(iface, &device_exchange, any_connected)
        } else {
            classify_device_outcome(
                profile_match,
                &hid_diags,
                &device_exchange,
                any_connected,
                audio_input,
                &system,
                linux_udev.as_ref(),
            )
        };

        devices.push(UsbDeviceDiagnostic {
            temp_index: devices.len() + 1,
            vendor_id: sys_dev.vendor_id,
            product_id: sys_dev.product_id,
            bcd_device,
            manufacturer,
            product,
            profile_match,
            usb_interfaces: sys_dev.usb_interfaces,
            hid_interfaces: hid_diags,
            audio_input,
            exchange: device_exchange,
            status,
            result_summary,
            next_step_hint,
        });
    }

    // 3. Any remaining hidapi-only entries (e.g., if OS USB enumeration missed a device or returned empty)
    // are grouped by (product_id, unit_token) so nothing from hidapi is ever lost.
    let mut hidapi_only_groups: Vec<(u16, String, Vec<usize>)> = Vec::new();
    for (idx, entry) in hidapi_snapshot.devices.iter().enumerate() {
        if matched_hidapi[idx] {
            continue;
        }
        if let Some(group) = hidapi_only_groups
            .iter_mut()
            .find(|(pid, unit, _)| *pid == entry.product_id && *unit == entry.unit_token)
        {
            group.2.push(idx);
        } else {
            hidapi_only_groups.push((entry.product_id, entry.unit_token.clone(), vec![idx]));
        }
    }

    let total_mics = devices.len() + hidapi_only_groups.len();
    for (pid, _unit, indices) in hidapi_only_groups {
        let profile_match = profile::match_product_id(pid);
        let first = &hidapi_snapshot.devices[indices[0]];
        let mut hid_diags = Vec::new();
        let mut device_exchange = ExchangeDiagnostic::default();
        let mut any_connected = false;

        for idx in indices {
            let h = &hidapi_snapshot.devices[idx];
            let rec = find_runtime_record(
                runtime,
                Some(h.path_token),
                h.product_id,
                h.interface_number,
                h.usage_page,
                h.usage,
            );
            let open = pick_open_outcome(h.extended_open, OpenOutcome::NotTested, rec);
            if h.extended_b5 != B5ProbeOutcome::NotTested {
                device_exchange.b5 = h.extended_b5;
            }
            if let Some(rec) = rec {
                if rec.connected {
                    any_connected = true;
                }
                merge_runtime_exchange(&mut device_exchange, rec);
            }
            hid_diags.push(HidInterfaceDiagnostic {
                interface_number: Some(h.interface_number),
                usage_page: Some(h.usage_page),
                usage: Some(h.usage),
                report_lengths: ReportLengthInfo::default(),
                in_system_enum: false,
                in_hidapi_enum: true,
                selection: hidapi_evals[idx].1,
                open,
                linux_access: None,
                probe_latency_ms: h.probe_latency_ms,
            });
        }

        let audio_input = match_audio_input(profile_match.profile(), total_mics <= 1, audio_inventory);
        let (status, result_summary, next_step_hint) = classify_device_outcome(
            profile_match,
            &hid_diags,
            &device_exchange,
            any_connected,
            audio_input,
            &system,
            linux_udev.as_ref(),
        );

        devices.push(UsbDeviceDiagnostic {
            temp_index: devices.len() + 1,
            vendor_id: first.vendor_id,
            product_id: first.product_id,
            bcd_device: first.bcd_device,
            manufacturer: first.manufacturer.clone(),
            product: first.product.clone(),
            profile_match,
            usb_interfaces: Vec::new(),
            hid_interfaces: hid_diags,
            audio_input,
            exchange: device_exchange,
            status,
            result_summary,
            next_step_hint,
        });
    }

    DiagnosticsReport {
        mode,
        system,
        devices,
        linux_udev,
        hidapi_available: hidapi_snapshot.available,
        hidapi_error: hidapi_snapshot.error.or(runtime.hidapi_init_error),
    }
}

fn find_matching_hidapi_entry(
    product_id: u16,
    sys_hid: &SystemHidInterface,
    hidapi_devices: &[HidApiDeviceEntry],
    used: &[bool],
) -> Option<usize> {
    // Prefer exact opaque path token match (handles two identical devices cleanly).
    if let Some(token) = sys_hid.path_token {
        if let Some(pos) = hidapi_devices
            .iter()
            .enumerate()
            .find(|(idx, h)| !used[*idx] && h.path_token == token)
            .map(|(idx, _)| idx)
        {
            return Some(pos);
        }
    }
    // Fallback: match by PID + interface number + usage pair.
    hidapi_devices
        .iter()
        .enumerate()
        .find(|(idx, h)| {
            !used[*idx]
                && h.product_id == product_id
                && sys_hid
                    .interface_number
                    .is_none_or(|iface| iface == h.interface_number)
                && sys_hid.usage_page.is_none_or(|page| page == h.usage_page)
                && sys_hid.usage.is_none_or(|usage| usage == h.usage)
        })
        .map(|(idx, _)| idx)
}

fn find_runtime_record(
    runtime: &RuntimeDiagnosticsSnapshot,
    path_token: Option<u64>,
    product_id: u16,
    interface_number: i32,
    usage_page: u16,
    usage: u16,
) -> Option<&RuntimeDeviceRecord> {
    if let Some(token) = path_token {
        if let Some(rec) = runtime.records.iter().find(|r| r.path_token == token) {
            return Some(rec);
        }
    }
    runtime.records.iter().find(|r| {
        r.product_id == product_id
            && r.interface_number == interface_number
            && r.usage_page == usage_page
            && r.usage == usage
    })
}

fn pick_open_outcome(
    extended: OpenOutcome,
    system_open: OpenOutcome,
    runtime: Option<&RuntimeDeviceRecord>,
) -> OpenOutcome {
    if extended != OpenOutcome::NotTested {
        return extended;
    }
    if let Some(rec) = runtime {
        if rec.open != OpenOutcome::NotTested {
            return rec.open;
        }
    }
    system_open
}

fn merge_runtime_exchange(target: &mut ExchangeDiagnostic, rec: &RuntimeDeviceRecord) {
    if rec.last_exchange.stage != ExchangeStage::None {
        target.stage = rec.last_exchange.stage;
        target.timed_out = rec.last_exchange.timed_out;
        target.response_len = rec.last_exchange.response_len;
        target.error = rec.last_exchange.error;
        target.os_code = rec.last_exchange.os_code;
    }
    if target.b5 == B5ProbeOutcome::NotTested && rec.b5 != B5ProbeOutcome::NotTested {
        target.b5 = rec.b5;
    }
}

fn classify_device_outcome(
    profile_match: ProfileMatch,
    hid_interfaces: &[HidInterfaceDiagnostic],
    exchange: &ExchangeDiagnostic,
    any_connected: bool,
    audio_input: AudioMatchStatus,
    system: &SystemInfo,
    linux_udev: Option<&LinuxUdevSummary>,
) -> (DeviceStatusKind, String, Option<String>) {
    if matches!(profile_match, ProfileMatch::Unknown) {
        return (
            DeviceStatusKind::UnknownModel,
            "unknown FIFINE product ID; not in Lite's supported profile table".to_owned(),
            Some("Share this diagnostic report so the product ID and HID layout can be evaluated.".to_owned()),
        );
    }

    if hid_interfaces.is_empty() {
        let note = if matches!(
            audio_input,
            crate::level::AudioMatchStatus::DetectedExact
                | crate::level::AudioMatchStatus::DetectedGeneric
        ) {
            "USB audio device detected, but no HID control interface was enumerated by the OS (absence of HID alone does not prove no software control exists)"
        } else {
            "USB device detected, but no HID interface was enumerated by the OS"
        };
        return (
            DeviceStatusKind::NoHidInterface,
            note.to_owned(),
            Some("Share this report to check whether this revision exposes a HID or alternative control interface.".to_owned()),
        );
    }

    if matches!(profile_match, ProfileMatch::Alias(_)) {
        return (DeviceStatusKind::FilteredOut,
            "A9 01A9 is an unconfirmed revision. The 02A9 control protocol is disabled.".into(),
            Some("Extended diagnostics > Test A9 buttons.".into()));
    }

    let selected: Vec<&HidInterfaceDiagnostic> = hid_interfaces
        .iter()
        .filter(|h| h.selection.is_selected())
        .collect();

    if selected.is_empty() {
        let am8_wrong_iface = hid_interfaces.iter().any(|h| {
            matches!(
                h.selection,
                SelectionDecision::Skipped(crate::device::SkipReason::Am8UnexpectedInterface { .. })
            )
        });
        let detail = if am8_wrong_iface {
            "HID collection FF00:55AA found on an unexpected interface number"
        } else {
            "HID interfaces exist, but none matched Lite's control interface filter"
        };
        return (
            DeviceStatusKind::FilteredOut,
            detail.to_owned(),
            Some("Share this report so the interface selection rules can be verified for this revision.".to_owned()),
        );
    }

    // Check Linux/Windows access denied before exchange errors.
    let access_denied = selected.iter().any(|h| {
        matches!(
            h.open,
            OpenOutcome::Failed {
                category: IoErrorCategory::AccessDenied,
                ..
            }
        ) || h.linux_access.is_some_and(|access| {
            matches!(
                access.user_rw,
                crate::diagnostics::AccessCheckResult::Denied { .. }
            )
        })
    });
    if access_denied {
        let hint = linux_udev
            .and_then(|u| u.hint.clone())
            .or_else(|| {
                if system.linux_distro.is_some() {
                    Some(crate::diagnostics::linux::default_linux_access_hint(
                        system
                            .linux_install_kind
                            .unwrap_or(crate::diagnostics::LinuxInstallKind::Unknown),
                        false,
                    ))
                } else {
                    Some("Close other applications using the microphone and check OS HID permissions.".to_owned())
                }
            });
        return (
            DeviceStatusKind::AccessDenied,
            "control HID interface found, but access was denied for the current user".to_owned(),
            hint,
        );
    }

    let device_busy = selected.iter().any(|h| {
        matches!(
            h.open,
            OpenOutcome::Failed {
                category: IoErrorCategory::Busy,
                ..
            }
        )
    });
    if device_busy {
        return (
            DeviceStatusKind::DeviceBusy,
            "control HID interface is currently held by another application".to_owned(),
            Some("Close FIFINE Genie or any other HID utility using the microphone, then retry connection.".to_owned()),
        );
    }

    if selected
        .iter()
        .any(|h| matches!(h.open, OpenOutcome::Failed { .. }))
    {
        return (
            DeviceStatusKind::OpenError,
            "control HID interface could not be opened".to_owned(),
            Some("Reconnect the USB cable and click Retry connection.".to_owned()),
        );
    }

    if let Some(status) = b5_status(exchange, any_connected) {
        return status;
    }

    if let Some(err) = exchange.error {
        return (
            DeviceStatusKind::ExchangeError,
            format!(
                "communication failed at {} ({})",
                exchange.stage.as_english(),
                err.as_english()
            ),
            Some("Check the USB cable/hub and click Retry connection.".to_owned()),
        );
    }

    if any_connected {
        let summary = match profile_match {
            ProfileMatch::Alias(p) => format!(
                "connected using fallback alias profile {} (revision compatibility unconfirmed)",
                p.name
            ),
            ProfileMatch::Exact(p) => format!("connected ({})", p.name),
            ProfileMatch::Unknown => "connected".to_owned(),
        };
        return (DeviceStatusKind::Connected, summary, None);
    }

    let summary = match profile_match {
        ProfileMatch::Alias(p) => format!(
            "detected as unconfirmed {} revision (matched via fallback PID alias)",
            p.name
        ),
        ProfileMatch::Exact(p) => format!("detected ({})", p.name),
        ProfileMatch::Unknown => "detected".to_owned(),
    };
    (DeviceStatusKind::Detected, summary, None)
}

type Status = (DeviceStatusKind, String, Option<String>);

fn b5_status(exchange: &ExchangeDiagnostic, connected: bool) -> Option<Status> {
    match exchange.b5 {
        B5ProbeOutcome::UnsupportedVersion { version: [a, b, c], .. } => {
            return Some((
                DeviceStatusKind::FirmwareLimitation,
                format!("detected, RGB unavailable on firmware B5 {a}.{b}.{c}"),
                Some(
                    if connected {
                        "Use Studio to check the DSP layout. Audio use is unaffected."
                    } else {
                        "Audio use is unaffected. Share Extended Diagnostics to identify this build."
                    }
                    .to_owned(),
                ),
            ));
        }
        B5ProbeOutcome::UnverifiedBuild { .. } if exchange.b5.lighting_allowed() => {}
        B5ProbeOutcome::UnverifiedBuild { version: [a, b, c], .. } => {
            return Some((
                DeviceStatusKind::FirmwareLimitation,
                format!("detected, unverified AM8 firmware build B5 {a}.{b}.{c}; RGB disabled"),
                Some("Run Extended Diagnostics and share the report so this B5 build can be reviewed.".to_owned()),
            ));
        }
        B5ProbeOutcome::SetReportFailed { .. }
        | B5ProbeOutcome::GetReportFailed { .. }
        | B5ProbeOutcome::Timeout
        | B5ProbeOutcome::ShortResponse { .. }
        | B5ProbeOutcome::StaleOrUnexpectedResponse { .. } => {
            return Some((
                DeviceStatusKind::ExchangeError,
                format!(
                    "control interface opened, but AM8 B5 check failed ({})",
                    exchange.b5.format_english(false)
                ),
                Some("Close FIFINE Genie if running and click Retry connection to repeat the B5 check.".to_owned()),
            ));
        }
        B5ProbeOutcome::Verified { .. } | B5ProbeOutcome::NotTested => {}
    }
    None
}

fn classify_usb_control(iface: &UsbInterfaceSummary, exchange: &ExchangeDiagnostic, connected: bool) -> Status {
    use super::AccessCheckResult;
    use DeviceStatusKind::*;
    let advice = "Install the current 70-fifine-lite.rules including its USB device rule for 3142:A010, reload udev rules and reconnect the mic. Do not run Lite as root.";
    let missing = "AM8 MI_04 has no usable vendor hidraw node. MI_03 consumer controls cannot identify B5.";
    match iface.usbfs_open {
        OpenOutcome::Success => {
            if let Some(status) = b5_status(exchange, connected) {
                return status;
            }
            if connected {
                return (
                    Connected,
                    "AM8 control active via USB control transfers on MI_04 (usbfs).".into(),
                    None,
                );
            }
        }
        OpenOutcome::Failed {
            category: IoErrorCategory::Busy,
            ..
        } => {
            return (
                DeviceBusy,
                "AM8 USB interface 4 is busy.".into(),
                Some("Close other AM8 control applications and retry.".into()),
            );
        }
        OpenOutcome::Failed {
            category: IoErrorCategory::AccessDenied,
            ..
        } => {
            return (
                AccessDenied,
                format!("{missing} USB device access denied."),
                Some(advice.into()),
            );
        }
        OpenOutcome::Failed { .. } => {
            return (
                OpenError,
                format!("{missing} USB open, claim or descriptor check failed."),
                Some("Reconnect the mic, retry and share Extended Diagnostics.".into()),
            );
        }
        _ => {}
    }
    if iface.endpoints == Some(0) && matches!(iface.driver_label.as_deref(), None | Some("usbfs")) {
        if matches!(iface.usbfs.map(|a| a.user_rw), Some(AccessCheckResult::Denied { .. })) {
            return (
                AccessDenied,
                format!("{missing} USB device access denied."),
                Some(advice.into()),
            );
        }
        return (
            ControlNodeMissing,
            format!("{missing} Interface 4 is control-only (zero endpoints)."),
            Some(
                "Select AM8 and retry to test direct USB access. Check USB device permissions separately from hidraw."
                    .into(),
            ),
        );
    }
    (
        ControlNodeMissing,
        missing.into(),
        Some("Check the driver and hidraw node for interface 4 and share Extended Diagnostics.".into()),
    )
}
