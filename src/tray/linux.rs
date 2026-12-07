use super::{Action, dispatch};
use crate::AppWindow;
use fifine_lite::i18n::tr;
use ksni::blocking::{Handle, TrayMethods};
use ksni::menu::{MenuItem, StandardItem};
use ksni::{Icon, OfflineReason, ToolTip};
use slint::Weak;
use std::cell::Cell;
use std::sync::{
    Arc, LazyLock,
    atomic::{AtomicBool, Ordering},
};

fn icon(bytes: &[u8], format: image::ImageFormat) -> Icon {
    let pixels = image::load_from_memory_with_format(bytes, format)
        .expect("bundled tray icon")
        .resize_exact(32, 32, image::imageops::FilterType::Lanczos3)
        .into_rgba8();
    let mut data = pixels.into_raw();
    for pixel in data.chunks_exact_mut(4) {
        pixel.rotate_right(1); // RGBA to ARGB
    }
    Icon { width: 32, height: 32, data }
}

static NORMAL_ICON: LazyLock<Icon> =
    LazyLock::new(|| icon(include_bytes!("../../ui/images/app-icon.png"), image::ImageFormat::Png));
static MUTED_ICON: LazyLock<Icon> =
    LazyLock::new(|| icon(include_bytes!("../../ui/images/app-muted.ico"), image::ImageFormat::Ico));

struct TrayItem {
    ui: Weak<AppWindow>,
    online: Arc<AtomicBool>,
    mute: Option<bool>,
}

impl ksni::Tray for TrayItem {
    fn id(&self) -> String {
        "fifine-lite".into()
    }

    fn title(&self) -> String {
        "FIFINE Lite".into()
    }

    fn activate(&mut self, _: i32, _: i32) {
        dispatch(self.ui.clone(), Action::Open);
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        vec![if self.mute == Some(true) { MUTED_ICON.clone() } else { NORMAL_ICON.clone() }]
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            title: "FIFINE Lite".into(),
            description: match self.mute {
                Some(true) => tr("Microphone muted", "Микрофон выключен"),
                Some(false) => tr("Microphone on", "Микрофон включён"),
                None => "",
            }.into(),
            ..Default::default()
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let item = |label: &str, action| StandardItem {
            label: label.into(),
            activate: Box::new(move |tray: &mut Self| dispatch(tray.ui.clone(), action)),
            ..Default::default()
        }.into();

        let mut menu = vec![item(tr("Open", "Открыть"), Action::Open)];
        if self.mute.is_some() {
            menu.push(item(tr("Mute / unmute microphone", "Вкл / выкл микрофон"), Action::Mute));
        }
        menu.push(MenuItem::Separator);
        menu.push(item(tr("Quit", "Выход"), Action::Quit));
        menu
    }

    fn watcher_online(&self) {
        self.online.store(true, Ordering::Relaxed);
    }

    fn watcher_offline(&self, _: OfflineReason) -> bool {
        self.online.store(false, Ordering::Relaxed);
        true
    }
}

pub struct Tray {
    handle: Handle<TrayItem>,
    online: Arc<AtomicBool>,
    mute: Cell<Option<bool>>,
}

impl Tray {
    pub fn new(ui: Weak<AppWindow>) -> Result<Self, Box<dyn std::error::Error>> {
        let online = Arc::new(AtomicBool::new(true));
        let handle = TrayItem { ui, online: online.clone(), mute: None }.spawn()?;
        Ok(Self { handle, online, mute: Cell::new(None) })
    }

    pub fn is_available(&self) -> bool {
        self.online.load(Ordering::Relaxed) && !self.handle.is_closed()
    }

    pub fn retranslate(&self) {
        self.handle.update(|_| {});
    }

    pub fn set_mute_state(&self, mute: Option<bool>) {
        if self.mute.replace(mute) != mute {
            self.handle.update(|item| item.mute = mute);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ksni::Tray as _;

    #[test]
    fn menu_and_icon_follow_mute_availability() {
        let mut item = TrayItem { ui: Weak::default(), online: Arc::default(), mute: None };
        for mute in [None, Some(true), None, Some(false), None] {
            item.mute = mute;
            let tooltip = item.tool_tip();
            let expected_icon = if mute == Some(true) { &*MUTED_ICON } else { &*NORMAL_ICON };
            assert_eq!(item.icon_pixmap()[0].data, expected_icon.data);
            assert_eq!(tooltip.title, "FIFINE Lite");
            assert_eq!(tooltip.description.is_empty(), mute.is_none());
            assert_eq!(item.menu().len(), if mute.is_some() { 4 } else { 3 });
        }
    }
}
