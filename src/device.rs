//! HID discovery, commands and polling for the selected device, plus BM88 Pro lighting.
use crate::diagnostics::{
    DiagnosticsReport, collect_extended, collect_standard_with_runtime,
    privacy::{classify_hid_error, opaque_path_token},
};
use crate::level::{Consumer, LevelMonitor};
use crate::light::{Frame, LightMode, clock};
use crate::profile::{self, Profile, ProfileMatch, USAGE, USAGE_PAGE, VENDOR_ID};
use crate::protocol::{
    DeviceState, EqChannel, EqPoint, PATTERN_CUSTOM, QUERY_REPORT, Setting, arm_reports, eq_report,
    frame_report_with_format, parse_input_report, reset_report, setting_report,
};
use crate::transport::Transport;
use hidapi::HidApi;
use std::collections::HashMap;
use std::ffi::CString;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// A recognized device that is plugged in.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceInfo {
    /// Identifies this very unit while it stays plugged in (two of the same model differ).
    pub key: String,
    pub product_id: u16,
    pub profile: &'static Profile,
    pub supported: bool,
    pub b5: Option<[u8; 3]>,
    pub b5_outcome: B5ProbeOutcome,
}

pub enum WriteCommand {
    /// Control this device from now on.
    Select(String),
    Dsp(String, crate::dsp::Action),
    Setting(Setting, u8),
    Eq(String, EqChannel, Vec<EqPoint>),
    /// Custom lighting. `Some` shows the mode (frames keep streaming where the microphone
    /// needs them), `None` stops sending frames.
    Light(Option<LightMode>),
    /// Lighting per boom arm model, independent of the selected device.
    BoomArmLight(&'static str, Option<LightMode>),
    Reset,
    /// Triggers an immediate device rescan without dropping the current connection.
    Rescan,
    /// Clears cached unsupported/probe-failed latches and retries connecting (including AM8 B5).
    RetryConnection,
    /// Triggers an immediate state poll (used when retrying an EQ channel read).
    RefreshState,
    /// Runs standard or extended diagnostics off the UI thread, routing any active probe of
    /// an already-open device through this HID worker thread (no competing read thread).
    RunDiagnostics {
        extended: bool,
        reply: Sender<DiagnosticsReport>,
    },
    /// Optionally leaves a final frame on the ring, then ends the thread.
    Quit(Option<Frame>),
}

/// Why something did not work; the app words it in the user's language.
#[derive(Debug, Clone, PartialEq)]
pub enum Problem {
    NotFound,
    NotResponding,
    UnsupportedAm8(Option<[u8; 3]>),
    /// Transient or transport-level AM8 B5 probe failure (retriable without restarting Lite).
    Am8ProbeFailed(B5ProbeOutcome),
    CannotOpen(String),
    InvalidValue,
    InvalidEq,
}

pub enum DeviceEvent {
    /// The set of plugged-in recognized devices changed.
    Devices(Vec<DeviceInfo>),
    /// This device is now the one being controlled.
    Connected(DeviceInfo),
    /// The selected AM8 revision was detected but cannot be controlled.
    Unsupported(DeviceInfo),
    State(DeviceState),
    Dsp(String, Result<crate::dsp::View, String>),
    /// The controlled device is unplugged or stopped answering.
    Disconnected(Problem),
    /// A command was refused; the connection itself is fine.
    Rejected(Problem),
}

/// How often the state is read back.
const POLL: Duration = Duration::from_millis(750);
/// Interval between frames of an animation (Genie streams at 30 fps).
const FRAME: Duration = Duration::from_millis(33);
/// Interval between repeats of a still frame for microphones that drop custom colours
/// when frames stop arriving.
const KEEP_ALIVE: Duration = Duration::from_millis(150);
const ARM_FRAME: Duration = Duration::from_millis(50);
const ARM_KEEP_ALIVE: Duration = Duration::from_millis(500);
/// How often the list of plugged-in microphones is refreshed.
const RESCAN: Duration = Duration::from_millis(1500);
const RESCAN_CONNECTED: Duration = Duration::from_secs(3);
/// Unreadable state reports in a row before the connection is reopened.
const MAX_BAD_REPORTS: u32 = 5;

/// Sanitized, English-only I/O error classification shared by device worker and diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoErrorCategory {
    AccessDenied,
    Busy,
    NotFound,
    Timeout,
    Disconnected,
    Other,
}

impl IoErrorCategory {
    pub fn as_english(self) -> &'static str {
        match self {
            IoErrorCategory::AccessDenied => "access denied",
            IoErrorCategory::Busy => "device busy",
            IoErrorCategory::NotFound => "device not found",
            IoErrorCategory::Timeout => "timeout",
            IoErrorCategory::Disconnected => "disconnected",
            IoErrorCategory::Other => "I/O error",
        }
    }
}

/// Result of attempting to open a HID interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OpenOutcome {
    #[default]
    NotTested,
    Success,
    Failed {
        category: IoErrorCategory,
        os_code: Option<i32>,
    },
}

impl OpenOutcome {
    pub fn format_english(self) -> String {
        match self {
            OpenOutcome::NotTested => "not tested".to_owned(),
            OpenOutcome::Success => "success".to_owned(),
            OpenOutcome::Failed { category, os_code } => match os_code {
                Some(code) => format!("failed ({}, code {code})", category.as_english()),
                None => format!("failed ({})", category.as_english()),
            },
        }
    }
}

/// Stage where the latest device exchange or failure occurred.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExchangeStage {
    #[default]
    None,
    Open,
    Am8B5SetReport,
    Am8B5GetReport,
    StateWrite,
    StateRead,
    CommandWrite,
    LightFrameWrite,
    BoomArmWrite,
}

impl ExchangeStage {
    pub fn as_english(self) -> &'static str {
        match self {
            ExchangeStage::None => "none",
            ExchangeStage::Open => "open",
            ExchangeStage::Am8B5SetReport => "AM8 B5 SET_REPORT",
            ExchangeStage::Am8B5GetReport => "AM8 B5 GET_REPORT",
            ExchangeStage::StateWrite => "state query write",
            ExchangeStage::StateRead => "state report read",
            ExchangeStage::CommandWrite => "setting write",
            ExchangeStage::LightFrameWrite => "lighting frame write",
            ExchangeStage::BoomArmWrite => "boom arm lighting write",
        }
    }
}

/// Detailed result of probing AM8 B5 firmware.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum B5ProbeOutcome {
    #[default]
    NotTested,
    /// Verified B5 0.7.4 / 0.7.6 build `[2, 43, 2, 2, 23, 2]` where RGB streaming is allowed.
    Verified { version: [u8; 3], build: [u8; 6] },
    /// Known firmware version without RGB support (e.g. 0.7.3).
    UnsupportedVersion { version: [u8; 3], build: [u8; 6] },
    /// Valid B5 response whose version or build bytes are not yet verified.
    UnverifiedBuild { version: [u8; 3], build: [u8; 6] },
    SetReportFailed { category: IoErrorCategory, os_code: Option<i32> },
    GetReportFailed { category: IoErrorCategory, os_code: Option<i32> },
    Timeout,
    ShortResponse { len: usize },
    StaleOrUnexpectedResponse { len: usize },
}

impl B5ProbeOutcome {
    pub fn version(self) -> Option<[u8; 3]> {
        match self {
            B5ProbeOutcome::Verified { version, .. }
            | B5ProbeOutcome::UnsupportedVersion { version, .. }
            | B5ProbeOutcome::UnverifiedBuild { version, .. } => Some(version),
            _ => None,
        }
    }

    pub fn build_bytes(self) -> Option<[u8; 6]> {
        match self {
            B5ProbeOutcome::Verified { build, .. }
            | B5ProbeOutcome::UnsupportedVersion { build, .. }
            | B5ProbeOutcome::UnverifiedBuild { build, .. } => Some(build),
            _ => None,
        }
    }

    pub fn lighting_allowed(self) -> bool {
        matches!(self.version(), Some([0, 7, 4 | 6]))
    }

    pub fn format_english(self, include_build_bytes: bool) -> String {
        let format_build = |build: [u8; 6]| {
            format!(
                "{:02X} {:02X} {:02X} {:02X} {:02X} {:02X}",
                build[0], build[1], build[2], build[3], build[4], build[5]
            )
        };
        match self {
            B5ProbeOutcome::NotTested => "not tested".to_owned(),
            B5ProbeOutcome::Verified { version: [a, b, c], build } => {
                if include_build_bytes {
                    format!("B5 {a}.{b}.{c} (verified, build {})", format_build(build))
                } else {
                    format!("B5 {a}.{b}.{c} (verified)")
                }
            }
            B5ProbeOutcome::UnsupportedVersion { version: [a, b, c], build } => {
                if include_build_bytes {
                    format!(
                        "B5 {a}.{b}.{c} (unsupported for RGB, build {})",
                        format_build(build)
                    )
                } else {
                    format!("B5 {a}.{b}.{c}")
                }
            }
            B5ProbeOutcome::UnverifiedBuild { version: [a, b, c], build } => {
                if include_build_bytes {
                    format!(
                        "B5 {a}.{b}.{c} (unverified build {})",
                        format_build(build)
                    )
                } else {
                    format!("B5 {a}.{b}.{c} (unverified build)")
                }
            }
            B5ProbeOutcome::SetReportFailed { category, os_code } => match os_code {
                Some(code) => format!("SET_REPORT failed ({}, code {code})", category.as_english()),
                None => format!("SET_REPORT failed ({})", category.as_english()),
            },
            B5ProbeOutcome::GetReportFailed { category, os_code } => match os_code {
                Some(code) => format!("GET_REPORT failed ({}, code {code})", category.as_english()),
                None => format!("GET_REPORT failed ({})", category.as_english()),
            },
            B5ProbeOutcome::Timeout => "timeout waiting for B5 response".to_owned(),
            B5ProbeOutcome::ShortResponse { len } => format!("short response ({len} bytes)"),
            B5ProbeOutcome::StaleOrUnexpectedResponse { len } => {
                format!("stale or unexpected response ({len} bytes)")
            }
        }
    }
}

/// Reason why Lite's working HID filter skipped a collection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    UnknownProductId,
    UnconfirmedRevision,
    ConsumerControls,
    NonVendorUsagePage,
    BoomArmWrongUsage,
    BoomArmUnexpectedInterface { found: i32, expected: i32 },
    Am8RequiresExactUsage,
    Am8UnexpectedInterface { found: i32, expected: i32 },
    SupersededByExactCollection,
    DuplicateFallbackForUnit,
}

impl SkipReason {
    pub fn as_english(self) -> String {
        match self {
            SkipReason::UnconfirmedRevision => "unconfirmed revision, diagnostics only".to_owned(),
            SkipReason::UnknownProductId => "unknown product ID".to_owned(),
            SkipReason::ConsumerControls => "consumer controls".to_owned(),
            SkipReason::NonVendorUsagePage => "non-vendor usage page".to_owned(),
            SkipReason::BoomArmWrongUsage => "Boom arm expects usage 000C:0001".to_owned(),
            SkipReason::BoomArmUnexpectedInterface { found, expected } => {
                format!("Boom arm expects interface {expected}, found {found}")
            }
            SkipReason::Am8RequiresExactUsage => "AM8 expects usage FF00:55AA".to_owned(),
            SkipReason::Am8UnexpectedInterface { found, expected } => {
                format!("AM8 expects interface {expected}, found {found}")
            }
            SkipReason::SupersededByExactCollection => "superseded by exact collection".to_owned(),
            SkipReason::DuplicateFallbackForUnit => "duplicate fallback interface for unit".to_owned(),
        }
    }
}

/// Outcome of applying Lite's HID interface filter to a candidate collection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionDecision {
    Exact,
    Fallback,
    /// Matched the model's exact usage pair on an unexpected USB interface number
    /// (preferred interface was not present).
    FallbackUnexpectedInterface { found: i32, expected: i32 },
    Skipped(SkipReason),
}

impl SelectionDecision {
    pub fn is_selected(self) -> bool {
        matches!(
            self,
            SelectionDecision::Exact
                | SelectionDecision::Fallback
                | SelectionDecision::FallbackUnexpectedInterface { .. }
        )
    }

    pub fn format_english(self) -> String {
        match self {
            SelectionDecision::Exact => "exact".to_owned(),
            SelectionDecision::Fallback => "fallback".to_owned(),
            SelectionDecision::FallbackUnexpectedInterface { found, expected } => {
                format!("fallback (expected interface {expected}, found {found})")
            }
            SelectionDecision::Skipped(reason) => format!("skipped ({})", reason.as_english()),
        }
    }
}

/// Inputs to Lite's HID interface selection filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceCandidate {
    pub product_id: u16,
    pub usage_page: u16,
    pub usage: u16,
    pub interface_number: i32,
    /// Opaque unit token used strictly in memory to deduplicate fallback collections
    /// on the same physical unit. Never written into diagnostic reports.
    pub unit_token: String,
}

/// Evaluates every candidate HID collection with the exact filter used by `scan()`.
///
/// Preferred interface numbers (interface 4 for AM8, interface 1 for BM88 Pro) are selected
/// as `Exact`. When the preferred interface is absent, an exact usage-pair match on another
/// interface is accepted as `FallbackUnexpectedInterface` so devices are not silently hidden,
/// while arbitrary non-matching collections remain skipped.
pub fn evaluate_candidates(
    candidates: &[InterfaceCandidate],
) -> Vec<(ProfileMatch, SelectionDecision)> {
    let mut initial: Vec<(ProfileMatch, SelectionDecision)> = candidates
        .iter()
        .map(|candidate| {
            let profile_match = profile::match_product_id(candidate.product_id);
            let Some(profile) = profile_match.profile() else {
                return (profile_match, SelectionDecision::Skipped(SkipReason::UnknownProductId));
            };
            let decision = if !profile_match.is_confirmed_revision() {
                SelectionDecision::Skipped(SkipReason::UnconfirmedRevision)
            } else if profile.is_boom_arm() {
                if candidate.usage_page == 0x000c && candidate.usage == 0x0001 {
                    let preferred = if profile.product_id == 0x0088 { 1 } else { 0 };
                    if candidate.interface_number == preferred {
                        SelectionDecision::Exact
                    } else {
                        SelectionDecision::FallbackUnexpectedInterface {
                            found: candidate.interface_number,
                            expected: preferred,
                        }
                    }
                } else {
                    SelectionDecision::Skipped(SkipReason::BoomArmWrongUsage)
                }
            } else if profile.is_am8() {
                let exact_usage = candidate.usage_page == USAGE_PAGE && candidate.usage == USAGE;
                if !exact_usage {
                    if candidate.usage_page == 0x000c && candidate.usage == 0x0001 {
                        SelectionDecision::Skipped(SkipReason::ConsumerControls)
                    } else {
                        SelectionDecision::Skipped(SkipReason::Am8RequiresExactUsage)
                    }
                } else if candidate.interface_number != 4 {
                    SelectionDecision::FallbackUnexpectedInterface {
                        found: candidate.interface_number,
                        expected: 4,
                    }
                } else {
                    SelectionDecision::Exact
                }
            } else if candidate.usage_page == USAGE_PAGE && candidate.usage == USAGE {
                SelectionDecision::Exact
            } else if candidate.usage_page >= 0xff00 {
                SelectionDecision::Fallback
            } else if candidate.usage_page == 0x000c && candidate.usage == 0x0001 {
                SelectionDecision::Skipped(SkipReason::ConsumerControls)
            } else {
                SelectionDecision::Skipped(SkipReason::NonVendorUsagePage)
            };
            (profile_match, decision)
        })
        .collect();

    // Pass 2: if a model has an exact collection, drop its fallbacks;
    // otherwise keep at most one fallback interface per unit.
    let mut seen_fallback_units: Vec<(&'static str, &str)> = Vec::new();
    let models_with_exact: Vec<&'static str> = initial
        .iter()
        .filter_map(|(pm, decision)| {
            (*decision == SelectionDecision::Exact).then_some(pm.profile()?.id)
        })
        .collect();

    for (index, (pm, decision)) in initial.iter_mut().enumerate() {
        let is_fallback = matches!(
            *decision,
            SelectionDecision::Fallback | SelectionDecision::FallbackUnexpectedInterface { .. }
        );
        if !is_fallback {
            continue;
        }
        let Some(profile) = pm.profile() else {
            continue;
        };
        if models_with_exact.contains(&profile.id) {
            *decision = SelectionDecision::Skipped(SkipReason::SupersededByExactCollection);
            continue;
        }
        let unit = candidates[index].unit_token.as_str();
        if seen_fallback_units.iter().any(|(id, seen_unit)| *id == profile.id && *seen_unit == unit)
        {
            *decision = SelectionDecision::Skipped(SkipReason::DuplicateFallbackForUnit);
        } else {
            seen_fallback_units.push((profile.id, unit));
        }
    }

    initial
}

/// Bounded in-memory record of the most recent exchange event for a device interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LastExchangeRecord {
    pub stage: ExchangeStage,
    pub timed_out: bool,
    pub response_len: Option<usize>,
    pub error: Option<IoErrorCategory>,
    pub os_code: Option<i32>,
}

/// Latest runtime diagnostics observed by the device worker for one HID interface.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RuntimeDeviceRecord {
    /// Non-reversible token derived from the OS HID path for in-memory correlation only.
    pub path_token: u64,
    pub product_id: u16,
    pub interface_number: i32,
    pub usage_page: u16,
    pub usage: u16,
    pub connected: bool,
    pub open: OpenOutcome,
    pub last_exchange: LastExchangeRecord,
    pub b5: B5ProbeOutcome,
}

/// Bounded snapshot of the latest runtime device events kept in memory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeDiagnosticsSnapshot {
    pub hidapi_init_error: Option<IoErrorCategory>,
    pub records: Vec<RuntimeDeviceRecord>,
}

const MAX_RUNTIME_RECORDS: usize = 32;

#[derive(Default)]
struct RuntimeDiagnosticsStore {
    hidapi_init_error: Option<IoErrorCategory>,
    records: HashMap<u64, RuntimeDeviceRecord>,
}

impl RuntimeDiagnosticsStore {
    fn upsert(&mut self, record: RuntimeDeviceRecord) {
        if self.records.len() >= MAX_RUNTIME_RECORDS && !self.records.contains_key(&record.path_token)
        {
            // Keep memory bounded: drop disconnected entries first.
            if let Some(stale_key) = self
                .records
                .iter()
                .find(|(_, value)| !value.connected)
                .map(|(key, _)| *key)
            {
                self.records.remove(&stale_key);
            }
        }
        self.records.insert(record.path_token, record);
    }

    fn snapshot(&self) -> RuntimeDiagnosticsSnapshot {
        RuntimeDiagnosticsSnapshot {
            hidapi_init_error: self.hidapi_init_error,
            records: self.records.values().cloned().collect(),
        }
    }
}

fn runtime_store() -> &'static Mutex<RuntimeDiagnosticsStore> {
    static STORE: OnceLock<Mutex<RuntimeDiagnosticsStore>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(RuntimeDiagnosticsStore::default()))
}

/// Returns the latest bounded runtime diagnostics collected by the device worker.
pub fn latest_runtime_diagnostics() -> RuntimeDiagnosticsSnapshot {
    runtime_store()
        .lock()
        .map(|store| store.snapshot())
        .unwrap_or_default()
}

fn record_hidapi_init(error: Option<IoErrorCategory>) {
    if let Ok(mut store) = runtime_store().lock() {
        store.hidapi_init_error = error;
    }
}

fn update_runtime_record(found: &Found, mutate: impl FnOnce(&mut RuntimeDeviceRecord)) {
    let token = found.path_token;
    if let Ok(mut store) = runtime_store().lock() {
        let mut record = store.records.get(&token).cloned().unwrap_or(RuntimeDeviceRecord {
            path_token: token,
            product_id: found.product_id,
            interface_number: found.interface_number,
            usage_page: found.usage_page,
            usage: found.usage,
            ..RuntimeDeviceRecord::default()
        });
        record.product_id = found.product_id;
        record.interface_number = found.interface_number;
        record.usage_page = found.usage_page;
        record.usage = found.usage;
        mutate(&mut record);
        store.upsert(record);
    }
}

fn update_runtime_open_record(open: &Open, mutate: impl FnOnce(&mut RuntimeDeviceRecord)) {
    let token = open.path_token;
    if let Ok(mut store) = runtime_store().lock() {
        if let Some(record) = store.records.get_mut(&token) {
            mutate(record);
        }
    }
}

enum Failure {
    Rejected(Problem),
    /// The device is gone or not answering.
    Io {
        stage: ExchangeStage,
        category: IoErrorCategory,
        os_code: Option<i32>,
        timed_out: bool,
        response_len: Option<usize>,
    },
}

struct Found {
    #[cfg(target_os = "linux")]
    usb: Option<crate::am8_usb::Candidate>,
    info: DeviceInfo,
    path: CString,
    path_token: u64,
    product_id: u16,
    interface_number: i32,
    usage_page: u16,
    usage: u16,
}

impl Found {
    fn connect(&self, api: &HidApi) -> hidapi::HidResult<Transport> {
        #[cfg(target_os = "linux")]
        if let Some(unit) = &self.usb {
            return Ok(Transport::Usb(crate::am8_usb::Control::open(unit)?));
        }
        api.open_path(&self.path).map(Transport::Hid)
    }
}

struct Open {
    info: DeviceInfo,
    hid: Transport,
    path_token: u64,
}

/// Parses an AM8 B5 firmware report into a detailed diagnostic outcome.
pub fn parse_b5_response(report: &[u8]) -> B5ProbeOutcome {
    if report.is_empty() {
        return B5ProbeOutcome::ShortResponse { len: 0 };
    }
    let data = report.strip_prefix(&[0]).unwrap_or(report);
    if data.len() < 19 {
        return B5ProbeOutcome::ShortResponse { len: data.len() };
    }
    if data.len() > 256
        || !data.starts_with(&[0xa5, 0x5a, 0, 14, 0x42])
        || data[14..19] != [2, b'B', b'5', 1, 0x16]
    {
        return B5ProbeOutcome::StaleOrUnexpectedResponse { len: data.len() };
    }
    let version = [data[5], data[6], data[7]];
    let build = [data[8], data[9], data[10], data[11], data[12], data[13]];
    if matches!(version, [0, 7, 4 | 6]) && build == [2, 43, 2, 2, 23, 2] {
        B5ProbeOutcome::Verified { version, build }
    } else if matches!(version, [0, 7, 1 | 3]) {
        B5ProbeOutcome::UnsupportedVersion { version, build }
    } else {
        B5ProbeOutcome::UnverifiedBuild { version, build }
    }
}

// AM8 (3142:a010) reports USB 1.00 on both firmware versions.
#[cfg(test)]
fn b5_version(report: &[u8]) -> Option<[u8; 3]> {
    parse_b5_response(report).version()
}

#[cfg(test)]
fn am8_lighting(report: &[u8]) -> bool {
    parse_b5_response(report).lighting_allowed()
}

const AM8_PROBE_BUDGET: Duration = Duration::from_millis(450);

pub(crate) fn probe_am8_detailed(hid: &Transport) -> B5ProbeOutcome {
    // SET_REPORT followed by GET_REPORT (with bounded interrupt-IN fallback) on the same
    // handle. Strictly read-only: no firmware writes, no settings mutated.
    let mut query = [0; 257];
    query[1..6].copy_from_slice(&[0xa5, 0x5a, 0, 0, 0x16]);
    let deadline = Instant::now() + AM8_PROBE_BUDGET;
    let mut last_outcome = B5ProbeOutcome::NotTested;

    for attempt in 0..3 {
        if attempt > 0 && Instant::now() >= deadline {
            break;
        }
        if let Err(err) = hid.send_output_report(&query) {
            let (category, os_code) = classify_hid_error(&err);
            return B5ProbeOutcome::SetReportFailed { category, os_code };
        }
        let wait_ms = if attempt == 0 { 65 } else { 90 };
        let remaining = deadline.saturating_duration_since(Instant::now());
        thread::sleep(Duration::from_millis(wait_ms).min(remaining));

        let mut buf = [0; 257];
        match hid.get_input_report(&mut buf) {
            Ok(n) => {
                let outcome = parse_b5_response(&buf[..n]);
                if outcome.version().is_some() {
                    return outcome;
                }
                last_outcome = outcome;
            }
            Err(err) => {
                let (category, os_code) = classify_hid_error(&err);
                last_outcome = if category == IoErrorCategory::Timeout {
                    B5ProbeOutcome::Timeout
                } else {
                    B5ProbeOutcome::GetReportFailed { category, os_code }
                };
            }
        }

        // Fallback: some OS/driver stacks deliver the reply on the interrupt IN pipe.
        let remaining_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(75) as i32;
        if remaining_ms > 0 {
            let mut intr = [0; 257];
            if let Ok(n) = hid.read_timeout(&mut intr, remaining_ms) {
                if n > 0 {
                    let outcome = parse_b5_response(&intr[..n]);
                    if outcome.version().is_some() {
                        return outcome;
                    }
                    if matches!(
                        last_outcome,
                        B5ProbeOutcome::NotTested | B5ProbeOutcome::GetReportFailed { .. } | B5ProbeOutcome::Timeout
                    ) {
                        last_outcome = outcome;
                    }
                }
            }
        }
    }
    last_outcome
}

#[cfg(test)]
fn is_boom_arm_interface(usage_page: u16, usage: u16, interface: i32) -> bool {
    usage_page == 0x000c && usage == 0x0001 && interface == 1
}

/// Lists the control interface of every recognized device.
fn scan(api: &mut Option<HidApi>) -> Vec<Found> {
    let api = match api {
        Some(api) => {
            if let Err(err) = api.refresh_devices() {
                let (category, _) = classify_hid_error(&err);
                record_hidapi_init(Some(category));
                return Vec::new();
            }
            record_hidapi_init(None);
            api
        }
        None => match HidApi::new() {
            Ok(created) => {
                record_hidapi_init(None);
                api.insert(created)
            }
            Err(err) => {
                let (category, _) = classify_hid_error(&err);
                record_hidapi_init(Some(category));
                return Vec::new();
            }
        },
    };
    let raw_devices: Vec<_> = api
        .device_list()
        .filter(|device| device.vendor_id() == VENDOR_ID)
        .collect();
    let candidates: Vec<InterfaceCandidate> = raw_devices
        .iter()
        .map(|device| InterfaceCandidate {
            product_id: device.product_id(),
            usage_page: device.usage_page(),
            usage: device.usage(),
            interface_number: device.interface_number(),
            unit_token: device.serial_number().unwrap_or_default().to_owned(),
        })
        .collect();
    let evaluations = evaluate_candidates(&candidates);

    let mut devices = Vec::new();
    for (device, (profile_match, decision)) in raw_devices.into_iter().zip(evaluations) {
        if !decision.is_selected() || !profile_match.is_confirmed_revision() {
            continue;
        }
        let Some(profile) = profile_match.profile() else {
            continue;
        };
        let path = device.path().to_owned();
        let path_str = path.to_string_lossy();
        let path_token = opaque_path_token(&path_str);
        let key = format!("{}|{}", profile.id, path_str);
        let info = DeviceInfo {
            key,
            product_id: device.product_id(),
            profile,
            supported: true,
            b5: None,
            b5_outcome: B5ProbeOutcome::NotTested,
        };
        devices.push(Found {
            #[cfg(target_os = "linux")]
            usb: None,
            info,
            path,
            path_token,
            product_id: device.product_id(),
            interface_number: device.interface_number(),
            usage_page: device.usage_page(),
            usage: device.usage(),
        });
    }
    #[cfg(target_os = "linux")]
    if let Some(profile) = profile::by_id("am8") {
        for unit in crate::am8_usb::discover() {
            // Prefer a usable vendor hidraw collection on the same physical device.
            let parent = std::path::Path::new("/sys/bus/usb/devices")
                .join(&unit.name)
                .canonicalize()
                .ok();
            if devices.iter().filter(|d| d.product_id == 0xa010).any(|d| {
                let path = d.path.to_string_lossy();
                std::path::Path::new(&*path)
                    .file_name()
                    .and_then(|node| std::path::Path::new("/sys/class/hidraw").join(node).canonicalize().ok())
                    .is_some_and(|p| parent.as_ref().is_some_and(|dir| p.starts_with(dir)))
            }) {
                continue;
            }
            let key = format!("am8|usbfs|{}|{}", unit.name, unit.node.display());
            devices.push(Found {
                info: DeviceInfo {
                    key,
                    product_id: 0xa010,
                    profile,
                    supported: true,
                    b5: None,
                    b5_outcome: B5ProbeOutcome::NotTested,
                },
                path_token: opaque_path_token(&unit.name),
                path: CString::default(),
                usb: Some(unit),
                product_id: 0xa010,
                interface_number: 4,
                usage_page: USAGE_PAGE,
                usage: USAGE,
            });
        }
    }
    devices.sort_by_key(|device| (!device.info.supported, device.info.profile.is_boom_arm()));
    devices
}

fn write(device: &Transport, bytes: &[u8], stage: ExchangeStage) -> Result<(), Failure> {
    #[cfg(target_os = "linux")]
    let report;
    #[cfg(target_os = "linux")]
    let bytes = if bytes.len() < 257 {
        // Windows pads short microphone commands to the output report length.
        // hidraw sends the length supplied by the caller.
        report = padded_mic_report(bytes);
        &report[..]
    } else {
        bytes
    };
    match device.write(bytes) {
        Ok(written) if written >= bytes.len() => Ok(()),
        Ok(written) => Err(Failure::Io {
            stage,
            category: IoErrorCategory::Other,
            os_code: None,
            timed_out: false,
            response_len: Some(written),
        }),
        Err(err) => {
            let (category, os_code) = classify_hid_error(&err);
            Err(Failure::Io {
                stage,
                category,
                os_code,
                timed_out: category == IoErrorCategory::Timeout,
                response_len: None,
            })
        }
    }
}

#[cfg(target_os = "linux")]
fn padded_mic_report(bytes: &[u8]) -> [u8; 257] {
    let mut report = [0; 257];
    report[..bytes.len()].copy_from_slice(bytes);
    report
}

fn write_boom_arm(device: &Transport, frame: &Frame, leds: usize) -> Result<(), Failure> {
    for report in arm_reports(frame, leds) {
        match device.write(&report) {
            Ok(written) if written == report.len() => {}
            Ok(written) => {
                return Err(Failure::Io {
                    stage: ExchangeStage::BoomArmWrite,
                    category: IoErrorCategory::Other,
                    os_code: None,
                    timed_out: false,
                    response_len: Some(written),
                });
            }
            Err(err) => {
                let (category, os_code) = classify_hid_error(&err);
                return Err(Failure::Io {
                    stage: ExchangeStage::BoomArmWrite,
                    category,
                    os_code,
                    timed_out: category == IoErrorCategory::Timeout,
                    response_len: None,
                });
            }
        }
    }
    Ok(())
}

fn refresh_background_arms(
    arms: &mut Vec<Open>,
    api: &HidApi,
    present: &[Found],
    selected: Option<&Open>,
) {
    arms.retain(|arm| present.iter().any(|found| found.info.key == arm.info.key));
    for found in present.iter().filter(|found| found.info.profile.is_boom_arm()) {
        if selected.is_some_and(|open| open.info.key == found.info.key)
            || arms.iter().any(|arm| arm.info.key == found.info.key)
        {
            continue;
        }
        if let Ok(hid) = found.connect(api) {
            update_runtime_record(found, |record| {
                record.open = OpenOutcome::Success;
                record.connected = true;
            });
            arms.push(Open { info: found.info.clone(), hid, path_token: found.path_token });
        }
    }
}

fn write_setting(open: &Open, setting: Setting, value: u8) -> Result<(), Failure> {
    let profile = open.info.profile;
    let codes = &profile.codes;
    let invalid = || Failure::Rejected(Problem::InvalidValue);
    if profile.id == "am68" && let Some(packet) = crate::protocol::am68_extra(setting, value) {
        return write(&open.hid, &packet, ExchangeStage::CommandWrite);
    }
    let code = setting.code(codes).ok_or_else(invalid)?;
    let allowed = match setting {
        Setting::HeadphoneVolume if profile.id == "am68" => value <= 33,
        Setting::InputVolume | Setting::HeadphoneVolume => value <= profile.volume_max,
        Setting::Realtime => matches!(profile.id, "am9" | "a9") && value <= 1,
        Setting::AutoGain | Setting::MonitorMute | Setting::Reverb | Setting::RouteMic | Setting::RoutePc => false,
        Setting::MonitorMix => value <= profile.mix_max,
        Setting::LightPattern => {
            (1..=profile.patterns).contains(&value) || (profile.holds_custom_light && value == PATTERN_CUSTOM)
        }
        Setting::Voice => value == 0 || (2..=8).contains(&value),
        Setting::Noise => value <= profile.noise_levels,
        Setting::Pickup => (1..=4).contains(&value),
        Setting::LightSwitch | Setting::Mute | Setting::LowCut | Setting::MidBoost => value <= 1,
    };
    if !allowed {
        return Err(invalid());
    }
    let volume_mode = match setting {
        Setting::InputVolume => Some(0),
        Setting::HeadphoneVolume => Some(1),
        Setting::MonitorMix => Some(2),
        _ => None,
    };
    if let (Some(mode), Some(mode_code)) = (volume_mode, codes.volume_mode) {
        write(&open.hid, &setting_report(mode_code, mode), ExchangeStage::CommandWrite)?;
    }
    write(&open.hid, &setting_report(code, value), ExchangeStage::CommandWrite)?;
    if let ("am8pro", Setting::Voice, Some(realtime)) = (profile.id, setting, codes.realtime) {
        thread::sleep(Duration::from_millis(100));
        write(&open.hid, &setting_report(realtime, 1), ExchangeStage::CommandWrite)?;
    }
    Ok(())
}

/// `Ok(None)` is a report that could not be understood; the next poll usually succeeds.
fn read_state(open: &Open) -> Result<(Option<DeviceState>, usize), Failure> {
    let profile = open.info.profile;
    let Some(layout) = &profile.layout else {
        // Nothing to read; an empty write still shows whether the microphone is there.
        write(&open.hid, &QUERY_REPORT, ExchangeStage::StateWrite)?;
        return Ok((Some(DeviceState::default()), 0));
    };
    write(&open.hid, &QUERY_REPORT, ExchangeStage::StateWrite)?;
    let mut buffer = [0u8; 257];
    #[cfg(windows)]
    let length = open.hid.get_input_report(&mut buffer).map_err(|err| {
        let (category, os_code) = classify_hid_error(&err);
        Failure::Io {
            stage: ExchangeStage::StateRead,
            category,
            os_code,
            timed_out: category == IoErrorCategory::Timeout,
            response_len: None,
        }
    })?;
    #[cfg(windows)]
    return Ok((
        parse_input_report(&buffer[1..length.max(1)], layout, profile.has_eq).ok(),
        length,
    ));
    #[cfg(target_os = "linux")]
    {
        // Some kernel/firmware combinations expose the report only on the interrupt endpoint.
        if let Ok(length) = open.hid.get_input_report(&mut buffer) {
            if let Ok(state) = parse_input_report(linux_report_payload(&buffer[..length]), layout, profile.has_eq) {
                return Ok((Some(state), length));
            }
        }
        let length = open.hid.read_timeout(&mut buffer, 80).map_err(|err| {
            let (category, os_code) = classify_hid_error(&err);
            Failure::Io {
                stage: ExchangeStage::StateRead,
                category,
                os_code,
                timed_out: category == IoErrorCategory::Timeout,
                response_len: None,
            }
        })?;
        Ok((
            parse_input_report(linux_report_payload(&buffer[..length]), layout, profile.has_eq).ok(),
            length,
        ))
    }
}

#[cfg(target_os = "linux")]
fn linux_report_payload(report: &[u8]) -> &[u8] {
    report.strip_prefix(&[0]).unwrap_or(report)
}

fn b5_exchange_record(b5_outcome: B5ProbeOutcome) -> LastExchangeRecord {
    match b5_outcome {
        B5ProbeOutcome::SetReportFailed { category, os_code } => LastExchangeRecord {
            stage: ExchangeStage::Am8B5SetReport,
            timed_out: category == IoErrorCategory::Timeout,
            response_len: None,
            error: Some(category),
            os_code,
        },
        B5ProbeOutcome::GetReportFailed { category, os_code } => LastExchangeRecord {
            stage: ExchangeStage::Am8B5GetReport,
            timed_out: category == IoErrorCategory::Timeout,
            response_len: None,
            error: Some(category),
            os_code,
        },
        B5ProbeOutcome::Timeout => LastExchangeRecord {
            stage: ExchangeStage::Am8B5GetReport,
            timed_out: true,
            response_len: None,
            error: Some(IoErrorCategory::Timeout),
            os_code: None,
        },
        B5ProbeOutcome::ShortResponse { len } | B5ProbeOutcome::StaleOrUnexpectedResponse { len } => {
            LastExchangeRecord {
                stage: ExchangeStage::Am8B5GetReport,
                timed_out: false,
                response_len: Some(len),
                error: Some(IoErrorCategory::Other),
                os_code: None,
            }
        }
        B5ProbeOutcome::NotTested => LastExchangeRecord::default(),
        B5ProbeOutcome::Verified { .. }
        | B5ProbeOutcome::UnsupportedVersion { .. }
        | B5ProbeOutcome::UnverifiedBuild { .. } => LastExchangeRecord {
            stage: ExchangeStage::Am8B5GetReport,
            timed_out: false,
            response_len: Some(256),
            error: None,
            os_code: None,
        },
    }
}

const AM8_TRANSIENT_BACKOFF: Duration = Duration::from_secs(4);

pub fn spawn_device(
    level: LevelMonitor,
    emit: impl Fn(DeviceEvent) + Send + 'static,
) -> (Sender<WriteCommand>, JoinHandle<()>) {
    let (sender, receiver) = mpsc::channel::<WriteCommand>();
    let handle = thread::spawn(move || {
        let mut api: Option<HidApi> = None;
        let mut present: Vec<Found> = Vec::new();
        let mut open: Option<Open> = None;
        let mut dsp = crate::dsp::Controller::default();
        let mut dsp_interface = false;
        // The device the user picked; the first one found is used otherwise.
        let mut wanted: Option<String> = None;
        let mut light: Option<LightMode> = None;
        let mut arm_lights = std::collections::BTreeMap::<&'static str, LightMode>::new();
        let mut background_arms: Vec<Open> = Vec::new();
        let mut next_arm_frame = Instant::now();
        let mut unsupported_key: Option<String> = None;
        // Transient AM8 B5 probe failure backoff: never locks the device permanently.
        let mut am8_retry_after: Option<(String, Instant)> = None;
        // True once this connection has been told to keep showing our frames.
        let mut custom_held = false;
        let mut bad_reports = 0;
        let mut missing_reported = false;
        let mut next_poll = Instant::now();
        let mut next_frame = Instant::now();
        let mut next_scan = Instant::now();
        loop {
            // Still frames are repeated for microphones that would otherwise drop them.
            let microphone = open.as_ref().filter(|device| !device.info.profile.is_boom_arm());
            let frame_interval = match (microphone, light) {
                (Some(_), Some(mode)) if mode.animated() => Some(FRAME),
                (Some(open), Some(_)) if !open.info.profile.holds_custom_light => Some(KEEP_ALIVE),
                _ => None,
            };
            let mut wake = next_scan;
            if let Some((_, retry_at)) = &am8_retry_after {
                wake = wake.min(*retry_at);
            }
            if microphone.is_some_and(|mic| !mic.info.profile.is_am8()) {
                wake = wake.min(next_poll);
            }
            if frame_interval.is_some() {
                wake = wake.min(next_frame);
            }
            if !arm_lights.is_empty()
                && (!background_arms.is_empty() || open.as_ref().is_some_and(|device| device.info.profile.is_boom_arm()))
            {
                wake = wake.min(next_arm_frame);
            }
            let command = match receiver.recv_timeout(wake.saturating_duration_since(Instant::now())) {
                Ok(command) => Some(command),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            let mut arm_started = false;
            let mut diagnostics_request: Option<(bool, Sender<DiagnosticsReport>)> = None;
            let command = match command {
                Some(WriteCommand::RunDiagnostics { extended, reply }) => {
                    diagnostics_request = Some((extended, reply));
                    None
                }
                other => other,
            };
            match &command {
                Some(WriteCommand::Light(mode)) => {
                    light = *mode;
                    level.set_wanted(Consumer::Light, light.is_some_and(|mode| mode.needs_level()));
                    if light.is_none() {
                        custom_held = false;
                    }
                }
                Some(WriteCommand::BoomArmLight(id, mode)) => {
                    if let Some(new_mode) = mode {
                        arm_started = arm_lights.insert(*id, *new_mode).is_none();
                    } else {
                        arm_lights.remove(*id);
                    }
                    next_arm_frame = next_arm_frame.min(Instant::now() + ARM_FRAME);
                    if arm_lights.is_empty() {
                        background_arms.clear();
                    }
                }
                Some(WriteCommand::Select(key)) => {
                    unsupported_key = None;
                    am8_retry_after = None;
                    if wanted.as_ref() != Some(key) {
                        missing_reported = false;
                    }
                    wanted = Some(key.clone());
                    if open.as_ref().is_some_and(|open| &open.info.key != key) {
                        if let Some(previous) = open.take() {
                            if previous.info.profile.is_boom_arm() && !arm_lights.is_empty() {
                                background_arms.push(previous);
                            }
                        }
                        light = None;
                        level.set_wanted(Consumer::Light, false);
                    }
                    next_scan = Instant::now();
                }
                Some(WriteCommand::Rescan) => {
                    next_scan = Instant::now();
                }
                Some(WriteCommand::RetryConnection) => {
                    unsupported_key = None;
                    am8_retry_after = None;
                    missing_reported = false;
                    next_scan = Instant::now();
                }
                Some(WriteCommand::RefreshState) => {
                    next_poll = Instant::now();
                }
                _ => {}
            }

            if let Some((extended, reply)) = diagnostics_request {
                if extended {
                    if let Some(device) = open.as_ref() {
                        let confirmed = profile::match_product_id(device.info.product_id)
                            .is_confirmed_revision();
                        if confirmed && device.info.profile.is_am8() {
                            let b5_outcome = probe_am8_detailed(&device.hid);
                            update_runtime_open_record(device, |record| {
                                record.b5 = b5_outcome;
                                record.last_exchange = b5_exchange_record(b5_outcome);
                            });
                        } else if confirmed && device.info.profile.layout.is_some() {
                            match read_state(device) {
                                Ok((_, len)) => {
                                    update_runtime_open_record(device, |record| {
                                        record.last_exchange = LastExchangeRecord {
                                            stage: ExchangeStage::StateRead,
                                            timed_out: false,
                                            response_len: Some(len),
                                            error: None,
                                            os_code: None,
                                        };
                                    });
                                }
                                Err(Failure::Io { stage, category, os_code, timed_out, response_len }) => {
                                    if let Some(closed) = open.take() {
                                        update_runtime_open_record(&closed, |record| {
                                            record.connected = false;
                                            record.last_exchange = LastExchangeRecord {
                                                stage,
                                                timed_out,
                                                response_len,
                                                error: Some(category),
                                                os_code,
                                            };
                                        });
                                    }
                                    level.set_target(None, false);
                                    custom_held = false;
                                    missing_reported = true;
                                    next_scan = Instant::now() + RESCAN;
                                    emit(DeviceEvent::Disconnected(Problem::NotResponding));
                                }
                                Err(Failure::Rejected(_)) => {}
                            }
                        }
                    }
                }
                let snapshot = latest_runtime_diagnostics();
                let _ = thread::Builder::new()
                    .name("diagnostics-collect".into())
                    .spawn(move || {
                        let report = if extended {
                            collect_extended(&snapshot)
                        } else {
                            collect_standard_with_runtime(&snapshot)
                        };
                        let _ = reply.send(report);
                    });
            }

            if let Some(WriteCommand::Quit(frame)) = &command {
                if open.is_none() || frame.is_none() {
                    break;
                }
            }
            let rescanned = Instant::now() >= next_scan || (open.is_none() && command.is_some());
            if rescanned {
                next_scan = Instant::now() + if open.is_some() { RESCAN_CONNECTED } else { RESCAN };
                let found = scan(&mut api);
                let changed = found.len() != present.len()
                    || found.iter().zip(&present).any(|(new, old)| new.info != old.info);
                present = found;
                if changed {
                    emit(DeviceEvent::Devices(present.iter().map(|found| found.info.clone()).collect()));
                }
                if open.as_ref().is_some_and(|open| !present.iter().any(|found| found.info.key == open.info.key)) {
                    if let Some(closed) = open.take() {
                        update_runtime_open_record(&closed, |record| {
                            record.connected = false;
                            record.last_exchange = LastExchangeRecord {
                                stage: ExchangeStage::None,
                                timed_out: false,
                                response_len: None,
                                error: Some(IoErrorCategory::Disconnected),
                                os_code: None,
                            };
                        });
                    }
                    light = None;
                    level.set_wanted(Consumer::Light, false);
                    missing_reported = true;
                    emit(DeviceEvent::Disconnected(Problem::NotFound));
                }
            }

            if open.is_none() {
                let target = wanted
                    .as_ref()
                    .and_then(|key| present.iter().find(|found| &found.info.key == key))
                    .or(present.first());
                if target.is_none_or(|found| Some(&found.info.key) != unsupported_key.as_ref()) {
                    unsupported_key = None;
                }
                if target.is_none_or(|found| {
                    am8_retry_after
                        .as_ref()
                        .is_some_and(|(key, at)| key != &found.info.key || Instant::now() >= *at)
                }) {
                    am8_retry_after = None;
                }
                let am8_backing_off = target.is_some_and(|found| {
                    am8_retry_after
                        .as_ref()
                        .is_some_and(|(key, at)| key == &found.info.key && Instant::now() < *at)
                });
                match (target, api.as_ref()) {
                    (Some(_), _) if unsupported_key.is_some() || am8_backing_off => {}
                    (Some(found), Some(api)) => match background_arms
                        .iter()
                        .position(|arm| arm.info.key == found.info.key)
                        .map_or_else(
                            || found.connect(api),
                            |index| Ok(background_arms.swap_remove(index).hid),
                        ) {
                        Ok(hid) => {
                            let mut info = found.info.clone();
                            let mut b5_outcome = B5ProbeOutcome::NotTested;
                            if info.profile.is_am8() {
                                b5_outcome = probe_am8_detailed(&hid);
                                info.b5 = b5_outcome.version();
                                info.b5_outcome = b5_outcome;
                                info.supported = b5_outcome.lighting_allowed()
                                    || (found.interface_number == 4 && b5_outcome.version().is_some());
                                update_runtime_record(found, |record| {
                                    record.open = OpenOutcome::Success;
                                    record.b5 = b5_outcome;
                                    record.connected = info.supported;
                                    record.last_exchange = b5_exchange_record(b5_outcome);
                                });
                                if !info.supported {
                                    if b5_outcome.version().is_some() {
                                        // Known unsupported version (e.g. 0.7.3) or unverified build:
                                        // keep latched until RetryConnection / Select / unplug.
                                        unsupported_key = Some(info.key.clone());
                                        missing_reported = false;
                                        emit(DeviceEvent::Unsupported(info));
                                    } else {
                                        // Transient B5 probe failure: never lock permanently as unsupported.
                                        am8_retry_after = Some((
                                            info.key.clone(),
                                            Instant::now() + AM8_TRANSIENT_BACKOFF,
                                        ));
                                        missing_reported = true;
                                        emit(DeviceEvent::Disconnected(Problem::Am8ProbeFailed(b5_outcome)));
                                    }
                                    continue;
                                }
                            } else {
                                update_runtime_record(found, |record| {
                                    record.open = OpenOutcome::Success;
                                    record.connected = true;
                                    record.b5 = b5_outcome;
                                    record.last_exchange = LastExchangeRecord::default();
                                });
                            }
                            dsp = crate::dsp::Controller::default();
                            dsp_interface = info.profile.is_am8()
                                && found.interface_number == 4
                                && found.usage_page == USAGE_PAGE
                                && found.usage == USAGE;
                            emit(DeviceEvent::Connected(info.clone()));
                            open = Some(Open { info, hid, path_token: found.path_token });
                            if found.info.profile.is_boom_arm() || found.info.profile.is_am8() {
                                emit(DeviceEvent::State(DeviceState::default()));
                            }
                            custom_held = false;
                            bad_reports = 0;
                            missing_reported = false;
                            next_poll = Instant::now();
                        }
                        Err(error) => {
                            let (category, os_code) = classify_hid_error(&error);
                            update_runtime_record(found, |record| {
                                record.open = OpenOutcome::Failed { category, os_code };
                                record.b5 = B5ProbeOutcome::NotTested;
                                record.connected = false;
                                record.last_exchange = LastExchangeRecord {
                                    stage: ExchangeStage::Open,
                                    timed_out: category == IoErrorCategory::Timeout,
                                    response_len: None,
                                    error: Some(category),
                                    os_code,
                                };
                            });
                            if found.info.profile.is_am8() {
                                am8_retry_after =
                                    Some((found.info.key.clone(), Instant::now() + AM8_TRANSIENT_BACKOFF));
                            }
                            if !missing_reported {
                                missing_reported = true;
                                emit(DeviceEvent::Disconnected(Problem::CannotOpen(error.to_string())));
                            }
                        }
                    },
                    _ => {
                        if !missing_reported {
                            missing_reported = true;
                            emit(DeviceEvent::Disconnected(Problem::NotFound));
                        }
                    }
                }
            }
            if !arm_lights.is_empty() {
                if let Some(api) = api.as_ref().filter(|_| rescanned || arm_started) {
                    refresh_background_arms(&mut background_arms, api, &present, open.as_ref());
                }
                let active_arm = open.as_ref().filter(|device| device.info.profile.is_boom_arm());
                let now = Instant::now();
                if now >= next_arm_frame {
                    next_arm_frame = now
                        + if arm_lights.values().any(|m| m.animated()) {
                            ARM_FRAME
                        } else {
                            ARM_KEEP_ALIVE
                        };
                    let render = |arm: &Open| {
                        let p = arm.info.profile;
                        arm_lights.get(p.id).is_none_or(|mode| {
                            let frame = mode.frame(clock(), 0.0, p.leds);
                            write_boom_arm(&arm.hid, &frame, p.leds).is_ok()
                        })
                    };
                    background_arms.retain(render);
                    if active_arm.is_some_and(|arm| !render(arm)) {
                        if let Some(closed) = open.take() {
                            update_runtime_open_record(&closed, |record| {
                                record.connected = false;
                                record.last_exchange = LastExchangeRecord {
                                    stage: ExchangeStage::BoomArmWrite,
                                    timed_out: false,
                                    response_len: None,
                                    error: Some(IoErrorCategory::Other),
                                    os_code: None,
                                };
                            });
                        }
                        missing_reported = true;
                        next_scan = now + RESCAN;
                        emit(DeviceEvent::Disconnected(Problem::NotResponding));
                    }
                }
            }
            let Some(device) = &open else {
                if let Some(WriteCommand::Dsp(key, _)) = &command {
                    emit(DeviceEvent::Dsp(key.clone(), Err("AM8 disconnected.".into())));
                }
                level.set_target(None, false);
                if matches!(command, Some(WriteCommand::Quit(_))) {
                    break;
                }
                continue;
            };
            let profile = device.info.profile;
            let other_mics = present.iter().filter(|found| {
                !found.info.profile.is_boom_arm() && found.info.key != device.info.key
            });
            let same_model = other_mics.clone().any(|found| found.info.profile == profile);
            level.set_target(
                (!profile.is_boom_arm() && !same_model).then_some(profile),
                other_mics.count() == 0,
            );

            let mut show_frame = |frame: &Frame| -> Result<(), Failure> {
                if profile.leds == 0
                    || profile.is_boom_arm()
                    || (profile.is_am8() && !device.info.b5_outcome.lighting_allowed())
                {
                    return Ok(());
                }
                let packet = frame_report_with_format(
                    frame,
                    profile.leds,
                    profile.frame_format(device.info.product_id),
                );
                if profile.is_am8() {
                    return device.hid.send_output_report(&packet).map_err(|err| {
                        let (category, os_code) = classify_hid_error(&err);
                        Failure::Io {
                            stage: ExchangeStage::LightFrameWrite,
                            category,
                            os_code,
                            timed_out: category == IoErrorCategory::Timeout,
                            response_len: None,
                        }
                    });
                }
                write(&device.hid, &packet, ExchangeStage::LightFrameWrite)?;
                if let (true, false, Some(code)) = (profile.holds_custom_light, custom_held, profile.codes.light_pattern) {
                    // Without this the ring falls back to its built-in effect half a second
                    // after the last frame.
                    write(&device.hid, &setting_report(code, PATTERN_CUSTOM), ExchangeStage::CommandWrite)?;
                    custom_held = true;
                }
                Ok(())
            };

            let mut result = match command {
                Some(WriteCommand::Quit(frame)) => {
                    if let Some(frame) = frame {
                        let _ = show_frame(&frame);
                    }
                    break;
                }
                Some(WriteCommand::Light(_)) => match light {
                    Some(mode) => {
                        next_frame = Instant::now() + frame_interval.unwrap_or(FRAME);
                        show_frame(&mode.frame(clock(), level.peak(), profile.leds))
                    }
                    None => Ok(()),
                },
                Some(WriteCommand::Setting(setting, value)) => write_setting(device, setting, value),
                Some(WriteCommand::Dsp(key, action)) => {
                    let result = if key == device.info.key && dsp_interface {
                        dsp.run(&device.hid, action)
                    } else {
                        Err("Select the original AM8 on MI_04 and read DSP again.".into())
                    };
                    emit(DeviceEvent::Dsp(key, result));
                    Ok(())
                }
                Some(WriteCommand::Eq(key, _, _)) if key != device.info.key => Ok(()),
                Some(WriteCommand::Eq(_, channel, points)) if dsp_interface => {
                    let result = dsp.run(&device.hid, crate::dsp::Action::Equalizer(channel, points));
                    emit(DeviceEvent::Dsp(device.info.key.clone(), result));
                    Ok(())
                }
                Some(WriteCommand::Eq(_, channel, points)) => match eq_report(channel, &points) {
                    Ok(bytes) if profile.has_eq => write(&device.hid, &bytes, ExchangeStage::CommandWrite),
                    _ => Err(Failure::Rejected(Problem::InvalidEq)),
                },
                Some(WriteCommand::Reset) if profile.has_reset => {
                    write(&device.hid, &reset_report(), ExchangeStage::CommandWrite)
                }
                Some(
                    WriteCommand::Reset
                    | WriteCommand::Select(_)
                    | WriteCommand::BoomArmLight(..)
                    | WriteCommand::Rescan
                    | WriteCommand::RetryConnection
                    | WriteCommand::RefreshState
                    | WriteCommand::RunDiagnostics { .. },
                )
                | None => Ok(()),
            };
            if let (Ok(()), Some(interval), Some(mode)) = (&result, frame_interval, light) {
                if Instant::now() >= next_frame {
                    next_frame = Instant::now() + interval;
                    result = show_frame(&mode.frame(clock(), level.peak(), profile.leds));
                }
            }
            if result.is_ok() && !profile.is_boom_arm() && !profile.is_am8() && Instant::now() >= next_poll {
                next_poll = Instant::now() + POLL;
                result = match read_state(device) {
                    Ok((Some(state), len)) => {
                        bad_reports = 0;
                        update_runtime_open_record(device, |record| {
                            record.last_exchange = LastExchangeRecord {
                                stage: ExchangeStage::StateRead,
                                timed_out: false,
                                response_len: Some(len),
                                error: None,
                                os_code: None,
                            };
                        });
                        emit(DeviceEvent::State(state));
                        Ok(())
                    }
                    Ok((None, len)) => {
                        bad_reports += 1;
                        update_runtime_open_record(device, |record| {
                            record.last_exchange = LastExchangeRecord {
                                stage: ExchangeStage::StateRead,
                                timed_out: false,
                                response_len: Some(len),
                                error: Some(IoErrorCategory::Other),
                                os_code: None,
                            };
                        });
                        if bad_reports >= MAX_BAD_REPORTS {
                            Err(Failure::Io {
                                stage: ExchangeStage::StateRead,
                                category: IoErrorCategory::Other,
                                os_code: None,
                                timed_out: false,
                                response_len: Some(len),
                            })
                        } else {
                            Ok(())
                        }
                    }
                    Err(failure) => Err(failure),
                };
            }
            match result {
                Ok(()) => {}
                Err(Failure::Rejected(problem)) => emit(DeviceEvent::Rejected(problem)),
                Err(Failure::Io { stage, category, os_code, timed_out, response_len }) => {
                    if let Some(closed) = open.take() {
                        update_runtime_open_record(&closed, |record| {
                            record.connected = false;
                            record.last_exchange = LastExchangeRecord {
                                stage,
                                timed_out,
                                response_len,
                                error: Some(category),
                                os_code,
                            };
                        });
                    }
                    level.set_target(None, false);
                    custom_held = false;
                    missing_reported = true;
                    next_scan = Instant::now() + RESCAN;
                    emit(DeviceEvent::Disconnected(Problem::NotResponding));
                }
            }
        }
        level.set_target(None, false);
    });
    (sender, handle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn am8_rgb_checks_protocol_and_version_not_library_bytes() {
        let mut data = [0; 257];
        data[1..20].copy_from_slice(&[
            0xa5, 0x5a, 0, 14, 0x42, 0, 7, 4, 2, 43, 2, 2, 23, 2, 2, b'B', b'5', 1, 0x16,
        ]);
        assert!(am8_lighting(&data));
        assert!(am8_lighting(&data[1..]));
        assert!(am8_lighting(&data[..20]));
        assert!(!am8_lighting(&data[..19]));
        for i in 1..20 {
            data[i] ^= 1;
            assert_eq!(am8_lighting(&data), (9..=14).contains(&i));
            data[i] ^= 1;
        }
        data[8] = 3;
        assert_eq!(b5_version(&data), Some([0, 7, 3]));
        assert!(!am8_lighting(&data));
        assert!(!am8_lighting(&[]));
    }

    #[test]
    fn boom_arm_uses_only_the_lighting_interface() {
        assert!(is_boom_arm_interface(0x000c, 1, 1));
        assert!(!is_boom_arm_interface(0x00ff, 1, 0));
        assert!(!is_boom_arm_interface(0x000c, 1, 0));
        assert!(!is_boom_arm_interface(0x000c, 2, 1));
    }

    #[test]
    fn shared_filter_decisions_explain_every_selection_and_skip_reason() {
        let candidates = vec![
            // AM8 consumer controls on iface 3 -> skipped (consumer controls)
            InterfaceCandidate {
                product_id: 0xa010,
                usage_page: 0x000c,
                usage: 0x0001,
                interface_number: 3,
                unit_token: "u1".into(),
            },
            // AM8 exact usage on wrong iface 3 -> skipped (AM8 expects interface 4)
            InterfaceCandidate {
                product_id: 0xa010,
                usage_page: USAGE_PAGE,
                usage: USAGE,
                interface_number: 3,
                unit_token: "u1".into(),
            },
            // AM8 exact usage on iface 4 -> exact
            InterfaceCandidate {
                product_id: 0xa010,
                usage_page: USAGE_PAGE,
                usage: USAGE,
                interface_number: 4,
                unit_token: "u1".into(),
            },
            // BM88 Pro on interface 0 -> skipped (expects interface 1)
            InterfaceCandidate {
                product_id: 0x0088,
                usage_page: 0x000c,
                usage: 0x0001,
                interface_number: 0,
                unit_token: "arm1".into(),
            },
            // A9 02A9 vendor fallback twice on same unit -> first Fallback, second DuplicateFallback
            InterfaceCandidate {
                product_id: 0x02a9,
                usage_page: 0xff01,
                usage: 0x0001,
                interface_number: 2,
                unit_token: "a9-unit".into(),
            },
            InterfaceCandidate {
                product_id: 0x02a9,
                usage_page: 0xff02,
                usage: 0x0002,
                interface_number: 3,
                unit_token: "a9-unit".into(),
            },
            // Unknown PID
            InterfaceCandidate {
                product_id: 0x9999,
                usage_page: USAGE_PAGE,
                usage: USAGE,
                interface_number: 4,
                unit_token: "unk".into(),
            },
        ];

        let evals = evaluate_candidates(&candidates);
        assert_eq!(evals[0].1, SelectionDecision::Skipped(SkipReason::ConsumerControls));
        // Interface 4 is present for AM8, so interface 3 exact-usage is superseded by exact.
        assert_eq!(evals[1].1, SelectionDecision::Skipped(SkipReason::SupersededByExactCollection));
        assert_eq!(evals[2].1, SelectionDecision::Exact);
        // BM88 Pro without interface 1 falls back to its 000C:0001 collection instead of hiding it.
        assert_eq!(
            evals[3].1,
            SelectionDecision::FallbackUnexpectedInterface { found: 0, expected: 1 }
        );
        assert!(evals[4].0.is_confirmed_revision());
        let alias = InterfaceCandidate {
            product_id: 0x01a9,
            ..candidates[4].clone()
        };
        let eval = evaluate_candidates(&[alias])[0];
        assert!(matches!(eval.0, ProfileMatch::Alias(_)));
        assert_eq!(eval.1, SelectionDecision::Skipped(SkipReason::UnconfirmedRevision));
        assert_eq!(evals[4].1, SelectionDecision::Fallback);
        assert_eq!(evals[5].1, SelectionDecision::Skipped(SkipReason::DuplicateFallbackForUnit));
        assert_eq!(evals[6].0, ProfileMatch::Unknown);
        assert_eq!(evals[6].1, SelectionDecision::Skipped(SkipReason::UnknownProductId));

        // When AM8 exposes FF00:55AA ONLY on an unexpected interface (no interface 4),
        // Lite accepts it as FallbackUnexpectedInterface instead of hiding the mic silently,
        // while still rejecting non-FF00:55AA collections.
        let am8_unexpected = vec![
            InterfaceCandidate {
                product_id: 0xa010,
                usage_page: 0xff01,
                usage: 0x0001,
                interface_number: 3,
                unit_token: "am8".into(),
            },
            InterfaceCandidate {
                product_id: 0xa010,
                usage_page: USAGE_PAGE,
                usage: USAGE,
                interface_number: 3,
                unit_token: "am8".into(),
            },
        ];
        let am8_evals = evaluate_candidates(&am8_unexpected);
        assert_eq!(am8_evals[0].1, SelectionDecision::Skipped(SkipReason::Am8RequiresExactUsage));
        assert_eq!(
            am8_evals[1].1,
            SelectionDecision::FallbackUnexpectedInterface { found: 3, expected: 4 }
        );
    }

    #[test]
    fn b5_parser_separates_verified_unsupported_unverified_short_and_stale() {
        assert_eq!(parse_b5_response(&[]), B5ProbeOutcome::ShortResponse { len: 0 });
        assert_eq!(parse_b5_response(&[0, 0xa5, 0x5a]), B5ProbeOutcome::ShortResponse { len: 2 });

        let mut stale = [0u8; 257];
        stale[1..4].copy_from_slice(&[0xa5, 0x5a, 0xfe]);
        assert_eq!(
            parse_b5_response(&stale),
            B5ProbeOutcome::StaleOrUnexpectedResponse { len: 256 }
        );

        let mut data = [0u8; 257];
        data[1..20].copy_from_slice(&[
            0xa5, 0x5a, 0, 14, 0x42, 0, 7, 4, 2, 43, 2, 2, 23, 2, 2, b'B', b'5', 1, 0x16,
        ]);
        assert_eq!(
            parse_b5_response(&data),
            B5ProbeOutcome::Verified {
                version: [0, 7, 4],
                build: [2, 43, 2, 2, 23, 2],
            }
        );

        // 0.7.6 with the same build bytes is also verified for RGB
        data[8] = 6;
        let parsed_076 = parse_b5_response(&data);
        assert_eq!(
            parsed_076,
            B5ProbeOutcome::Verified {
                version: [0, 7, 6],
                build: [2, 43, 2, 2, 23, 2],
            }
        );
        assert!(parsed_076.lighting_allowed());

        // 0.7.3 is known unsupported for RGB
        data[8] = 3;
        assert_eq!(
            parse_b5_response(&data),
            B5ProbeOutcome::UnsupportedVersion {
                version: [0, 7, 3],
                build: [2, 43, 2, 2, 23, 2],
            }
        );

        // 0.7.4 with different build bytes is unverified build
        data[8] = 4;
        data[9] = 9;
        assert_eq!(
            parse_b5_response(&data),
            B5ProbeOutcome::UnverifiedBuild {
                version: [0, 7, 4],
                build: [9, 43, 2, 2, 23, 2],
            }
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn hidraw_command_is_padded_and_report_id_is_optional_on_read() {
        let report = padded_mic_report(&QUERY_REPORT);
        assert_eq!(&report[..QUERY_REPORT.len()], &QUERY_REPORT);
        assert!(report[QUERY_REPORT.len()..].iter().all(|byte| *byte == 0));
        assert_eq!(linux_report_payload(&[0, 0xa5, 0x5a, 0xfe]), [0xa5, 0x5a, 0xfe]);
        assert_eq!(linux_report_payload(&[0xa5, 0x5a, 0xfe]), [0xa5, 0x5a, 0xfe]);
    }
}
