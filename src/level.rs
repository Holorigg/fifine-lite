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

#[derive(Clone, Copy, PartialEq)]
enum InputName {
    Other,
    Fifine,
    Model(&'static Profile),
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

#[derive(Clone)]
pub struct LevelMonitor {
    /// Peak level 0–1 (linear), stored as f32 bits; decays smoothly between buffers.
    peak: Arc<AtomicU32>,
    wanted: Arc<[AtomicBool; 2]>,
    active: Arc<AtomicBool>,
    target: Arc<Mutex<Option<CaptureTarget>>>,
}

impl LevelMonitor {
    pub fn spawn() -> Self {
        let monitor = Self {
            peak: Arc::new(AtomicU32::new(0f32.to_bits())),
            wanted: Arc::new([AtomicBool::new(false), AtomicBool::new(false)]),
            active: Arc::new(AtomicBool::new(false)),
            target: Arc::default(),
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
        self.wanted.iter().any(|w| w.load(Ordering::Relaxed))
    }

    fn run(self) {
        loop {
            let target = *self.target.lock().unwrap();
            let Some(target) = target.filter(|_| self.any_wanted()) else {
                thread::sleep(Duration::from_millis(200));
                continue;
            };
            let healthy = Arc::new(AtomicBool::new(true));
            match self.open_stream(target, healthy.clone()) {
                Ok(stream) => {
                    {
                        let current = self.target.lock().unwrap();
                        self.active.store(*current == Some(target), Ordering::Relaxed);
                    }
                    while self.capturing() && self.any_wanted() && healthy.load(Ordering::Relaxed) {
                        thread::sleep(Duration::from_millis(100));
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

    fn open_stream(&self, target: CaptureTarget, healthy: Arc<AtomicBool>) -> Result<cpal::Stream, String> {
        let host = cpal::default_host();
        let (names, mut devices): (Vec<_>, Vec<_>) = host.input_devices()
            .map_err(|error| error.to_string())?
            .filter_map(|device| {
                let description = device.description().ok()?;
                #[cfg(target_os = "linux")]
                let name = {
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
                let name = input_name(description.name());
                Some((name, device))
            })
            .unzip();
        let index = select_input(target, names).ok_or("no unambiguous FIFINE input device")?;
        let device = devices.swap_remove(index);
        let supported = device.default_input_config().map_err(|e| e.to_string())?;
        let config = supported.config();
        let peak = self.peak.clone();
        // Per-buffer peak with a smooth fall-off so the meter does not flicker.
        let mut held = 0f32;
        let mut on_samples = move |samples: &mut dyn Iterator<Item = f32>| {
            let buffer_peak = samples.fold(0f32, |acc, s| acc.max(s.abs())).min(1.0);
            held = if buffer_peak >= held { buffer_peak } else { held * 0.85 + buffer_peak * 0.15 };
            peak.store(held.to_bits(), Ordering::Relaxed);
        };
        let on_error = move |_| healthy.store(false, Ordering::Relaxed);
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
}
