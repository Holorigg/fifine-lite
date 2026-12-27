//! Microphone input level, captured from the selected FIFINE audio endpoint.
//!
//! Capture runs only while someone asks for it (the visible level meter or the
//! voice-reactive light), because Windows shows "microphone in use" while it is open.
use crate::profile::{PROFILES, Profile};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU32, Ordering},
};
use std::thread;
use std::time::Duration;

/// Who currently needs the level. Capture is open while any flag is set.
#[derive(Clone, Copy)]
pub enum Consumer {
    Meter = 0,
    Light = 1,
}

#[derive(Clone, Copy, PartialEq)]
struct CaptureTarget {
    profile: &'static Profile,
    allow_generic: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum InputName {
    Other,
    Fifine,
    Model(&'static Profile),
}

/// Sanitized audio-input association result for diagnostics (no capture stream is opened).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioMatchStatus {
    DetectedExact,
    DetectedGeneric,
    Ambiguous,
    NotDetected,
    NotApplicable,
    Unknown,
}

impl AudioMatchStatus {
    pub fn as_report_str(self) -> &'static str {
        match self {
            AudioMatchStatus::DetectedExact => "detected (exact match)",
            AudioMatchStatus::DetectedGeneric => "detected (generic FIFINE input)",
            AudioMatchStatus::Ambiguous => "ambiguous (multiple matching inputs)",
            AudioMatchStatus::NotDetected => "not detected",
            AudioMatchStatus::NotApplicable => "not applicable",
            AudioMatchStatus::Unknown => "unknown",
        }
    }
}

/// Anonymized inventory of FIFINE audio capture endpoints (never stores raw device names).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioInputInventory {
    entries: Vec<InputName>,
}

impl AudioInputInventory {
    pub fn from_device_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Self {
        let entries = names
            .into_iter()
            .map(input_name)
            .filter(|entry| *entry != InputName::Other)
            .collect();
        Self { entries }
    }

    pub fn fifine_count(&self) -> usize {
        self.entries.len()
    }
}

/// Enumerates audio inputs without opening any audio capture stream.
pub fn inspect_audio_inputs() -> Option<AudioInputInventory> {
    let host = cpal::default_host();
    let devices = host.input_devices().ok()?;
    let mut entries = Vec::new();
    for device in devices {
        let Ok(description) = device.description() else {
            continue;
        };
        #[cfg(target_os = "linux")]
        let classified = {
            let Ok(id) = device.id() else {
                continue;
            };
            if id.id().ends_with(".monitor") {
                continue;
            }
            if host.id() == cpal::HostId::Alsa {
                let Some(card) = id.id().strip_prefix("plughw:CARD=").and_then(|s| s.split_once(',')).map(|(c, _)| c) else {
                    continue;
                };
                if card.parse::<u32>().is_err() {
                    continue;
                }
            }
            input_name(&format!("{} {}", description.name(), id.id()))
        };
        #[cfg(windows)]
        let classified = input_name(description.name());
        #[cfg(not(any(windows, target_os = "linux")))]
        let classified = input_name(description.name());
        if classified != InputName::Other {
            entries.push(classified);
        }
    }
    Some(AudioInputInventory { entries })
}

/// Matches a USB device profile against the read-only audio input inventory.
pub fn match_audio_input(
    profile: Option<&'static Profile>,
    single_mic_on_host: bool,
    inventory: Option<&AudioInputInventory>,
) -> AudioMatchStatus {
    if profile.is_some_and(|p| p.is_boom_arm()) {
        return AudioMatchStatus::NotApplicable;
    }
    let Some(inventory) = inventory else {
        return AudioMatchStatus::Unknown;
    };
    let Some(profile) = profile else {
        return match inventory.entries.len() {
            0 => AudioMatchStatus::NotDetected,
            1 if single_mic_on_host => AudioMatchStatus::DetectedGeneric,
            _ => AudioMatchStatus::Ambiguous,
        };
    };
    let exact_matches = inventory
        .entries
        .iter()
        .filter(|entry| **entry == InputName::Model(profile))
        .count();
    if exact_matches == 1 {
        return AudioMatchStatus::DetectedExact;
    }
    if exact_matches > 1 {
        return AudioMatchStatus::Ambiguous;
    }
    let generic_matches = inventory
        .entries
        .iter()
        .filter(|entry| **entry == InputName::Fifine)
        .count();
    if generic_matches == 1 && single_mic_on_host && inventory.entries.len() == 1 {
        return AudioMatchStatus::DetectedGeneric;
    }
    if generic_matches > 0 {
        return AudioMatchStatus::Ambiguous;
    }
    AudioMatchStatus::NotDetected
}

fn input_name(name: &str) -> InputName {
    let words: Vec<_> = name.split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    if !words.iter().any(|word| word.eq_ignore_ascii_case("fifine")) {
        return InputName::Other;
    }
    PROFILES.iter()
        .filter(|profile| !profile.is_boom_arm())
        .filter(|profile| {
            let model = profile.name.split_ascii_whitespace();
            let word_count = model.clone().count();
            words.iter().any(|word| word.eq_ignore_ascii_case(profile.id))
                || words.windows(word_count).any(|window| {
                    window.iter().zip(model.clone()).all(|(word, part)| word.eq_ignore_ascii_case(part))
                })
        })
        .max_by_key(|profile| profile.name.len())
        .map_or(InputName::Fifine, InputName::Model)
}

fn select_input(target: CaptureTarget, inputs: impl IntoIterator<Item = InputName>) -> Option<usize> {
    let mut exact = None;
    let mut fifine = None;
    let mut fifine_count = 0;
    for (index, input) in inputs.into_iter().enumerate() {
        if input == InputName::Other {
            continue;
        }
        fifine_count += 1;
        if input == InputName::Model(target.profile) && exact.replace(index).is_some() {
            return None;
        }
        if input == InputName::Fifine {
            fifine = Some(index);
        }
    }
    exact.or_else(|| fifine.filter(|_| target.allow_generic && fifine_count == 1))
}

/// Lists available system audio capture input names without opening any audio stream.
/// Used for the optional manual audio input override in Settings (never included in diagnostics).
pub fn list_audio_input_names() -> Vec<String> {
    let host = cpal::default_host();
    let Ok(devices) = host.input_devices() else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for device in devices {
        let Ok(description) = device.description() else {
            continue;
        };
        #[cfg(target_os = "linux")]
        {
            let Ok(id) = device.id() else {
                continue;
            };
            if id.id().ends_with(".monitor") {
                continue;
            }
            if host.id() == cpal::HostId::Alsa {
                let Some(card) = id
                    .id()
                    .strip_prefix("plughw:CARD=")
                    .and_then(|s| s.split_once(','))
                    .map(|(c, _)| c)
                else {
                    continue;
                };
                if card.parse::<u32>().is_err() {
                    continue;
                }
            }
        }
        let name = description.name().trim().to_owned();
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    }
    names.sort();
    names
}

/// Returns true only for stream errors that actually invalidate or disconnect the audio stream.
/// Transient buffer xruns (such as WASAPI's initial `AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY`),
/// automatic route changes, and realtime-priority denials keep the stream running and must not
/// trigger teardown/reopen loops.
pub(crate) fn is_fatal_stream_error(error: &cpal::Error) -> bool {
    !matches!(
        error.kind(),
        cpal::ErrorKind::Xrun
            | cpal::ErrorKind::DeviceChanged
            | cpal::ErrorKind::RealtimeDenied
    )
}

#[derive(Clone)]
pub struct LevelMonitor {
    pub audition: crate::audition::Audition,
    /// Peak level 0–1 (linear), stored as f32 bits; decays smoothly between buffers.
    peak: Arc<AtomicU32>,
    wanted: Arc<[AtomicBool; 2]>,
    active: Arc<AtomicBool>,
    target: Arc<Mutex<Option<CaptureTarget>>>,
    /// Optional user-chosen capture device display name; `None` uses automatic FIFINE matching.
    override_input: Arc<Mutex<Option<String>>>,
}

impl LevelMonitor {
    pub fn spawn() -> Self {
        let monitor = Self {
            audition: Default::default(),
            peak: Arc::new(AtomicU32::new(0f32.to_bits())),
            wanted: Arc::new([AtomicBool::new(false), AtomicBool::new(false)]),
            active: Arc::new(AtomicBool::new(false)),
            target: Arc::default(),
            override_input: Arc::default(),
        };
        let worker = monitor.clone();
        thread::Builder::new()
            .name("level-monitor".into())
            .spawn(move || worker.run())
            .expect("spawn level monitor");
        monitor
    }

    pub fn set_wanted(&self, consumer: Consumer, wanted: bool) {
        self.wanted[consumer as usize].store(wanted, Ordering::Relaxed);
    }

    /// Sets an explicit audio input name for renamed microphones, or `None` for Auto (FIFINE).
    pub fn set_input_override(&self, name: Option<String>) {
        let normalized = name.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
        let mut slot = self.override_input.lock().unwrap();
        if *slot != normalized {
            *slot = normalized;
            self.active.store(false, Ordering::Relaxed);
        }
    }

        /// Chooses the microphone to capture. A generic FIFINE input requires a single HID microphone.
    pub(crate) fn set_target(&self, profile: Option<&'static Profile>, allow_generic: bool) {
        let next = profile.map(|profile| CaptureTarget { profile, allow_generic });
        let mut target = self.target.lock().unwrap();
        if *target != next {
            *target = next;
            self.active.store(false, Ordering::Relaxed);
        }
    }

    /// Linear peak 0–1.
    pub fn peak(&self) -> f32 {
        if self.capturing() { f32::from_bits(self.peak.load(Ordering::Relaxed)) } else { 0.0 }
    }

    /// Peak in dBFS, floored at -60.
    pub fn peak_db(&self) -> f32 {
        let peak = self.peak();
        if peak <= 0.001 { -60.0 } else { (20.0 * peak.log10()).max(-60.0) }
    }

    /// True while the capture stream is open.
    pub fn capturing(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    fn any_wanted(&self) -> bool {
        self.audition.recording() != 0 || self.wanted.iter().any(|w| w.load(Ordering::Relaxed))
    }

    fn run(self) {
        loop {
            let target = *self.target.lock().unwrap();
            let override_name = self.override_input.lock().unwrap().clone();
            let Some(target) = target.filter(|_| self.any_wanted()) else {
                thread::sleep(Duration::from_millis(50));
                continue;
            };
            let healthy = Arc::new(AtomicBool::new(true));
            match self.open_stream(target, override_name.as_deref(), healthy.clone()) {
                Ok(stream) => {
                    {
                        let current = self.target.lock().unwrap();
                        let current_override = self.override_input.lock().unwrap();
                        self.active.store(
                            *current == Some(target) && *current_override == override_name,
                            Ordering::Relaxed,
                        );
                    }
                    while self.capturing() && self.any_wanted() && healthy.load(Ordering::Relaxed) {
                        thread::sleep(Duration::from_millis(50));
                    }
                    self.active.store(false, Ordering::Relaxed);
                    drop(stream);
                    self.peak.store(0f32.to_bits(), Ordering::Relaxed);
                    if !healthy.load(Ordering::Relaxed) {
                        thread::sleep(Duration::from_millis(300));
                    }
                }
                // Microphone missing or busy: try again a bit later.
                Err(_) => thread::sleep(Duration::from_secs(2)),
            }
        }
    }

    fn open_stream(
        &self,
        target: CaptureTarget,
        override_name: Option<&str>,
        healthy: Arc<AtomicBool>,
    ) -> Result<cpal::Stream, String> {
        let host = cpal::default_host();
        let mut entries: Vec<(String, InputName, cpal::Device)> = host
            .input_devices()
            .map_err(|error| error.to_string())?
            .filter_map(|device| {
                let description = device.description().ok()?;
                let display_name = description.name().trim().to_owned();
                #[cfg(target_os = "linux")]
                let classified = {
                    let id = device.id().ok()?;
                    if id.id().ends_with(".monitor") {
                        return None;
                    }
                    // CPAL lists the physical ALSA PCM twice, plus named aliases from hints.
                    // Keep the numeric plughw entry for each actual capture device.
                    if host.id() == cpal::HostId::Alsa {
                        let card = id.id().strip_prefix("plughw:CARD=")?.split_once(',')?.0;
                        card.parse::<u32>().ok()?;
                    }
                    input_name(&format!("{} {}", description.name(), id.id()))
                };
                #[cfg(windows)]
                let classified = input_name(description.name());
                #[cfg(not(any(windows, target_os = "linux")))]
                let classified = input_name(description.name());
                Some((display_name, classified, device))
            })
            .collect();
        let index = if let Some(wanted_name) = override_name {
            entries
                .iter()
                .position(|(name, _, _)| name == wanted_name)
                .ok_or("selected audio input device not found")?
        } else {
            select_input(target, entries.iter().map(|(_, classified, _)| *classified))
                .ok_or("no unambiguous FIFINE input device")?
        };
        let (_, _, device) = entries.swap_remove(index);
        let supported = device.default_input_config().map_err(|e| e.to_string())?;
        let config = supported.config();
        let peak = self.peak.clone();
        let audition = self.audition.clone();
        let rate = config.sample_rate;
        let channels = config.channels as usize;
        // Per-buffer peak with a smooth fall-off so the meter does not flicker.
        let mut held = 0f32;
        let mut on_samples = move |samples: &mut dyn Iterator<Item = f32>| {
            let buffer_peak = if audition.recording() != 0 {
                audition.push(rate, channels, samples)
            } else {
                samples.fold(0f32, |acc, s| acc.max(s.abs())).min(1.0)
            };
            held = if buffer_peak >= held {
                buffer_peak
            } else {
                held * 0.85 + buffer_peak * 0.15
            };
            peak.store(held.to_bits(), Ordering::Relaxed);
        };
        let on_error = move |err: cpal::Error| {
            if is_fatal_stream_error(&err) {
                healthy.store(false, Ordering::Relaxed);
            }
        };
        let stream = match supported.sample_format() {
            cpal::SampleFormat::F32 => device.build_input_stream(
                config,
                move |data: &[f32], _: &_| on_samples(&mut data.iter().copied()),
                on_error,
                None,
            ),
            cpal::SampleFormat::I16 => device.build_input_stream(
                config,
                move |data: &[i16], _: &_| on_samples(&mut data.iter().map(|&s| f32::from(s) / 32768.0)),
                on_error,
                None,
            ),
            cpal::SampleFormat::I24 => device.build_input_stream(
                config,
                move |data: &[cpal::I24], _: &_| on_samples(&mut data.iter().map(|s| s.inner() as f32 / 8_388_608.0)),
                on_error,
                None,
            ),
            cpal::SampleFormat::U8 => device.build_input_stream(
                config,
                move |data: &[u8], _: &_| on_samples(&mut data.iter().map(|&s| (f32::from(s) - 128.0) / 128.0)),
                on_error,
                None,
            ),
            cpal::SampleFormat::I32 => device.build_input_stream(
                config,
                move |data: &[i32], _: &_| on_samples(&mut data.iter().map(|&s| s as f32 / 2_147_483_648.0)),
                on_error,
                None,
            ),
            other => return Err(format!("sample format {other:?} is not supported")),
        }
        .map_err(|e| e.to_string())?;
        stream.play().map_err(|e| e.to_string())?;
        Ok(stream)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::by_id;

    fn select(model: &str, allow_generic: bool, names: &[&str]) -> Option<usize> {
        let target = CaptureTarget { profile: by_id(model).unwrap(), allow_generic };
        select_input(target, names.iter().map(|name| input_name(name)))
    }

    #[test]
    fn matches_the_selected_model_in_either_order() {
        let pro = "Microphone (FIFINE AM8 Pro)";
        let am8 = "Microphone (FIFINE AM8)";
        assert_eq!(select("am8", false, &[pro, am8]), Some(1));
        assert_eq!(select("am8pro", false, &[pro, am8]), Some(0));
        assert_eq!(select("am8", false, &[am8, pro]), Some(0));
        assert_eq!(select("am8pro", false, &[am8, pro]), Some(1));
        assert_eq!(select("am8pro", false, &["usb-FIFINE_AM8_Pro-00"]), Some(0));
        assert_eq!(select("am8", true, &[pro]), None);
        assert_eq!(select("am8", true, &["Internal Microphone"]), None);
    }

    #[test]
    fn generic_inputs_require_an_unambiguous_match() {
        let generic = "Microphone (FIFINE Microphone)";
        let pro = "Microphone (FIFINE AM8 Pro)";
        assert_eq!(select("am8", true, &["Internal Microphone", generic]), Some(1));
        assert_eq!(select("am8", false, &[generic]), None);
        assert_eq!(select("am8", true, &[generic, generic]), None);
        assert_eq!(select("am8", true, &[generic, pro]), None);
        assert_eq!(select("am8pro", false, &[generic, pro]), Some(1));
        assert_eq!(select("am8pro", false, &[pro, pro]), None);
    }

    #[test]
    fn non_fatal_stream_errors_do_not_restart_capture() {
        assert!(!is_fatal_stream_error(&cpal::Error::new(cpal::ErrorKind::Xrun)));
        assert!(!is_fatal_stream_error(&cpal::Error::new(cpal::ErrorKind::DeviceChanged)));
        assert!(!is_fatal_stream_error(&cpal::Error::new(cpal::ErrorKind::RealtimeDenied)));
        assert!(is_fatal_stream_error(&cpal::Error::new(cpal::ErrorKind::DeviceNotAvailable)));
        assert!(is_fatal_stream_error(&cpal::Error::new(cpal::ErrorKind::StreamInvalidated)));
        assert!(is_fatal_stream_error(&cpal::Error::new(cpal::ErrorKind::HostUnavailable)));
    }
}
