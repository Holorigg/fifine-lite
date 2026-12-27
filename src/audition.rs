//! Two short mono clips, in memory only. Shares the existing level capture stream.
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU8, Ordering},
};
use std::time::{Duration, Instant};

const SECONDS: usize = 8;
#[derive(Clone, Default)]
struct Clip {
    rate: u32,
    pcm: Vec<f32>,
}
impl Clip {
    fn sample(&self, pos: f64) -> f32 {
        let i = pos as usize;
        let x = self.pcm.get(i).copied().unwrap_or_default();
        let y = self.pcm.get(i + 1).copied().unwrap_or(x);
        (x + (y - x) * pos.fract() as f32).clamp(-1., 1.)
    }
    fn bars(&self) -> Vec<f32> {
        let step = (self.rate as usize * SECONDS / 80).max(1);
        let mut bars: Vec<_> = self
            .pcm
            .chunks(step)
            .take(80)
            .map(|p| p.iter().fold(0.0f32, |a, s| a.max(s.abs())).sqrt())
            .collect();
        bars.resize(80, 0.);
        bars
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
            pcm: Vec::with_capacity(SECONDS * 192000),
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
    /// Real-time callback. Never block the audio driver on UI drawing or playback.
    pub(crate) fn push(&self, rate: u32, channels: usize, samples: &mut dyn Iterator<Item = f32>) -> f32 {
        let Ok(mut slots) = self.slots.try_lock() else {
            return samples.fold(0f32, |v, x| v.max(x.abs()));
        };
        let slot = self.recording();
        if slot == 0 || channels == 0 || !(8000..=192000).contains(&rate) {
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
        let mut peak = 0f32;
        let mut mono = 0.;
        for (i, sample) in samples.enumerate() {
            let v = if sample.is_finite() { sample.clamp(-1., 1.) } else { 0. };
            peak = peak.max(v.abs());
            mono += v;
            if i % channels == channels - 1 {
                if clip.pcm.len() < limit {
                    clip.pcm.push(mono / channels as f32);
                }
                mono = 0.;
            }
        }
        if clip.pcm.len() >= limit {
            self.recording.store(0, Ordering::Release);
        }
        slots.dirty = true;
        peak
    }

    pub fn display(&self) -> Option<Display> {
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
        Some(Display {
            bars: std::array::from_fn(|i| s.clips[i].bars()),
            times: std::array::from_fn(|i| s.clips[i].pcm.len() as f32 / (s.clips[i].rate.max(1) as f32)),
            recording: self.recording(),
            playing: s.playing,
            error: s.error,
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
    let error = move |_| {
        let _ = failed.try_send(false);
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
        let v = clip.sample(pos);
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
        assert_eq!(a.slots.lock().unwrap().clips[0].sample(0.5), 0.);
        a.clear();
        assert_eq!(a.display().unwrap().times, [0.; 2]);
    }
}
