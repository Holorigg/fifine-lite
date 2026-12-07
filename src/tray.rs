//! Platform tray icons and the window actions they expose.
use crate::AppWindow;
use slint::{ComponentHandle, Weak};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub use linux::Tray;
#[cfg(windows)]
pub use windows::Tray;

#[derive(Clone, Copy)]
enum Action {
    Open,
    Mute,
    Quit,
}

fn dispatch(ui: Weak<AppWindow>, action: Action) {
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = ui.upgrade() else { return };
        match action {
            Action::Open => show_window(&ui),
            Action::Mute if ui.get_device_ready() && ui.get_has_mute() => {
                let muted = !ui.get_mic_muted();
                ui.set_mic_muted(muted);
                ui.invoke_setting_changed("mic-mute".into(), i32::from(muted));
            }
            Action::Mute => {}
            Action::Quit => { let _ = slint::quit_event_loop(); }
        }
    });
}

pub fn show_window(ui: &AppWindow) {
    let _ = ui.show();
    ui.window().set_minimized(false);
    #[cfg(target_os = "linux")]
    {
        use slint::winit_030::WinitWindowAccessor;
        ui.window().with_winit_window(|window| window.focus_window());
    }
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        if let Ok(handle) = ui.window().window_handle().window_handle() {
            if let RawWindowHandle::Win32(win32) = handle.as_raw() {
                unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::SetForegroundWindow(win32.hwnd.get() as _);
                }
            }
        }
    }
}
