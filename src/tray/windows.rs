//! Notification-area icon: click to open, menu to mute or quit.
use crate::AppWindow;
use super::{Action, dispatch};
use fifine_lite::i18n::tr;
use slint::Weak;
use tray_icon::{
    Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
};

pub struct Tray {
    icon: TrayIcon,
    open: MenuItem,
    mute: MenuItem,
    quit: MenuItem,
    mute_state: std::cell::Cell<Option<bool>>,
}
impl Tray {
    pub fn new(ui: Weak<AppWindow>) -> Result<Self, Box<dyn std::error::Error>> {
        let open = MenuItem::new("", true, None);
        let mute = MenuItem::new("", false, None);
        let quit = MenuItem::new("", true, None);
        let menu = Menu::new();
        menu.append_items(&[&open, &mute, &PredefinedMenuItem::separator(), &quit])?;

        let icon = TrayIconBuilder::new()
            .with_icon(Icon::from_resource(1, None)?)
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .build()?;

        let (open_id, mute_id, quit_id) = (open.id().clone(), mute.id().clone(), quit.id().clone());
        let menu_ui = ui.clone();
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            let action = if event.id == open_id {
                Action::Open
            } else if event.id == mute_id {
                Action::Mute
            } else if event.id == quit_id {
                Action::Quit
            } else {
                return;
            };
            dispatch(menu_ui.clone(), action);
        }));

        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                dispatch(ui.clone(), Action::Open);
            }
        }));

        let tray = Self { icon, open, mute, quit, mute_state: Default::default() };
        tray.retranslate();
        Ok(tray)
    }

    pub fn is_available(&self) -> bool {
        true
    }

    /// Puts the menu and tooltip into the current language.
    pub fn retranslate(&self) {
        self.open.set_text(tr("Open", "Открыть"));
        self.mute.set_text(tr("Mute / unmute microphone", "Вкл / выкл микрофон"));
        self.quit.set_text(tr("Quit", "Выход"));
        self.update_tooltip();
    }

    /// Swaps the tray icon and tooltip to match the microphone mute state.
    /// Resource 1 is the normal icon, resource 2 the muted one (see build.rs).
    pub fn set_mute_state(&self, mute: Option<bool>) {
        if self.mute_state.replace(mute) == mute {
            return;
        }
        self.mute.set_enabled(mute.is_some());
        if let Ok(icon) = Icon::from_resource(if mute == Some(true) { 2 } else { 1 }, None) {
            let _ = self.icon.set_icon(Some(icon));
        }
        self.update_tooltip();
    }

    fn update_tooltip(&self) {
        let text = match self.mute_state.get() {
            Some(true) => tr("FIFINE Lite — microphone muted", "FIFINE Lite — микрофон выключен"),
            Some(false) => tr("FIFINE Lite — microphone on", "FIFINE Lite — микрофон включён"),
            None => "FIFINE Lite",
        };
        let _ = self.icon.set_tooltip(Some(text));
    }
}
