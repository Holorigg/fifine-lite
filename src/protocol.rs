//! HID reports for fifine microphones and BM88 Pro lighting.
use crate::light::Frame;
use crate::profile::{BM88_PRO_LEDS, Codes, ColorOrder, Field, FrameFormat, Layout, MIC_MAX_LEDS};
use serde::{Deserialize, Serialize};

/// A setting the app can change. Models support different subsets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setting {
    LightSwitch,
    LightPattern,
    Mute,
    Noise,
    Voice,
    Realtime,
    AutoGain,
    MonitorMute,
    Reverb,
    RouteMic,
    RoutePc,
    InputVolume,
    HeadphoneVolume,
    MonitorMix,
    Pickup,
    LowCut,
    MidBoost,
}

impl Setting {
    /// Command code of this setting on a given model.
    pub fn code(self, codes: &Codes) -> Option<u8> {
        match self {
            Setting::LightSwitch => codes.light_switch,
            Setting::LightPattern => codes.light_pattern,
            Setting::Mute => codes.mute,
            Setting::Noise => codes.noise,
            Setting::Voice => codes.voice,
            Setting::Realtime => codes.realtime,
            Setting::AutoGain | Setting::MonitorMute | Setting::Reverb | Setting::RouteMic | Setting::RoutePc => None,
            Setting::InputVolume => codes.input_volume,
            Setting::HeadphoneVolume => codes.headphone_volume,
            Setting::MonitorMix => codes.monitor_mix,
            Setting::Pickup => codes.pickup,
            Setting::LowCut => codes.low_cut,
            Setting::MidBoost => codes.mid_boost,
        }
    }
}

/// Report ID precedes the payload, matching Genie's configData().
pub fn setting_report(code: u8, value: u8) -> Vec<u8> {
    vec![0, 0xa5, 0x5a, 0xfe, 0x02, code, value, 0x16]
}

/// Only AM68 uses this command family in Lite.
pub fn am68_extra(setting: Setting, value: u8) -> Option<Vec<u8>> {
    match setting {
        Setting::AutoGain if value <= 1 => Some(setting_report(0x1c, value)),
        Setting::MonitorMute if value <= 1 => Some(setting_report(8, value)),
        Setting::Reverb if value <= 10 => Some(vec![0, 0xa5, 0x5a, 0xfe, 3, 20, u8::from(value > 0), value, 0x16]),
        Setting::RouteMic | Setting::RoutePc if value <= 1 => Some(vec![
            0,
            0xa5,
            0x5a,
            0xfe,
            3,
            19,
            u8::from(setting == Setting::RoutePc),
            value,
            0x16,
        ]),
        _ => None,
    }
}

/// Factory reset.
pub fn reset_report() -> Vec<u8> {
    vec![0, 0xa5, 0x5a, 0xfe, 0x01, 0x20, 0x16]
}

/// Asks the microphone to refresh its state report (report ID first).
pub const QUERY_REPORT: [u8; 6] = [0, 0xa5, 0x5a, 0xfe, 0x00, 0x16];

/// Light pattern the AM8 Pro reports while it shows colours sent by the computer.
/// Lower numbers are built-in effects. Selecting 16 makes the last frame stick.
pub const PATTERN_CUSTOM: u8 = 16;

/// One colour per LED, matching Genie's Render(): A5 5A FE len 0B n, n×(RGB or BGR), 16.
/// Sent with report ID 0 and padded to the 256-byte transfer like the EQ report.
pub fn frame_report(frame: &Frame, leds: usize) -> Vec<u8> {
    frame_report_with_format(frame, leds, FrameFormat::RGB_FORWARD)
}

/// Encodes a per-LED frame using model/revision-specific colour byte order and LED direction.
pub fn frame_report_with_format(frame: &Frame, leds: usize, format: FrameFormat) -> Vec<u8> {
    let leds = leds.min(MIC_MAX_LEDS);
    let mut bytes = vec![0, 0xa5, 0x5a, 0xfe, (2 + 3 * leds) as u8, 0x0b, leds as u8];
    let mut push_led = |[r, g, b]: [u8; 3]| match format.color_order {
        ColorOrder::Rgb => bytes.extend_from_slice(&[r, g, b]),
        ColorOrder::Bgr => bytes.extend_from_slice(&[b, g, r]),
    };
    if format.reverse_leds {
        for &rgb in frame[..leds].iter().rev() {
            push_led(rgb);
        }
    } else {
        for &rgb in &frame[..leds] {
            push_led(rgb);
        }
    }
    bytes.push(0x16);
    bytes.resize(257, 0);
    bytes
}

/// Keep the entire RGB frame together. Only the leading byte of each host
/// buffer is a report ID. The payload is continuous across 64-byte boundaries.
pub fn arm_reports(frame: &Frame, leds: usize) -> impl Iterator<Item = [u8; 65]> {
    assert!(matches!(leds, 32 | 36 | 48));
    let mut reports = [[0u8; 65]; 3];
    let payload = [0x41, leds as u8]
        .into_iter()
        .chain(frame[..leds].as_flattened().iter().copied())
        .chain([1]);
    for (i, b) in payload.enumerate() {
        reports[i / 64][1 + i % 64] = b;
    }
    reports.into_iter().take((3 * leds + 3).div_ceil(64))
}

pub fn boom_arm_reports(frame: &Frame) -> [[u8; 65]; 2] {
    let mut reports = arm_reports(frame, BM88_PRO_LEDS);
    [reports.next().unwrap(), reports.next().unwrap()]
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EqPoint {
    pub filter_type: u16,
    pub frequency_hz: u16,
    pub q: f32,
    pub gain_db: f32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub enum EqChannel {
    Output,
    Microphone,
}

/// What a state report says. A value is `None` when the model has no such setting.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DeviceState {
    pub light_on: Option<bool>,
    pub light_pattern: Option<u8>,
    pub mic_mute: Option<bool>,
    pub noise: Option<u8>,
    pub voice: Option<u8>,
    pub realtime: Option<bool>,
    pub auto_gain: Option<bool>,
    pub monitor_mute: Option<bool>,
    pub reverb: Option<u8>,
    pub route_mic: Option<bool>,
    pub route_pc: Option<bool>,
    pub revision: Option<u8>,
    pub input_volume: Option<u8>,
    pub headphone_volume: Option<u8>,
    pub monitor_mix: Option<u8>,
    pub pickup: Option<u8>,
    pub low_cut: Option<bool>,
    pub mid_boost: Option<bool>,
    /// EQ of the channel this report carries; reports alternate between the two.
    pub eq: Option<(EqChannel, Vec<EqPoint>)>,
}

/// Parses a state report starting at A5 (the report ID is already removed).
/// LED colours (three bytes each) sit before the EQ channel and its ten bands.
pub fn parse_input_report(bytes: &[u8], layout: &Layout, has_eq: bool) -> Result<DeviceState, &'static str> {
    if bytes.len() < 118 || bytes[..3] != [0xa5, 0x5a, 0xfe] {
        return Err("invalid report header or length");
    }
    // AM9 v2 uses index 11 for EQ mode and 15 for the LED block.
    // Accept the older packed layout when no such 12-zone block is present.
    let len = bytes[3] as usize;
    let end = 4 + len;
    let framed = bytes.get(end) == Some(&0x16);
    if framed && len < 113 {
        return Err("not a state report");
    }
    let am9 = layout.led_count_at == 11;
    let am9_v2 = am9 && (bytes[15] == 12 || (framed && bytes[15] == 0 && end > 149 && bytes[11] < 12));
    let led_at = if am9_v2 { 15 } else { layout.led_count_at };
    let led_count = bytes[led_at] as usize;
    let eq_channel_at = led_at + 1 + 3 * led_count;
    let eq_start = eq_channel_at + 1;
    if eq_start + 100 >= bytes.len() || (framed && eq_start + 100 > end) {
        return Err("report truncated after LED data");
    }
    let read = |field: Option<Field>| -> Option<u8> {
        let index = match field? {
            Field::At(index) => index,
            Field::AfterEq(offset) => eq_start + 100 + offset - 1,
            Field::AfterLeds(index) if led_count == 0 => index.checked_sub(3 * MIC_MAX_LEDS)?,
            Field::AfterLeds(index) => index,
        };
        bytes.get(index).copied().filter(|_| !framed || index < end)
    };
    let flag = |field| read(field).map(|value| value != 0);
    let eq = if has_eq {
        let channel = match bytes[eq_channel_at] {
            0 => EqChannel::Output,
            1 => EqChannel::Microphone,
            _ => return Err("unknown EQ channel in report"),
        };
        let mut points = Vec::new();
        for offset in (eq_start..eq_start + 100).step_by(10) {
            let band = &bytes[offset..offset + 10];
            if band[0] == 0 {
                continue;
            }
            points.push(EqPoint {
                filter_type: u16::from_le_bytes([band[2], band[3]]),
                frequency_hz: u16::from_le_bytes([band[4], band[5]]),
                q: f32::from(u16::from_le_bytes([band[6], band[7]])) / 1024.0,
                gain_db: f32::from(i16::from_le_bytes([band[8], band[9]])) / 256.0,
            });
        }
        Some((channel, points))
    } else {
        None
    };
    let mut extra = DeviceState::default();
    let flag_value = |v: u8| (v <= 1).then_some(v == 1);
    if am9_v2 {
        // Genie 2 removes a 36-byte LED block before reading switch byte 149.
        let at = 149 + led_count * 3;
        if framed && at + 1 < end {
            extra.revision = Some(bytes[end - 1]).filter(|v| (1..=200).contains(v));
        }
    } else if layout.am68 {
        // The trailer follows the 100-byte EQ. Its position depends on the LED block.
        let tail = eq_start + 100;
        let item = |n: usize| bytes.get(tail + n).copied().filter(|_| framed && tail + n < end);
        extra.route_mic = item(2).and_then(flag_value);
        extra.route_pc = item(3).and_then(flag_value);
        extra.reverb = match (item(4), item(5)) {
            (Some(0), _) => Some(0),
            (Some(1), Some(v @ 1..=10)) => Some(v),
            _ => None,
        };
        extra.monitor_mute = item(6).and_then(flag_value);
        if framed && len >= 139 {
            let at = if len > 170 { 179 } else { end - 1 };
            if at < end && at >= tail + 8 {
                extra.auto_gain = flag_value(bytes[at]);
                extra.revision = Some(bytes[at - 1]);
            }
        }
    } else if framed && eq_start + 101 < end && layout.led_count_at == 15 {
        extra.revision = Some(bytes[end - 1]).filter(|v| (1..=200).contains(v));
    }
    // A9 v2 puts the light switch and pickup pattern at the end of the body.
    let a9_tail = layout.led_count_at == 13 && framed && len >= 113;
    let has_levels = !am9 || am9_v2;
    let light = if a9_tail {
        flag_value(bytes[end - 2])
    } else if am9_v2 && framed && 149 + led_count * 3 < end {
        flag_value(bytes[149 + led_count * 3])
    } else {
        flag(layout.light_switch)
    };
    Ok(DeviceState {
        realtime: read(layout.realtime).and_then(flag_value),
        light_on: light,
        light_pattern: read(layout.light_pattern),
        mic_mute: flag(layout.mute),
        noise: read(layout.noise),
        voice: read(layout.voice),
        input_volume: read(layout.input_volume).filter(|_| has_levels),
        headphone_volume: read(layout.headphone_volume).filter(|_| has_levels),
        monitor_mix: read(layout.monitor_mix).filter(|_| has_levels),
        pickup: if a9_tail {
            Some(bytes[end - 1])
        } else {
            read(layout.pickup)
        },
        low_cut: flag(layout.low_cut),
        mid_boost: flag(layout.mid_boost),
        eq,
        ..extra
    })
}

/// Matches AM8Pro.js sendAM9Eq(): 10 filters, little-endian fields, 256-byte report.
pub fn eq_report(channel: EqChannel, points: &[EqPoint]) -> Result<Vec<u8>, &'static str> {
    if points.len() > 10 {
        return Err("EQ supports at most 10 points");
    }
    let mut bytes = vec![0, 0xa5, 0x5a, 0xfe, 0x66, 0x0a];
    bytes.push(match channel {
        EqChannel::Output => 0,
        EqChannel::Microphone => 1,
    });
    for point in points {
        if !(20..=20_000).contains(&point.frequency_hz)
            || !crate::genie2::supported(point.filter_type)
            || !point.q.is_finite()
            || !(0.5..=10.0).contains(&point.q)
            || !point.gain_db.is_finite()
            || !(-12.0..=12.0).contains(&point.gain_db)
        {
            return Err("EQ point out of supported range");
        }
        let q = (point.q * 1024.0).round() as u16;
        let gain = ((point.gain_db * 256.0).round() as i16) as u16;
        bytes.extend_from_slice(&[1, 0]);
        bytes.extend_from_slice(&point.filter_type.to_le_bytes());
        bytes.extend_from_slice(&point.frequency_hz.to_le_bytes());
        bytes.extend_from_slice(&q.to_le_bytes());
        bytes.extend_from_slice(&gain.to_le_bytes());
    }
    for _ in points.len()..10 {
        bytes.extend_from_slice(&[0, 0, 1, 0, 0x2c, 1, 0xcd, 2, 0, 0]);
    }
    bytes.push(0x16);
    bytes.resize(257, 0); // report ID plus the 256-byte transfer in send.js
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::MAX_LEDS;

    #[test]
    fn boom_arm_frame_preserves_rgb_across_report_boundary() {
        let frame = std::array::from_fn(|i| [i as u8, 0x80 + i as u8, 0xff - i as u8]);
        let [first, second] = boom_arm_reports(&frame);
        assert_eq!(&first[..6], &[0, 0x41, 36, 0, 0x80, 0xff]);
        assert_eq!(&first[63..], &frame[20][..2]);
        assert_eq!(&second[..2], &[0, frame[20][2]]);
        assert_eq!(&second[44..48], &[35, 0xa3, 0xdc, 1]);
        assert_eq!(&second[48..], &[0; 17]);
        let mut actual = first[3..].to_vec();
        actual.extend_from_slice(&second[1..47]);
        assert_eq!(actual, frame[..BM88_PRO_LEDS].as_flattened());
    }

    #[test]
    fn all_arm_models_include_last_zone_and_zero_padding() {
        let frame = std::array::from_fn(|i| [i as u8, 255, 26]);
        for leds in [32, 36, 48] {
            let packets = arm_reports(&frame, leds).collect::<Vec<_>>();
            assert_eq!(packets.len(), if leds == 48 { 3 } else { 2 });
            let bytes = packets.iter().flat_map(|p| &p[1..]).copied().collect::<Vec<_>>();
            assert_eq!(&bytes[..2], &[0x41, leds as u8]);
            assert_eq!(&bytes[2..2 + 3 * leds], frame[..leds].as_flattened());
            assert_eq!(bytes[2 + 3 * leds], 1);
            assert!(bytes[3 + 3 * leds..].iter().all(|&b| b == 0));
        }
    }
    use crate::profile::by_id;

    fn layout(id: &str) -> Layout {
        by_id(id).unwrap().layout.unwrap()
    }

    #[test]
    fn simple_packets_match_vendor_format() {
        assert_eq!(setting_report(0x02, 1), [0, 0xa5, 0x5a, 0xfe, 2, 2, 1, 0x16]);
        assert_eq!(reset_report(), [0, 0xa5, 0x5a, 0xfe, 1, 0x20, 0x16]);
    }

    #[test]
    fn frame_packet_matches_vendor_render() {
        let packet = frame_report(&[[0x12, 0x34, 0x56]; MAX_LEDS], 12);
        assert_eq!(packet.len(), 257);
        assert_eq!(&packet[..7], &[0, 0xa5, 0x5a, 0xfe, 0x26, 0x0b, 12]);
        assert_eq!(&packet[40..43], &[0x12, 0x34, 0x56]);
        assert_eq!(packet[43], 0x16);
        // A9: nine LEDs, as in Genie's A9S plugin (29, 0x0b, 9).
        let packet = frame_report(&[[1, 2, 3]; MAX_LEDS], 9);
        assert_eq!(&packet[..7], &[0, 0xa5, 0x5a, 0xfe, 29, 0x0b, 9]);
        assert_eq!(packet[7 + 27], 0x16);
    }

    #[test]
    fn am9_and_a9_02a9_frame_packets_apply_bgr_and_reverse_led_order() {
        let frame = std::array::from_fn(|i| [i as u8 + 1, 0x40 + i as u8, 0x80 + i as u8]);
        let am9 = by_id("am9").unwrap();
        let am9_packet = frame_report_with_format(&frame, am9.leds, am9.frame_format(0xa009));
        assert_eq!(&am9_packet[..7], &[0, 0xa5, 0x5a, 0xfe, 0x26, 0x0b, 12]);
        // LED 0 is encoded as [B, G, R]
        assert_eq!(&am9_packet[7..10], &[frame[0][2], frame[0][1], frame[0][0]]);
        // LED 11 is encoded last as [B, G, R]
        assert_eq!(&am9_packet[40..43], &[frame[11][2], frame[11][1], frame[11][0]]);
        assert_eq!(am9_packet[43], 0x16);

        let a9 = by_id("a9").unwrap();
        let a9_02a9 = frame_report_with_format(&frame, a9.leds, a9.frame_format(0x02a9));
        assert_eq!(&a9_02a9[..7], &[0, 0xa5, 0x5a, 0xfe, 29, 0x0b, 9]);
        // First wire triplet is LED 8 in BGR order; last wire triplet is LED 0 in BGR order.
        assert_eq!(&a9_02a9[7..10], &[frame[8][2], frame[8][1], frame[8][0]]);
        assert_eq!(&a9_02a9[31..34], &[frame[0][2], frame[0][1], frame[0][0]]);
        assert_eq!(a9_02a9[34], 0x16);

        // Unconfirmed A9 01A9 stays RGB forward.
        let a9_01a9 = frame_report_with_format(&frame, a9.leds, a9.frame_format(0x01a9));
        assert_eq!(&a9_01a9[7..10], &[frame[0][0], frame[0][1], frame[0][2]]);
        assert_eq!(&a9_01a9[31..34], &[frame[8][0], frame[8][1], frame[8][2]]);
    }

    #[test]
    fn eq_packet_has_correct_channel_and_size() {
        let points = [EqPoint { filter_type: 1, frequency_hz: 1000, q: 1.0, gain_db: -2.5 }];
        let packet = eq_report(EqChannel::Microphone, &points).unwrap();
        assert_eq!(packet.len(), 257);
        assert_eq!(&packet[..7], &[0, 0xa5, 0x5a, 0xfe, 0x66, 0x0a, 1]);
        assert_eq!(&packet[7..17], &[1, 0, 1, 0, 0xe8, 3, 0, 4, 0x80, 0xfd]);
        assert_eq!(packet[107], 0x16);
    }

    fn report() -> Vec<u8> {
        let mut report = vec![0; 256];
        report[..3].copy_from_slice(&[0xa5, 0x5a, 0xfe]);
        report[3] = 0x96;
        report
    }

    #[test]
    fn parses_am8_pro_report() {
        let mut bytes = report();
        bytes[4] = 5;
        bytes[5] = 1;
        bytes[12] = 27;
        bytes[14] = 12;
        bytes[15] = 12; // LEDs
        bytes[16 + 36] = 1; // microphone channel
        bytes[53..63].copy_from_slice(&[1, 0, 0, 0, 0xc8, 0, 0xd4, 2, 0, 0]);
        bytes[153] = 1; // light switch
        let state = parse_input_report(&bytes, &layout("am8pro"), true).unwrap();
        assert_eq!(state.light_pattern, Some(5));
        assert_eq!(state.mic_mute, Some(true));
        assert_eq!(state.input_volume, Some(27));
        assert_eq!(state.monitor_mix, Some(12));
        assert_eq!(state.light_on, Some(true));
        assert_eq!(state.pickup, None);
        let (channel, points) = state.eq.unwrap();
        assert_eq!(channel, EqChannel::Microphone);
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].frequency_hz, 200);
        assert!((points[0].q - 0.707).abs() < 0.001);
    }

    #[test]
    fn led_count_shifts_everything_after_it() {
        let mut bytes = report();
        bytes[15] = 2;
        bytes[123] = 1;
        let state = parse_input_report(&bytes, &layout("am8pro"), true).unwrap();
        assert_eq!(state.eq.unwrap().0, EqChannel::Output);
        assert_eq!(state.light_on, Some(true));
    }

    #[test]
    fn a9_reads_pickup_pattern_after_the_eq() {
        let mut bytes = report();
        bytes[13] = 9; // LEDs
        bytes[10] = 3; // voice
        let after_eq = 13 + 27 + 1 + 100;
        bytes[after_eq + 1] = 1; // light switch
        bytes[after_eq + 2] = 4; // omni
        let state = parse_input_report(&bytes, &layout("a9"), true).unwrap();
        assert_eq!(state.voice, Some(3));
        assert_eq!(state.light_on, Some(true));
        assert_eq!(state.pickup, Some(4));
        assert_eq!(state.input_volume, None);
    }

    #[test]
    fn genie2_am9_legacy_colors_are_not_volume_readings() {
        let mut b = report();
        b[11] = 12;
        b[12..15].copy_from_slice(&[196, 30, 10]);
        let old = parse_input_report(&b, &layout("am9"), true).unwrap();
        assert_eq!(
            (old.input_volume, old.monitor_mix, old.headphone_volume),
            (None, None, None)
        );
        b[11] = 2;
        b[15] = 12;
        b[12..15].copy_from_slice(&[23, 19, 10]);
        b[3] = 183;
        b[10] = 1;
        b[185..188].copy_from_slice(&[1, 8, 22]);
        let new = parse_input_report(&b, &layout("am9"), true).unwrap();
        assert_eq!(
            (new.input_volume, new.headphone_volume, new.monitor_mix),
            (Some(23), Some(19), Some(10))
        );
        assert_eq!(
            (new.light_on, new.realtime, new.revision),
            (Some(true), Some(true), Some(8))
        );
    }

    #[test]
    fn genie2_a9_pickup_is_not_a_firmware_version() {
        for (len, zones) in [(113, 0), (140, 9)] {
            let mut b = report();
            b[3] = len;
            b[13] = zones;
            b[11] = 1;
            let end = 4 + usize::from(len);
            b[end - 2..=end].copy_from_slice(&[1, 4, 0x16]);
            let state = parse_input_report(&b[..=end], &layout("a9"), true).unwrap();
            assert_eq!(state.revision, None);
            assert_eq!(
                (state.light_on, state.pickup, state.realtime),
                (Some(true), Some(4), Some(true))
            );
        }
    }

    #[test]
    fn genie2_am68_variable_tail_and_command_bounds() {
        for (len, zones, agc) in [(139, 0, 142), (176, 12, 179)] {
            let mut b = report();
            b[3] = len;
            b[15] = zones;
            let at = 117 + usize::from(zones) * 3;
            b[at..at + 7].copy_from_slice(&[1, 2, 1, 0, 1, 8, 1]);
            b[agc - 1..=agc].copy_from_slice(&[6, 1]);
            b[4 + usize::from(len)] = 0x16;
            let s = parse_input_report(&b, &layout("am68"), true).unwrap();
            assert_eq!((s.noise, s.route_mic, s.route_pc), (Some(2), Some(true), Some(false)));
            assert_eq!(
                (s.monitor_mute, s.reverb, s.auto_gain, s.revision),
                (Some(true), Some(8), Some(true), Some(6))
            );
            b[agc] = 5;
            assert_eq!(parse_input_report(&b, &layout("am68"), true).unwrap().auto_gain, None);
        }
        assert_eq!(am68_extra(Setting::AutoGain, 1).unwrap(), setting_report(0x1c, 1));
        assert_eq!(&am68_extra(Setting::RoutePc, 0).unwrap()[4..], &[3, 19, 1, 0, 22]);
        assert_eq!(&am68_extra(Setting::Reverb, 8).unwrap()[4..], &[3, 20, 1, 8, 22]);
        assert_eq!(am68_extra(Setting::Reverb, 11), None);
        assert_eq!(am68_extra(Setting::MonitorMute, 2), None);
    }

    #[test]
    fn legacy_am8_offsets_move_when_no_leds_are_reported() {
        let mut bytes = report();
        bytes[15] = 12;
        bytes[154] = 2;
        bytes[161] = 7;
        let state = parse_input_report(&bytes, &layout("am8"), true).unwrap();
        assert_eq!(state.noise, Some(2));
        assert_eq!(state.monitor_mix, Some(7));

        let mut bytes = report();
        bytes[154 - 36] = 3;
        bytes[160 - 36] = 1;
        let state = parse_input_report(&bytes, &layout("am8"), true).unwrap();
        assert_eq!(state.noise, Some(3));
        assert_eq!(state.low_cut, Some(true));
    }
}
