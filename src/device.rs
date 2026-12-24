//! HID discovery, commands and polling for the selected device, plus BM88 Pro lighting.
use crate::level::{Consumer, LevelMonitor};
use crate::light::{Frame, LightMode, clock};
use crate::profile::{self, Profile, USAGE, USAGE_PAGE, VENDOR_ID};
use crate::protocol::{
    DeviceState, EqChannel, EqPoint, PATTERN_CUSTOM, QUERY_REPORT, Setting, boom_arm_reports,
    eq_report, frame_report, parse_input_report, reset_report, setting_report,
};
use hidapi::{HidApi, HidDevice};
use std::ffi::CString;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// A recognized device that is plugged in.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceInfo {
    /// Identifies this very unit while it stays plugged in (two of the same model differ).
    pub key: String,
    pub profile: &'static Profile,
    pub supported: bool,
    pub b5: Option<[u8; 3]>,
}

pub enum WriteCommand {
    /// Control this device from now on.
    Select(String),
    Setting(Setting, u8),
    Eq(EqChannel, Vec<EqPoint>),
    /// Custom lighting. `Some` shows the mode (frames keep streaming where the microphone
    /// needs them), `None` stops sending frames.
    Light(Option<LightMode>),
    /// Lighting for BM88 Pro units, independent of the selected device.
    BoomArmLight(Option<LightMode>),
    Reset,
    /// Optionally leaves a final frame on the ring, then ends the thread.
    Quit(Option<Frame>),
}

/// Why something did not work; the app words it in the user's language.
#[derive(Debug, Clone, PartialEq)]
pub enum Problem {
    NotFound,
    NotResponding,
    UnsupportedAm8(Option<[u8; 3]>),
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

enum Failure {
    Rejected(Problem),
    /// The device is gone or not answering.
    Io,
}

struct Found {
    info: DeviceInfo,
    path: CString,
}

struct Open {
    info: DeviceInfo,
    hid: HidDevice,
}

// AM8 (3142:a010) reports USB 1.00 on both firmware versions.
fn b5_version(report: &[u8]) -> Option<[u8; 3]> {
    let data = report.strip_prefix(&[0]).unwrap_or(report);
    if data.len() != 256 || !data.starts_with(&[0xa5, 0x5a, 0, 14, 0x42])
        || data[14..19] != [2, b'B', b'5', 1, 0x16]
    {
        return None;
    }
    Some([data[5], data[6], data[7]])
}

fn am8_lighting(report: &[u8]) -> bool {
    let data = report.strip_prefix(&[0]).unwrap_or(report);
    b5_version(report) == Some([0, 7, 4]) && data[8..14] == [2, 43, 2, 2, 23, 2]
}

fn probe_am8(hid: &HidDevice) -> (Option<[u8; 3]>, bool) {
    // SET_REPORT followed by GET_REPORT on the same handle. No firmware writes.
    let mut query = [0; 257];
    query[1..6].copy_from_slice(&[0xa5, 0x5a, 0, 0, 0x16]);
    for _ in 0..2 {
        if hid.send_output_report(&query).is_err() {
            break;
        }
        thread::sleep(Duration::from_millis(65));
        let mut buf = [0; 257];
        if let Ok(n) = hid.get_input_report(&mut buf) {
            let data = &buf[..n];
            if let Some(version) = b5_version(data) {
                return (Some(version), am8_lighting(data));
            }
        }
    }
    (None, false)
}

fn is_boom_arm_interface(usage_page: u16, usage: u16, interface: i32) -> bool {
    usage_page == 0x000c && usage == 0x0001 && interface == 1
}

/// Lists the control interface of every recognized device.
fn scan(api: &mut Option<HidApi>) -> Vec<Found> {
    let api = match api {
        Some(api) => {
            if api.refresh_devices().is_err() {
                return Vec::new();
            }
            api
        }
        None => match HidApi::new() {
            Ok(created) => api.insert(created),
            Err(_) => return Vec::new(),
        },
    };
    // (unit, uses the model's preferred collection)
    let mut found: Vec<(Found, String, bool)> = Vec::new();
    for device in api.device_list().filter(|device| device.vendor_id() == VENDOR_ID) {
        let Some(profile) = profile::by_product_id(device.product_id()) else { continue };
        let exact = if profile.is_boom_arm() {
            is_boom_arm_interface(device.usage_page(), device.usage(), device.interface_number())
        } else {
            device.usage_page() == USAGE_PAGE && device.usage() == USAGE
        };
        // The microphone profiles also accept vendor-defined fallback collections.
        if !exact && (profile.is_boom_arm() || device.usage_page() < 0xff00) {
            continue;
        }
        if profile.is_am8() && (!exact || device.interface_number() != 4) {
            continue;
        }
        let unit = device.serial_number().unwrap_or_default().to_owned();
        let path = device.path().to_owned();
        let key = format!("{}|{}", profile.id, path.to_string_lossy());
        let info = DeviceInfo { key, profile, supported: true, b5: None };
        found.push((Found { info, path }, unit, exact));
    }
    // One microphone exposes several interfaces: keep the usual collection when the model
    // has it, otherwise one fallback interface per unit.
    let mut kept: Vec<(Found, String, bool)> = Vec::new();
    for entry in found {
        let model = entry.0.info.profile.id;
        let model_has_exact = entry.2 || kept.iter().any(|other| other.0.info.profile.id == model && other.2);
        if entry.2 {
            kept.retain(|other| other.0.info.profile.id != model || other.2);
            kept.push(entry);
        } else if !model_has_exact && !kept.iter().any(|other| other.0.info.profile.id == model && other.1 == entry.1) {
            kept.push(entry);
        }
    }
    let mut devices: Vec<_> = kept.into_iter().map(|entry| entry.0).collect();
    devices.sort_by_key(|device| (!device.info.supported, device.info.profile.is_boom_arm()));
    devices
}

fn write(device: &HidDevice, bytes: &[u8]) -> Result<(), Failure> {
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
        _ => Err(Failure::Io),
    }
}

#[cfg(target_os = "linux")]
fn padded_mic_report(bytes: &[u8]) -> [u8; 257] {
    let mut report = [0; 257];
    report[..bytes.len()].copy_from_slice(bytes);
    report
}

fn write_boom_arm(device: &HidDevice, frame: &Frame) -> Result<(), Failure> {
    for report in boom_arm_reports(frame) {
        if device.write(&report).ok() != Some(report.len()) {
            return Err(Failure::Io);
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
        if let Ok(hid) = api.open_path(&found.path) {
            arms.push(Open { info: found.info.clone(), hid });
        }
    }
}

fn write_setting(open: &Open, setting: Setting, value: u8) -> Result<(), Failure> {
    let profile = open.info.profile;
    let codes = &profile.codes;
    let invalid = || Failure::Rejected(Problem::InvalidValue);
    let code = setting.code(codes).ok_or_else(invalid)?;
    let allowed = match setting {
        Setting::InputVolume | Setting::HeadphoneVolume => value <= profile.volume_max,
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
        write(&open.hid, &setting_report(mode_code, mode))?;
    }
    write(&open.hid, &setting_report(code, value))?;
    if let (Setting::Voice, Some(realtime)) = (setting, codes.realtime) {
        thread::sleep(Duration::from_millis(100));
        write(&open.hid, &setting_report(realtime, 1))?;
    }
    Ok(())
}

/// `Ok(None)` is a report that could not be understood; the next poll usually succeeds.
fn read_state(open: &Open) -> Result<Option<DeviceState>, Failure> {
    let profile = open.info.profile;
    let Some(layout) = &profile.layout else {
        // Nothing to read; an empty write still shows whether the microphone is there.
        write(&open.hid, &QUERY_REPORT)?;
        return Ok(Some(DeviceState::default()));
    };
    write(&open.hid, &QUERY_REPORT)?;
    let mut buffer = [0u8; 257];
    #[cfg(windows)]
    let length = open.hid.get_input_report(&mut buffer).map_err(|_| Failure::Io)?;
    #[cfg(windows)]
    return Ok(parse_input_report(&buffer[1..length.max(1)], layout, profile.has_eq).ok());
    #[cfg(target_os = "linux")]
    {
        // Some kernel/firmware combinations expose the report only on the interrupt endpoint.
        if let Ok(length) = open.hid.get_input_report(&mut buffer) {
            if let Ok(state) = parse_input_report(linux_report_payload(&buffer[..length]), layout, profile.has_eq) {
                return Ok(Some(state));
            }
        }
        let length = open.hid.read_timeout(&mut buffer, 80).map_err(|_| Failure::Io)?;
        Ok(parse_input_report(linux_report_payload(&buffer[..length]), layout, profile.has_eq).ok())
    }
}

#[cfg(target_os = "linux")]
fn linux_report_payload(report: &[u8]) -> &[u8] {
    report.strip_prefix(&[0]).unwrap_or(report)
}

pub fn spawn_device(
    level: LevelMonitor,
    emit: impl Fn(DeviceEvent) + Send + 'static,
) -> (Sender<WriteCommand>, JoinHandle<()>) {
    let (sender, receiver) = mpsc::channel::<WriteCommand>();
    let handle = thread::spawn(move || {
        let mut api: Option<HidApi> = None;
        let mut present: Vec<Found> = Vec::new();
        let mut open: Option<Open> = None;
        // The device the user picked; the first one found is used otherwise.
        let mut wanted: Option<String> = None;
        let mut light: Option<LightMode> = None;
        let mut arm_light: Option<LightMode> = None;
        let mut background_arms: Vec<Open> = Vec::new();
        let mut next_arm_frame = Instant::now();
        let mut unsupported_key: Option<String> = None;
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
            if microphone.is_some_and(|mic| !mic.info.profile.is_am8()) {
                wake = wake.min(next_poll);
            }
            if frame_interval.is_some() {
                wake = wake.min(next_frame);
            }
            if arm_light.is_some()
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
            match &command {
                Some(WriteCommand::Light(mode)) => {
                    light = *mode;
                    level.set_wanted(Consumer::Light, light.is_some_and(|mode| mode.needs_level()));
                    if light.is_none() {
                        custom_held = false;
                    }
                }
                Some(WriteCommand::BoomArmLight(mode)) => {
                    arm_started = arm_light.is_none() && mode.is_some();
                    arm_light = *mode;
                    next_arm_frame = next_arm_frame.min(Instant::now() + ARM_FRAME);
                    if arm_light.is_none() {
                        background_arms.clear();
                    }
                }
                Some(WriteCommand::Select(key)) => {
                    if wanted.as_ref() != Some(key) {
                        unsupported_key = None;
                        missing_reported = false;
                    }
                    wanted = Some(key.clone());
                    if open.as_ref().is_some_and(|open| &open.info.key != key) {
                        if let Some(previous) = open.take() {
                            if previous.info.profile.is_boom_arm() && arm_light.is_some() {
                                background_arms.push(previous);
                            }
                        }
                        light = None;
                        level.set_wanted(Consumer::Light, false);
                    }
                    next_scan = Instant::now();
                }
                _ => {}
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
                    open = None;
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
                match (target, api.as_ref()) {
                    (Some(_), _) if unsupported_key.is_some() => {}
                    (Some(found), Some(api)) => match background_arms
                        .iter()
                        .position(|arm| arm.info.key == found.info.key)
                        .map_or_else(|| api.open_path(&found.path), |index| Ok(background_arms.swap_remove(index).hid))
                    {
                        Ok(hid) => {
                            let mut info = found.info.clone();
                            if info.profile.is_am8() {
                                (info.b5, info.supported) = probe_am8(&hid);
                                if !info.supported {
                                    unsupported_key = Some(info.key.clone());
                                    missing_reported = false;
                                    emit(DeviceEvent::Unsupported(info));
                                    continue;
                                }
                            }
                            emit(DeviceEvent::Connected(info.clone()));
                            open = Some(Open { info, hid });
                            if found.info.profile.is_boom_arm() || found.info.profile.is_am8() {
                                emit(DeviceEvent::State(DeviceState::default()));
                            }
                            custom_held = false;
                            bad_reports = 0;
                            missing_reported = false;
                            next_poll = Instant::now();
                        }
                        Err(error) => {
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
            if let Some(mode) = arm_light {
                if let Some(api) = api.as_ref().filter(|_| rescanned || arm_started) {
                    refresh_background_arms(&mut background_arms, api, &present, open.as_ref());
                }
                let active_arm = open.as_ref().filter(|device| device.info.profile.is_boom_arm());
                let now = Instant::now();
                if now >= next_arm_frame {
                    next_arm_frame = now + if mode.animated() { ARM_FRAME } else { ARM_KEEP_ALIVE };
                    let frame = mode.frame(clock(), 0.0, profile::BM88_PRO_LEDS);
                    background_arms.retain(|arm| write_boom_arm(&arm.hid, &frame).is_ok());
                    if active_arm.is_some_and(|arm| write_boom_arm(&arm.hid, &frame).is_err()) {
                        open = None;
                        missing_reported = true;
                        next_scan = now + RESCAN;
                        emit(DeviceEvent::Disconnected(Problem::NotResponding));
                    }
                }
            }
            let Some(device) = &open else {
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
                if profile.leds == 0 || profile.is_boom_arm() {
                    return Ok(());
                }
                let packet = frame_report(frame, profile.leds);
                if profile.is_am8() {
                    return device.hid.send_output_report(&packet).map_err(|_| Failure::Io);
                }
                write(&device.hid, &packet)?;
                if let (true, false, Some(code)) = (profile.holds_custom_light, custom_held, profile.codes.light_pattern) {
                    // Without this the ring falls back to its built-in effect half a second
                    // after the last frame.
                    write(&device.hid, &setting_report(code, PATTERN_CUSTOM))?;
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
                Some(WriteCommand::Eq(channel, points)) => match eq_report(channel, &points) {
                    Ok(bytes) if profile.has_eq => write(&device.hid, &bytes),
                    _ => Err(Failure::Rejected(Problem::InvalidEq)),
                },
                Some(WriteCommand::Reset) if profile.has_reset => write(&device.hid, &reset_report()),
                Some(WriteCommand::Reset | WriteCommand::Select(_) | WriteCommand::BoomArmLight(_)) | None => Ok(()),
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
                    Ok(Some(state)) => {
                        bad_reports = 0;
                        emit(DeviceEvent::State(state));
                        Ok(())
                    }
                    Ok(None) => {
                        bad_reports += 1;
                        if bad_reports >= MAX_BAD_REPORTS { Err(Failure::Io) } else { Ok(()) }
                    }
                    Err(failure) => Err(failure),
                };
            }
            match result {
                Ok(()) => {}
                Err(Failure::Rejected(problem)) => emit(DeviceEvent::Rejected(problem)),
                Err(Failure::Io) => {
                    open = None;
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
    fn am8_requires_the_verified_b5_build() {
        let mut data = [0; 257];
        data[1..20].copy_from_slice(&[
            0xa5, 0x5a, 0, 14, 0x42, 0, 7, 4, 2, 43, 2, 2, 23, 2, 2, b'B', b'5', 1, 0x16,
        ]);
        assert!(am8_lighting(&data));
        assert!(am8_lighting(&data[1..]));
        assert!(!am8_lighting(&data[..256]));
        for i in 1..20 {
            data[i] ^= 1;
            assert!(!am8_lighting(&data));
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
