//! What the app knows about each device: USB identity, command codes,
//! where each setting sits in the state report and which controls to show.
//!
//! Offsets and codes come from fifine Genie's device tables. Only the AM8 Pro has been
//! checked against real hardware; the rest are marked `verified: false`.

/// All supported devices share fifine's USB vendor ID.
pub const VENDOR_ID: u16 = 0x3142;
/// Vendor-defined HID collection the control interface normally uses.
pub const USAGE_PAGE: u16 = 0xff00;
pub const USAGE: u16 = 0x55aa;

/// Full LED block in the microphone protocol.
pub const MIC_MAX_LEDS: usize = 12;
pub const BM88_PRO_ID: &str = "bm88pro";
pub const BM88_PRO_LEDS: usize = 36;
pub const MAX_LEDS: usize = 48;

/// Position of a one-byte value in the state report (index 0 is the leading A5).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Field {
    /// Fixed index.
    At(usize),
    /// Counted from the end of the EQ block, which follows the per-LED colours.
    AfterEq(usize),
    /// Fixed index for a full LED block; moves down when the report carries no LED colours.
    AfterLeds(usize),
}

/// Where the settings are in the state report.
#[derive(Debug, Clone, Copy)]
pub struct Layout {
    /// Index of the "number of LEDs in this report" byte; LED colours, the EQ channel
    /// and ten EQ bands follow it.
    pub led_count_at: usize,
    pub realtime: Option<Field>,
    pub am68: bool,
    pub light_switch: Option<Field>,
    pub light_pattern: Option<Field>,
    pub mute: Option<Field>,
    pub noise: Option<Field>,
    pub voice: Option<Field>,
    pub input_volume: Option<Field>,
    pub headphone_volume: Option<Field>,
    pub monitor_mix: Option<Field>,
    pub pickup: Option<Field>,
    pub low_cut: Option<Field>,
    pub mid_boost: Option<Field>,
}

/// Command codes (the byte after `A5 5A FE 02`). `None` means the microphone has no such setting.
#[derive(Debug, Clone, Copy)]
pub struct Codes {
    pub light_switch: Option<u8>,
    pub light_pattern: Option<u8>,
    pub mute: Option<u8>,
    pub noise: Option<u8>,
    pub voice: Option<u8>,
    /// Live monitor control. AM8 Pro keeps its original voice-change sequence.
    pub realtime: Option<u8>,
    pub input_volume: Option<u8>,
    pub headphone_volume: Option<u8>,
    pub monitor_mix: Option<u8>,
    /// Selects which of the three volumes the next value applies to.
    pub volume_mode: Option<u8>,
    pub pickup: Option<u8>,
    pub low_cut: Option<u8>,
    pub mid_boost: Option<u8>,
}

#[derive(Debug)]
pub struct Profile {
    /// Stable key used in the settings file.
    pub id: &'static str,
    pub name: &'static str,
    pub product_id: u16,
    /// Checked on real hardware.
    pub verified: bool,
    /// Number of LEDs; 0 means no controllable lighting.
    pub leds: usize,
    /// Number of built-in light effects; 0 means they cannot be chosen from the computer.
    pub patterns: u8,
    /// Selecting pattern 16 makes the last colour frame stay without a stream of frames.
    pub holds_custom_light: bool,
    /// Highest noise suppression level: 1 is an on/off switch.
    pub noise_levels: u8,
    /// Highest input and headphone volume step, and highest monitor mix step.
    pub volume_max: u8,
    pub mix_max: u8,
    pub has_eq: bool,
    pub has_reset: bool,
    pub codes: Codes,
    /// `None`: the microphone only takes commands and lighting, its state cannot be read.
    pub layout: Option<Layout>,
}

/// Byte order for per-LED colour frames on the USB wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorOrder {
    Rgb,
    Bgr,
}

/// Wire encoding of custom LED colour frames for a specific model/revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameFormat {
    pub color_order: ColorOrder,
    pub reverse_leds: bool,
}

impl FrameFormat {
    pub const RGB_FORWARD: Self = Self {
        color_order: ColorOrder::Rgb,
        reverse_leds: false,
    };
}

impl Profile {
    pub fn is_boom_arm(&self) -> bool {
        matches!(self.id, BM88_PRO_ID | "bm66pro" | "bm38")
    }

    pub fn is_am8(&self) -> bool {
        self.product_id == 0xa010
    }

    /// Returns the wire colour/LED order for this profile and USB product ID.
    ///
    /// AM9 uses BGR; A9 `02A9` uses BGR with reversed LED order (8..0) matching Genie 1.6.84.
    /// Unconfirmed alias revisions (such as A9 `01A9`) keep default RGB forward until verified
    /// on hardware.
    pub fn frame_format(&self, product_id: u16) -> FrameFormat {
        match (self.id, product_id) {
            ("am9" | "am68", _) => FrameFormat {
                color_order: ColorOrder::Bgr,
                reverse_leds: false,
            },
            ("a9", 0x02a9) => FrameFormat {
                color_order: ColorOrder::Bgr,
                reverse_leds: true,
            },
            _ => FrameFormat::RGB_FORWARD,
        }
    }
}

const NO_CODES: Codes = Codes {
    light_switch: None,
    light_pattern: None,
    mute: None,
    noise: None,
    voice: None,
    realtime: None,
    input_volume: None,
    headphone_volume: None,
    monitor_mix: None,
    volume_mode: None,
    pickup: None,
    low_cut: None,
    mid_boost: None,
};

const NO_LAYOUT: Layout = Layout {
    realtime: None,
    am68: false,
    led_count_at: 0,
    light_switch: None,
    light_pattern: None,
    mute: None,
    noise: None,
    voice: None,
    input_volume: None,
    headphone_volume: None,
    monitor_mix: None,
    pickup: None,
    low_cut: None,
    mid_boost: None,
};

/// Commands shared by the AM8 Pro, AM9, A9 and A8 Plus.
const MODERN_CODES: Codes = Codes {
    light_switch: Some(0x11),
    light_pattern: Some(0x00),
    mute: Some(0x01),
    noise: Some(0x02),
    voice: Some(0x04),
    realtime: Some(0x05),
    ..NO_CODES
};

/// Genie 2 maps AM68 to AMX3. Unlike the legacy profile, 0 selects a preset.
const AM68_CODES: Codes = Codes {
    light_switch: Some(0x11),
    light_pattern: Some(0),
    voice: Some(4),
    mute: Some(0x01),
    noise: Some(0x12),
    monitor_mix: Some(0x0f),
    volume_mode: Some(0x0c),
    ..NO_CODES
};

/// Profiles are compared by identity: there is one per model.
impl PartialEq for Profile {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for Profile {}

/// How a USB product ID matches the known FIFINE profile table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileMatch {
    /// Product ID directly listed in the profile table.
    Exact(&'static Profile),
    /// Unconfirmed alias product ID mapped to an existing profile (for example A9 0x01A9).
    Alias(&'static Profile),
    /// VID 3142 device with an unknown product ID.
    Unknown,
}

impl ProfileMatch {
    pub fn profile(self) -> Option<&'static Profile> {
        match self {
            ProfileMatch::Exact(profile) | ProfileMatch::Alias(profile) => Some(profile),
            ProfileMatch::Unknown => None,
        }
    }

    pub fn is_confirmed_revision(self) -> bool {
        matches!(self, ProfileMatch::Exact(_))
    }
}

pub static PROFILES: [Profile; 9] = [
    Profile {
        id: "am8pro",
        name: "AM8 Pro",
        product_id: 0x01a8,
        verified: true,
        leds: 12,
        patterns: 15,
        holds_custom_light: true,
        noise_levels: 1,
        volume_max: 27,
        mix_max: 24,
        has_eq: true,
        has_reset: true,
        codes: Codes {
            input_volume: Some(0x0d),
            headphone_volume: Some(0x0e),
            monitor_mix: Some(0x0f),
            volume_mode: Some(0x0c),
            ..MODERN_CODES
        },
        layout: Some(Layout {
            led_count_at: 15,
            light_switch: Some(Field::AfterEq(1)),
            light_pattern: Some(Field::At(4)),
            mute: Some(Field::At(5)),
            noise: Some(Field::At(8)),
            voice: Some(Field::At(9)),
            input_volume: Some(Field::At(12)),
            headphone_volume: Some(Field::At(13)),
            monitor_mix: Some(Field::At(14)),
            ..NO_LAYOUT
        }),
    },
    Profile {
        id: "am9",
        name: "AM9",
        product_id: 0xa009,
        verified: false,
        leds: 12,
        patterns: 12,
        holds_custom_light: false,
        noise_levels: 1,
        volume_max: 27,
        mix_max: 24,
        has_eq: true,
        has_reset: true,
        codes: Codes {
            input_volume: Some(13),
            headphone_volume: Some(14),
            monitor_mix: Some(15),
            ..MODERN_CODES
        },
        layout: Some(Layout {
            led_count_at: 11,
            realtime: Some(Field::At(10)),
            input_volume: Some(Field::At(12)),
            headphone_volume: Some(Field::At(13)),
            monitor_mix: Some(Field::At(14)),
            light_switch: Some(Field::AfterEq(1)),
            light_pattern: Some(Field::At(4)),
            mute: Some(Field::At(5)),
            noise: Some(Field::At(8)),
            voice: Some(Field::At(9)),
            ..NO_LAYOUT
        }),
    },
    Profile {
        id: "a9",
        name: "A9",
        product_id: 0x02a9,
        verified: false,
        leds: 9,
        patterns: 11,
        holds_custom_light: false,
        noise_levels: 1,
        volume_max: 0,
        mix_max: 0,
        has_eq: true,
        has_reset: true,
        codes: Codes { pickup: Some(0x12), ..MODERN_CODES },
        layout: Some(Layout {
            led_count_at: 13,
            realtime: Some(Field::At(11)),
            light_switch: Some(Field::AfterEq(1)),
            light_pattern: Some(Field::At(4)),
            mute: Some(Field::At(5)),
            noise: Some(Field::At(8)),
            voice: Some(Field::At(10)),
            pickup: Some(Field::AfterEq(2)),
            ..NO_LAYOUT
        }),
    },
    // Genie drives only the lighting of the A8 Plus and never reads its state.
    Profile {
        id: "a8plus",
        name: "A8 Plus",
        product_id: 0x0a80,
        verified: false,
        leds: 10,
        patterns: 0,
        holds_custom_light: false,
        noise_levels: 0,
        volume_max: 0,
        mix_max: 0,
        has_eq: false,
        has_reset: false,
        codes: NO_CODES,
        layout: None,
    },
    Profile {
        id: "am8",
        name: "AM8",
        product_id: 0xa010,
        verified: false,
        leds: 12,
        patterns: 0,
        holds_custom_light: false,
        noise_levels: 0,
        volume_max: 0,
        mix_max: 0,
        has_eq: false,
        has_reset: false,
        codes: NO_CODES,
        // Keep the legacy report layout for offline parsing only.
        layout: Some(Layout {
            led_count_at: 15,
            light_switch: Some(Field::At(4)),
            mute: Some(Field::At(5)),
            noise: Some(Field::AfterLeds(154)),
            low_cut: Some(Field::AfterLeds(160)),
            mid_boost: Some(Field::AfterLeds(159)),
            monitor_mix: Some(Field::AfterLeds(161)),
            ..NO_LAYOUT
        }),
    },
    Profile {
        id: "am68",
        name: "AM68",
        product_id: 0x0a68,
        verified: false,
        leds: 12,
        patterns: 13,
        holds_custom_light: false,
        noise_levels: 3,
        volume_max: 27,
        mix_max: 30,
        has_eq: true,
        has_reset: true,
        codes: Codes {
            input_volume: Some(0x0d),
            headphone_volume: Some(0x0e),
            ..AM68_CODES
        },
        layout: Some(Layout {
            led_count_at: 15,
            am68: true,
            light_switch: Some(Field::AfterEq(1)),
            light_pattern: Some(Field::At(4)),
            voice: Some(Field::At(9)),
            mute: Some(Field::At(5)),
            noise: Some(Field::AfterLeds(154)),
            input_volume: Some(Field::At(12)),
            headphone_volume: Some(Field::At(13)),
            monitor_mix: Some(Field::At(14)),
            ..NO_LAYOUT
        }),
    },
    Profile {
        id: BM88_PRO_ID,
        name: "BM88 Pro",
        product_id: 0x0088,
        verified: false,
        leds: BM88_PRO_LEDS,
        patterns: 0,
        holds_custom_light: false,
        noise_levels: 0,
        volume_max: 0,
        mix_max: 0,
        has_eq: false,
        has_reset: false,
        codes: NO_CODES,
        layout: None,
    },
    Profile {
        id: "bm66pro",
        name: "BM66 Pro",
        product_id: 0x0066,
        verified: false,
        leds: 32,
        patterns: 0,
        holds_custom_light: false,
        noise_levels: 0,
        volume_max: 0,
        mix_max: 0,
        has_eq: false,
        has_reset: false,
        codes: NO_CODES,
        layout: None,
    },
    Profile {
        id: "bm38",
        name: "BM38",
        product_id: 0x0038,
        verified: false,
        leds: 48,
        patterns: 0,
        holds_custom_light: false,
        noise_levels: 0,
        volume_max: 0,
        mix_max: 0,
        has_eq: false,
        has_reset: false,
        codes: NO_CODES,
        layout: None,
    },
];

pub fn match_product_id(product_id: u16) -> ProfileMatch {
    // Genie lists 02a9. The A9 reported in issue #5 uses 01a9 (unconfirmed compatibility).
    if product_id == 0x01a9 {
        return by_id("a9").map_or(ProfileMatch::Unknown, ProfileMatch::Alias);
    }
    PROFILES
        .iter()
        .find(|profile| profile.product_id == product_id)
        .map_or(ProfileMatch::Unknown, ProfileMatch::Exact)
}

pub fn by_product_id(product_id: u16) -> Option<&'static Profile> {
    match_product_id(product_id).profile()
}

pub fn by_id(id: &str) -> Option<&'static Profile> {
    PROFILES.iter().find(|profile| profile.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_a9_product_ids_select_the_same_profile() {
        let a9 = by_id("a9").unwrap();
        for pid in [0x01a9, 0x02a9] {
            let profile = by_product_id(pid).unwrap();
            assert!(std::ptr::eq(profile, a9));
            assert!(!profile.is_am8());
        }
        assert!(by_product_id(0x03a9).is_none());
    }

    #[test]
    fn profiles_are_distinct_and_fit_the_ring() {
        for (index, profile) in PROFILES.iter().enumerate() {
            assert!(profile.leds <= MAX_LEDS, "{}", profile.id);
            for other in &PROFILES[index + 1..] {
                assert_ne!(profile.id, other.id);
                assert_ne!(profile.product_id, other.product_id);
            }
        }
        assert_eq!(by_product_id(424).map(|p| p.id), Some("am8pro"));
        assert_eq!(by_product_id(40976).map(|p| p.id), Some("am8"));
    }

    #[test]
    fn standard_am8_is_lighting_only() {
        let am8 = by_product_id(0xa010).unwrap();
        assert!(am8.is_am8());
        assert_eq!(am8.leds, 12);
        assert!(!am8.has_reset && !am8.has_eq && am8.codes.mute.is_none());
        assert!(!by_product_id(0x01a8).unwrap().is_am8());
    }

    #[test]
    fn am9_and_a9_pattern_limits_and_frame_formats_match_plan() {
        let am8pro = by_id("am8pro").unwrap();
        let am9 = by_id("am9").unwrap();
        let a9 = by_id("a9").unwrap();

        assert_eq!(am8pro.patterns, 15);
        assert_eq!(am9.patterns, 12);
        assert_eq!(a9.patterns, 11);

        assert_eq!(am8pro.frame_format(0x01a8), FrameFormat::RGB_FORWARD);
        assert_eq!(
            am9.frame_format(0xa009),
            FrameFormat {
                color_order: ColorOrder::Bgr,
                reverse_leds: false,
            }
        );
        assert_eq!(
            a9.frame_format(0x02a9),
            FrameFormat {
                color_order: ColorOrder::Bgr,
                reverse_leds: true,
            }
        );
        // Unconfirmed A9 01A9 alias must not inherit BGR/reverse automatically.
        assert_eq!(a9.frame_format(0x01a9), FrameFormat::RGB_FORWARD);
    }
}
