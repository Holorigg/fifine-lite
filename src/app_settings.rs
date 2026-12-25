//! Per-user settings and autostart.
use fifine_lite::light::{LightMode, hsv_to_rgb};
use fifine_lite::profile::{MAX_LEDS, PROFILES, Profile};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// While set, `save` does nothing (screenshot previews must not touch real settings).
pub static READ_ONLY: AtomicBool = AtomicBool::new(false);

/// What the window close button does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum CloseAction {
    #[default]
    Ask,
    Tray,
    Exit,
}

impl CloseAction {
    pub fn index(self) -> i32 {
        match self {
            CloseAction::Ask => 0,
            CloseAction::Tray => 1,
            CloseAction::Exit => 2,
        }
    }

    pub fn from_index(index: i32) -> Self {
        match index {
            1 => CloseAction::Tray,
            2 => CloseAction::Exit,
            _ => CloseAction::Ask,
        }
    }
}

/// Interface language. `Auto` follows the system locale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Language {
    #[default]
    Auto,
    English,
    Russian,
}

impl Language {
    pub fn index(self) -> i32 {
        match self {
            Language::Auto => 0,
            Language::English => 1,
            Language::Russian => 2,
        }
    }

    pub fn from_index(index: i32) -> Self {
        match index {
            1 => Language::English,
            2 => Language::Russian,
            _ => Language::Auto,
        }
    }

    pub fn is_russian(self) -> bool {
        match self {
            Language::Auto => fifine_lite::i18n::system_is_russian(),
            Language::English => false,
            Language::Russian => true,
        }
    }
}

/// A user-saved lighting preset for one model (e.g. "Stream", "Night").
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LightPreset {
    pub name: String,
    #[serde(default)]
    pub light_mode: u8,
    #[serde(default = "default_custom_color")]
    pub custom_color: [f32; 3],
    #[serde(default)]
    pub per_led: bool,
    #[serde(default)]
    pub leds: Vec<[f32; 3]>,
    #[serde(default)]
    pub animation: u8,
    #[serde(default = "default_speed")]
    pub anim_speed: f32,
    #[serde(default = "default_second_hue")]
    pub second_hue: f32,
    #[serde(default)]
    pub builtin_pattern: u8,
}

pub const MAX_LIGHT_PRESETS: usize = 12;

/// Lighting choices; every model keeps its own.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LightSettings {
    /// 0 built-in effect, 1 custom colour, 2 animation.
    #[serde(default)]
    pub light_mode: u8,
    /// Primary custom colour as hue (0–360), saturation and brightness (0–1).
    #[serde(default = "default_custom_color")]
    pub custom_color: [f32; 3],
    /// Paint each LED separately instead of one colour.
    #[serde(default)]
    pub per_led: bool,
    /// Per-LED colours (HSV), used when `per_led` is on.
    #[serde(default)]
    pub leds: Vec<[f32; 3]>,
    /// 0 breath, 1 rainbow, 2 gradient, 3 voice, 4 comet, 5 wave, 6 sparkle.
    #[serde(default)]
    pub animation: u8,
    #[serde(default = "default_speed")]
    pub anim_speed: f32,
    /// Second colour of gradient/wave animations (hue).
    #[serde(default = "default_second_hue")]
    pub second_hue: f32,
    /// Built-in effect (counted from 0) to return to when custom lighting is turned off.
    #[serde(default)]
    pub builtin_pattern: u8,
    /// User labels for the built-in effects; empty means "Effect N".
    #[serde(default)]
    pub effect_names: Vec<String>,
    /// Saved user lighting presets for this model.
    #[serde(default)]
    pub presets: Vec<LightPreset>,
}

fn default_custom_color() -> [f32; 3] {
    [260.0, 0.65, 1.0]
}
fn default_speed() -> f32 {
    1.0
}
fn default_second_hue() -> f32 {
    190.0
}

impl Default for LightSettings {
    fn default() -> Self {
        serde_json::from_str("{}").expect("defaults")
    }
}

impl LightSettings {
    /// Per-LED colours, padded with the primary colour.
    pub fn led_colors(&self, count: usize) -> Vec<[f32; 3]> {
        let mut leds = self.leds.clone();
        leds.resize(count, self.custom_color);
        leds
    }

    pub fn mode(&self, profile: &Profile) -> Option<LightMode> {
        let color = hsv_to_rgb(self.custom_color);
        let speed = self.anim_speed.clamp(0.2, 3.0);
        let brightness = self.custom_color[2].clamp(0.05, 1.0);
        let second = hsv_to_rgb([self.second_hue, 0.85, brightness]);
        match self.light_mode {
            1 if self.per_led => {
                let leds = self.led_colors(MAX_LEDS);
                Some(LightMode::Static(std::array::from_fn(|i| hsv_to_rgb(leds[i]))))
            }
            1 => Some(LightMode::Static([color; MAX_LEDS])),
            2 => Some(match self.animation {
                0 => LightMode::Breath { color, speed },
                1 => LightMode::Rainbow { speed, brightness },
                2 => LightMode::Gradient { from: color, to: second, speed },
                4 => LightMode::Comet { color, speed },
                5 => LightMode::Wave { from: color, to: second, speed },
                6 => LightMode::Sparkle { color, speed },
                _ if profile.is_boom_arm() => LightMode::Breath { color, speed },
                _ if profile.is_am8() => LightMode::Am8Meter { color },
                _ => LightMode::Voice { color },
            }),
            _ => None,
        }
    }

    /// Saves the current lighting configuration as a named preset (updates in place if
    /// a preset with the same name exists). Returns the preset's index.
    pub fn save_preset(&mut self, name: &str) -> Option<usize> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return None;
        }
        let preset = LightPreset {
            name: trimmed.chars().take(32).collect(),
            light_mode: self.light_mode,
            custom_color: self.custom_color,
            per_led: self.per_led,
            leds: self.leds.clone(),
            animation: self.animation,
            anim_speed: self.anim_speed,
            second_hue: self.second_hue,
            builtin_pattern: self.builtin_pattern,
        };
        if let Some(pos) = self
            .presets
            .iter()
            .position(|existing| existing.name.eq_ignore_ascii_case(&preset.name))
        {
            self.presets[pos] = preset;
            return Some(pos);
        }
        if self.presets.len() >= MAX_LIGHT_PRESETS {
            return None;
        }
        self.presets.push(preset);
        Some(self.presets.len() - 1)
    }

    /// Applies saved preset `index` to this model's current lighting settings.
    pub fn apply_preset(&mut self, index: usize) -> bool {
        let Some(preset) = self.presets.get(index).cloned() else {
            return false;
        };
        self.light_mode = preset.light_mode;
        self.custom_color = preset.custom_color;
        self.per_led = preset.per_led;
        self.leds = preset.leds;
        self.animation = preset.animation;
        self.anim_speed = preset.anim_speed;
        self.second_hue = preset.second_hue;
        self.builtin_pattern = preset.builtin_pattern;
        true
    }

    pub fn delete_preset(&mut self, index: usize) -> bool {
        if index < self.presets.len() {
            self.presets.remove(index);
            true
        } else {
            false
        }
    }
}

fn default_auto_check_updates() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default)]
    pub close_action: CloseAction,
    #[serde(default)]
    pub sidebar_collapsed: bool,
    #[serde(default)]
    pub language: Language,
    /// Model used last; preferred when several microphones are plugged in.
    #[serde(default)]
    pub last_model: String,
    /// Automatically check GitHub Releases once per day on startup.
    #[serde(default = "default_auto_check_updates")]
    pub auto_check_updates: bool,
    /// Version tag (e.g. "0.3.7") the user chose to skip.
    #[serde(default)]
    pub skipped_version: String,
    /// Unix timestamp (seconds) of the last automatic update check.
    #[serde(default)]
    pub last_update_check: u64,
    /// Cached HTTP ETag for GitHub Releases latest endpoint.
    #[serde(default)]
    pub update_etag: String,
    /// Optional manual audio input override for renamed microphones (level meter / Voice RGB).
    #[serde(default)]
    pub audio_input_override: Option<String>,
    /// One-shot notice shown after a Linux portable self-update bundled updated udev rules.
    #[serde(default)]
    pub udev_update_notice: bool,
    /// Lighting per model, keyed by profile id.
    #[serde(default)]
    pub devices: BTreeMap<String, LightSettings>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            close_action: CloseAction::default(),
            sidebar_collapsed: false,
            language: Language::default(),
            last_model: String::new(),
            auto_check_updates: default_auto_check_updates(),
            skipped_version: String::new(),
            last_update_check: 0,
            update_etag: String::new(),
            audio_input_override: None,
            udev_update_notice: false,
            devices: BTreeMap::new(),
        }
    }
}

#[cfg(windows)]
fn settings_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|dir| PathBuf::from(dir).join(name))
}

#[cfg(target_os = "linux")]
fn config_dir() -> Option<PathBuf> {
    let absolute_env_path = |key| std::env::var_os(key).map(PathBuf::from).filter(|path| path.is_absolute());
    absolute_env_path("XDG_CONFIG_HOME").or_else(|| absolute_env_path("HOME").map(|path| path.join(".config")))
}

#[cfg(target_os = "linux")]
fn settings_dir(name: &str) -> Option<PathBuf> {
    config_dir().map(|dir| dir.join(name))
}

fn settings_path() -> Option<PathBuf> {
    settings_dir("fifine-lite").map(|dir| dir.join("settings.json"))
}

/// Where versions before 0.3.1 (named "FIFINE AM8 Pro Lite") kept their settings.
fn old_settings_path() -> Option<PathBuf> {
    settings_dir("fifine-am8-lite").map(|dir| dir.join("settings.json"))
}

impl AppSettings {
    pub fn load() -> Self {
        [settings_path(), old_settings_path()]
            .into_iter()
            .flatten()
            .find_map(|path| std::fs::read_to_string(path).ok())
            .and_then(|text| Self::parse(&text))
            .unwrap_or_default()
    }

    fn parse(text: &str) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
        let mut settings: Self = serde_json::from_value(value.clone()).ok()?;
        // Versions before 0.3 knew only the AM8 Pro and kept its lighting at the top level.
        if settings.devices.is_empty() && value.get("light_mode").is_some() {
            if let Ok(mut light) = serde_json::from_value::<LightSettings>(value.clone()) {
                if value.get("custom_color_mode").and_then(|v| v.as_bool()) == Some(true) && light.light_mode == 0 {
                    light.light_mode = 1;
                }
                settings.devices.insert("am8pro".to_owned(), light);
            }
        }
        settings.normalize();
        Some(settings)
    }

    /// Clamps saved per-model pattern indices and trims excess effect names to the current
    /// profile limits (for example AM9 12 and A9 11), keeping 0.3.5 settings compatible.
    fn normalize(&mut self) {
        for profile in &PROFILES {
            let Some(light) = self.devices.get_mut(profile.id) else {
                continue;
            };
            if profile.patterns > 0 {
                let max_index = profile.patterns - 1;
                if light.builtin_pattern > max_index {
                    light.builtin_pattern = max_index;
                }
                if light.effect_names.len() > usize::from(profile.patterns) {
                    light.effect_names.truncate(usize::from(profile.patterns));
                }
            }
        }
    }

    pub fn light(&self, model: &str) -> LightSettings {
        self.devices.get(model).cloned().unwrap_or_default()
    }

    pub fn light_mut(&mut self, model: &str) -> &mut LightSettings {
        self.devices.entry(model.to_owned()).or_default()
    }

    pub fn save(&self) -> Result<(), String> {
        if READ_ONLY.load(Ordering::Relaxed) {
            return Ok(());
        }
        let path = settings_path().ok_or("configuration directory could not be found")?;
        self.save_to_path(&path)
    }

    /// Writes settings atomically via a same-directory temp file, flush/sync, and atomic replace.
    pub(crate) fn save_to_path(&self, path: &Path) -> Result<(), String> {
        static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = path
            .parent()
            .ok_or("configuration directory could not be found")?;
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("settings.json");
        let tmp_path = dir.join(format!("{file_name}.{}.{seq}.tmp", std::process::id()));

        let write_result = (|| -> Result<(), std::io::Error> {
            let mut file = std::fs::File::create(&tmp_path)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(err) = write_result {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err.to_string());
        }

        if let Err(err) = atomic_replace(&tmp_path, path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }
        Ok(())
    }
}

#[cfg(unix)]
fn atomic_replace(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::rename(src, dst).map_err(|e| e.to_string())
}

#[cfg(windows)]
fn atomic_replace(src: &Path, dst: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };

    let src_wide: Vec<u16> = src.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let dst_wide: Vec<u16> = dst.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let ok = unsafe {
        MoveFileExW(
            src_wide.as_ptr(),
            dst_wide.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error().to_string())
    }
}

/// Command-line flag used by the autostart entry: start hidden in the tray.
pub const TRAY_FLAG: &str = "--tray";

#[cfg(windows)]
mod autostart_impl {
    use winreg::{RegKey, enums::HKEY_CURRENT_USER};

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE: &str = "FIFINE Lite";
    /// Name of the autostart entry before the app was renamed.
    const OLD_VALUE: &str = "FIFINE AM8 Pro Lite";

    fn command() -> Result<String, String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        Ok(format!("\"{}\" {}", exe.display(), super::TRAY_FLAG))
    }

    pub fn is_enabled() -> bool {
        let Ok(key) = RegKey::predef(HKEY_CURRENT_USER).open_subkey(RUN_KEY) else {
            return false;
        };
        let Ok(value) = key.get_value::<String, _>(VALUE) else {
            return false;
        };
        // Enabled only if it points at this executable.
        command().is_ok_and(|expected| value.eq_ignore_ascii_case(&expected))
    }

    /// Replaces an autostart entry left by a version with the old name, so the renamed
    /// app keeps starting with Windows.
    pub fn migrate() {
        let Ok(key) = RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(RUN_KEY, winreg::enums::KEY_ALL_ACCESS)
        else {
            return;
        };
        if key.get_value::<String, _>(OLD_VALUE).is_ok() && set(true).is_ok() {
            let _ = key.delete_value(OLD_VALUE);
        }
    }

    pub fn set(enabled: bool) -> Result<(), String> {
        let (key, _) = RegKey::predef(HKEY_CURRENT_USER)
            .create_subkey(RUN_KEY)
            .map_err(|e| e.to_string())?;
        if enabled {
            key.set_value(VALUE, &command()?).map_err(|e| e.to_string())
        } else {
            match key.delete_value(VALUE) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
                _ => Ok(()),
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod autostart_impl {
    use std::{fs, io, path::PathBuf};

    fn path() -> Result<PathBuf, String> {
        super::config_dir()
            .map(|dir| dir.join("autostart/io.github.holorigg.FifineLite.desktop"))
            .ok_or_else(|| "configuration directory could not be found".into())
    }

    fn desktop_entry(exe: &std::path::Path) -> Result<String, String> {
        let exe = exe.to_str().ok_or("the executable path must be UTF-8")?;
        if exe.chars().any(char::is_control) {
            return Err("the executable path contains control characters".into());
        }
        // Desktop Entry string escaping is applied before parsing the quoted Exec argument.
        let command = exe.replace('\\', "\\\\\\\\").replace('"', "\\\\\"")
            .replace('`', "\\\\`").replace('$', "\\\\$").replace('%', "%%");
        Ok(format!("[Desktop Entry]\nType=Application\nName=FIFINE Lite\nExec=\"{command}\" {}\nTerminal=false\n", super::TRAY_FLAG))
    }

    fn current_entry() -> Result<String, String> {
        desktop_entry(&std::env::current_exe().map_err(|error| error.to_string())?)
    }

    pub fn is_enabled() -> bool {
        let Ok(path) = path() else { return false };
        let Ok(current_entry) = current_entry() else { return false };
        fs::read_to_string(path).is_ok_and(|entry| entry == current_entry)
    }

    pub fn set(enabled: bool) -> Result<(), String> {
        let path = path()?;
        if !enabled {
            return match fs::remove_file(path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                result => result.map_err(|error| error.to_string()),
            };
        }
        fs::create_dir_all(path.parent().expect("autostart parent")).map_err(|error| error.to_string())?;
        let temporary = path.with_extension(format!("desktop.{}.tmp", std::process::id()));
        fs::write(&temporary, current_entry()?).map_err(|error| error.to_string())?;
        if let Err(error) = fs::rename(&temporary, path) {
            let _ = fs::remove_file(temporary);
            return Err(error.to_string());
        }
        Ok(())
    }

    pub fn migrate() {}

    #[cfg(test)]
    #[test]
    fn desktop_entry_quotes_exec_and_escapes_field_codes() {
        let entry = desktop_entry(std::path::Path::new("/home/test/My 100% bin/fifine-lite")).unwrap();
        assert!(entry.contains("Exec=\"/home/test/My 100%% bin/fifine-lite\" --tray\n"));
        assert!(desktop_entry(std::path::Path::new("/bad\nname")).is_err());
    }
}

pub use autostart_impl::{is_enabled as autostart_enabled, migrate as migrate_autostart, set as set_autostart};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_flat_settings_become_the_am8_pro_entry() {
        let old = r#"{"close_action":"Tray","light_mode":2,"animation":1,"builtin_pattern":8,"effect_names":["Wave"]}"#;
        let settings = AppSettings::parse(old).unwrap();
        assert_eq!(settings.close_action, CloseAction::Tray);
        let light = settings.light("am8pro");
        assert_eq!((light.light_mode, light.animation, light.builtin_pattern), (2, 1, 8));
        assert_eq!(light.effect_names, ["Wave"]);
        assert_eq!(settings.light("am9").light_mode, 0);
    }

    #[test]
    fn saved_boom_arm_settings_keep_the_last_led_and_leave_default_effect_alone() {
        let arm = fifine_lite::profile::by_id(fifine_lite::profile::BM88_PRO_ID).unwrap();
        let mut settings = LightSettings::default();
        assert_eq!(settings.mode(arm), None);
        settings.light_mode = 1;
        settings.per_led = true;
        settings.custom_color = [0.0, 1.0, 1.0];
        settings.leds = vec![[120.0, 1.0, 1.0]; arm.leds];
        settings.leds[35] = [240.0, 1.0, 1.0];
        let restored: LightSettings = serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        let Some(LightMode::Static(frame)) = restored.mode(arm) else { panic!("expected a static frame") };
        assert_eq!(frame[0], [0, 255, 0]);
        assert_eq!(frame[35], [0, 0, 255]);
    }

    #[test]
    fn old_035_settings_clamp_am9_and_a9_pattern_indices_and_save_atomically() {
        let json = r#"{
            "last_model": "a9",
            "devices": {
                "am9": { "builtin_pattern": 14, "effect_names": ["1","2","3","4","5","6","7","8","9","10","11","12","13","14","15"] },
                "a9":  { "builtin_pattern": 13, "effect_names": ["1","2","3","4","5","6","7","8","9","10","11","12","13"] }
            }
        }"#;
        let settings = AppSettings::parse(json).unwrap();
        assert_eq!(settings.light("am9").builtin_pattern, 11);
        assert_eq!(settings.light("am9").effect_names.len(), 12);
        assert_eq!(settings.light("a9").builtin_pattern, 10);
        assert_eq!(settings.light("a9").effect_names.len(), 11);

        let dir = std::env::temp_dir().join(format!("fifine-lite-atomic-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("settings.json");
        settings.save_to_path(&path).unwrap();
        let mut updated = settings.clone();
        updated.last_model = "am8pro".to_owned();
        updated.save_to_path(&path).unwrap();

        let reloaded = AppSettings::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(reloaded.last_model, "am8pro");
        // No leftover .tmp files in the settings directory.
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lighting_presets_save_apply_overwrite_and_delete_cleanly() {
        let mut light = LightSettings::default();
        light.light_mode = 2;
        light.animation = 4; // Comet
        light.custom_color = [180.0, 0.9, 0.7];
        assert_eq!(light.save_preset("Stream"), Some(0));
        assert_eq!(light.presets.len(), 1);

        // Overwrite same name case-insensitively.
        light.animation = 6; // Sparkle
        assert_eq!(light.save_preset("stream"), Some(0));
        assert_eq!(light.presets.len(), 1);
        assert_eq!(light.presets[0].animation, 6);

        // Change current state, then re-apply preset.
        light.light_mode = 1;
        light.animation = 0;
        assert!(light.apply_preset(0));
        assert_eq!(light.light_mode, 2);
        assert_eq!(light.animation, 6);

        let arm = fifine_lite::profile::by_id(fifine_lite::profile::BM88_PRO_ID).unwrap();
        assert!(matches!(light.mode(arm), Some(LightMode::Sparkle { .. })));

        assert!(light.delete_preset(0));
        assert!(light.presets.is_empty());
    }
}
