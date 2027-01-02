#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

slint::include_modules!();
mod app_settings;
mod eq_ui;
mod single_instance;
mod tray;

use app_settings::{AppSettings, CloseAction, Language, LightSettings, TRAY_FLAG};
use fifine_lite::device::{B5ProbeOutcome, DeviceEvent, DeviceInfo, Problem, WriteCommand, spawn_device};
use fifine_lite::diagnostics::{
    self, DeviceStatusKind, DiagnosticsMode, DiagnosticsReport, format_report,
    technical_card_for_device,
};
use fifine_lite::editor::EqEditor;
use fifine_lite::i18n::{self, tr};
use fifine_lite::level::{Consumer, LevelMonitor, list_audio_input_names};
use fifine_lite::light::LightMode;
use fifine_lite::profile::{self, PROFILES, Profile};
use fifine_lite::protocol::{DeviceState, PATTERN_CUSTOM, Setting};
use fifine_lite::updater::{
    self, CheckOutcome, DownloadProgress, InstallOutcome, RELEASES_PAGE_URL, UpdateInfo,
    UpdateStage,
};
use slint::{CloseRequestResponse, ComponentHandle, Model, SharedString};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::mpsc::{self, Sender};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

/// Set while a screenshot preview runs: the app then never writes to the device or to
/// its settings file.
static PREVIEW: AtomicBool = AtomicBool::new(false);

/// After the app changes something, state reports are ignored for this long: the
/// microphone needs a moment before it reports the new value.
const SETTLE: Duration = Duration::from_millis(1200);

type Hsv = [f32; 3];

enum UpdateUiEvent {
    CheckDone {
        manual: bool,
        result: Result<CheckOutcome, String>,
    },
    Progress(DownloadProgress),
    InstallDone(Result<InstallOutcome, String>),
}

thread_local! {
    /// Runs on the UI thread for every event from the device thread.
    static ON_DEVICE_EVENT: RefCell<Option<Box<dyn Fn(DeviceEvent)>>> = const { RefCell::new(None) };
    /// Runs on the UI thread when an async diagnostics collection completes.
    static ON_DIAGNOSTICS_READY: RefCell<Option<Box<dyn Fn(u64, Option<DiagnosticsReport>)>>> = const { RefCell::new(None) };
    /// Runs on the UI thread for background update check/download/install events.
    static ON_UPDATE_EVENT: RefCell<Option<Box<dyn Fn(UpdateUiEvent)>>> = const { RefCell::new(None) };
}

/// State shared by the handlers; everything here lives on the UI thread.
struct App {
    ui: slint::Weak<AppWindow>,
    writer: Sender<WriteCommand>,
    settings: Rc<RefCell<AppSettings>>,
    editor: Arc<Mutex<EqEditor>>,
    /// Model the controls are laid out for: the connected microphone, or the last one used.
    profile: Cell<&'static Profile>,
    /// Supported microphones that are plugged in.
    devices: RefCell<Vec<DeviceInfo>>,
    /// Currently connected or detected-unsupported device, used for the technical card.
    active_device: RefCell<Option<DeviceInfo>>,
    /// Latest collected diagnostics report and its exact formatted English text.
    last_diag_report: RefCell<Option<DiagnosticsReport>>,
    /// Monotonic counter so stale async diagnostics results are ignored.
    diag_generation: Cell<u64>,
    /// Kept alive on the UI thread so X11/Wayland/Windows clipboard ownership persists.
    clipboard: RefCell<Option<arboard::Clipboard>>,
    /// Latest update metadata discovered from GitHub Releases.
    pending_update: RefCell<Option<UpdateInfo>>,
    /// System audio capture device names matching `audio-input-names[1..]`.
    audio_inputs: RefCell<Vec<String>>,
    /// The user picked a microphone in this run, so the app stops choosing for them.
    picked: Cell<bool>,
    /// Why there is no connection, kept so the banner can follow a language change.
    problem: RefCell<Option<Problem>>,
    /// Per-LED colours of the "paint each LED" mode.
    leds: RefCell<Vec<Hsv>>,
    /// Colours the ring diagram currently shows.
    ring: Rc<slint::VecModel<slint::Color>>,
    last_write: Cell<Option<Instant>>,
    /// A preview of another model is on screen: ignore the real microphone.
    frozen: Cell<bool>,
    /// Set during factory reset so switching UI back to mode 0 does not re-send the old effect.
    suppress_pattern_restore: Cell<bool>,
    level: LevelMonitor,
    tray: RefCell<Option<Rc<tray::Tray>>>,
}

fn problem_text(problem: &Problem) -> String {
    match problem {
        Problem::NotFound => tr(
            "No supported FIFINE device found. Check the USB cable.",
            "Поддерживаемое устройство FIFINE не найдено. Проверьте USB-кабель.",
        )
        .to_owned(),
        Problem::NotResponding => {
            tr("The device is not responding. Check the USB cable.", "Устройство не отвечает. Проверьте USB-кабель.")
                .to_owned()
        }
        Problem::UnsupportedAm8(Some([0, 7, 3])) => tr(
            "AM8 B5 0.7.3 does not respond to RGB commands. RGB was tested on B5 0.7.4.",
            "AM8 B5 0.7.3 не реагирует на команды RGB. Подсветка проверена на B5 0.7.4.",
        ).to_owned(),
        Problem::UnsupportedAm8(Some([a, b, c])) => format!(
            "AM8 B5 {a}.{b}.{c} — {}", tr("Unverified build. Lighting disabled.", "Сборка не проверена. Подсветка отключена.")
        ),
        Problem::UnsupportedAm8(None) => tr(
            "Could not read the AM8 firmware version. Close Genie and retry connection.",
            "Не удалось прочитать версию прошивки AM8. Закройте Genie и повторите подключение.",
        ).to_owned(),
        Problem::Am8ProbeFailed(outcome) => match outcome {
            B5ProbeOutcome::SetReportFailed { .. } => tr(
                "Could not send the AM8 B5 query (SET_REPORT failed). Close Genie and retry connection.",
                "Не удалось отправить запрос AM8 B5 (ошибка SET_REPORT). Закройте Genie и повторите подключение.",
            )
            .to_owned(),
            B5ProbeOutcome::GetReportFailed { .. } => tr(
                "Could not read the AM8 B5 response (GET_REPORT failed). Close Genie and retry connection.",
                "Не удалось прочитать ответ AM8 B5 (ошибка GET_REPORT). Закройте Genie и повторите подключение.",
            )
            .to_owned(),
            B5ProbeOutcome::Timeout => tr(
                "Timed out waiting for the AM8 B5 firmware response. Close Genie and retry connection.",
                "Истекло время ожидания ответа AM8 B5. Закройте Genie и повторите подключение.",
            )
            .to_owned(),
            B5ProbeOutcome::ShortResponse { .. } | B5ProbeOutcome::StaleOrUnexpectedResponse { .. } => tr(
                "Received an incomplete or unexpected AM8 B5 response. Retry connection without restarting Lite.",
                "Получен неполный или неожиданный ответ AM8 B5. Повторите подключение без перезапуска Lite.",
            )
            .to_owned(),
            _ => tr(
                "Could not read the AM8 firmware version. Close Genie and retry connection.",
                "Не удалось прочитать версию прошивки AM8. Закройте Genie и повторите подключение.",
            )
            .to_owned(),
        },
        Problem::CannotOpen(error) => {
            let message = format!("{}: {error}", tr("Could not open the FIFINE device", "Не удалось открыть устройство FIFINE"));
            if cfg!(target_os = "linux") && error.to_ascii_lowercase().contains("permission denied") {
                let hint = tr("Install the FIFINE Lite udev rule and reconnect the USB device.", "Установите правило udev для FIFINE Lite и переподключите устройство.");
                return format!("{message}\n{hint}");
            }
            message
        }
        Problem::InvalidValue => {
            tr("This microphone does not accept that value", "Микрофон не принимает такое значение").to_owned()
        }
        Problem::InvalidEq => {
            tr("This microphone does not accept that equalizer curve", "Микрофон не принимает такую кривую эквалайзера")
                .to_owned()
        }
    }
}

impl App {
    fn new(
        ui: &AppWindow,
        writer: Sender<WriteCommand>,
        settings: AppSettings,
        level: LevelMonitor,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let last_profile = profile::by_id(&settings.last_model).unwrap_or(&PROFILES[0]);
        Ok(Self {
            ui: ui.as_weak(),
            writer,
            settings: Rc::new(RefCell::new(settings)),
            editor: Arc::new(Mutex::new(EqEditor::new()?)),
            profile: Cell::new(last_profile),
            devices: RefCell::default(),
            active_device: RefCell::default(),
            last_diag_report: RefCell::default(),
            diag_generation: Cell::new(0),
            clipboard: RefCell::default(),
            pending_update: RefCell::default(),
            audio_inputs: RefCell::default(),
            picked: Cell::new(false),
            problem: RefCell::default(),
            leds: RefCell::default(),
            ring: Rc::new(slint::VecModel::default()),
            last_write: Cell::new(None),
            frozen: Cell::new(false),
            suppress_pattern_restore: Cell::new(false),
            level,
            tray: RefCell::default(),
        })
    }

    fn tray_available(&self) -> bool {
        self.tray.borrow().as_ref().is_some_and(|tray| tray.is_available())
    }

    fn show_connection_problem(&self, ui: &AppWindow, problem: Option<Problem>) {
        ui.set_device_unsupported(matches!(problem, Some(Problem::UnsupportedAm8(_))));
        *self.problem.borrow_mut() = problem;
        self.refresh_device_status(ui);
    }

    fn refresh_device_status(&self, ui: &AppWindow) {
        let status = match &*self.problem.borrow() {
            Some(problem) => problem_text(problem),
            None => tr("Looking for a FIFINE device…", "Поиск устройства FIFINE…").to_owned(),
        };
        ui.set_device_status(status.into());
    }

    fn send(&self, command: WriteCommand) {
        if self.writer.send(command).is_ok() {
            self.last_write.set(Some(Instant::now()));
        }
    }

    fn settled(&self) -> bool {
        !self.last_write.get().is_some_and(|time| time.elapsed() < SETTLE)
    }

    fn save_settings(&self) {
        if let (Err(error), Some(ui)) = (self.settings.borrow().save(), self.ui.upgrade()) {
            let text = tr("Could not save settings", "Не удалось сохранить настройки");
            ui.set_error_message(format!("{text}: {error}").into());
        }
    }

    fn read_lighting(&self, ui: &AppWindow, light: &mut LightSettings) {
        light.light_mode = ui.get_light_mode().clamp(0, 2) as u8;
        light.per_led = ui.get_per_led();
        light.animation = ui.get_anim_index().clamp(0, 6) as u8;
        light.anim_speed = ui.get_anim_speed();
        light.second_hue = ui.get_second_hue();
        light.custom_color = [ui.get_custom_hue(), ui.get_custom_sat(), ui.get_custom_value()];
        light.leds = self.leds.borrow().clone();
    }

    fn light_mode(&self, ui: &AppWindow) -> Option<LightMode> {
        let mut light = LightSettings::default();
        self.read_lighting(ui, &mut light);
        light.mode(self.profile.get())
    }

    /// Shows the colours of the current mode on the ring diagram (a still picture).
    fn update_ring(&self, mode: Option<LightMode>) {
        let Some(mode) = mode else { return };
        let leds = self.profile.get().leds;
        for (index, [r, g, b]) in mode.rest_frame(leds).into_iter().take(leds).enumerate() {
            let color = slint::Color::from_rgb_u8(r, g, b);
            if self.ring.row_data(index) != Some(color) {
                self.ring.set_row_data(index, color);
            }
        }
    }

    /// Labels of the built-in effects: the user's own, or "Effect N".
    fn show_effect_names(&self, ui: &AppWindow) {
        let profile = self.profile.get();
        let light = self.settings.borrow().light(profile.id);
        let custom: Vec<SharedString> = (0..usize::from(profile.patterns))
            .map(|i| light.effect_names.get(i).map(|name| name.trim()).unwrap_or_default().into())
            .collect();
        let labels: Vec<SharedString> = custom
            .iter()
            .enumerate()
            .map(|(i, name)| if name.is_empty() { format!("{} {}", tr("Effect", "Эффект"), i + 1).into() } else { name.clone() })
            .collect();
        ui.set_effect_names(slint::ModelRc::new(slint::VecModel::from(labels)));
        ui.set_effect_custom_names(slint::ModelRc::new(slint::VecModel::from(custom)));
    }

    fn show_light_presets(&self, ui: &AppWindow, selected: i32) {
        let profile = self.profile.get();
        let names: Vec<SharedString> = self
            .settings
            .borrow()
            .light(profile.id)
            .presets
            .into_iter()
            .map(|p| p.name.into())
            .collect();
        ui.set_light_preset_names(slint::ModelRc::new(slint::VecModel::from(names)));
        ui.set_light_preset_index(selected);
    }

    fn refresh_audio_inputs(&self, ui: &AppWindow, probe_os: bool) {
        let mut names = if probe_os {
            list_audio_input_names()
        } else {
            self.audio_inputs.borrow().clone()
        };
        let saved = self.settings.borrow().audio_input_override.clone();
        if let Some(ref wanted) = saved {
            if !wanted.is_empty() && !names.iter().any(|n| n == wanted) {
                names.push(wanted.clone());
            }
        }
        let selected_index = saved
            .as_deref()
            .and_then(|wanted| names.iter().position(|n| n == wanted).map(|i| (i + 1) as i32))
            .unwrap_or(0);
        *self.audio_inputs.borrow_mut() = names.clone();
        let mut labels: Vec<SharedString> =
            vec![tr("Auto (FIFINE)", "Авто (FIFINE)").into()];
        labels.extend(names.into_iter().map(Into::into));
        ui.set_audio_input_names(slint::ModelRc::new(slint::VecModel::from(labels)));
        ui.set_audio_input_index(selected_index);
        self.level.set_input_override(saved);
    }

    fn apply_light_settings_to_ui(&self, ui: &AppWindow, profile: &'static Profile, light: &LightSettings) {
        *self.leds.borrow_mut() = light.led_colors(profile.leds);
        self.ring.set_vec(vec![slint::Color::default(); profile.leds]);
        ui.set_light_mode(i32::from(light.light_mode.min(2)));
        ui.set_per_led(light.per_led);
        let anim = if profile.is_boom_arm() && light.animation == 3 {
            0
        } else {
            light.animation.min(6)
        };
        ui.set_anim_index(i32::from(anim));
        ui.set_anim_speed(light.anim_speed.clamp(0.2, 3.0));
        ui.set_second_hue(light.second_hue);
        ui.set_light_pattern_index(i32::from(light.builtin_pattern.min(profile.patterns.saturating_sub(1))));
        let [hue, sat, value] = light.custom_color;
        ui.set_custom_hue(hue);
        ui.set_custom_sat(sat);
        ui.set_custom_value(value);
        self.update_ring(light.mode(profile));
    }

    /// Lays the controls out for a model and loads that model's lighting choices.
    fn show_profile(&self, ui: &AppWindow, profile: &'static Profile) {
        self.profile.set(profile);
        ui.set_dsp_writable(false);
        ui.set_dsp_busy(false);
        ui.set_dsp_changed(false);
        ui.set_dsp_summary("".into());
        ui.set_direct_available(false);
        ui.set_auto_gain(false);
        ui.set_agc_available(false);
        ui.set_routing_available(false);
        ui.set_reverb_available(false);
        self.level.audition.clear();
        let (codes, layout) = (&profile.codes, profile.layout.as_ref());
        ui.set_device_name(profile.name.into());
        ui.set_firmware("".into());
        ui.set_experimental(!profile.verified);
        ui.set_model_id(profile.id.into());
        ui.set_has_light_switch(codes.light_switch.is_some());
        ui.set_has_custom_light(profile.leds > 0);
        ui.set_pattern_count(i32::from(profile.patterns));
        ui.set_has_mute(codes.mute.is_some());
        ui.set_noise_levels(if codes.noise.is_some() { i32::from(profile.noise_levels) } else { 0 });
        ui.set_has_voice(codes.voice.is_some());
        ui.set_has_input(codes.input_volume.is_some());
        ui.set_has_headphone(codes.headphone_volume.is_some());
        ui.set_has_mix(codes.monitor_mix.is_some());
        ui.set_has_pickup(codes.pickup.is_some());
        ui.set_has_low_cut(codes.low_cut.is_some());
        ui.set_has_mid_boost(codes.mid_boost.is_some());
        ui.set_has_eq(profile.has_eq);
        ui.set_has_reset(profile.has_reset);
        ui.set_volume_max(f32::from(profile.volume_max.max(1)));
        ui.set_mix_max(f32::from(profile.mix_max.max(1)));
        // A microphone without a readable light switch is treated as always lit.
        if profile.is_am8() || layout.is_none_or(|layout| layout.light_switch.is_none()) {
            ui.set_light_on(true);
        }
        let page = ui.get_page();
        if (profile.is_boom_arm() && matches!(page, 0 | 1 | 5)) || (profile.is_am8() && matches!(page, 0 | 1)) {
            ui.set_page(2);
        } else if (page == 1 && !profile.has_eq) || (page == 2 && profile.leds == 0 && profile.patterns == 0) {
            ui.set_page(0);
        }

        let light = self.settings.borrow().light(profile.id);
        self.apply_light_settings_to_ui(ui, profile, &light);
        self.show_effect_names(ui);
        self.show_light_presets(ui, -1);
    }

    /// Names for the microphone picker; two of the same model get a number.
    fn show_devices(&self, ui: &AppWindow) {
        let devices = self.devices.borrow();
        let names: Vec<SharedString> = devices
            .iter()
            .enumerate()
            .map(|(index, device)| {
                let same = |other: &&DeviceInfo| other.profile == device.profile;
                if devices.iter().filter(same).count() > 1 {
                    let number = devices[..=index].iter().filter(same).count();
                    format!("{} ({number})", device.profile.name).into()
                } else {
                    device.profile.name.into()
                }
            })
            .collect();
        ui.set_device_names(slint::ModelRc::new(slint::VecModel::from(names)));
    }

    fn on_state(&self, ui: &AppWindow, state: DeviceState) {
        let profile = self.profile.get();
        let just_connected = !ui.get_device_ready();
        if just_connected || self.settled() {
            if let Some(muted) = state.mic_mute {
                ui.set_mic_muted(muted);
            }
        }
        ui.set_device_ready(true);
        if self.settled() {
            if let Some(on) = state.light_on {
                ui.set_light_on(on);
            }
            if let Some(v) = state.revision {
                if !profile.is_am8() {
                    ui.set_firmware(format!("V{v}").into());
                }
            }
            ui.set_direct_available(state.realtime.is_some());
            if let Some(x) = state.realtime {
                ui.set_direct_monitor(x);
            }
            ui.set_agc_available(state.auto_gain.is_some());
            if let Some(x) = state.auto_gain {
                ui.set_auto_gain(x);
            }
            ui.set_routing_available(
                state.monitor_mute.is_some() && state.route_mic.is_some() && state.route_pc.is_some(),
            );
            if let Some(x) = state.monitor_mute {
                ui.set_monitor_muted(x);
            }
            if let Some(x) = state.route_mic {
                ui.set_route_mic(x);
            }
            if let Some(x) = state.route_pc {
                ui.set_route_pc(x);
            }
            ui.set_reverb_available(state.reverb.is_some());
            if let Some(x) = state.reverb {
                ui.set_reverb(x.into());
            }
            if let Some(level) = state.noise {
                ui.set_noise_level(i32::from(level.min(profile.noise_levels)));
            }
            if let Some(voice) = state.voice {
                ui.set_voice_index(if voice < 2 { 0 } else { i32::from(voice - 1) });
            }
            if profile.id == "am9" {
                ui.set_has_input(state.input_volume.is_some());
                ui.set_has_headphone(state.headphone_volume.is_some());
                ui.set_has_mix(state.monitor_mix.is_some());
            }
            if let Some(volume) = state.input_volume {
                ui.set_input_volume(f32::from(volume));
            }
            if let Some(volume) = state.headphone_volume {
                ui.set_headphone_volume(f32::from(volume));
            }
            if let Some(mix) = state.monitor_mix {
                ui.set_monitor_mix(f32::from(mix));
            }
            if let Some(pickup) = state.pickup {
                ui.set_pickup_index(i32::from(pickup.clamp(1, 4) - 1));
            }
            if let Some(on) = state.low_cut {
                ui.set_low_cut(on);
            }
            if let Some(on) = state.mid_boost {
                ui.set_mid_boost(on);
            }
            let lit = ui.get_light_on();
            match state.light_pattern {
                Some(pattern) if (1..=profile.patterns).contains(&pattern) => {
                    let index = pattern - 1;
                    ui.set_light_pattern_index(i32::from(index));
                    if self.settings.borrow().light(profile.id).builtin_pattern != index {
                        self.settings.borrow_mut().light_mut(profile.id).builtin_pattern = index;
                        self.save_settings();
                    }
                    // A built-in effect was chosen with the button on the microphone. Only
                    // models that hold custom colours report this reliably.
                    if profile.holds_custom_light && !just_connected && lit && ui.get_light_mode() != 0 {
                        ui.set_light_mode(0);
                        ui.invoke_light_config_changed();
                    }
                }
                // The ring already shows custom colours, e.g. left there by an earlier run.
                Some(PATTERN_CUSTOM) if profile.holds_custom_light && lit && ui.get_light_mode() == 0 => {
                    ui.set_light_mode(1);
                    ui.invoke_light_config_changed();
                }
                _ => {}
            }
        }
        // After a reconnect the microphone may be back on a built-in effect.
        if just_connected && ui.get_has_custom_light() && ui.get_light_mode() != 0 && !profile.is_boom_arm() {
            ui.invoke_light_config_changed();
        }
        if let Some((channel, points)) = state.eq {
            let mut editor = self.editor.lock().unwrap();
            if editor.receive_device(channel, points) {
                eq_ui::refresh(ui, &editor);
            } else {
                ui.set_eq_ready(editor.loaded());
            }
        }
    }

    fn diag_mode_label(mode: DiagnosticsMode) -> SharedString {
        match mode {
            DiagnosticsMode::Standard => "Standard".into(),
            DiagnosticsMode::Extended => "Extended".into(),
        }
    }

    fn start_diagnostics(&self, ui: &AppWindow, extended: bool) {
        let generation = self.diag_generation.get().wrapping_add(1);
        self.diag_generation.set(generation);
        ui.set_diag_trace_id(ui.get_diag_trace_id().wrapping_add(1));
        ui.set_diag_running(true);
        ui.set_diag_feedback("".into());
        let (reply_tx, reply_rx) = mpsc::channel();
        if self
            .writer
            .send(WriteCommand::RunDiagnostics {
                extended,
                reply: reply_tx,
            })
            .is_err()
        {
            ui.set_diag_running(false);
            ui.set_diag_feedback("Diagnostics worker is unavailable.".into());
            return;
        }
        let _ = std::thread::Builder::new()
            .name("diagnostics-waiter".into())
            .spawn(move || {
                let report = reply_rx.recv_timeout(Duration::from_secs(10)).ok();
                let _ = slint::invoke_from_event_loop(move || {
                    ON_DIAGNOSTICS_READY.with(|handler| {
                        if let Some(handler) = handler.borrow().as_ref() {
                            handler(generation, report);
                        }
                    });
                });
            });
    }

    fn apply_diagnostics_report(&self, ui: &AppWindow, generation: u64, report: Option<DiagnosticsReport>) {
        if generation != self.diag_generation.get() {
            return;
        }
        ui.set_diag_running(false);
        let Some(report) = report else {
            ui.set_diag_feedback("Timed out while collecting diagnostics.".into());
            return;
        };
        ui.set_diag_mode_label(Self::diag_mode_label(report.mode));
        let os_line = match (&report.system.linux_distro, &report.system.linux_kernel, &report.system.session_type) {
            (Some(distro), Some(kernel), Some(session)) => format!(
                "App {} | {} {} | Kernel {} | Session {}",
                report.system.app_version, distro, report.system.arch, kernel, session
            ),
            (Some(distro), _, _) => format!(
                "App {} | {} {}",
                report.system.app_version, distro, report.system.arch
            ),
            _ => format!(
                "App {} | {} {}",
                report.system.app_version, report.system.os_name, report.system.arch
            ),
        };
        ui.set_diag_system_summary(os_line.into());

        let views: Vec<DiagDeviceView> = report
            .devices
            .iter()
            .map(|dev| {
                let model = dev
                    .profile()
                    .map_or("Unknown FIFINE", |profile| profile.name);
                let title = format!(
                    "USB Device {} - {} ({:04X}:{:04X})",
                    dev.temp_index, model, dev.vendor_id, dev.product_id
                );
                let severity = match dev.status {
                    DeviceStatusKind::Connected | DeviceStatusKind::Detected => 0,
                    DeviceStatusKind::FirmwareLimitation
                    | DeviceStatusKind::UnknownModel
                    | DeviceStatusKind::ControlNodeMissing
                    | DeviceStatusKind::NoHidInterface
                    | DeviceStatusKind::FilteredOut => 1,
                    DeviceStatusKind::AccessDenied
                    | DeviceStatusKind::DeviceBusy
                    | DeviceStatusKind::OpenError
                    | DeviceStatusKind::ExchangeError => 2,
                };
                DiagDeviceView {
                    title: title.into(),
                    status: dev.status.as_english().into(),
                    severity,
                    detail: dev.result_summary.clone().into(),
                    hint: dev.next_step_hint.clone().unwrap_or_default().into(),
                }
            })
            .collect();
        ui.set_diag_devices(slint::ModelRc::new(slint::VecModel::from(views)));

        let mut formatted = format_report(&report);
        if report.mode == DiagnosticsMode::Extended && self.profile.get().is_am8() && ui.get_device_ready() {
            let dsp = ui.get_dsp_summary();
            formatted.push_str("\n[Selected AM8 DSP]\n");
            formatted.push_str(if dsp.is_empty() {
                "Not read. Use Studio > Read DSP and repeat Extended Diagnostics."
            } else {
                dsp.as_str()
            });
            formatted.push('\n');
        }
        ui.set_diag_has_a9(
            report.mode == DiagnosticsMode::Extended && report.devices.iter().any(|d| d.product_id == 0x01a9),
        );
        *self.last_diag_report.borrow_mut() = Some(report);
        ui.set_diag_report_text(formatted.into());

        if ui.get_tech_card_open() {
            self.populate_technical_card(ui);
        }
    }

    /// Populates the strictly-English technical card for the currently connected/detected device.
    /// Never substitutes `bcdDevice` for firmware version.
    fn populate_technical_card(&self, ui: &AppWindow) {
        let active = self.active_device.borrow().clone();
        let report = self.last_diag_report.borrow();

        if let (Some(active), Some(report)) = (&active, report.as_ref()) {
            if let Some(diag_dev) = report
                .devices
                .iter()
                // A previous scan or a second AM8 may have the same PID but no control node.
                .find(|d| {
                    d.product_id == active.product_id
                        && d.status != DeviceStatusKind::ControlNodeMissing
                })
            {
                let mut card = technical_card_for_device(diag_dev);
                // Prefer live firmware version from the active connection if already known.
                if card.firmware_version == "unknown" {
                    if let Some([a, b, c]) = active.b5 {
                        card.firmware_version = format!("B5 {a}.{b}.{c}");
                    }
                }
                ui.set_tech_model(card.model_name.into());
                ui.set_tech_pid(card.product_id_hex.into());
                ui.set_tech_bcd(card.usb_release_bcd.into());
                ui.set_tech_firmware(card.firmware_version.into());
                ui.set_tech_features(card.available_features.join(", ").into());
                return;
            }
        }

        if let Some(active) = active {
            let profile = active.profile;
            let model_name = match profile::match_product_id(active.product_id) {
                profile::ProfileMatch::Alias(p) => format!("{} (unconfirmed revision)", p.name),
                _ => profile.name.to_owned(),
            };
            let firmware = match active.b5 {
                Some([a, b, c]) => format!("B5 {a}.{b}.{c}"),
                None => "unknown".to_owned(),
            };
            let mut features = Vec::new();
            if profile.is_am8() {
                if active.supported {
                    features.push(if ui.get_dsp_writable() {
                        "DSP and EQ"
                    } else {
                        "DSP inspection in Studio on MI_04"
                    });
                }
                if active.b5_outcome.lighting_allowed() {
                    features.push("RGB lighting");
                } else {
                    features.push("RGB lighting unavailable on this firmware");
                }
            } else {
                if profile.leds > 0 { features.push("RGB lighting"); }
                if profile.patterns > 0 { features.push("Built-in lighting effects"); }
                if profile.codes.mute.is_some() { features.push("Mute"); }
                if profile.codes.input_volume.is_some() { features.push("Input volume"); }
                if profile.codes.headphone_volume.is_some() { features.push("Headphone volume"); }
                if profile.codes.monitor_mix.is_some() { features.push("Monitor mix"); }
                if profile.codes.noise.is_some() { features.push("Noise suppression"); }
                if profile.codes.voice.is_some() { features.push("Voice effects"); }
                if profile.codes.pickup.is_some() { features.push("Pickup pattern"); }
                if profile.has_eq { features.push("Equalizer"); }
                if profile.has_reset { features.push("Factory reset"); }
            }
            if features.is_empty() {
                features.push("None");
            }
            ui.set_tech_model(model_name.into());
            ui.set_tech_pid(format!("{:04X}", active.product_id).into());
            ui.set_tech_bcd("unknown".into());
            ui.set_tech_firmware(firmware.into());
            ui.set_tech_features(features.join(", ").into());
        } else {
            ui.set_tech_model("No device connected".into());
            ui.set_tech_pid("unknown".into());
            ui.set_tech_bcd("unknown".into());
            ui.set_tech_firmware("unknown".into());
            ui.set_tech_features("None".into());
        }
    }

    fn copy_text_to_clipboard(&self, text: String) -> bool {
        let mut slot = self.clipboard.borrow_mut();
        if slot.is_none() {
            *slot = arboard::Clipboard::new().ok();
        }
        slot.as_mut()
            .and_then(|clip| clip.set_text(text).ok())
            .is_some()
    }

    fn copy_diagnostics_report(&self, ui: &AppWindow) {
        let text = ui.get_diag_report_text().to_string();
        if text.is_empty() {
            return;
        }
        if self.copy_text_to_clipboard(text) {
            ui.set_diag_feedback("Report copied to clipboard.".into());
        } else {
            ui.set_error_message("Could not copy diagnostics report to clipboard.".into());
        }
    }

    fn start_update_check(&self, ui: &AppWindow, manual: bool) {
        if PREVIEW.load(Ordering::Relaxed) || ui.get_update_checking() || ui.get_update_downloading()
        {
            return;
        }
        let cached_etag = if manual {
            None
        } else {
            let tag = self.settings.borrow().update_etag.clone();
            (!tag.is_empty()).then_some(tag)
        };
        ui.set_update_checking(true);
        if manual {
            ui.set_update_status_text(tr("Checking for updates…", "Проверка обновлений…").into());
        }
        let _ = std::thread::Builder::new()
            .name("update-check".into())
            .spawn(move || {
                if !manual {
                    std::thread::sleep(Duration::from_secs(2));
                }
                let result = updater::check_for_updates(cached_etag.as_deref());
                let _ = slint::invoke_from_event_loop(move || {
                    ON_UPDATE_EVENT.with(|handler| {
                        if let Some(handler) = handler.borrow().as_ref() {
                            handler(UpdateUiEvent::CheckDone { manual, result });
                        }
                    });
                });
            });
    }

    fn on_update_event(&self, ui: &AppWindow, event: UpdateUiEvent) {
        match event {
            UpdateUiEvent::CheckDone { manual, result } => {
                ui.set_update_checking(false);
                match result {
                    Ok(CheckOutcome::UpToDate { etag }) => {
                        {
                            let mut settings = self.settings.borrow_mut();
                            settings.last_update_check = updater::now_epoch_secs();
                            if let Some(etag) = etag {
                                settings.update_etag = etag;
                            }
                        }
                        self.save_settings();
                        *self.pending_update.borrow_mut() = None;
                        ui.set_update_available(false);
                        ui.set_update_status_text(
                            tr("Up to date", "Установлена последняя версия").into(),
                        );
                    }
                    Ok(CheckOutcome::NotModified) => {
                        self.settings.borrow_mut().last_update_check = updater::now_epoch_secs();
                        self.save_settings();
                        if manual && !ui.get_update_available() {
                            ui.set_update_status_text(
                                tr("Up to date", "Установлена последняя версия").into(),
                            );
                        }
                    }
                    Ok(CheckOutcome::Available { info, etag }) => {
                        let version_str = info.version.to_string();
                        let skipped = self.settings.borrow().skipped_version == version_str;
                        {
                            let mut settings = self.settings.borrow_mut();
                            settings.last_update_check = updater::now_epoch_secs();
                            if let Some(etag) = etag {
                                settings.update_etag = etag;
                            }
                        }
                        self.save_settings();
                        let can_self_install =
                            info.install_method.can_self_install() && info.asset.is_some();
                        ui.set_update_version(version_str.clone().into());
                        ui.set_update_notes(info.notes.clone().into());
                        ui.set_update_can_self_install(can_self_install);
                        ui.set_update_progress(0.0);
                        ui.set_update_progress_text("".into());
                        ui.set_update_install_cmd("".into());
                        ui.set_update_saved_path("".into());
                        *self.pending_update.borrow_mut() = Some(info);
                        if manual || !skipped {
                            ui.set_update_available(true);
                            ui.set_update_status_text(
                                format!(
                                    "{} {version_str}",
                                    tr("Available:", "Доступна:")
                                )
                                .into(),
                            );
                            if manual {
                                ui.set_update_dialog_open(true);
                            }
                        }
                    }
                    Err(err) => {
                        if manual {
                            ui.set_update_status_text(
                                tr("Check failed", "Не удалось проверить").into(),
                            );
                            ui.set_error_message(err.into());
                        }
                    }
                }
            }
            UpdateUiEvent::Progress(progress) => {
                let ratio = progress
                    .total_bytes
                    .filter(|&total| total > 0)
                    .map_or(0.0, |total| (progress.downloaded_bytes as f32 / total as f32).clamp(0.0, 1.0));
                ui.set_update_progress(ratio);
                let text = match progress.stage {
                    UpdateStage::DownloadingChecksum => {
                        tr("Downloading SHA-256 checksums…", "Загрузка контрольных сумм SHA-256…").to_owned()
                    }
                    UpdateStage::DownloadingPackage => {
                        let mb = progress.downloaded_bytes as f64 / (1024.0 * 1024.0);
                        match progress.total_bytes {
                            Some(total) if total > 0 => {
                                let total_mb = total as f64 / (1024.0 * 1024.0);
                                format!(
                                    "{} {mb:.1} / {total_mb:.1} MB",
                                    tr("Downloading update…", "Загрузка обновления…")
                                )
                            }
                            _ => format!(
                                "{} {mb:.1} MB",
                                tr("Downloading update…", "Загрузка обновления…")
                            ),
                        }
                    }
                    UpdateStage::Verifying => {
                        tr("Verifying SHA-256 checksum…", "Проверка контрольной суммы SHA-256…").to_owned()
                    }
                    UpdateStage::Installing => {
                        tr("Installing update…", "Установка обновления…").to_owned()
                    }
                };
                ui.set_update_progress_text(text.into());
            }
            UpdateUiEvent::InstallDone(result) => {
                ui.set_update_downloading(false);
                match result {
                    Ok(InstallOutcome::LaunchedInstaller) => {
                        ui.set_update_progress(1.0);
                        ui.set_update_progress_text(
                            tr("Restarting FIFINE Lite…", "Перезапуск FIFINE Lite…").into(),
                        );
                        let _ = slint::quit_event_loop();
                    }
                    Ok(InstallOutcome::ReplacedAndRestarted { udev_hint }) => {
                        if udev_hint {
                            self.settings.borrow_mut().udev_update_notice = true;
                            self.save_settings();
                        }
                        ui.set_update_progress(1.0);
                        ui.set_update_progress_text(
                            tr("Restarting FIFINE Lite…", "Перезапуск FIFINE Lite…").into(),
                        );
                        let _ = slint::quit_event_loop();
                    }
                    Ok(InstallOutcome::DownloadedPackage {
                        saved_path,
                        install_command,
                    }) => {
                        ui.set_update_progress(1.0);
                        ui.set_update_saved_path(saved_path.to_string_lossy().into_owned().into());
                        ui.set_update_install_cmd(install_command.unwrap_or_default().into());
                        ui.set_update_progress_text(
                            tr(
                                "Package downloaded and verified with SHA-256.",
                                "Пакет скачан и проверен по SHA-256.",
                            )
                            .into(),
                        );
                    }
                    Err(err) => {
                        ui.set_update_progress(0.0);
                        ui.set_update_progress_text("".into());
                        ui.set_error_message(err.into());
                    }
                }
            }
        }
    }

    fn save_diagnostics_report(&self, ui: &AppWindow) {
        let text = ui.get_diag_report_text().to_string();
        if text.is_empty() {
            return;
        }
        let Some(path) = rfd::FileDialog::new()
            .add_filter("Diagnostics report", &["txt"])
            .set_file_name("fifine-lite-diagnostics.txt")
            .save_file()
        else {
            return;
        };
        match std::fs::write(path, text) {
            Ok(()) => ui.set_diag_feedback("Report saved.".into()),
            Err(_) => ui.set_error_message("Could not save diagnostics report.".into()),
        }
    }

    fn on_device_event(&self, event: DeviceEvent) {
        let Some(ui) = self.ui.upgrade() else { return };
        if self.frozen.get() {
            return;
        }
        match event {
            DeviceEvent::Devices(devices) => {
                // Prefer the model used last time until the user picks one themselves.
                if !self.picked.get() {
                    let last = self.settings.borrow().last_model.clone();
                    if let Some(device) = devices.iter().find(|device| device.supported && device.profile.id == last) {
                        self.send(WriteCommand::Select(device.key.clone()));
                    }
                }
                *self.devices.borrow_mut() = devices;
                self.show_devices(&ui);
            }
            DeviceEvent::Connected(device) | DeviceEvent::Unsupported(device) => {
                *self.active_device.borrow_mut() = Some(device.clone());
                ui.set_device_ready(false);
                ui.set_eq_ready(false);
                {
                    let mut editor = self.editor.lock().unwrap();
                    editor.forget_device();
                    editor.device_key = device.key.clone();
                    if device.supported && device.profile.has_eq {
                        let channel = editor.channel;
                        editor.begin_waiting(channel, Instant::now());
                    }
                }
                self.show_profile(&ui, device.profile);
                if let Some([a, b, c]) = device.b5 {
                    ui.set_firmware(format!("B5 {a}.{b}.{c}").into());
                }
                if device.profile.is_am8() && !matches!(device.b5, Some([0, 7, 4 | 6])) && device.supported {
                    ui.set_has_custom_light(false);
                    if matches!(ui.get_page(), 0..=2) {
                        ui.set_page(5);
                    }
                }
                if !device.supported {
                    ui.set_experimental(false);
                    ui.set_has_mute(false);
                }
                self.show_connection_problem(&ui, (!device.supported).then_some(Problem::UnsupportedAm8(device.b5)));
                let index = self.devices.borrow().iter().position(|other| other.key == device.key);
                ui.set_device_index(index.map_or(0, |index| index as i32));
                if device.supported && self.settings.borrow().last_model != device.profile.id {
                    self.settings.borrow_mut().last_model = device.profile.id.to_owned();
                    self.save_settings();
                }
            }
            DeviceEvent::State(state) => self.on_state(&ui, state),
            DeviceEvent::Dsp(key, result) => {
                if self.active_device.borrow().as_ref().is_none_or(|d| d.key != key) {
                    return;
                }
                ui.set_dsp_busy(false);
                match result {
                    Ok(v) => {
                        ui.set_dsp_summary(v.summary.into());
                        ui.set_dsp_writable(v.writable);
                        ui.set_dsp_changed(v.changed);
                        ui.set_dsp_gain(v.gain as f32 / 100.);
                        ui.set_dsp_preamp(v.preamp as f32 / 256.);
                        ui.set_dsp_threshold(v.threshold as f32 / 100.);
                        ui.set_dsp_gate(v.gate);
                        ui.set_dsp_mono(v.mono);
                        ui.set_dsp_muted(v.muted);
                        ui.set_has_eq(v.writable);
                        ui.set_error_message("".into());
                        if v.writable {
                            let mut editor = self.editor.lock().unwrap();
                            editor.receive_device(fifine_lite::protocol::EqChannel::Microphone, v.mic);
                            editor.receive_device(fifine_lite::protocol::EqChannel::Output, v.phones);
                            eq_ui::refresh(&ui, &editor);
                        }
                    }
                    Err(why) => {
                        ui.set_dsp_summary(why.clone().into());
                        ui.set_error_message(why.into());
                        ui.set_has_eq(false);
                        ui.set_eq_ready(false);
                        ui.set_dsp_writable(false);
                        if ui.get_page() == 1 {
                            ui.set_page(5);
                        }
                    }
                }
            }
            DeviceEvent::Disconnected(problem) => {
                self.level.audition.clear();
                ui.set_dsp_writable(false);
                ui.set_dsp_busy(false);
                ui.set_dsp_summary("".into());
                *self.active_device.borrow_mut() = None;
                ui.set_firmware("".into());
                ui.set_device_ready(false);
                ui.set_eq_ready(false);
                self.show_connection_problem(&ui, Some(problem));
                // The microphone may come back with other settings; read the EQ again.
                self.editor.lock().unwrap().forget_device();
            }
            DeviceEvent::Rejected(problem) => ui.set_error_message(problem_text(&problem).into()),
        }
    }

    /// Switches every piece of text to the language chosen in the settings.
    fn apply_language(&self, ui: &AppWindow) {
        let russian = self.settings.borrow().language.is_russian();
        i18n::set_russian(russian);
        let _ = slint::select_bundled_translation(if russian { "ru" } else { "en" });
        self.show_effect_names(ui);
        self.refresh_audio_inputs(ui, false);
        let diag_mode = self
            .last_diag_report
            .borrow()
            .as_ref()
            .map_or(DiagnosticsMode::Standard, |report| report.mode);
        ui.set_diag_mode_label(Self::diag_mode_label(diag_mode));
        eq_ui::refresh(ui, &self.editor.lock().unwrap());
        self.refresh_device_status(ui);
        if let Some(tray) = &*self.tray.borrow() {
            tray.retranslate();
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Clean up any leftover `.old` executable from a previous Windows portable self-update.
    updater::cleanup_old_executable();
    // Forward one-shot CLI control flags (--toggle-mute, --mute, --unmute, --light-toggle)
    // to the running instance and exit immediately without opening a second window.
    if let Some(cli_cmd) = single_instance::InstanceCommand::from_args(std::env::args()) {
        let _ = single_instance::Instance::send_to_running(cli_cmd);
        return Ok(());
    }
    // A second launch (for example from the Start menu while autostarted) just shows the first copy.
    let Some(instance) = single_instance::Instance::acquire() else {
        return Ok(());
    };
    let preview = std::env::var_os("FIFINE_LITE_PREVIEW").is_some();
    PREVIEW.store(preview, Ordering::Relaxed);
    app_settings::READ_ONLY.store(preview, Ordering::Relaxed);
    let start_in_tray = std::env::args().any(|arg| arg == TRAY_FLAG);
    let mut settings = AppSettings::load();
    // FIFINE_LITE_LANG=en|ru overrides the language for one run (handy for screenshots).
    match std::env::var("FIFINE_LITE_LANG").as_deref() {
        Ok("en") => settings.language = Language::English,
        Ok("ru") => settings.language = Language::Russian,
        _ => {}
    }
    i18n::set_russian(settings.language.is_russian());
    let ui = AppWindow::new()?;
    ui.set_app_version(env!("CARGO_PKG_VERSION").into());

    let level = LevelMonitor::spawn();
    let (device_writer, device_thread) = spawn_device(level.clone(), |event| {
        let _ = slint::invoke_from_event_loop(move || {
            ON_DEVICE_EVENT.with(|handler| {
                if let Some(handler) = handler.borrow().as_ref() {
                    handler(event);
                }
            });
        });
    });
    // A preview only reads the microphone: its commands go nowhere.
    let writer = if preview {
        let (sender, receiver) = mpsc::channel();
        Box::leak(Box::new(receiver));
        sender
    } else {
        device_writer.clone()
    };

    let app = Rc::new(App::new(&ui, writer.clone(), settings, level)?);

    ui.set_ring_colors(slint::ModelRc::from(app.ring.clone()));
    app.show_profile(&ui, app.profile.get());
    wire_settings(&ui, &app);
    wire_diagnostics(&ui, &app);
    wire_updates(&ui, &app);
    eq_ui::wire(&ui, app.editor.clone(), writer);
    wire_lighting(&ui, &app);
    let _window_timers = wire_window_lifecycle(&ui, &app, instance);
    app.apply_language(&ui);
    apply_preview(&ui, &app);
    for arm in PROFILES.iter().filter(|p| p.is_boom_arm()) {
        let mode = app.settings.borrow().light(arm.id).mode(arm);
        if mode.is_some() {
            let _ = app.writer.send(WriteCommand::BoomArmLight(arm.id, mode));
        }
    }

    let event_app = app.clone();
    ON_DEVICE_EVENT.with(|handler| {
        *handler.borrow_mut() = Some(Box::new(move |event| event_app.on_device_event(event)));
    });
    let diag_app = app.clone();
    ON_DIAGNOSTICS_READY.with(|handler| {
        *handler.borrow_mut() = Some(Box::new(move |generation, report| {
            if let Some(ui) = diag_app.ui.upgrade() {
                diag_app.apply_diagnostics_report(&ui, generation, report);
            }
        }));
    });
    let update_app = app.clone();
    ON_UPDATE_EVENT.with(|handler| {
        *handler.borrow_mut() = Some(Box::new(move |event| {
            if let Some(ui) = update_app.ui.upgrade() {
                update_app.on_update_event(&ui, event);
            }
        }));
    });
    if !preview {
        let (auto_check, last_check) = {
            let s = app.settings.borrow();
            (s.auto_check_updates, s.last_update_check)
        };
        if auto_check && updater::should_auto_check(last_check, updater::now_epoch_secs()) {
            app.start_update_check(&ui, false);
        }
    }

    if !start_in_tray || !app.tray_available() {
        ui.show()?;
    }
    // Keep running while the window is hidden in the tray; quit only on an explicit exit.
    let result = slint::run_event_loop_until_quit();

    // An animation cannot outlive the app. Where the microphone keeps custom colours by
    // itself, leave the animation's colours on the ring; elsewhere it returns to its own effect.
    let profile = app.profile.get();
    let rest = (profile.holds_custom_light && ui.get_device_ready() && ui.get_light_on() && ui.get_light_mode() == 2)
        .then(|| app.light_mode(&ui).map(|mode| mode.rest_frame(profile.leds)))
        .flatten();
    let _ = app.writer.send(WriteCommand::Quit(rest));
    let _ = device_writer.send(WriteCommand::Quit(None));
    let _ = device_thread.join();
    result?;
    Ok(())
}

/// Mixer controls, microphone picker, factory reset.
fn wire_settings(ui: &AppWindow, app: &Rc<App>) {
    let state = app.clone();
    ui.on_clip_action(move |op, slot| {
        let clip = &state.level.audition;
        match op.as_str() {
            "record" if !PREVIEW.load(Ordering::Relaxed) => clip.record(slot as u8),
            "play" => clip.play(slot as u8),
            "stop" => clip.stop(),
            "clear" => clip.clear(),
            _ => {}
        }
    });
    let state = app.clone();
    ui.on_dsp_action(move |op| {
        use fifine_lite::dsp::Action;
        let Some(ui) = state.ui.upgrade() else { return };
        if ui.get_dsp_busy() || !ui.get_device_ready() || PREVIEW.load(Ordering::Relaxed) {
            return;
        }
        let active = state.active_device.borrow();
        let Some(device) = active.as_ref().filter(|d| d.profile.is_am8()) else {
            return;
        };
        let action = match op.as_str() {
            "read" => Action::Inspect,
            "restore" if ui.get_dsp_writable() => Action::Restore,
            "apply" if ui.get_dsp_writable() => Action::Apply {
                gain: (ui.get_dsp_gain() * 100.).round() as i16,
                mute: ui.get_dsp_muted(),
                threshold: (ui.get_dsp_threshold() * 100.).round() as i16,
                gate: ui.get_dsp_gate(),
                mono: ui.get_dsp_mono(),
                preamp: (ui.get_dsp_preamp() * 256.).round() as i16,
            },
            _ => return,
        };
        if !matches!(action, Action::Apply { .. }) {
            state.editor.lock().unwrap().forget_device();
            ui.set_eq_ready(false);
            ui.set_has_eq(false);
        }
        ui.set_dsp_busy(true);
        state.send(WriteCommand::Dsp(device.key.clone(), action));
    });
    let state = app.clone();
    ui.on_setting_changed(move |name, value| {
        let Some(ui) = state.ui.upgrade() else { return };
        let Ok(value) = u8::try_from(value) else { return };
        let setting = match name.as_str() {
            "light-switch" => Setting::LightSwitch,
            "light-pattern" => Setting::LightPattern,
            "mic-mute" => Setting::Mute,
            "noise" => Setting::Noise,
            "voice-changer" => Setting::Voice,
            "input-volume" => Setting::InputVolume,
            "headphone-volume" => Setting::HeadphoneVolume,
            "monitor-mix" => Setting::MonitorMix,
            "realtime" => Setting::Realtime,
            "agc" => Setting::AutoGain,
            "monitor-mute" => Setting::MonitorMute,
            "reverb" => Setting::Reverb,
            "route-mic" => Setting::RouteMic,
            "route-pc" => Setting::RoutePc,
            "pickup" => Setting::Pickup,
            "low-cut" => Setting::LowCut,
            "mid-boost" => Setting::MidBoost,
            _ => return,
        };
        match setting {
            // Frames would switch the light straight back on.
            Setting::LightSwitch if value == 0 => state.send(WriteCommand::Light(None)),
            Setting::LightPattern => {
                let model = state.profile.get().id;
                state.settings.borrow_mut().light_mut(model).builtin_pattern = value.saturating_sub(1);
                state.save_settings();
            }
            _ => {}
        }
        state.send(WriteCommand::Setting(setting, value));
        // Turning the light back on resumes a custom colour or animation.
        if matches!(setting, Setting::LightSwitch) && value == 1 && ui.get_light_mode() != 0 {
            ui.invoke_light_config_changed();
        }
    });

    let state = app.clone();
    ui.on_device_selected(move |index| {
        let key = usize::try_from(index).ok().and_then(|index| state.devices.borrow().get(index).map(|d| d.key.clone()));
        if let Some(key) = key {
            state.picked.set(true);
            state.send(WriteCommand::Light(None));
            state.send(WriteCommand::Select(key));
        }
    });

    let state = app.clone();
    ui.on_reset_confirmed(move || {
        let Some(ui) = state.ui.upgrade() else { return };
        state.send(WriteCommand::Light(None));
        state.send(WriteCommand::Reset);
        // The microphone is back on its own factory lighting and EQ: do NOT re-send the old
        // saved built-in effect; let the next state report synchronize the factory pattern.
        ui.set_light_mode(0);
        state.suppress_pattern_restore.set(true);
        ui.invoke_light_config_changed();
        let mut editor = state.editor.lock().unwrap();
        editor.forget_device();
        if state.profile.get().has_eq {
            let channel = editor.channel;
            editor.begin_waiting(channel, Instant::now());
        }
        eq_ui::refresh(&ui, &editor);
    });
}

/// Built-in English-only Diagnostics screen and connected device technical card.
fn wire_diagnostics(ui: &AppWindow, app: &Rc<App>) {
    let state = app.clone();
    ui.on_diag_a9_trace(move || {
        let Some(ui) = state.ui.upgrade() else { return };
        if !ui.get_diag_has_a9() || ui.get_diag_running() {
            return;
        }
        let id = ui.get_diag_trace_id().wrapping_add(1);
        ui.set_diag_trace_id(id);
        ui.set_diag_running(true);
        ui.set_diag_feedback("Opening A9…".into());
        let weak = ui.as_weak();
        std::thread::spawn(move || {
            let trace = diagnostics::a9::observe(|prompt| {
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    if ui.get_diag_trace_id() == id {
                        ui.set_diag_feedback(prompt.into());
                    }
                });
            });
            let _ = weak.upgrade_in_event_loop(move |ui| {
                if ui.get_diag_trace_id() == id {
                    ui.set_diag_report_text((ui.get_diag_report_text().to_string() + &trace).into());
                    ui.set_diag_feedback("A9 trace added.".into());
                    ui.set_diag_running(false);
                }
            });
        });
    });
    let state = app.clone();
    ui.on_diag_open(move || {
        let Some(ui) = state.ui.upgrade() else { return };
        ui.set_page(4);
        state.start_diagnostics(&ui, false);
    });

    let state = app.clone();
    ui.on_diag_rescan(move || {
        let Some(ui) = state.ui.upgrade() else { return };
        let _ = state.writer.send(WriteCommand::Rescan);
        state.start_diagnostics(&ui, false);
    });

    let state = app.clone();
    let retry_refresh_timer = slint::Timer::default();
    ui.on_diag_retry(move || {
        let Some(ui) = state.ui.upgrade() else { return };
        let _ = state.writer.send(WriteCommand::RetryConnection);
        if ui.get_page() == 4 {
            ui.set_diag_running(true);
            ui.set_diag_feedback("Retrying connection…".into());
            let delayed = state.clone();
            retry_refresh_timer.start(
                slint::TimerMode::SingleShot,
                Duration::from_millis(450),
                move || {
                    if let Some(ui) = delayed.ui.upgrade() {
                        delayed.start_diagnostics(&ui, false);
                    }
                },
            );
        }
    });

    let state = app.clone();
    ui.on_diag_run_extended(move || {
        let Some(ui) = state.ui.upgrade() else { return };
        state.start_diagnostics(&ui, true);
    });

    let state = app.clone();
    ui.on_diag_copy(move || {
        let Some(ui) = state.ui.upgrade() else { return };
        state.copy_diagnostics_report(&ui);
    });

    let state = app.clone();
    ui.on_diag_save(move || {
        let Some(ui) = state.ui.upgrade() else { return };
        state.save_diagnostics_report(&ui);
    });

    let state = app.clone();
    ui.on_tech_card_requested(move || {
        let Some(ui) = state.ui.upgrade() else { return };
        state.populate_technical_card(&ui);
        ui.set_tech_card_open(true);
        // Passively refresh diagnostics so bcdDevice populates without probing the microphone.
        if state.last_diag_report.borrow().is_none() {
            state.start_diagnostics(&ui, false);
        }
    });
}

/// Built-in GitHub Releases updater controls.
fn wire_updates(ui: &AppWindow, app: &Rc<App>) {
    ui.set_auto_check_updates(app.settings.borrow().auto_check_updates);

    let state = app.clone();
    ui.on_auto_updates_toggled(move |enabled| {
        state.settings.borrow_mut().auto_check_updates = enabled;
        state.save_settings();
    });

    let state = app.clone();
    ui.on_check_updates_requested(move || {
        let Some(ui) = state.ui.upgrade() else { return };
        state.start_update_check(&ui, true);
    });

    let state = app.clone();
    ui.on_update_skip_requested(move || {
        let Some(ui) = state.ui.upgrade() else { return };
        if let Some(info) = state.pending_update.borrow().as_ref() {
            state.settings.borrow_mut().skipped_version = info.version.to_string();
            state.save_settings();
        }
        ui.set_update_available(false);
    });

    let state = app.clone();
    ui.on_update_open_release_page(move || {
        let url = state
            .pending_update
            .borrow()
            .as_ref()
            .map(|info| info.release_url.clone())
            .unwrap_or_else(|| RELEASES_PAGE_URL.to_owned());
        open_url_in_browser(&url);
    });

    let state = app.clone();
    ui.on_update_copy_command(move || {
        let Some(ui) = state.ui.upgrade() else { return };
        let cmd = ui.get_update_install_cmd().to_string();
        if !cmd.is_empty() && state.copy_text_to_clipboard(cmd) {
            ui.set_update_progress_text(tr("Command copied.", "Команда скопирована.").into());
        }
    });

    let state = app.clone();
    ui.on_update_install_requested(move || {
        let Some(ui) = state.ui.upgrade() else { return };
        if ui.get_update_downloading() {
            return;
        }
        let Some(info) = state.pending_update.borrow().clone() else {
            return;
        };
        if info.asset.is_none() || info.checksum_asset.is_none() {
            open_url_in_browser(&info.release_url);
            return;
        }
        ui.set_update_downloading(true);
        ui.set_update_progress(0.0);
        ui.set_update_install_cmd("".into());
        ui.set_update_saved_path("".into());
        let _ = std::thread::Builder::new()
            .name("update-download".into())
            .spawn(move || {
                let result = updater::download_and_install(&info, |progress| {
                    let _ = slint::invoke_from_event_loop(move || {
                        ON_UPDATE_EVENT.with(|handler| {
                            if let Some(handler) = handler.borrow().as_ref() {
                                handler(UpdateUiEvent::Progress(progress));
                            }
                        });
                    });
                });
                let _ = slint::invoke_from_event_loop(move || {
                    ON_UPDATE_EVENT.with(|handler| {
                        if let Some(handler) = handler.borrow().as_ref() {
                            handler(UpdateUiEvent::InstallDone(result));
                        }
                    });
                });
            });
    });
}

fn open_url_in_browser(url: &str) {
    if !updater::is_allowed_download_url(url) {
        return;
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", url])
            .spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

/// Close-button behaviour, tray icon, autostart, language, the level meter tick and the
/// "show me" signal from a second launch.
fn wire_window_lifecycle(
    ui: &AppWindow,
    app: &Rc<App>,
    instance: single_instance::Instance,
) -> (slint::Timer, slint::Timer) {
    ui.set_on_linux(cfg!(target_os = "linux"));
    let tray = tray::Tray::new(ui.as_weak()).ok().map(Rc::new);
    *app.tray.borrow_mut() = tray.clone();
    ui.set_tray_available(app.tray_available());
    {
        let settings = app.settings.borrow();
        ui.set_close_action(settings.close_action.index());
        ui.set_sidebar_collapsed(settings.sidebar_collapsed);
        ui.set_language_index(settings.language.index());
        ui.set_udev_update_notice(settings.udev_update_notice);
    }
    app.refresh_audio_inputs(ui, true);
    if !PREVIEW.load(Ordering::Relaxed) {
        app_settings::migrate_autostart();
    }
    ui.set_autostart(app_settings::autostart_enabled());

    let state = app.clone();
    ui.on_udev_notice_dismissed(move || {
        state.settings.borrow_mut().udev_update_notice = false;
        state.save_settings();
    });

    let state = app.clone();
    ui.on_audio_input_changed(move |index| {
        let chosen = if index <= 0 {
            None
        } else {
            state.audio_inputs.borrow().get((index - 1) as usize).cloned()
        };
        state.settings.borrow_mut().audio_input_override = chosen.clone();
        state.save_settings();
        state.level.set_input_override(chosen);
    });

    let state = app.clone();
    ui.on_audio_inputs_refresh(move || {
        let Some(ui) = state.ui.upgrade() else { return };
        state.refresh_audio_inputs(&ui, true);
    });

    let state = app.clone();
    ui.on_sidebar_toggled(move |collapsed| {
        state.settings.borrow_mut().sidebar_collapsed = collapsed;
        state.save_settings();
    });

    let state = app.clone();
    ui.on_language_changed(move |index| {
        let Some(ui) = state.ui.upgrade() else { return };
        state.settings.borrow_mut().language = Language::from_index(index);
        state.save_settings();
        state.apply_language(&ui);
    });

    let weak = ui.as_weak();
    ui.on_autostart_toggled(move |enabled| {
        let Some(ui) = weak.upgrade() else { return };
        if let Err(error) = app_settings::set_autostart(enabled) {
            let text = tr("Could not change autostart", "Не удалось изменить автозапуск");
            ui.set_error_message(format!("{text}: {error}").into());
        }
        ui.set_autostart(app_settings::autostart_enabled());
    });

    let state = app.clone();
    ui.on_close_action_changed(move |index| {
        state.settings.borrow_mut().close_action = CloseAction::from_index(index);
        state.save_settings();
    });

    let state = app.clone();
    ui.on_close_choice(move |to_tray, remember| {
        let Some(ui) = state.ui.upgrade() else { return };
        ui.set_close_prompt(false);
        if remember {
            let action = if to_tray { CloseAction::Tray } else { CloseAction::Exit };
            state.settings.borrow_mut().close_action = action;
            state.save_settings();
            ui.set_close_action(action.index());
        }
        if to_tray && state.tray_available() {
            let _ = ui.hide();
        } else {
            let _ = slint::quit_event_loop();
        }
    });

    let state = app.clone();
    ui.window().on_close_requested(move || {
        let Some(ui) = state.ui.upgrade() else {
            return CloseRequestResponse::HideWindow;
        };
        if !state.tray_available() {
            let _ = slint::quit_event_loop();
            return CloseRequestResponse::HideWindow;
        }
        let action = state.settings.borrow().close_action;
        match action {
            CloseAction::Ask => {
                ui.set_close_remember(false);
                ui.set_close_prompt(true);
                CloseRequestResponse::KeepWindowShown
            }
            CloseAction::Tray => CloseRequestResponse::HideWindow,
            CloseAction::Exit => {
                let _ = slint::quit_event_loop();
                CloseRequestResponse::HideWindow
            }
        }
    });

    if let Some(tray) = tray {
        ui.on_mute_state_changed(move |available, muted| {
            tray.set_mute_state(available.then_some(muted));
        });
    }

    // Restore the window on a second launch, handle CLI commands, or recover if the tray disappears.
    let state = app.clone();
    let show_timer = slint::Timer::default();
    show_timer.start(slint::TimerMode::Repeated, Duration::from_millis(100), move || {
        let Some(ui) = state.ui.upgrade() else { return };
        let available = state.tray_available();
        let lost_tray = ui.get_tray_available() && !available;
        ui.set_tray_available(available);
        if lost_tray && !ui.window().is_visible() {
            tray::show_window(&ui);
        }
        for cmd in instance.poll_commands() {
            match cmd {
                single_instance::InstanceCommand::Show => tray::show_window(&ui),
                single_instance::InstanceCommand::ToggleMute => {
                    if ui.get_device_ready() && ui.get_has_mute() {
                        let next = !ui.get_mic_muted();
                        ui.set_mic_muted(next);
                        ui.invoke_setting_changed("mic-mute".into(), i32::from(next));
                    }
                }
                single_instance::InstanceCommand::Mute => {
                    if ui.get_device_ready() && ui.get_has_mute() && !ui.get_mic_muted() {
                        ui.set_mic_muted(true);
                        ui.invoke_setting_changed("mic-mute".into(), 1);
                    }
                }
                single_instance::InstanceCommand::Unmute => {
                    if ui.get_device_ready() && ui.get_has_mute() && ui.get_mic_muted() {
                        ui.set_mic_muted(false);
                        ui.invoke_setting_changed("mic-mute".into(), 0);
                    }
                }
                single_instance::InstanceCommand::ToggleLight => {
                    if ui.get_device_ready() && ui.get_has_light_switch() {
                        let next = !ui.get_light_on();
                        ui.set_light_on(next);
                        ui.invoke_setting_changed("light-switch".into(), i32::from(next));
                    }
                }
            }
        }
    });
    (show_timer, wire_tick(app))
}

/// Feeds the mixer's level meter. Capture is requested only while the mixer page is on
/// screen in the foreground, so Windows' "microphone in use" mark appears only then.
fn wire_tick(app: &Rc<App>) -> slint::Timer {
    let state = app.clone();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(50), move || {
        let Some(ui) = state.ui.upgrade() else { return };
        let on_screen = ui.window().is_visible() && !ui.window().is_minimized();
        let clips=&state.level.audition;
        if !on_screen || ui.get_page()!=5 || !ui.get_device_ready(){ clips.stop(); }
        if let Some(d)=clips.display(){
            let [a,b]=d.bars;
            ui.set_bars_a(slint::ModelRc::new(slint::VecModel::from(a)));
            ui.set_bars_b(slint::ModelRc::new(slint::VecModel::from(b)));
            ui.set_clip_a(d.times[0]);
            ui.set_clip_b(d.times[1]);
            ui.set_recording(d.recording.into());
            ui.set_playing(d.playing.into());
            ui.set_clip_error(d.error);
        }
        let wanted = on_screen
            && matches!(ui.get_page(), 0 | 5)
            && ui.get_device_ready()
            && app_in_foreground(&ui)
            && !PREVIEW.load(Ordering::Relaxed)
            && !state.profile.get().is_boom_arm();
        state.level.set_wanted(Consumer::Meter, wanted);
        let active = (wanted || clips.recording() != 0) && state.level.capturing();
        if ui.get_level_active() != active {
            ui.set_level_active(active);
        }
        if active {
            let db = state.level.peak_db();
            ui.set_mic_level_db(db);
            ui.set_mic_level(((db + 60.0) / 60.0).clamp(0.0, 1.0));
        }
        if ui.get_page() == 1 && ui.get_device_ready() && state.profile.get().has_eq {
            let timed_out = {
                let mut editor = state.editor.lock().unwrap();
                editor.take_timeout_notification(Instant::now())
            };
            if timed_out {
                ui.set_error_message(
                    tr(
                        "Timed out waiting for this EQ channel. Click the channel tab again to retry reading.",
                        "Истекло время ожидания канала эквалайзера. Нажмите на вкладку канала ещё раз, чтобы повторить чтение.",
                    )
                    .into(),
                );
            }
        }
    });
    timer
}

/// Developer preview hook for screenshots. FIFINE_LITE_PREVIEW is one of page:N, close, reset,
/// collapsed, effects, color, anim, or model:<id> (lays the window out for that model as if
/// it were connected). A preview never writes to the device or to the settings file.
fn apply_preview(ui: &AppWindow, app: &Rc<App>) {
    let Ok(preview) = std::env::var("FIFINE_LITE_PREVIEW") else { return };
    match preview.as_str() {
        "close" => ui.set_close_prompt(true),
        "reset" => ui.set_confirm_reset(true),
        "collapsed" => ui.set_sidebar_collapsed(true),
        "effects" => {
            ui.set_page(2);
            ui.set_light_mode(0);
        }
        "color" => {
            ui.set_page(2);
            ui.set_light_mode(1);
            ui.set_per_led(true);
        }
        "anim" => {
            ui.set_page(2);
            ui.set_light_mode(2);
            ui.set_anim_index(2);
        }
        "diagnostics" => {
            ui.set_page(4);
            let report = diagnostics::collect_standard();
            let generation = app.diag_generation.get();
            app.apply_diagnostics_report(ui, generation, Some(report));
        }
        other => {
            if let Some(page) = other.strip_prefix("page:").and_then(|n| n.parse().ok()) {
                ui.set_page(page);
            } else if let Some(model) = other.strip_prefix("model:").and_then(profile::by_id) {
                app.frozen.set(true);
                app.show_profile(ui, model);
                ui.set_device_ready(true);
                ui.set_light_on(true);
            }
        }
    }
    app.update_ring(app.light_mode(ui));
}

/// Lighting page: effect names, built-in effects, custom colours and animations.
fn wire_lighting(ui: &AppWindow, app: &Rc<App>) {
    let state = app.clone();
    ui.on_effect_name_edited(move |index, text| {
        let Ok(index) = usize::try_from(index) else { return };
        let profile = state.profile.get();
        if index >= usize::from(profile.patterns) {
            return;
        }
        {
            let mut settings = state.settings.borrow_mut();
            let names = &mut settings.light_mut(profile.id).effect_names;
            names.resize(usize::from(profile.patterns), String::new());
            names[index] = text.trim().to_owned();
        }
        state.save_settings();
        let Some(ui) = state.ui.upgrade() else { return };
        // Update only the edited entry so the text field keeps its cursor.
        let model = ui.get_effect_names();
        if let Some(names) = model.as_any().downcast_ref::<slint::VecModel<SharedString>>() {
            let label = if text.trim().is_empty() {
                format!("{} {}", tr("Effect", "Эффект"), index + 1)
            } else {
                text.trim().to_owned()
            };
            names.set_row_data(index, label.into());
        }
    });

    // Slider drags fire many changes; save settings once things settle.
    let save_timer = slint::Timer::default();
    let previous_mode = Cell::new(ui.get_light_mode());
    let state = app.clone();
    ui.on_light_config_changed(move || {
        let Some(ui) = state.ui.upgrade() else { return };
        let profile = state.profile.get();
        let mode = {
            let mut settings = state.settings.borrow_mut();
            let light = settings.light_mut(profile.id);
            state.read_lighting(&ui, light);
            light.mode(profile)
        };
        let saver = state.clone();
        save_timer.start(slint::TimerMode::SingleShot, Duration::from_millis(400), move || saver.save_settings());
        state.update_ring(mode);

        let was = previous_mode.replace(ui.get_light_mode());
        let suppress_pattern = state.suppress_pattern_restore.replace(false);
        if profile.is_boom_arm() {
            let _ = state.writer.send(WriteCommand::BoomArmLight(profile.id, mode));
            return;
        }
        let usable = ui.get_has_custom_light() && ui.get_light_on() && ui.get_device_ready() && profile.leds > 0;
        match mode {
            None => {
                state.send(WriteCommand::Light(None));
                if !suppress_pattern && was != 0 && usable && profile.patterns > 0 {
                    // Hand the ring back to the selected built-in effect.
                    ui.invoke_setting_changed("light-pattern".into(), ui.get_light_pattern_index() + 1);
                }
            }
            Some(mode) if usable => state.send(WriteCommand::Light(Some(mode))),
            Some(_) => state.send(WriteCommand::Light(None)),
        }
    });

    let state = app.clone();
    ui.on_led_painted(move |index| {
        let Some(ui) = state.ui.upgrade() else { return };
        let hsv = [ui.get_custom_hue(), ui.get_custom_sat(), ui.get_custom_value()];
        let Ok(index) = usize::try_from(index) else { return };
        match state.leds.borrow_mut().get_mut(index) {
            Some(slot) => *slot = hsv,
            None => return,
        }
        ui.invoke_light_config_changed();
    });

    let state = app.clone();
    ui.on_led_fill_all(move || {
        let Some(ui) = state.ui.upgrade() else { return };
        let hsv = [ui.get_custom_hue(), ui.get_custom_sat(), ui.get_custom_value()];
        state.leds.borrow_mut().fill(hsv);
        ui.invoke_light_config_changed();
    });

    let state = app.clone();
    ui.on_light_preset_selected(move |index| {
        let Some(ui) = state.ui.upgrade() else { return };
        let Ok(index) = usize::try_from(index) else { return };
        let profile = state.profile.get();
        let applied = {
            let mut settings = state.settings.borrow_mut();
            let light = settings.light_mut(profile.id);
            if light.apply_preset(index) {
                Some(light.clone())
            } else {
                None
            }
        };
        let Some(light) = applied else { return };
        state.apply_light_settings_to_ui(&ui, profile, &light);
        state.save_settings();
        ui.invoke_light_config_changed();
        if light.light_mode == 0 && profile.patterns > 0 && ui.get_device_ready() && ui.get_light_on() {
            ui.invoke_setting_changed("light-pattern".into(), ui.get_light_pattern_index() + 1);
        }
    });

    let state = app.clone();
    ui.on_light_preset_saved(move |name| {
        let Some(ui) = state.ui.upgrade() else { return };
        let profile = state.profile.get();
        let saved_idx = {
            let mut settings = state.settings.borrow_mut();
            let light = settings.light_mut(profile.id);
            state.read_lighting(&ui, light);
            light.builtin_pattern = ui.get_light_pattern_index().max(0) as u8;
            light.save_preset(name.as_str())
        };
        if let Some(idx) = saved_idx {
            state.save_settings();
            ui.set_light_preset_draft("".into());
            state.show_light_presets(&ui, idx as i32);
        }
    });

    let state = app.clone();
    ui.on_light_preset_deleted(move |index| {
        let Some(ui) = state.ui.upgrade() else { return };
        let Ok(index) = usize::try_from(index) else { return };
        let profile = state.profile.get();
        let deleted = state
            .settings
            .borrow_mut()
            .light_mut(profile.id)
            .delete_preset(index);
        if deleted {
            state.save_settings();
            state.show_light_presets(&ui, -1);
        }
    });
}

/// True when the foreground window belongs to this process.
#[cfg(windows)]
fn app_in_foreground(_: &AppWindow) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    let mut pid = 0u32;
    unsafe {
        let window = GetForegroundWindow();
        if window.is_null() {
            return false;
        }
        GetWindowThreadProcessId(window, &mut pid);
    }
    pid == std::process::id()
}

#[cfg(target_os = "linux")]
fn app_in_foreground(ui: &AppWindow) -> bool {
    use slint::winit_030::WinitWindowAccessor;
    ui.window().with_winit_window(|window| window.has_focus()).unwrap_or(false)
}

#[cfg(test)]
mod ui_tests {
    use super::*;
    use std::sync::{MutexGuard, OnceLock};

    fn lock_ui_test() -> MutexGuard<'static, ()> {
        static UI_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        let guard = UI_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();
        use slint::platform::{Platform, PlatformError, WindowAdapter, software_renderer};
        struct TestPlatform;
        impl Platform for TestPlatform {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
                Ok(software_renderer::MinimalSoftwareWindow::new(
                    software_renderer::RepaintBufferType::NewBuffer,
                ))
            }
        }
        let _ = slint::platform::set_platform(Box::new(TestPlatform));
        guard
    }

    #[test]
    fn studio_dsp_stays_locked_until_inspection_and_resets_on_disconnect() {
        let _guard = lock_ui_test();
        app_settings::READ_ONLY.store(true, Ordering::Relaxed);
        let ui = AppWindow::new().unwrap();
        let (writer, receiver) = mpsc::channel();
        let settings = AppSettings {
            last_model: "am8".into(),
            language: Language::English,
            ..Default::default()
        };
        let app = Rc::new(App::new(&ui, writer, settings, LevelMonitor::spawn()).unwrap());
        wire_settings(&ui, &app);
        let info = DeviceInfo {
            key: "am8-usb".into(),
            product_id: 0xa010,
            profile: profile::by_id("am8").unwrap(),
            supported: true,
            b5: Some([0, 7, 3]),
            b5_outcome: B5ProbeOutcome::UnsupportedVersion {
                version: [0, 7, 3],
                build: [2, 43, 2, 2, 23, 2],
            },
        };
        app.on_device_event(DeviceEvent::Connected(info.clone()));
        app.on_device_event(DeviceEvent::State(DeviceState::default()));
        assert_eq!(ui.get_page(), 5);
        assert!(!ui.get_has_custom_light());
        ui.invoke_dsp_action("apply".into());
        ui.invoke_dsp_action("read".into());
        assert!(ui.get_dsp_busy());
        let actions: Vec<_> = receiver
            .try_iter()
            .filter(|cmd| matches!(cmd, WriteCommand::Dsp(..)))
            .collect();
        assert!(matches!(&actions[..], [WriteCommand::Dsp(k, fifine_lite::dsp::Action::Inspect)] if k=="am8-usb"));
        let view = fifine_lite::dsp::View {
            gain: 300,
            threshold: -4800,
            writable: true,
            gate: true,
            summary: "B5 0.7.3 · Library 2.43.2 · Engine 2.23.2 · DSP 2931 bytes · matched · experimental".into(),
            ..Default::default()
        };
        app.on_device_event(DeviceEvent::Dsp("other".into(), Ok(view.clone())));
        assert!(ui.get_dsp_busy() && !ui.get_dsp_writable());
        app.on_device_event(DeviceEvent::Dsp(info.key, Ok(view)));
        assert!(ui.get_eq_ready() && ui.get_dsp_writable());
        assert_eq!(ui.get_dsp_gain(), 3.);
        if let Some(dir) = std::env::var_os("FIFINE_TEST_RENDER_DIR") {
            ui.window().set_size(slint::PhysicalSize::new(960, 660));
            ui.show().unwrap();
            let render = |name| {
                let pixels = ui.window().take_snapshot().unwrap();
                std::fs::write(std::path::Path::new(&dir).join(name), pixels.as_bytes()).unwrap();
            };
            let _ = slint::select_bundled_translation("en");
            render("studio-en.rgba");
            let _ = slint::select_bundled_translation("ru");
            render("studio-ru.rgba");
            ui.set_page(4);
            ui.set_diag_has_a9(true);
            ui.set_diag_feedback(
                "2 / 5   Press mute   (3 s)"
                    .into(),
            );
            render("diagnostics.rgba");
            let _ = slint::select_bundled_translation("en");
            ui.hide().unwrap();
        }
        app.on_device_event(DeviceEvent::Disconnected(Problem::NotFound));
        assert!(!ui.get_dsp_writable() && !ui.get_eq_ready());
    }

    #[test]
    fn unsupported_am8_status_clears_on_unplug_and_supported_connection() {
        let _guard = lock_ui_test();
        let ui = AppWindow::new().unwrap();
        let (writer, _) = mpsc::channel();
        let settings = AppSettings { last_model: "am8pro".into(), language: Language::English, ..Default::default() };
        let app = App::new(&ui, writer, settings, LevelMonitor::spawn()).unwrap();
        let am8 = DeviceInfo {
            key: "am8".into(),
            product_id: 0xa010,
            profile: profile::by_id("am8").unwrap(),
            supported: false,
            b5: Some([0, 7, 3]),
            b5_outcome: B5ProbeOutcome::UnsupportedVersion {
                version: [0, 7, 3],
                build: [0; 6],
            },
        };
        let pro = DeviceInfo {
            key: "am8pro".into(),
            product_id: 0x01a8,
            profile: &PROFILES[0],
            supported: true,
            b5: None,
            b5_outcome: B5ProbeOutcome::NotTested,
        };

        app.apply_language(&ui);
        assert!(!ui.get_device_unsupported());
        app.on_device_event(DeviceEvent::Unsupported(am8.clone()));
        assert!(ui.get_device_unsupported());
        assert!(!ui.get_device_ready());
        assert!(!ui.get_has_mute());
        assert!(ui.get_device_status().contains("B5 0.7.3"));
        app.settings.borrow_mut().language = Language::Russian;
        app.apply_language(&ui);
        assert!(ui.get_device_status().contains("B5 0.7.3"));

        app.on_device_event(DeviceEvent::Disconnected(Problem::Am8ProbeFailed(
            B5ProbeOutcome::Timeout,
        )));
        assert!(!ui.get_device_unsupported());
        assert!(ui.get_device_status().contains("B5"));

        app.on_device_event(DeviceEvent::Disconnected(Problem::NotFound));
        assert!(!ui.get_device_unsupported());
        assert!(!ui.get_device_ready());
        assert!(!ui.get_device_status().contains("B5 0.7.3"));

        let mut newer = am8.clone();
        newer.b5 = Some([0, 7, 4]);
        newer.supported = true;
        app.on_device_event(DeviceEvent::Connected(newer));
        app.on_device_event(DeviceEvent::State(DeviceState::default()));
        assert_eq!(ui.get_firmware(), "B5 0.7.4");
        assert_eq!(ui.get_page(), 2);
        assert!(ui.get_device_ready() && ui.get_light_on());
        assert!(!ui.get_has_mute() && !ui.get_has_reset() && !ui.get_has_eq());
        app.on_device_event(DeviceEvent::Unsupported(am8));
        app.on_device_event(DeviceEvent::Connected(pro));
        assert!(!ui.get_device_unsupported());
        assert!(!ui.get_device_status().contains("B5 0.7.3"));
        assert!(!ui.get_device_ready());
        app.on_device_event(DeviceEvent::State(DeviceState { mic_mute: Some(true), ..Default::default() }));
        assert!(ui.get_device_ready());
        assert!(ui.get_has_mute());
        assert!(ui.get_mic_muted());
    }

    #[test]
    fn reset_from_custom_lighting_does_not_resend_old_builtin_effect() {
        let _guard = lock_ui_test();
        app_settings::READ_ONLY.store(true, Ordering::Relaxed);
        let ui = AppWindow::new().unwrap();
        let (writer, receiver) = mpsc::channel();
        let mut settings = AppSettings {
            last_model: "am8pro".into(),
            language: Language::English,
            ..Default::default()
        };
        settings.light_mut("am8pro").light_mode = 1;
        settings.light_mut("am8pro").builtin_pattern = 5;
        let app = Rc::new(App::new(&ui, writer, settings, LevelMonitor::spawn()).unwrap());
        app.show_profile(&ui, &PROFILES[0]);
        ui.set_device_ready(true);
        ui.set_light_on(true);
        ui.set_light_mode(1);
        ui.set_light_pattern_index(5);
        wire_settings(&ui, &app);
        wire_lighting(&ui, &app);

        ui.invoke_reset_confirmed();

        let sent: Vec<WriteCommand> = receiver.try_iter().collect();
        assert!(sent.iter().any(|cmd| matches!(cmd, WriteCommand::Reset)));
        assert!(
            !sent
                .iter()
                .any(|cmd| matches!(cmd, WriteCommand::Setting(Setting::LightPattern, _))),
            "factory reset must not re-send the previously saved built-in lighting pattern"
        );
        assert_eq!(ui.get_light_mode(), 0);
    }

    #[test]
    fn diagnostics_ui_and_technical_card_stay_english_even_in_russian_locale() {
        let _guard = lock_ui_test();
        app_settings::READ_ONLY.store(true, Ordering::Relaxed);
        let ui = AppWindow::new().unwrap();
        let (writer, receiver) = mpsc::channel();
        let settings = AppSettings {
            last_model: "am8".into(),
            language: Language::Russian,
            ..Default::default()
        };
        let app = Rc::new(App::new(&ui, writer, settings, LevelMonitor::spawn()).unwrap());
        app.apply_language(&ui);
        wire_diagnostics(&ui, &app);

        // Open Diagnostics without any connected device.
        ui.invoke_diag_open();
        assert_eq!(ui.get_page(), 4);
        assert!(ui.get_diag_running());
        let cmds: Vec<WriteCommand> = receiver.try_iter().collect();
        assert!(cmds.iter().any(|c| matches!(c, WriteCommand::RunDiagnostics { extended: false, .. })));

        // Both the diagnostics UI and the report stay in English.
        let report = diagnostics::collect_standard();
        let generation = app.diag_generation.get();
        app.apply_diagnostics_report(&ui, generation, Some(report));
        assert!(!ui.get_diag_running());
        assert_eq!(ui.get_diag_mode_label(), "Standard");
        assert!(ui.get_diag_report_text().as_str().is_ascii());
        assert!(ui.get_diag_system_summary().as_str().is_ascii());

        // Connected AM8 B5 0.7.3 technical card must stay English and never copy bcdDevice into firmware.
        let am8 = DeviceInfo {
            key: "am8".into(),
            product_id: 0xa010,
            profile: profile::by_id("am8").unwrap(),
            supported: false,
            b5: Some([0, 7, 3]),
            b5_outcome: B5ProbeOutcome::UnsupportedVersion {
                version: [0, 7, 3],
                build: [0; 6],
            },
        };
        app.on_device_event(DeviceEvent::Unsupported(am8));
        ui.invoke_tech_card_requested();
        assert!(ui.get_tech_card_open());
        assert_eq!(ui.get_tech_pid(), "A010");
        assert_eq!(ui.get_tech_firmware(), "B5 0.7.3");
        assert!(ui.get_tech_model().as_str().is_ascii());
        assert!(ui.get_tech_features().as_str().is_ascii());
    }

    #[test]
    fn update_event_populates_ui_and_skip_version_clears_badge() {
        let _guard = lock_ui_test();
        app_settings::READ_ONLY.store(true, Ordering::Relaxed);
        let ui = AppWindow::new().unwrap();
        let (writer, _) = mpsc::channel();
        let settings = AppSettings {
            language: Language::English,
            ..Default::default()
        };
        let app = Rc::new(App::new(&ui, writer, settings, LevelMonitor::spawn()).unwrap());
        app.apply_language(&ui);
        wire_updates(&ui, &app);

        let info = UpdateInfo {
            version: updater::SemVer { major: 0, minor: 3, patch: 7 },
            tag: "v0.3.7".to_owned(),
            release_url: RELEASES_PAGE_URL.to_owned(),
            notes: "New features".to_owned(),
            install_method: updater::InstallMethod::LinuxArch,
            asset: Some(updater::UpdateAsset {
                name: "fifine-lite-0.3.7-1-x86_64.pkg.tar.zst".to_owned(),
                download_url: "https://github.com/Holorigg/fifine-lite/releases/download/v0.3.7/fifine-lite-0.3.7-1-x86_64.pkg.tar.zst".to_owned(),
                size: 1000,
            }),
            checksum_asset: None,
        };
        app.on_update_event(
            &ui,
            UpdateUiEvent::CheckDone {
                manual: false,
                result: Ok(CheckOutcome::Available { info, etag: Some("\"e1\"".into()) }),
            },
        );
        assert!(ui.get_update_available());
        assert_eq!(ui.get_update_version(), "0.3.7");
        assert!(!ui.get_update_can_self_install());
        assert!(!ui.get_update_dialog_open());

        ui.invoke_update_skip_requested();
        assert!(!ui.get_update_available());
        assert_eq!(app.settings.borrow().skipped_version, "0.3.7");
    }
}
