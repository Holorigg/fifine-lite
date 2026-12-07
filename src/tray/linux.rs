use super::{Action, dispatch};
use crate::AppWindow;
use fifine_lite::i18n::tr;
use ksni::blocking::{Handle, TrayMethods};
use ksni::menu::{MenuItem, StandardItem};
use ksni::{Icon, OfflineReason, ToolTip};
use slint::Weak;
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
    muted: bool,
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
        vec![if self.muted { MUTED_ICON.clone() } else { NORMAL_ICON.clone() }]
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            title: "FIFINE Lite".into(),
            description: if self.muted {
                tr("Microphone muted", "Микрофон выключен")
            } else {
                tr("Microphone on", "Микрофон включён")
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

        vec![
            item(tr("Open", "Открыть"), Action::Open),
            item(tr("Mute / unmute microphone", "Вкл / выкл микрофон"), Action::Mute),
            MenuItem::Separator,
            item(tr("Quit", "Выход"), Action::Quit),
        ]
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
}

impl Tray {
    pub fn new(ui: Weak<AppWindow>) -> Result<Self, Box<dyn std::error::Error>> {
        let online = Arc::new(AtomicBool::new(true));
        let handle = TrayItem { ui, online: online.clone(), muted: false }.spawn()?;
        Ok(Self { handle, online })
    }

    pub fn is_available(&self) -> bool {
        self.online.load(Ordering::Relaxed) && !self.handle.is_closed()
    }

    pub fn retranslate(&self) {
        self.handle.update(|_| {});
    }

    pub fn set_muted(&self, muted: bool) {
        self.handle.update(|item| item.muted = muted);
    }
}
