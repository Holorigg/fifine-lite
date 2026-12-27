//! Interoperability with the wired and wireless Genie 2 equalizer files.
use crate::{
    eq::GeniePoint,
    i18n::tr,
    protocol::{EqChannel, EqPoint},
};
use serde::{Deserialize, Serialize};

const TYPES: [(u16, &str); 6] = [
    (0, "peaking"),
    (1, "lowshelf"),
    (2, "highshelf"),
    (3, "lowpass"),
    (4, "highpass"),
    (6, "notch"),
];

pub fn supported(code: u16) -> bool {
    TYPES.iter().any(|&(n, _)| n == code)
}

fn channel_name(channel: EqChannel) -> &'static str {
    match channel {
        EqChannel::Microphone => "input",
        EqChannel::Output => "output",
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Band {
    freq: f32,
    gain_db: f32,
    q: f32,
    filter_type: String,
    #[serde(default = "enabled")]
    enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    color: Option<String>,
}

fn enabled() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Preset {
    pub name: String,
    channel: String,
    mode: String,
    bands: Vec<Band>,
}

fn invalid() -> String {
    tr(
        "Invalid Genie 2 preset or unsupported band",
        "Неверный пресет Genie 2 или неподдерживаемая полоса",
    )
    .to_owned()
}

impl Preset {
    pub fn parse(text: &str) -> Result<Self, String> {
        let p: Self = serde_json::from_str(text).map_err(|_| invalid())?;
        if !matches!((p.mode.as_str(), p.bands.len()), ("wired", 8 | 10) | ("wireless", 5))
            || !matches!(p.channel.as_str(), "input" | "output")
            || p.bands
                .iter()
                .any(|b| b.channel.as_ref().is_some_and(|c| c != &p.channel))
        {
            return Err(invalid());
        }
        Ok(p)
    }

    pub fn channel(&self) -> EqChannel {
        if self.channel == "input" {
            EqChannel::Microphone
        } else {
            EqChannel::Output
        }
    }

    pub fn points(&self) -> Result<Vec<EqPoint>, String> {
        self.bands
            .iter()
            .filter(|b| b.enabled)
            .map(|b| {
                let code = TYPES
                    .iter()
                    .find(|(_, key)| b.filter_type == *key)
                    .ok_or_else(invalid)?
                    .0;
                EqPoint::try_from(GeniePoint {
                    x: b.freq,
                    y: b.gain_db,
                    q: b.q,
                    filter_type: code,
                })
                .map_err(|_| {
                    tr(
                        "Band out of range (20–20000 Hz, Q 0.5–10, ±12 dB)",
                        "Полоса вне диапазона (20–20000 Гц, Q 0,5–10, ±12 дБ)",
                    )
                    .to_owned()
                })
            })
            .collect()
    }
}

/// Keep unused slots and names on round trips. Disabled bands never become active
/// filters in the HID report. Newly authored files default to ten wired slots.
pub fn export(points: &[EqPoint], channel: EqChannel, template: Option<&Preset>) -> Result<String, String> {
    let channel = channel_name(channel);
    let mut preset = template
        .filter(|p| p.channel == channel)
        .cloned()
        .unwrap_or_else(|| Preset {
            name: "FIFINE Lite".into(),
            mode: "wired".into(),
            channel: channel.into(),
            bands: vec![],
        });
    let count = if preset.mode == "wireless" && points.len() <= 5 {
        5
    } else if preset.mode == "wired" && preset.bands.len() == 8 && points.len() <= 8 {
        8
    } else {
        preset.mode = "wired".into();
        10
    };
    if points.len() > count {
        return Err(invalid());
    }
    let old_len = preset.bands.len();
    while preset.bands.len() < count {
        let i = preset.bands.len();
        preset.bands.push(Band {
            freq: [31., 63., 125., 250., 500., 1000., 2000., 4000., 8000., 16000.][i],
            gain_db: 0.,
            q: 0.707,
            filter_type: "peaking".into(),
            enabled: false,
            color: None,
            channel: Some(channel.into()),
        });
    }
    let mut left = points.iter().peekable();
    for i in 0..count {
        let b = &mut preset.bands[i];
        if i < old_len && !b.enabled && left.len() < count - i {
            continue;
        }
        b.enabled = left.peek().is_some();
        if let Some(point) = left.next() {
            b.freq = point.frequency_hz.into();
            b.gain_db = point.gain_db;
            b.q = point.q;
            b.filter_type = TYPES
                .iter()
                .find(|(code, _)| point.filter_type == *code)
                .ok_or_else(invalid)?
                .1
                .to_string();
        }
    }
    serde_json::to_string_pretty(&preset).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn filters_and_disabled_slots_survive() {
        let points: Vec<_> = TYPES
            .iter()
            .map(|(code, _)| EqPoint {
                filter_type: *code,
                frequency_hz: 1000,
                q: 1.1,
                gain_db: -1.25,
            })
            .collect();
        let raw = export(&points, EqChannel::Microphone, None).unwrap();
        let mut p = Preset::parse(&raw).unwrap();
        assert_eq!(p.channel(), EqChannel::Microphone);
        assert_eq!(p.points().unwrap(), points);
        p.bands.swap(0, 8);
        let result = Preset::parse(&export(&p.points().unwrap(), p.channel(), Some(&p)).unwrap()).unwrap();
        assert!(!result.bands[0].enabled);
        assert_eq!(result.points().unwrap(), p.points().unwrap());
        assert_eq!(p.bands.len(), 10);
    }

    #[test]
    fn preserves_output_channel_and_native_slot_counts() {
        for (mode, n) in [("wireless", 5), ("wired", 8), ("wired", 10)] {
            let mut p = Preset::parse(&export(&[], EqChannel::Output, None).unwrap()).unwrap();
            p.bands.truncate(n);
            p.mode = mode.to_owned();
            p.bands[n - 1].enabled = true;
            let file = export(&p.points().unwrap(), EqChannel::Output, Some(&p)).unwrap();
            let saved = Preset::parse(&file).unwrap();
            assert_eq!(saved.bands.len(), n);
            assert!(saved.bands[n - 1].enabled);
            assert_eq!(saved.channel(), EqChannel::Output);
            assert_eq!(saved.mode, mode);
        }
    }

    #[test]
    fn rejects_conflicts_and_unknown_filters() {
        let raw = export(&[], EqChannel::Output, None).unwrap();
        assert!(Preset::parse(&raw.replacen("output", "input", 1)).is_err());
        let mut p = Preset::parse(&raw).unwrap();
        p.bands[0].enabled = true;
        p.bands[0].filter_type = "unknown".into();
        assert!(p.points().is_err());
        assert!(!supported(5));
        assert!(crate::eq::import_genie_json(r#"[{"x":200,"y":0,"q":1,"type":5}]"#).is_err());
    }
}
