use crate::eq::{Presets, import_genie_json};
use crate::i18n::tr;
use crate::protocol::{EqChannel, EqPoint, eq_report};
use std::time::{Duration, Instant};

/// How long the UI waits for an alternating EQ channel report before showing a timeout
/// and allowing the user to retry reading.
pub const EQ_CHANNEL_TIMEOUT: Duration = Duration::from_secs(6);

fn out_of_range() -> String {
    tr("The value is outside the supported range", "Значение вне допустимого диапазона").to_owned()
}

fn no_point() -> &'static str {
    tr("No point is selected", "Точка не выбрана")
}

#[derive(Default)]
struct ChannelState {
    current: Vec<EqPoint>,
    template: Option<crate::genie2::Preset>,
    device_default: Option<Vec<EqPoint>>,
    preset_index: usize,
    base_preset_index: usize,
    custom: Option<Vec<EqPoint>>,
    waiting_since: Option<Instant>,
    timeout_notified: bool,
}

pub struct EqEditor {
    pub presets: Presets,
    channels: [ChannelState; 2],
    pub channel: EqChannel,
    pub selected: Option<usize>,
    pub locked: bool,
    pub generation: u64,
    pub device_key: String,
}

impl EqEditor {
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            presets: Presets::load_bundled()?,
            channels: [ChannelState::default(), ChannelState::default()],
            channel: EqChannel::Microphone,
            selected: None,
            locked: true,
            generation: 0,
            device_key: String::new(),
        })
    }

    fn index(channel: EqChannel) -> usize {
        match channel {
            EqChannel::Output => 0,
            EqChannel::Microphone => 1,
        }
    }

    fn active(&self) -> &ChannelState {
        &self.channels[Self::index(self.channel)]
    }
    fn active_mut(&mut self) -> &mut ChannelState {
        &mut self.channels[Self::index(self.channel)]
    }

    pub fn receive_device(&mut self, channel: EqChannel, points: Vec<EqPoint>) -> bool {
        let state = &mut self.channels[Self::index(channel)];
        state.waiting_since = None;
        state.timeout_notified = false;
        if state.device_default.is_none() {
            state.device_default = Some(points.clone());
            state.current = points;
            return channel == self.channel;
        }
        false
    }

    /// Starts (or keeps) the wait timer for `channel` if it has not been read yet.
    pub fn begin_waiting(&mut self, channel: EqChannel, now: Instant) {
        let state = &mut self.channels[Self::index(channel)];
        if state.device_default.is_none() && state.waiting_since.is_none() {
            state.waiting_since = Some(now);
            state.timeout_notified = false;
        }
    }

    /// True if the active channel is still waiting past [`EQ_CHANNEL_TIMEOUT`].
    pub fn channel_timed_out(&self, now: Instant) -> bool {
        let state = self.active();
        state.device_default.is_none()
            && state
                .waiting_since
                .is_some_and(|since| now.saturating_duration_since(since) >= EQ_CHANNEL_TIMEOUT)
    }

    /// Returns `true` once per timeout episode so the UI does not spam the status banner.
    pub fn take_timeout_notification(&mut self, now: Instant) -> bool {
        if !self.channel_timed_out(now) {
            return false;
        }
        let state = self.active_mut();
        if state.timeout_notified {
            return false;
        }
        state.timeout_notified = true;
        true
    }

    /// Resets the wait state for the active channel so the user can retry reading it.
    pub fn retry_active_channel(&mut self, now: Instant) {
        let state = self.active_mut();
        if state.device_default.is_none() {
            state.waiting_since = Some(now);
            state.timeout_notified = false;
        }
    }

    /// Forgets what was read from the microphone, so the next state report is taken as
    /// the new starting point (after a factory reset or a reconnect).
    pub fn forget_device(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.channels = [ChannelState::default(), ChannelState::default()];
        self.selected = None;
    }

    pub fn loaded(&self) -> bool {
        self.active().device_default.is_some()
    }
    pub fn points(&self) -> &[EqPoint] {
        &self.active().current
    }
    pub fn preset_index(&self) -> usize {
        self.active().preset_index
    }
    pub fn selected_point(&self) -> Option<&EqPoint> {
        self.selected.and_then(|index| self.points().get(index))
    }

    pub fn choose_channel(&mut self, channel: EqChannel) {
        self.channel = channel;
        self.selected = None;
    }

    pub fn choose_preset(&mut self, index: usize) -> Result<(), String> {
        let custom = self.presets.custom_index(self.channel);
        let points = if index == 0 {
            self.active()
                .device_default
                .clone()
                .ok_or(tr("The microphone's own EQ has not been read yet", "Эквалайзер микрофона ещё не прочитан"))?
        } else if index == custom {
            self.active()
                .custom
                .clone()
                .ok_or(tr("Change a point first: there is no custom curve yet", "Сначала измените одну из точек: своей кривой пока нет"))?
        } else {
            self.presets.points(self.channel, index)?
        };
        eq_report(self.channel, &points).map_err(|_| out_of_range())?;
        let state = self.active_mut();
        state.current = points;
        state.preset_index = index;
        if index != custom {
            state.base_preset_index = index;
        }
        self.selected = None;
        Ok(())
    }

    pub fn reset_preset(&mut self) -> Result<(), String> {
        let index = self.active().base_preset_index;
        self.choose_preset(index)?;
        Ok(())
    }

    fn edit(&mut self, update: impl FnOnce(&mut Vec<EqPoint>)) -> Result<(), String> {
        if self.locked {
            return Err(tr("Unlock the equalizer first", "Сначала снимите блокировку эквалайзера").to_owned());
        }
        let mut next = self.points().to_vec();
        update(&mut next);
        eq_report(self.channel, &next).map_err(|_| out_of_range())?;
        let custom = self.presets.custom_index(self.channel);
        let state = self.active_mut();
        state.custom = Some(next.clone());
        state.current = next;
        state.preset_index = custom;
        Ok(())
    }

    pub fn edit_frequency(&mut self, frequency: u16) -> Result<(), String> {
        let index = self.selected.ok_or(no_point())?;
        self.edit(|points| points[index].frequency_hz = frequency)
    }

    pub fn edit_q(&mut self, q: f32) -> Result<(), String> {
        let index = self.selected.ok_or(no_point())?;
        self.edit(|points| points[index].q = q)
    }

    pub fn edit_gain(&mut self, gain: f32) -> Result<(), String> {
        let index = self.selected.ok_or(no_point())?;
        self.edit(|points| points[index].gain_db = gain)
    }

    pub fn edit_filter(&mut self, filter_type: u16) -> Result<(), String> {
        let index = self.selected.ok_or(no_point())?;
        self.edit(|points| points[index].filter_type = filter_type)
    }

    pub fn move_selected(&mut self, frequency: u16, gain: f32) -> Result<(), String> {
        let index = self.selected.ok_or(no_point())?;
        self.edit(|points| {
            points[index].frequency_hz = frequency;
            points[index].gain_db = gain;
        })
    }

    pub fn add_band(&mut self) -> Result<(), String> {
        if self.points().len() >= 10 {
            return Err(tr("The equalizer has at most 10 points", "В эквалайзере не больше 10 точек").to_owned());
        }
        let next_index = self.points().len();
        self.edit(|points| {
            points.push(EqPoint {
                filter_type: 0,
                frequency_hz: 1000,
                q: 0.707,
                gain_db: 0.0,
            })
        })?;
        self.selected = Some(next_index);
        Ok(())
    }

    pub fn remove_selected(&mut self) -> Result<(), String> {
        let index = self.selected.ok_or(no_point())?;
        self.edit(|points| {
            points.remove(index);
        })?;
        self.selected = None;
        Ok(())
    }

    pub fn export_genie2(&self) -> Result<String, String> {
        let template = (self.preset_index() == self.presets.custom_index(self.channel))
            .then(|| self.active().template.as_ref())
            .flatten();
        crate::genie2::export(self.points(), self.channel, template)
    }

    pub fn import(&mut self, json: &str) -> Result<(), String> {
        let template = if json.trim_start().starts_with('{') {
            let preset = crate::genie2::Preset::parse(json)?;
            if preset.channel() != self.channel {
                return Err(match preset.channel() {
                    EqChannel::Microphone => tr(
                        "Select the microphone channel before importing",
                        "Перед импортом выберите канал микрофона",
                    ),
                    EqChannel::Output => tr(
                        "Select the headphone channel before importing",
                        "Перед импортом выберите канал наушников",
                    ),
                }
                .into());
            }
            Some(preset)
        } else {
            None
        };
        let points = match &template {
            Some(p) => p.points()?,
            None => import_genie_json(json)?,
        };
        self.edit(|current| *current = points)?;
        self.active_mut().template = template;
        self.selected = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receiving_both_channels_preserves_their_own_defaults() {
        let mut editor = EqEditor::new().unwrap();
        let output = vec![EqPoint {
            filter_type: 0,
            frequency_hz: 100,
            q: 0.707,
            gain_db: 1.0,
        }];
        let mic = vec![EqPoint {
            filter_type: 0,
            frequency_hz: 200,
            q: 0.707,
            gain_db: 2.0,
        }];
        editor.receive_device(EqChannel::Output, output.clone());
        editor.receive_device(EqChannel::Microphone, mic.clone());
        editor.choose_channel(EqChannel::Microphone);
        assert_eq!(editor.points(), mic);
        editor.choose_channel(EqChannel::Output);
        assert_eq!(editor.points(), output);
    }

    #[test]
    fn second_channel_eq_times_out_and_allows_retry() {
        let mut editor = EqEditor::new().unwrap();
        let t0 = Instant::now();
        editor.receive_device(EqChannel::Microphone, Vec::new());
        editor.choose_channel(EqChannel::Output);
        editor.begin_waiting(EqChannel::Output, t0);

        assert!(!editor.loaded());
        assert!(!editor.channel_timed_out(t0 + Duration::from_secs(5)));
        assert!(editor.channel_timed_out(t0 + EQ_CHANNEL_TIMEOUT));
        assert!(editor.take_timeout_notification(t0 + EQ_CHANNEL_TIMEOUT));
        // Second call during the same timeout episode does not repeat the notification.
        assert!(!editor.take_timeout_notification(t0 + EQ_CHANNEL_TIMEOUT + Duration::from_secs(1)));

        // Retrying restarts the timer cleanly.
        let t1 = t0 + EQ_CHANNEL_TIMEOUT + Duration::from_secs(2);
        editor.retry_active_channel(t1);
        assert!(!editor.channel_timed_out(t1 + Duration::from_secs(1)));
        assert!(editor.take_timeout_notification(t1 + EQ_CHANNEL_TIMEOUT));

        // Receiving the channel clears the timeout state.
        editor.receive_device(EqChannel::Output, Vec::new());
        assert!(editor.loaded());
        assert!(!editor.channel_timed_out(t1 + EQ_CHANNEL_TIMEOUT + Duration::from_secs(10)));
    }
}
