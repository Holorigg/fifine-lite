//! Built-in privacy-safe diagnostics for Windows and Linux.
//!
//! All user-facing diagnostic strings, technical cards, statuses, hints, and exported
//! reports are strictly in English regardless of the app's UI language.
pub mod a9;
pub mod devices;
pub mod linux;
pub mod privacy;
pub mod report;
pub mod windows;

use crate::device::{
    B5ProbeOutcome, ExchangeStage, IoErrorCategory, OpenOutcome, RuntimeDiagnosticsSnapshot,
    SelectionDecision, latest_runtime_diagnostics,
};
use crate::level::{AudioMatchStatus, inspect_audio_inputs};
use crate::profile::{Profile, ProfileMatch};

pub use report::{DeviceTechnicalCard, format_report, technical_card_for_device};

/// Controls whether diagnostics stays strictly passive or performs explicit read-only probes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticsMode {
    /// Passive enumeration only: no active HID requests to microphones and no audio capture.
    Standard,
    /// Explicitly triggered read-only diagnostics: checks HID open, descriptors, timings,
    /// and allowed read-only status queries for confirmed profiles only.
    Extended,
}

impl DiagnosticsMode {
    pub fn as_english(self) -> &'static str {
        match self {
            DiagnosticsMode::Standard => "standard",
            DiagnosticsMode::Extended => "extended",
        }
    }
}

/// Detected Linux packaging flavor, used to tailor non-root udev access hints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxInstallKind {
    ArchPackage,
    DebPackage,
    Portable,
    Unknown,
}

impl LinuxInstallKind {
    pub fn as_english(self) -> &'static str {
        match self {
            LinuxInstallKind::ArchPackage => "Arch/CachyOS package",
            LinuxInstallKind::DebPackage => "DEB package",
            LinuxInstallKind::Portable => "portable archive",
            LinuxInstallKind::Unknown => "unknown",
        }
    }
}

/// Sanitized host operating system information.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemInfo {
    pub app_version: String,
    pub os_name: String,
    pub arch: String,
    pub linux_distro: Option<String>,
    pub linux_kernel: Option<String>,
    pub session_type: Option<String>,
    pub linux_install_kind: Option<LinuxInstallKind>,
}

/// Units for HID report lengths (Windows HIDP_CAPS includes the report ID byte;
/// raw report descriptors measure payload bits/bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LengthUnit {
    BytesIncludingReportId,
    BytesPayloadOnly,
    #[default]
    Unknown,
}

impl LengthUnit {
    pub fn as_english(self) -> &'static str {
        match self {
            LengthUnit::BytesIncludingReportId => "bytes, includes report ID",
            LengthUnit::BytesPayloadOnly => "bytes, payload only",
            LengthUnit::Unknown => "unknown",
        }
    }
}

/// Report ID usage observed in HID descriptors or caps.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ReportIdInfo {
    None,
    Present(Vec<u8>),
    #[default]
    Unknown,
}

impl ReportIdInfo {
    pub fn format_english(&self) -> String {
        match self {
            ReportIdInfo::None => "none (implicit 0)".to_owned(),
            ReportIdInfo::Present(ids) if ids.is_empty() => "none (implicit 0)".to_owned(),
            ReportIdInfo::Present(ids) => ids
                .iter()
                .map(|id| format!("0x{id:02X}"))
                .collect::<Vec<_>>()
                .join(", "),
            ReportIdInfo::Unknown => "unknown".to_owned(),
        }
    }
}

/// Available HID report lengths and report ID metadata for one HID collection.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReportLengthInfo {
    pub input: Option<u16>,
    pub output: Option<u16>,
    pub feature: Option<u16>,
    pub report_ids: ReportIdInfo,
    /// Numeric USB/HID metadata only. Rendered in extended mode.
    pub fields: Vec<String>,
    pub unit: LengthUnit,
}

impl ReportLengthInfo {
    pub fn is_known(&self) -> bool {
        self.input.is_some() || self.output.is_some() || self.feature.is_some()
    }
}

/// Effective access check result for a Linux `/dev/hidraw*` node without opening the HID stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AccessCheckResult {
    Allowed,
    Denied { os_code: Option<i32> },
    NotFound,
    #[default]
    Unknown,
}

impl AccessCheckResult {
    pub fn format_english(self) -> String {
        match self {
            AccessCheckResult::Allowed => "yes".to_owned(),
            AccessCheckResult::Denied { os_code: Some(code) } => format!("denied (errno {code})"),
            AccessCheckResult::Denied { os_code: None } => "denied".to_owned(),
            AccessCheckResult::NotFound => "node missing".to_owned(),
            AccessCheckResult::Unknown => "unknown".to_owned(),
        }
    }
}

/// Sanitized access state of a Linux `hidraw` node (never stores `/dev/hidrawN` paths).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LinuxNodeAccess {
    pub node_present: bool,
    pub mode_octal: Option<u16>,
    pub has_acl: Option<bool>,
    pub user_rw: AccessCheckResult,
}

/// Where a Linux udev rule file resides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UdevRuleScope {
    EtcRulesD,
    UsrLibRulesD,
}

impl UdevRuleScope {
    pub fn as_english(self) -> &'static str {
        match self {
            UdevRuleScope::EtcRulesD => "/etc/udev/rules.d",
            UdevRuleScope::UsrLibRulesD => "/usr/lib/udev/rules.d",
        }
    }
}

/// Sanitized metadata for one FIFINE-related udev rule file (never dumps raw contents or custom paths).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxUdevRuleEntry {
    pub scope: UdevRuleScope,
    /// Only known fixed rule names (e.g. `70-fifine-lite.rules`) are kept verbatim;
    /// custom filenames are reported generically as `None` ("custom rule").
    pub known_rule_name: Option<&'static str>,
    pub matches_vendor: bool,
    pub covers_detected_pids: bool,
    pub am8_usb_uaccess: bool,
    pub grants_uaccess: bool,
    pub grants_mode_or_group: bool,
    pub shadows_package_rule: bool,
}

/// Summary of `/etc/udev/rules.d` and `/usr/lib/udev/rules.d` inspection on Linux.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LinuxUdevSummary {
    pub etc_dir_checked: bool,
    pub usr_lib_dir_checked: bool,
    pub package_rule_present: bool,
    pub shadowed_by_etc_rule: bool,
    pub rules: Vec<LinuxUdevRuleEntry>,
    pub hint: Option<String>,
}

/// Summary of a child USB interface (e.g., Audio MI_00 vs HID MI_03/MI_04).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbInterfaceSummary {
    pub interface_number: Option<i32>,
    pub class_label: String,
    pub driver_label: Option<String>,
    pub has_hid_child: bool,
    pub endpoints: Option<u16>,
    pub usbfs: Option<LinuxNodeAccess>,
    pub usbfs_open: OpenOutcome,
}

/// Diagnostic details for a single HID interface / top-level collection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HidInterfaceDiagnostic {
    pub interface_number: Option<i32>,
    pub usage_page: Option<u16>,
    pub usage: Option<u16>,
    pub report_lengths: ReportLengthInfo,
    pub in_system_enum: bool,
    pub in_hidapi_enum: bool,
    pub selection: SelectionDecision,
    pub open: OpenOutcome,
    pub linux_access: Option<LinuxNodeAccess>,
    /// Optional probe latency measured only during extended diagnostics.
    pub probe_latency_ms: Option<u64>,
}

/// Exchange diagnostics for one USB device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExchangeDiagnostic {
    pub stage: ExchangeStage,
    pub timed_out: bool,
    pub response_len: Option<usize>,
    pub error: Option<IoErrorCategory>,
    pub os_code: Option<i32>,
    pub b5: B5ProbeOutcome,
}

/// High-level English status category distinguishing why a device works or is unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceStatusKind {
    Connected,
    Detected,
    UnknownModel,
    NoHidInterface,
    ControlNodeMissing,
    FilteredOut,
    AccessDenied,
    DeviceBusy,
    OpenError,
    ExchangeError,
    FirmwareLimitation,
}

impl DeviceStatusKind {
    pub fn as_english(self) -> &'static str {
        match self {
            DeviceStatusKind::Connected => "connected",
            DeviceStatusKind::Detected => "detected",
            DeviceStatusKind::UnknownModel => "unknown model",
            DeviceStatusKind::NoHidInterface => "no HID interface detected",
            DeviceStatusKind::ControlNodeMissing => "control node not found",
            DeviceStatusKind::FilteredOut => "filtered out by Lite selection rules",
            DeviceStatusKind::AccessDenied => "access denied",
            DeviceStatusKind::DeviceBusy => "device busy",
            DeviceStatusKind::OpenError => "open failed",
            DeviceStatusKind::ExchangeError => "exchange error",
            DeviceStatusKind::FirmwareLimitation => "firmware limitation",
        }
    }
}

/// Full anonymized diagnostic record for one physical FIFINE USB device (VID 3142).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbDeviceDiagnostic {
    /// Temporary 1-based number valid only within this report.
    pub temp_index: usize,
    pub vendor_id: u16,
    pub product_id: u16,
    pub bcd_device: Option<u16>,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    pub profile_match: ProfileMatch,
    pub usb_interfaces: Vec<UsbInterfaceSummary>,
    pub hid_interfaces: Vec<HidInterfaceDiagnostic>,
    pub audio_input: AudioMatchStatus,
    pub exchange: ExchangeDiagnostic,
    pub status: DeviceStatusKind,
    pub result_summary: String,
    pub next_step_hint: Option<String>,
}

impl UsbDeviceDiagnostic {
    pub fn profile(&self) -> Option<&'static Profile> {
        self.profile_match.profile()
    }
}

/// Complete anonymized diagnostic report for preview, clipboard copy, and file export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticsReport {
    pub mode: DiagnosticsMode,
    pub system: SystemInfo,
    pub devices: Vec<UsbDeviceDiagnostic>,
    pub linux_udev: Option<LinuxUdevSummary>,
    pub hidapi_available: bool,
    pub hidapi_error: Option<IoErrorCategory>,
}

/// Collects a standard (passive, read-only, no active HID queries) diagnostic report.
pub fn collect_standard() -> DiagnosticsReport {
    let runtime = latest_runtime_diagnostics();
    collect_standard_with_runtime(&runtime)
}

/// Collects a standard diagnostic report using an explicit runtime diagnostics snapshot.
pub fn collect_standard_with_runtime(runtime: &RuntimeDiagnosticsSnapshot) -> DiagnosticsReport {
    collect_with_mode(DiagnosticsMode::Standard, runtime)
}

/// Collects an extended read-only diagnostic report.
///
/// For confirmed profiles not already held by the device worker, performs safe read-only
/// open/descriptor checks (and B5 identification on AM8). For unconfirmed revisions (such as
/// A9 `01A9`) or unknown PIDs, strictly limits checks to enumeration, descriptors, and open.
/// Never writes settings, lighting, USB mode, reset, or firmware.
pub fn collect_extended(runtime: &RuntimeDiagnosticsSnapshot) -> DiagnosticsReport {
    collect_with_mode(DiagnosticsMode::Extended, runtime)
}

fn collect_with_mode(
    mode: DiagnosticsMode,
    runtime: &RuntimeDiagnosticsSnapshot,
) -> DiagnosticsReport {
    let system = collect_system_info();
    let system_usb = collect_system_usb(mode);
    let hidapi_snapshot = devices::collect_hidapi_snapshot(mode, runtime);
    let audio_inventory = inspect_audio_inputs();

    let detected_pids: Vec<u16> = {
        let mut pids: Vec<u16> = system_usb.iter().map(|d| d.product_id).collect();
        for h in &hidapi_snapshot.devices {
            if !pids.contains(&h.product_id) {
                pids.push(h.product_id);
            }
        }
        pids
    };

    let linux_udev = collect_linux_udev(&system, &detected_pids);

    devices::correlate_diagnostics(
        mode,
        system,
        system_usb,
        hidapi_snapshot,
        audio_inventory.as_ref(),
        runtime,
        linux_udev,
    )
}

fn collect_system_info() -> SystemInfo {
    #[cfg(windows)]
    {
        windows::collect_system_info()
    }
    #[cfg(target_os = "linux")]
    {
        linux::collect_system_info()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        SystemInfo {
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            os_name: std::env::consts::OS.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            linux_distro: None,
            linux_kernel: None,
            session_type: None,
            linux_install_kind: None,
        }
    }
}

fn collect_system_usb(mode: DiagnosticsMode) -> Vec<devices::SystemUsbDevice> {
    #[cfg(windows)]
    {
        windows::enumerate_fifine_usb(mode)
    }
    #[cfg(target_os = "linux")]
    {
        let _ = mode;
        linux::enumerate_fifine_usb()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = mode;
        Vec::new()
    }
}

fn collect_linux_udev(system: &SystemInfo, detected_pids: &[u16]) -> Option<LinuxUdevSummary> {
    #[cfg(target_os = "linux")]
    {
        Some(linux::inspect_live_udev(
            detected_pids,
            system.linux_install_kind.unwrap_or(LinuxInstallKind::Unknown),
        ))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (system, detected_pids);
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::{LastExchangeRecord, RuntimeDeviceRecord, SkipReason};
    use crate::diagnostics::devices::{
        HidApiDeviceEntry, HidApiSnapshot, SystemHidInterface, SystemUsbDevice,
        correlate_diagnostics, parse_hid_report_descriptor,
    };
    use crate::diagnostics::linux::{
        PACKAGE_UDEV_RULE_NAME, detect_install_kind, detect_session_type_from_env,
        inspect_sysfs_usb_tree, inspect_udev_rules, parse_os_release,
    };
    use crate::diagnostics::privacy::{
        classify_linux_errno, classify_raw_error_message, classify_windows_error_code,
        opaque_path_token, sanitize_distro_name_with_secrets, sanitize_usb_string_with_secrets,
    };
    use crate::diagnostics::windows::{format_windows_os_name, parse_windows_pnp_ids};
    use crate::level::AudioInputInventory;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn unique_temp_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "fifine-lite-diag-test-{}-{}-{}",
            std::process::id(),
            label,
            id
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    fn windows_system() -> SystemInfo {
        SystemInfo {
            app_version: "0.3.6".to_owned(),
            os_name: "Windows 11 24H2 (build 26100)".to_owned(),
            arch: "x86_64".to_owned(),
            linux_distro: None,
            linux_kernel: None,
            session_type: None,
            linux_install_kind: None,
        }
    }

    fn cachyos_system() -> SystemInfo {
        SystemInfo {
            app_version: "0.3.6".to_owned(),
            os_name: "Linux".to_owned(),
            arch: "x86_64".to_owned(),
            linux_distro: Some("CachyOS".to_owned()),
            linux_kernel: Some("6.12.6-2-cachyos".to_owned()),
            session_type: Some("Wayland".to_owned()),
            linux_install_kind: Some(LinuxInstallKind::ArchPackage),
        }
    }

    /// Standard vendor HID report descriptor: Usage Page 0xFF00, Usage 0x55AA,
    /// Application collection, 256-byte Input and 256-byte Output reports, no Report ID.
    fn sample_vendor_hid_descriptor() -> Vec<u8> {
        vec![
            0x06, 0x00, 0xff, // Usage Page (0xFF00)
            0x0a, 0xaa, 0x55, // Usage (0x55AA)
            0xa1, 0x01,       // Collection (Application)
            0x75, 0x08,       //   Report Size (8)
            0x96, 0x00, 0x01, //   Report Count (256)
            0x81, 0x02,       //   Input (Data,Var,Abs)
            0x96, 0x00, 0x01, //   Report Count (256)
            0x91, 0x02,       //   Output (Data,Var,Abs)
            0xc0,             // End Collection
        ]
    }

    /// Consumer Control descriptor: Usage Page 0x000C, Usage 0x0001, 1-byte Input, Report ID 1.
    fn sample_consumer_hid_descriptor() -> Vec<u8> {
        vec![
            0x05, 0x0c, // Usage Page (Consumer)
            0x09, 0x01, // Usage (Consumer Control)
            0xa1, 0x01, // Collection (Application)
            0x85, 0x01, //   Report ID (1)
            0x75, 0x08, //   Report Size (8)
            0x95, 0x01, //   Report Count (1)
            0x81, 0x02, //   Input
            0xc0,       // End Collection
        ]
    }

    #[test]
    fn parses_windows_pnp_ids_and_os_version() {
        let parsed = parse_windows_pnp_ids("USB\\VID_3142&PID_01A9&REV_0100&MI_00\\7&12345&0&0000");
        assert_eq!(parsed.vendor_id, Some(0x3142));
        assert_eq!(parsed.product_id, Some(0x01a9));
        assert_eq!(parsed.bcd_device, Some(0x0100));
        assert_eq!(parsed.interface_number, Some(0));

        let win11 = format_windows_os_name(Some("Windows 10 Pro"), Some("24H2"), Some("26100"));
        assert_eq!(win11, "Windows 11 Pro 24H2 (build 26100)");
    }

    #[test]
    fn parses_hid_report_descriptors_for_vendor_and_consumer_collections() {
        let vendor = parse_hid_report_descriptor(&sample_vendor_hid_descriptor());
        assert_eq!(vendor.len(), 1);
        assert_eq!(vendor[0].usage_page, 0xff00);
        assert_eq!(vendor[0].usage, 0x55aa);
        assert_eq!(vendor[0].report_lengths.input, Some(256));
        assert_eq!(vendor[0].report_lengths.output, Some(256));
        assert_eq!(vendor[0].report_lengths.feature, None);
        assert_eq!(vendor[0].report_lengths.report_ids, ReportIdInfo::None);
        assert_eq!(vendor[0].report_lengths.unit, LengthUnit::BytesPayloadOnly);

        let consumer = parse_hid_report_descriptor(&sample_consumer_hid_descriptor());
        assert_eq!(consumer.len(), 1);
        assert_eq!(consumer[0].usage_page, 0x000c);
        assert_eq!(consumer[0].usage, 0x0001);
        assert_eq!(consumer[0].report_lengths.input, Some(1));
        assert_eq!(consumer[0].report_lengths.report_ids, ReportIdInfo::Present(vec![1]));
    }

    #[test]
    fn packaged_rule_includes_usb_access_for_control_only_am8() {
        let root = unique_temp_dir("am8-rules");
        fs::write(
            root.join(PACKAGE_UDEV_RULE_NAME),
            include_str!("../../packaging/linux/70-fifine-lite.rules"),
        )
        .unwrap();
        let rules = inspect_udev_rules(
            &root.join("etc"),
            &root,
            &[0xa010, 0x0066, 0x0038],
            LinuxInstallKind::ArchPackage,
        );
        assert!(rules.rules[0].am8_usb_uaccess && rules.rules[0].covers_detected_pids);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn fedora_am8_without_control_hidraw_distinguishes_usb_access_from_b5() {
        let root = unique_temp_dir("am8-fedora");
        let device = root.join("1-4");
        let hid = device.join("interface3").join("0003:3142:A010.0001".replace(':', "_"));
        fs::create_dir_all(hid.join("hidraw/hidraw1")).unwrap();
        fs::create_dir_all(device.join("interface4")).unwrap();
        for (f, v) in [
            ("idVendor", "3142"),
            ("idProduct", "a010"),
            ("busnum", "1"),
            ("devnum", "17"),
            ("interface3/bInterfaceNumber", "03"),
            ("interface3/bInterfaceClass", "03"),
            ("interface4/bInterfaceNumber", "04"),
            ("interface4/bInterfaceClass", "03"),
            ("interface4/bNumEndpoints", "00"),
        ] {
            fs::write(device.join(f), v).unwrap();
        }
        fs::write(hid.join("report_descriptor"), sample_consumer_hid_descriptor()).unwrap();
        let simulate = |rw, runtime: RuntimeDiagnosticsSnapshot| {
            let sys = inspect_sysfs_usb_tree(&root, &root, &|p| LinuxNodeAccess {
                node_present: true,
                user_rw: if p.ends_with("bus/usb/001/017") {
                    rw
                } else {
                    AccessCheckResult::Allowed
                },
                ..Default::default()
            });
            assert!(!sys[0].usb_interfaces[1].has_hid_child);
            assert_eq!(sys[0].hid_interfaces.len(), 1);
            correlate_diagnostics(
                DiagnosticsMode::Extended,
                cachyos_system(),
                sys,
                HidApiSnapshot {
                    available: true,
                    error: None,
                    devices: vec![],
                },
                None,
                &runtime,
                None,
            )
        };
        let denied = simulate(AccessCheckResult::Denied { os_code: Some(13) }, Default::default());
        assert_eq!(denied.devices[0].status, DeviceStatusKind::AccessDenied);
        assert!(format_report(&denied).contains("usbfs) user rw=denied (errno 13)"));
        let missing = simulate(AccessCheckResult::Allowed, Default::default());
        assert_eq!(missing.devices[0].status, DeviceStatusKind::ControlNodeMissing);
        assert!(format_report(&missing).contains("MI_04: endpoints=0"));
        let success = simulate(
            AccessCheckResult::Allowed,
            RuntimeDiagnosticsSnapshot {
                records: vec![RuntimeDeviceRecord {
                    path_token: opaque_path_token("1-4"),
                    product_id: 0xa010,
                    interface_number: 4,
                    connected: true,
                    open: OpenOutcome::Success,
                    b5: B5ProbeOutcome::Verified {
                        version: [0, 7, 4],
                        build: [2, 43, 2, 2, 23, 2],
                    },
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        assert_eq!(success.devices[0].status, DeviceStatusKind::Connected);
        assert!(format_report(&success).contains("B5 0.7.4"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn issue_5_a9_consumer_output_is_not_genie_control() {
        let collections = [(11, 5, 2, 0, 2), (12, 1, 16, 16, 1)]
            .into_iter()
            .map(|(page, usage, input, output, id)| SystemHidInterface {
                path_token: None,
                interface_number: Some(3),
                usage_page: Some(page),
                usage: Some(usage),
                report_lengths: ReportLengthInfo {
                    input: Some(input),
                    output: Some(output),
                    feature: Some(0),
                    report_ids: ReportIdInfo::Present(vec![id]),
                    unit: LengthUnit::BytesIncludingReportId,
                    fields: vec!["sample control".into()],
                },
                linux_access: None,
                open: OpenOutcome::Success,
            })
            .collect();
        let dev = SystemUsbDevice {
            group_token: 4,
            vendor_id: 0x3142,
            product_id: 0x01a9,
            bcd_device: Some(0x100),
            manufacturer: None,
            product: Some("USB Microphone".into()),
            usb_interfaces: vec![],
            hid_interfaces: collections,
        };
        for mode in [DiagnosticsMode::Extended, DiagnosticsMode::Standard] {
            let report = correlate_diagnostics(
                mode,
                windows_system(),
                vec![dev.clone()],
                HidApiSnapshot {
                    available: true,
                    error: None,
                    devices: vec![],
                },
                None,
                &Default::default(),
                None,
            );
            assert!(
                report.devices[0]
                    .hid_interfaces
                    .iter()
                    .all(|h| !h.selection.is_selected())
            );
            let text = format_report(&report);
            assert!(text.contains("02A9 control protocol is disabled"));
            assert_eq!(
                text.contains("16-byte maximum Output"),
                mode == DiagnosticsMode::Extended
            );
            assert_eq!(text.contains("sample control"), mode == DiagnosticsMode::Extended);
        }
    }

    #[test]
    fn scenario_issue_5_a9_01a9_without_hid_reports_audio_and_missing_hid_clearly() {
        let sys_usb = vec![SystemUsbDevice {
            group_token: 101,
            vendor_id: 0x3142,
            product_id: 0x01a9,
            bcd_device: Some(0x0100),
            manufacturer: Some("FIFINE".to_owned()),
            product: Some("FIFINE A9".to_owned()),
            usb_interfaces: vec![
                UsbInterfaceSummary {
                    interface_number: Some(0),
                    class_label: "MEDIA".to_owned(),
                    driver_label: Some("usbaudio".to_owned()),
                    has_hid_child: false,
                    endpoints: None,
                    usbfs: None,
                    usbfs_open: OpenOutcome::NotTested,
                },
                UsbInterfaceSummary {
                    interface_number: Some(1),
                    class_label: "MEDIA".to_owned(),
                    driver_label: Some("usbaudio".to_owned()),
                    has_hid_child: false,
                    endpoints: None,
                    usbfs: None,
                    usbfs_open: OpenOutcome::NotTested,
                },
            ],
            hid_interfaces: Vec::new(),
        }];
        let audio = AudioInputInventory::from_device_names(["Microphone (FIFINE A9)"]);
        let report = correlate_diagnostics(
            DiagnosticsMode::Standard,
            windows_system(),
            sys_usb,
            HidApiSnapshot {
                available: true,
                error: None,
                devices: Vec::new(),
            },
            Some(&audio),
            &RuntimeDiagnosticsSnapshot::default(),
            None,
        );

        assert_eq!(report.devices.len(), 1);
        let dev = &report.devices[0];
        assert_eq!(dev.status, DeviceStatusKind::NoHidInterface);
        assert!(matches!(dev.profile_match, ProfileMatch::Alias(_)));
        assert_eq!(dev.audio_input, AudioMatchStatus::DetectedExact);

        let text = format_report(&report);
        assert!(text.contains("VID:PID: 3142:01A9"));
        assert!(text.contains("USB release: 0100"));
        assert!(text.contains("Profile: A9 (fallback alias, unconfirmed revision)"));
        assert!(text.contains("Audio input: detected (exact match)"));
        assert!(text.contains("HID interfaces: none detected"));
        assert!(text.contains("absence of HID alone does not prove no software control exists"));

        // Technical card must never substitute bcdDevice (0100) for firmware version.
        let card = technical_card_for_device(dev);
        assert_eq!(card.product_id_hex, "01A9");
        assert_eq!(card.usb_release_bcd, "0100");
        assert_eq!(card.firmware_version, "unknown");
    }

    #[test]
    fn scenario_unknown_pid_and_two_identical_devices_use_temporary_numbers_without_serials() {
        let sys_usb = vec![
            SystemUsbDevice {
                group_token: 1,
                vendor_id: 0x3142,
                product_id: 0x9999,
                bcd_device: None,
                manufacturer: Some("FIFINE".to_owned()),
                product: None,
                usb_interfaces: Vec::new(),
                hid_interfaces: vec![SystemHidInterface {
                    path_token: Some(opaque_path_token("\\\\?\\hid#vid_3142&pid_9999#unit1")),
                    interface_number: Some(2),
                    usage_page: Some(0xff00),
                    usage: Some(0x55aa),
                    report_lengths: ReportLengthInfo::default(),
                    open: OpenOutcome::NotTested,
                    linux_access: None,
                }],
            },
            SystemUsbDevice {
                group_token: 2,
                vendor_id: 0x3142,
                product_id: 0x01a8,
                bcd_device: Some(0x0100),
                manufacturer: Some("FIFINE".to_owned()),
                product: Some("FIFINE AM8 Pro".to_owned()),
                usb_interfaces: Vec::new(),
                hid_interfaces: vec![SystemHidInterface {
                    path_token: Some(opaque_path_token("unit-a-path")),
                    interface_number: Some(4),
                    usage_page: Some(0xff00),
                    usage: Some(0x55aa),
                    report_lengths: ReportLengthInfo::default(),
                    open: OpenOutcome::Success,
                    linux_access: None,
                }],
            },
            SystemUsbDevice {
                group_token: 3,
                vendor_id: 0x3142,
                product_id: 0x01a8,
                bcd_device: Some(0x0100),
                manufacturer: Some("FIFINE".to_owned()),
                product: Some("FIFINE AM8 Pro".to_owned()),
                usb_interfaces: Vec::new(),
                hid_interfaces: vec![SystemHidInterface {
                    path_token: Some(opaque_path_token("unit-b-path")),
                    interface_number: Some(4),
                    usage_page: Some(0xff00),
                    usage: Some(0x55aa),
                    report_lengths: ReportLengthInfo::default(),
                    open: OpenOutcome::Success,
                    linux_access: None,
                }],
            },
        ];

        let report = correlate_diagnostics(
            DiagnosticsMode::Standard,
            windows_system(),
            sys_usb,
            HidApiSnapshot {
                available: true,
                error: None,
                devices: Vec::new(),
            },
            None,
            &RuntimeDiagnosticsSnapshot::default(),
            None,
        );

        assert_eq!(report.devices.len(), 3);
        assert_eq!(report.devices[0].temp_index, 1);
        assert_eq!(report.devices[0].status, DeviceStatusKind::UnknownModel);
        assert_eq!(report.devices[1].temp_index, 2);
        assert_eq!(report.devices[2].temp_index, 3);

        let text = format_report(&report);
        assert!(text.contains("[USB Device 1]"));
        assert!(text.contains("[USB Device 2]"));
        assert!(text.contains("[USB Device 3]"));
        assert!(text.contains("USB release: unknown"));
        assert!(text.contains("Product: unknown"));
        assert!(!text.contains("unit-a-path"));
        assert!(!text.contains("unit-b-path"));
    }

    #[test]
    fn scenario_issue_4_linux_sysfs_udev_shadowing_dynamic_hidraw_and_access_denied() {
        let root = unique_temp_dir("linux-cachyos");
        let sysfs_usb = root.join("sys_usb");
        let dev_root = root.join("dev");
        let etc_udev = root.join("etc_udev");
        let usr_lib_udev = root.join("usr_lib_udev");

        // Build synthetic sysfs tree for AM8 (3142:a010) on bus port 1-4 using hidraw9 & hidraw11
        // (proving zero hardcoding to hidraw3).
        let dev_dir = sysfs_usb.join("1-4");
        fs::create_dir_all(&dev_dir).unwrap();
        fs::write(dev_dir.join("idVendor"), "3142\n").unwrap();
        fs::write(dev_dir.join("idProduct"), "a010\n").unwrap();
        fs::write(dev_dir.join("bcdDevice"), "0100\n").unwrap();
        fs::write(dev_dir.join("manufacturer"), "FIFINE\n").unwrap();
        fs::write(dev_dir.join("product"), "FIFINE AM8\n").unwrap();
        // Put a fake serial file to prove inspect_sysfs_usb_tree never reads or leaks it.
        fs::write(dev_dir.join("serial"), "SECRET-SERIAL-99887766\n").unwrap();

        let iface0 = if cfg!(windows) { dev_dir.join("iface_0") } else { sysfs_usb.join("1-4:1.0") };
        fs::create_dir_all(&iface0).unwrap();
        fs::write(iface0.join("bInterfaceNumber"), "00\n").unwrap();
        fs::write(iface0.join("bInterfaceClass"), "01\n").unwrap();

        let iface3 = if cfg!(windows) { dev_dir.join("iface_3") } else { sysfs_usb.join("1-4:1.3") };
        let iface3_hid = iface3.join(if cfg!(windows) { "hid_3142_a010_0004" } else { "0003:3142:A010.0004" });
        fs::create_dir_all(iface3_hid.join("hidraw").join("hidraw9")).unwrap();
        fs::write(iface3.join("bInterfaceNumber"), "03\n").unwrap();
        fs::write(iface3.join("bInterfaceClass"), "03\n").unwrap();
        fs::write(iface3_hid.join("report_descriptor"), sample_consumer_hid_descriptor()).unwrap();

        let iface4 = if cfg!(windows) { dev_dir.join("iface_4") } else { sysfs_usb.join("1-4:1.4") };
        let iface4_hid = iface4.join(if cfg!(windows) { "hid_3142_a010_0005" } else { "0003:3142:A010.0005" });
        fs::create_dir_all(iface4_hid.join("hidraw").join("hidraw11")).unwrap();
        fs::write(iface4.join("bInterfaceNumber"), "04\n").unwrap();
        fs::write(iface4.join("bInterfaceClass"), "03\n").unwrap();
        fs::write(iface4_hid.join("report_descriptor"), sample_vendor_hid_descriptor()).unwrap();

        // Build synthetic udev dirs where an old manual /etc copy shadows /usr/lib package rule.
        fs::create_dir_all(&etc_udev).unwrap();
        fs::create_dir_all(&usr_lib_udev).unwrap();
        fs::write(
            etc_udev.join(PACKAGE_UDEV_RULE_NAME),
            "SUBSYSTEM==\"hidraw\", ATTRS{idVendor}==\"3142\", ATTRS{idProduct}==\"01a8\", TAG+=\"uaccess\"\n",
        )
        .unwrap();
        fs::write(
            usr_lib_udev.join(PACKAGE_UDEV_RULE_NAME),
            "SUBSYSTEM==\"hidraw\", ATTRS{idVendor}==\"3142\", ATTRS{idProduct}==\"01a8|a010\", TAG+=\"uaccess\"\n",
        )
        .unwrap();

        let sys_usb = inspect_sysfs_usb_tree(&sysfs_usb, &dev_root, &|path| {
            let name = path.file_name().unwrap().to_string_lossy();
            assert!(name == "hidraw9" || name == "hidraw11");
            LinuxNodeAccess {
                node_present: true,
                mode_octal: Some(0o600),
                has_acl: Some(false),
                user_rw: AccessCheckResult::Denied { os_code: Some(13) },
            }
        });
        assert_eq!(sys_usb.len(), 1);
        assert_eq!(sys_usb[0].hid_interfaces.len(), 2);

        let distro = parse_os_release("NAME=\"CachyOS Linux\"\nPRETTY_NAME=\"CachyOS\"\nID=cachyos\nID_LIKE=arch\n");
        assert_eq!(distro.display_name, "CachyOS");
        let install_kind = detect_install_kind(&distro, true, true);
        assert_eq!(install_kind, LinuxInstallKind::ArchPackage);
        assert_eq!(
            detect_session_type_from_env(Some("wayland"), Some("wayland-1"), None, Some("secret-hypr-id")),
            "Wayland"
        );

        let udev = inspect_udev_rules(&etc_udev, &usr_lib_udev, &[0xa010], install_kind);
        assert!(udev.package_rule_present);
        assert!(udev.shadowed_by_etc_rule);
        assert!(udev.hint.as_deref().unwrap().contains("overrides the packaged rule"));
        assert!(udev.hint.as_deref().unwrap().contains("Do not run FIFINE Lite as root"));

        let report = correlate_diagnostics(
            DiagnosticsMode::Standard,
            cachyos_system(),
            sys_usb,
            HidApiSnapshot {
                available: true,
                error: None,
                devices: Vec::new(), // hidapi didn't enumerate due to permissions / backend
            },
            Some(&AudioInputInventory::from_device_names(["FIFINE AM8"])),
            &RuntimeDiagnosticsSnapshot::default(),
            Some(udev),
        );

        let dev = &report.devices[0];
        assert_eq!(dev.status, DeviceStatusKind::AccessDenied);
        assert_eq!(
            dev.hid_interfaces[0].selection,
            SelectionDecision::Skipped(SkipReason::ConsumerControls)
        );
        assert_eq!(dev.hid_interfaces[1].selection, SelectionDecision::Exact);
        assert!(dev.hid_interfaces[1].in_system_enum);
        assert!(!dev.hid_interfaces[1].in_hidapi_enum);

        let text = format_report(&report);
        assert!(text.contains("OS: CachyOS x86_64"));
        assert!(text.contains("Session: Wayland"));
        assert!(text.contains("Manual override (/etc/udev/rules.d): overrides package rule"));
        assert!(text.contains("Enumerated by: system only (not listed by hidapi)"));
        assert!(text.contains("Access: hidraw present, mode 0600, acl none, user rw=denied (errno 13)"));
        // Verify zero leakage of dynamic node name, sysfs path, or serial!
        assert!(!text.contains("hidraw9"));
        assert!(!text.contains("hidraw11"));
        assert!(!text.contains("SECRET-SERIAL-99887766"));
        assert!(!text.contains("secret-hypr-id"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scenario_am8_b5_build_bytes_only_appear_in_extended_mode_after_valid_parse() {
        let token = opaque_path_token("/dev/hidraw5");
        let hid_entry = HidApiDeviceEntry {
            path_token: token,
            vendor_id: 0x3142,
            product_id: 0xa010,
            bcd_device: Some(0x0100),
            manufacturer: Some("FIFINE".to_owned()),
            product: Some("FIFINE AM8".to_owned()),
            interface_number: 4,
            usage_page: 0xff00,
            usage: 0x55aa,
            unit_token: "am8-1".to_owned(),
            extended_open: OpenOutcome::Success,
            extended_b5: B5ProbeOutcome::NotTested,
            probe_latency_ms: Some(72),
        };
        let runtime = RuntimeDiagnosticsSnapshot {
            hidapi_init_error: None,
            records: vec![RuntimeDeviceRecord {
                path_token: token,
                product_id: 0xa010,
                interface_number: 4,
                usage_page: 0xff00,
                usage: 0x55aa,
                connected: false,
                open: OpenOutcome::Success,
                last_exchange: LastExchangeRecord {
                    stage: ExchangeStage::Am8B5GetReport,
                    timed_out: false,
                    response_len: Some(256),
                    error: None,
                    os_code: None,
                },
                b5: B5ProbeOutcome::UnsupportedVersion {
                    version: [0, 7, 3],
                    build: [0x02, 0x2b, 0x02, 0x02, 0x17, 0x01],
                },
            }],
        };

        let standard = correlate_diagnostics(
            DiagnosticsMode::Standard,
            cachyos_system(),
            Vec::new(),
            HidApiSnapshot {
                available: true,
                error: None,
                devices: vec![hid_entry.clone()],
            },
            None,
            &runtime,
            None,
        );
        let standard_text = format_report(&standard);
        assert!(standard_text.contains("Firmware: B5 0.7.3"));
        assert!(!standard_text.contains("02 2B 02 02 17 01"));
        assert!(!standard_text.to_ascii_lowercase().contains("flash"));

        let extended = correlate_diagnostics(
            DiagnosticsMode::Extended,
            cachyos_system(),
            Vec::new(),
            HidApiSnapshot {
                available: true,
                error: None,
                devices: vec![hid_entry],
            },
            None,
            &runtime,
            None,
        );
        let extended_text = format_report(&extended);
        assert!(extended_text.contains("build 02 2B 02 02 17 01"));
        // Copy and save share the exact same formatted string.
        assert_eq!(extended_text, format_report(&extended));
    }

    #[test]
    fn privacy_sanitizer_strips_pii_and_diagnostics_stay_english_when_app_is_russian() {
        let secrets = ["IvanPetrov", "WORKSTATION-99"];
        assert_eq!(
            sanitize_usb_string_with_secrets(Some("FIFINE AM8 Pro"), &secrets),
            Some("FIFINE AM8 Pro".to_owned())
        );
        assert_eq!(
            sanitize_usb_string_with_secrets(Some("C:\\Users\\IvanPetrov\\hid"), &secrets),
            None
        );
        assert_eq!(
            sanitize_usb_string_with_secrets(Some("/home/IvanPetrov/device"), &secrets),
            None
        );
        assert_eq!(
            sanitize_usb_string_with_secrets(Some("FIFINE IvanPetrov A1B2C3D4E5F6"), &secrets),
            Some("FIFINE".to_owned())
        );
        assert_eq!(
            sanitize_distro_name_with_secrets("Arch Linux WORKSTATION-99", &secrets),
            "Arch Linux"
        );

        // Localized Russian OS error containing user path & device path must collapse to fixed English enum.
        let (cat_text, _) = classify_raw_error_message(
            "Отказано в доступе: \\\\?\\hid#vid_3142&pid_01a8#7&1234 C:\\Users\\IvanPetrov",
        );
        assert_eq!(cat_text, IoErrorCategory::AccessDenied);
        #[cfg(windows)]
        {
            let (cat, code) = classify_raw_error_message(
                "Отказано в доступе (0x00000005): \\\\?\\hid#vid_3142&pid_01a8#7&1234 C:\\Users\\IvanPetrov",
            );
            assert_eq!(cat, IoErrorCategory::AccessDenied);
            assert_eq!(code, Some(5));
        }
        #[cfg(not(windows))]
        {
            let (cat, code) = classify_raw_error_message(
                "Отказано в доступе (errno 13): /dev/hidraw3 /home/IvanPetrov",
            );
            assert_eq!(cat, IoErrorCategory::AccessDenied);
            assert_eq!(code, Some(13));
        }
        assert_eq!(classify_windows_error_code(32), IoErrorCategory::Busy);
        assert_eq!(classify_linux_errno(13), IoErrorCategory::AccessDenied);

        // Switch app UI language to Russian and verify all diagnostics remain strictly English ASCII.
        let previous = crate::i18n::is_russian();
        crate::i18n::set_russian(true);

        let report = correlate_diagnostics(
            DiagnosticsMode::Standard,
            cachyos_system(),
            Vec::new(),
            HidApiSnapshot {
                available: true,
                error: None,
                devices: vec![HidApiDeviceEntry {
                    path_token: 42,
                    vendor_id: 0x3142,
                    product_id: 0xa010,
                    bcd_device: Some(0x0100),
                    manufacturer: Some("FIFINE".to_owned()),
                    product: Some("FIFINE AM8".to_owned()),
                    interface_number: 3, // wrong interface for AM8
                    usage_page: 0xff00,
                    usage: 0x55aa,
                    unit_token: "u".to_owned(),
                    extended_open: OpenOutcome::NotTested,
                    extended_b5: B5ProbeOutcome::NotTested,
                    probe_latency_ms: None,
                }],
            },
            None,
            &RuntimeDiagnosticsSnapshot::default(),
            None,
        );
        let text = format_report(&report);
        assert!(text.is_ascii(), "diagnostics output contained non-ASCII text: {text}");
        assert!(text.contains("expected interface 4, found 3"));

        crate::i18n::set_russian(previous);
    }

    #[test]
    fn passive_live_diagnostics_smoke_test_is_english_and_non_destructive() {
        let report = collect_standard();
        let text = format_report(&report);
        assert!(text.starts_with("FIFINE Lite Diagnostics\n"));
        assert!(text.contains("Mode: standard\n"));
        assert!(text.is_ascii(), "live diagnostics report contained non-ASCII: {text}");
    }

    #[test]
    fn missing_am8_control_node_keeps_consumer_open_separate_and_avoids_firmware_blame() {
        let root = unique_temp_dir("am8-missing-control-pr6");
        let usb = root.join("usb");
        let dev = usb.join("1-2");
        let consumer = dev.join("iface_3").join("hid");
        fs::create_dir_all(consumer.join("hidraw").join("hidraw17")).unwrap();
        fs::create_dir_all(dev.join("iface_4")).unwrap();
        fs::write(dev.join("idVendor"), "3142").unwrap();
        fs::write(dev.join("idProduct"), "a010").unwrap();
        for number in [3, 4] {
            let iface = dev.join(format!("iface_{number}"));
            fs::write(iface.join("bInterfaceNumber"), format!("{number:02}")).unwrap();
            fs::write(iface.join("bInterfaceClass"), "03").unwrap();
        }
        fs::write(dev.join("iface_4").join("bNumEndpoints"), "00").unwrap();
        fs::write(
            consumer.join("report_descriptor"),
            [0x05, 0x0c, 0x09, 0x01, 0xa1, 0x01, 0x75, 0x08, 0x95, 0x01, 0x81, 0x02, 0xc0],
        )
        .unwrap();

        let sys_usb = inspect_sysfs_usb_tree(&usb, &root.join("dev"), &|_| LinuxNodeAccess {
            node_present: true,
            mode_octal: Some(0o660),
            has_acl: Some(true),
            user_rw: AccessCheckResult::Allowed,
        });
        assert_eq!(sys_usb.len(), 1);
        assert!(sys_usb[0].usb_interfaces[0].has_hid_child);
        assert!(!sys_usb[0].usb_interfaces[1].has_hid_child);

        // Extended open on MI_03 consumer controls must never look like a valid AM8 B5 check.
        let consumer_entry = HidApiDeviceEntry {
            path_token: opaque_path_token("/dev/hidraw17"),
            vendor_id: 0x3142,
            product_id: 0xa010,
            bcd_device: Some(0x0100),
            manufacturer: Some("FIFINE".to_owned()),
            product: Some("FIFINE AM8".to_owned()),
            interface_number: 3,
            usage_page: 0x000c,
            usage: 0x0001,
            unit_token: "am8-consumer".to_owned(),
            extended_open: OpenOutcome::Success,
            extended_b5: B5ProbeOutcome::NotTested,
            probe_latency_ms: Some(4),
        };
        let report = correlate_diagnostics(
            DiagnosticsMode::Extended,
            cachyos_system(),
            sys_usb.clone(),
            HidApiSnapshot {
                available: true,
                error: None,
                devices: vec![consumer_entry],
            },
            None,
            &RuntimeDiagnosticsSnapshot::default(),
            None,
        );
        assert_eq!(report.devices.len(), 1);
        assert_eq!(report.devices[0].status, DeviceStatusKind::ControlNodeMissing);
        let text = format_report(&report);
        assert!(text.contains("Open: success"));
        assert!(!text.contains("Firmware:"));

        // Technical card must not blame firmware when MI_04 control node is missing.
        let card = technical_card_for_device(&report.devices[0]);
        assert!(card.available_features.contains(&"RGB control interface unavailable"));
        assert!(!card.available_features.contains(&"RGB lighting unavailable on this firmware"));

        // Mixed layout: one AM8 missing MI_04 control node + another AM8 with fallback vendor HID.
        let mut fallback = sys_usb[0].clone();
        fallback.group_token = opaque_path_token("1-3");
        fallback.hid_interfaces[0].path_token = Some(opaque_path_token("/dev/hidraw18"));
        fallback.hid_interfaces[0].usage_page = Some(0xff00);
        fallback.hid_interfaces[0].usage = Some(0x55aa);
        let mixed = correlate_diagnostics(
            DiagnosticsMode::Standard,
            cachyos_system(),
            vec![sys_usb[0].clone(), fallback],
            HidApiSnapshot {
                available: true,
                error: None,
                devices: Vec::new(),
            },
            None,
            &RuntimeDiagnosticsSnapshot::default(),
            None,
        );
        assert_eq!(mixed.devices[0].status, DeviceStatusKind::ControlNodeMissing);
        assert_eq!(mixed.devices[1].status, DeviceStatusKind::Detected);

        // Windows AM8 and AM8 Pro without vendor interface remain FilteredOut.
        let mut pro = sys_usb[0].clone();
        pro.product_id = 0x01a8;
        let pro_report = correlate_diagnostics(
            DiagnosticsMode::Standard,
            cachyos_system(),
            vec![pro],
            HidApiSnapshot { available: true, error: None, devices: Vec::new() },
            None,
            &RuntimeDiagnosticsSnapshot::default(),
            None,
        );
        assert_eq!(pro_report.devices[0].status, DeviceStatusKind::FilteredOut);

        let win_report = correlate_diagnostics(
            DiagnosticsMode::Standard,
            windows_system(),
            sys_usb,
            HidApiSnapshot { available: true, error: None, devices: Vec::new() },
            None,
            &RuntimeDiagnosticsSnapshot::default(),
            None,
        );
        assert_eq!(win_report.devices[0].status, DeviceStatusKind::FilteredOut);

        let _ = fs::remove_dir_all(&root);
    }
}
