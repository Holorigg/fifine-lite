//! Custom lighting for the LED ring: static colours, per-LED colours and animations.
//! Frames are computed on the writer thread and streamed to the microphone.
use crate::profile::MAX_LEDS;
use std::sync::OnceLock;
use std::time::Instant;

/// Seconds since the first call. The device thread and the on-screen preview share it,
/// so both show the same phase of an animation.
pub fn clock() -> f32 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f32()
}

pub type Rgb = [u8; 3];
/// Colours for up to `MAX_LEDS`; shorter devices use the first entries.
pub type Frame = [Rgb; MAX_LEDS];

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LightMode {
    /// Every LED shows its own colour (all equal for a single colour).
    Static(Frame),
    /// The colour fades in and out.
    Breath { color: Rgb, speed: f32 },
    /// A full hue wheel rotating around the ring.
    Rainbow { speed: f32 },
    /// Two colours blended around the ring, rotating.
    Gradient { from: Rgb, to: Rgb, speed: f32 },
    /// A VU ring: the number of lit LEDs follows the microphone level.
    Voice { color: Rgb },
    Am8Meter { color: Rgb },
}

impl LightMode {
    pub fn needs_level(&self) -> bool {
        matches!(self, LightMode::Voice { .. } | LightMode::Am8Meter { .. })
    }

    /// True when the frame changes over time and has to be streamed.
    pub fn animated(&self) -> bool {
        !matches!(self, LightMode::Static(_))
    }

    /// A still frame to leave on the ring when the animation can no longer run.
    pub fn rest_frame(&self, leds: usize) -> Frame {
        match *self {
            LightMode::Static(frame) => frame,
            LightMode::Breath { color, .. } | LightMode::Voice { color } | LightMode::Am8Meter { color } => [color; MAX_LEDS],
            LightMode::Rainbow { .. } | LightMode::Gradient { .. } => self.frame(0.0, 0.0, leds),
        }
    }

    /// Frame at `t` seconds for a ring of `leds`; `level` is the microphone peak 0–1.
    pub fn frame(&self, t: f32, level: f32, leds: usize) -> Frame {
        let ring = leds.clamp(1, MAX_LEDS) as f32;
        match *self {
            LightMode::Static(frame) => frame,
            LightMode::Breath { color, speed } => {
                let phase = (t * speed / 3.0) * std::f32::consts::TAU;
                let brightness = 0.12 + 0.88 * (0.5 - 0.5 * phase.cos());
                [scale(color, brightness); MAX_LEDS]
            }
            LightMode::Rainbow { speed } => {
                std::array::from_fn(|i| hsv_to_rgb([(i as f32 / ring + t * speed * 0.15) * 360.0, 1.0, 1.0]))
            }
            LightMode::Gradient { from, to, speed } => std::array::from_fn(|i| {
                let pos = (i as f32 / ring + t * speed * 0.1).rem_euclid(1.0);
                // Triangle wave so the ring loops without a seam.
                let k = 1.0 - (pos * 2.0 - 1.0).abs();
                mix(from, to, k)
            }),
            LightMode::Am8Meter { color } => {
                // AM8 positions run clockwise. LED 8 sits below the mute lamp.
                let db = 20.0 * level.max(0.0001).log10();
                let radius = ((db + 50.0) / 44.0).clamp(0.0, 1.0) * 7.0;
                let mut frame = [[0; 3]; MAX_LEDS];
                for (i, pixel) in frame[..12].iter_mut().enumerate() {
                    let distance = i.abs_diff(7);
                    *pixel = scale(color, (radius - distance.min(12 - distance) as f32).clamp(0.0, 1.0));
                }
                frame
            }
            LightMode::Voice { color } => {
                // Map -50..-6 dBFS to the whole ring; the last lit LED is partially bright.
                let db = if level <= 0.0001 { -60.0 } else { 20.0 * level.log10() };
                let lit = ((db + 50.0) / 44.0).clamp(0.0, 1.0) * ring;
                std::array::from_fn(|i| {
                    let fill = (lit - i as f32).clamp(0.0, 1.0);
                    scale(color, 0.06 + 0.94 * fill)
                })
            }
        }
    }
}

fn scale([r, g, b]: Rgb, k: f32) -> Rgb {
    let f = |v: u8| (f32::from(v) * k).round().clamp(0.0, 255.0) as u8;
    [f(r), f(g), f(b)]
}

fn mix(a: Rgb, b: Rgb, k: f32) -> Rgb {
    std::array::from_fn(|i| (f32::from(a[i]) * (1.0 - k) + f32::from(b[i]) * k).round() as u8)
}

/// HSV (hue in degrees, saturation and value 0–1) to 8-bit RGB.
pub fn hsv_to_rgb([hue, sat, value]: [f32; 3]) -> Rgb {
    let h = hue.rem_euclid(360.0) / 60.0;
    let v = value.clamp(0.0, 1.0);
    let c = v * sat.clamp(0.0, 1.0);
    let x = c * (1.0 - (h % 2.0 - 1.0).abs());
    let (r, g, b) = match h as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = v - c;
    let to_byte = |v: f32| ((v + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    [to_byte(r), to_byte(g), to_byte(b)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hsv_conversion_hits_primaries() {
        assert_eq!(hsv_to_rgb([0.0, 1.0, 1.0]), [255, 0, 0]);
        assert_eq!(hsv_to_rgb([120.0, 1.0, 1.0]), [0, 255, 0]);
        assert_eq!(hsv_to_rgb([240.0, 1.0, 1.0]), [0, 0, 255]);
        assert_eq!(hsv_to_rgb([0.0, 0.0, 1.0]), [255, 255, 255]);
        assert_eq!(hsv_to_rgb([300.0, 1.0, 0.0]), [0, 0, 0]);
    }

    #[test]
    fn am8_meter_grows_from_the_mute_lamp() {
        let mode = LightMode::Am8Meter { color: [0, 255, 0] };
        assert!(mode.needs_level());
        assert_eq!(mode.frame(0.0, 0.0, 12), [[0; 3]; MAX_LEDS]);
        let quiet = mode.frame(0.0, 0.008, 12);
        assert!(quiet[7][1] > quiet[6][1] && quiet[6][1] > 0);
        assert_eq!(quiet[6], quiet[8]);
        assert_eq!(quiet[1], [0; 3]);
        assert_eq!(&mode.frame(0.0, 1.0, 12)[..12], &[[0, 255, 0]; 12]);
    }

    #[test]
    fn voice_ring_fills_with_level() {
        let mode = LightMode::Voice { color: [255, 0, 0] };
        let silent = mode.frame(0.0, 0.0, 12);
        let loud = mode.frame(0.0, 1.0, 12);
        assert!(silent.iter().all(|led| led[0] < 20));
        assert!(loud[..12].iter().all(|led| led[0] == 255));
        assert!(loud[12..].iter().all(|led| led[0] < 20));
    }

    #[test]
    fn breath_stays_within_colour() {
        let mode = LightMode::Breath { color: [200, 100, 50], speed: 1.0 };
        for step in 0..30 {
            let frame = mode.frame(step as f32 * 0.1, 0.0, 12);
            assert!(frame[0][0] <= 200 && frame[0][1] <= 100);
        }
    }
}
