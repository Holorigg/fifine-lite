//! Two short mono clips, in memory only. Shares the existing level capture stream.
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU8, Ordering},
};
use std::time::{Duration, Instant};

const SECONDS: usize = 8;
const BAR_COUNT: usize = 80;

#[derive(Clone)]
struct Clip {
    rate: u32,
    pcm: Vec<f32>,
    bars: [f32; BAR_COUNT],
    mono_acc: f32,
    mono_count: usize,
}

impl Default for Clip {
    fn default() -> Self {
        Self {
            rate: 0,
            pcm: Vec::new(),
            bars: [0.0; BAR_COUNT],
            mono_acc: 0.0,
            mono_count: 0,
        }
    }
}

impl Clip {
    fn sample(&self, pos: f64) -> f32 {
        let i = pos as usize;
        let x = self.pcm.get(i).copied().unwrap_or_default();
        let y = self.pcm.get(i + 1).copied().unwrap_or(x);
        (x + (y - x) * pos.fract() as f32).clamp(-1., 1.)
    }

    /// Reads an interpolated sample with a short 3 ms fade-in / fade-out envelope
    /// so playback starts and ends cleanly without clicks.
    fn sample_smooth(&self, pos: f64) -> f32 {
        let raw = self.sample(pos);
        let len = self.pcm.len() as f64;
        if len <= 1.0 || self.rate == 0 {
            return raw;
        }
        let fade = (f64::from(self.rate) * 0.003).min(len * 0.25);
        if fade < 1.0 {
            return raw;
        }
        let env = if pos < fade {
            (pos / fade).clamp(0.0, 1.0)
        } else if pos > len - fade {
            ((len - pos) / fade).clamp(0.0, 1.0)
        } else {
            1.0
        };
        raw * env as f32
    }

    /// Appends one mono sample and updates its waveform bar in O(1), so the UI thread
    /// never needs to scan the full PCM buffer while holding the lock.
    fn push_mono(&mut self, value: f32, limit: usize) {
        if self.pcm.len() >= limit {
            return;
        }
        let idx = self.pcm.len();
        self.pcm.push(value);
        let step = (self.rate as usize * SECONDS / BAR_COUNT).max(1);
        let bucket = idx / step;
        if bucket < BAR_COUNT {
            let level = value.abs().sqrt();
            if level > self.bars[bucket] {
                self.bars[bucket] = level;
            }
        }
    }
}

#[derive(Default)]
struct Slots {
    clips: [Clip; 2],
    started: Option<Instant>,
    playing: u8,
    error: bool,
    dirty: bool,
}

#[derive(Clone, Default)]
pub struct Audition {
    slots: Arc<Mutex<Slots>>,
    recording: Arc<AtomicU8>,
    playback: Arc<AtomicU8>,
}

pub struct Display {
    pub bars: [Vec<f32>; 2],
    pub times: [f32; 2],
    pub recording: u8,
    pub playing: u8,
    pub error: bool,
}

impl Audition {
    pub fn recording(&self) -> u8 {
        self.recording.load(Ordering::Acquire)
    }

    pub fn record(&self, slot: u8) {
        if !(1..=2).contains(&slot) {
            return;
        }
        let mut s = self.slots.lock().unwrap();
        if s.playing != 0 || self.recording() != 0 {
            return;
        }
        s.clips[usize::from(slot - 1)] = Clip {
            rate: 0,
            pcm: Vec::with_capacity(SECONDS * 192_000),
            bars: [0.0; BAR_COUNT],
            mono_acc: 0.0,
            mono_count: 0,
        };
        s.started = Some(Instant::now());
        s.dirty = true;
        s.error = false;
        self.recording.store(slot, Ordering::Release);
    }

    pub fn stop(&self) {
        self.playback.store(0, Ordering::Release);
        if self.recording.swap(0, Ordering::AcqRel) != 0 {
            self.slots.lock().unwrap().dirty = true;
        }
    }

    pub fn clear(&self) {
        self.stop();
        let mut s = self.slots.lock().unwrap();
        s.clips = Default::default();
        s.error = false;
        s.dirty = true;
    }

    /// Real-time callback. Acquires the short-held slots lock without blocking on UI rendering;
    /// `display()` only copies fixed 80-float arrays so contention is sub-microsecond.
    pub(crate) fn push(&self, rate: u32, channels: usize, samples: &mut dyn Iterator<Item = f32>) -> f32 {
        let mut guard = self.slots.try_lock();
        if guard.is_err() {
            for _ in 0..8 {
                std::hint::spin_loop();
                guard = self.slots.try_lock();
                if guard.is_ok() {
                    break;
                }
            }
        }
        let Ok(mut slots) = guard else {
            return samples.fold(0f32, |v, x| v.max(x.abs())).min(1.0);
        };
        let slot = self.recording();
        if slot == 0 || channels == 0 || !(8000..=192_000).contains(&rate) {
            return 0.;
        }
        let clip = &mut slots.clips[(slot - 1) as usize];
        if clip.rate != 0 && clip.rate != rate {
            self.recording.store(0, Ordering::Release);
            slots.error = true;
            slots.dirty = true;
            return 0.;
        }
        clip.rate = rate;
        let limit = rate as usize * SECONDS;
        let inv_channels = 1.0 / channels as f32;
        let mut peak = 0f32;
        for sample in samples {
            let v = if sample.is_finite() { sample.clamp(-1., 1.) } else { 0. };
            peak = peak.max(v.abs());
            clip.mono_acc += v;
            clip.mono_count += 1;
            if clip.mono_count >= channels {
                let mono = clip.mono_acc * inv_channels;
                clip.mono_acc = 0.0;
                clip.mono_count = 0;
                clip.push_mono(mono, limit);
            }
        }
        if clip.pcm.len() >= limit {
            self.recording.store(0, Ordering::Release);
        }
        slots.dirty = true;
        peak
    }

    pub fn display(&self) -> Option<Display> {
        let (bars, times, recording, playing, error) = {
            let mut s = self.slots.lock().unwrap();
            if self.recording() != 0 && s.started.is_some_and(|t| t.elapsed() > Duration::from_secs(10)) {
                self.recording.store(0, Ordering::Release);
                s.error = true;
                s.dirty = true;
            }
            if !s.dirty {
                return None;
            }
            s.dirty = false;
            let bars = [s.clips[0].bars, s.clips[1].bars];
            let times = std::array::from_fn(|i| {
                s.clips[i].pcm.len() as f32 / (s.clips[i].rate.max(1) as f32)
            });
            (bars, times, self.recording(), s.playing, s.error)
        };
        Some(Display {
            bars: [bars[0].to_vec(), bars[1].to_vec()],
            times,
            recording,
            playing,
            error,
        })
    }

    pub fn play(&self, slot: u8) {
        if !(1..=2).contains(&slot) {
            return;
        }
        let mut s = self.slots.lock().unwrap();
        if self.recording() != 0 || s.playing != 0 {
            return;
        }
        let clip = s.clips[(slot - 1) as usize].clone();
        if clip.pcm.is_empty() {
            return;
        }
        s.playing = slot;
        s.dirty = true;
        s.error = false;
        self.playback.store(slot, Ordering::Release);
        let owner = self.clone();
        std::thread::spawn(move || {
            let ok = play_clip(clip, owner.playback.clone()).is_ok();
            let mut s = owner.slots.lock().unwrap();
            s.playing = 0;
            s.dirty = true;
            s.error = !ok;
            owner.playback.store(0, Ordering::Release);
        });
    }
}

fn play_clip(clip: Clip, playback: Arc<AtomicU8>) -> Result<(), ()> {
    let device = cpal::default_host().default_output_device().ok_or(())?;
    let supported = device.default_output_config().map_err(|_| ())?;
    let config = supported.config();
    let channels = usize::from(config.channels);
    let step = f64::from(clip.rate) / f64::from(config.sample_rate);
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let failed = tx.clone();
    let error = move |err: cpal::Error| {
        if crate::level::is_fatal_stream_error(&err) {
            let _ = failed.try_send(false);
        }
    };
    let mut pos = 0.;
    let mut finished = false;
    let mut next = move || {
        if pos >= clip.pcm.len() as f64 {
            if !finished {
                let _ = tx.try_send(true);
                finished = true;
            }
            return 0.;
        }
        let v = clip.sample_smooth(pos);
        pos += step;
        v
    };
    macro_rules! out {
        ($ty:ty,$convert:expr) => {
            device.build_output_stream(
                config,
                move |buf: &mut [$ty], _: &_| {
                    for frame in buf.chunks_mut(channels) {
                        frame.fill(($convert)(next()));
                    }
                },
                error,
                None,
            )
        };
    }
    let stream = match supported.sample_format() {
        cpal::SampleFormat::F32 => out!(f32, |x| x),
        cpal::SampleFormat::I16 => out!(i16, |x: f32| (x * 32767.) as i16),
        cpal::SampleFormat::U16 => out!(u16, |x: f32| ((x + 1.) * 32767.5) as u16),
        cpal::SampleFormat::U8 => out!(u8, |x: f32| ((x + 1.) * 127.5).clamp(0., 255.) as u8),
        cpal::SampleFormat::I24 => out!(cpal::I24, |x: f32| {
            cpal::I24::new((x * 8_388_607.).clamp(-8_388_608., 8_388_607.) as i32)
                .unwrap_or_else(|| cpal::I24::new(0).unwrap())
        }),
        cpal::SampleFormat::I32 => out!(i32, |x: f32| (x * i32::MAX as f32) as i32),
        _ => return Err(()),
    }
    .map_err(|_| ())?;
    stream.play().map_err(|_| ())?;
    let start = Instant::now();
    while playback.load(Ordering::Acquire) != 0 {
        if start.elapsed() > Duration::from_secs(11) {
            return Err(());
        }
        match rx.recv_timeout(Duration::from_millis(25)) {
            Ok(true) => {
                std::thread::sleep(Duration::from_millis(100));
                break;
            }
            Ok(false) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Err(()),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_and_bounded() {
        let a = Audition::default();
        assert_eq!(a.recording(), 0);
        a.record(1);
        a.push(8000, 2, &mut [0.75, 0.25, -0.5, -0.5].into_iter());
        a.stop();
        a.record(2);
        a.push(8000, 1, &mut std::iter::repeat_n(0.25, 80001));
        assert_eq!(a.recording(), 0);
        let d = a.display().unwrap();
        assert_eq!(d.times[1], 8.);
        assert_eq!(d.bars[1].len(), 80);
        assert!((d.bars[1][0] - 0.5).abs() < 0.01);
        assert!((d.bars[1][79] - 0.5).abs() < 0.01);
        assert_eq!(a.slots.lock().unwrap().clips[0].sample(0.5), 0.);
        assert!(a.slots.lock().unwrap().clips[1].sample_smooth(0.0).abs() < 0.01);
        assert!((a.slots.lock().unwrap().clips[1].sample_smooth(4000.0) - 0.25).abs() < 0.01);
        a.clear();
        assert_eq!(a.display().unwrap().times, [0.; 2]);
    }
}
