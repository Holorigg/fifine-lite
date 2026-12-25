//! One running copy per user session. A second launch signals the first one to show
//! its window (or execute a lightweight CLI control command) and then exits.

/// Action forwarded from a second launch (or CLI invocation) to the running instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstanceCommand {
    Show,
    ToggleMute,
    Mute,
    Unmute,
    ToggleLight,
}

impl InstanceCommand {
    /// Parses CLI control flags from process arguments (`--toggle-mute`, `--mute`,
    /// `--unmute`, `--light-toggle`). Returns `None` for normal GUI launches.
    pub fn from_args(args: impl IntoIterator<Item = String>) -> Option<Self> {
        for arg in args.into_iter().skip(1) {
            match arg.as_str() {
                "--toggle-mute" => return Some(InstanceCommand::ToggleMute),
                "--mute" => return Some(InstanceCommand::Mute),
                "--unmute" => return Some(InstanceCommand::Unmute),
                "--light-toggle" => return Some(InstanceCommand::ToggleLight),
                _ => {}
            }
        }
        None
    }

    #[cfg(target_os = "linux")]
    fn to_byte(self) -> u8 {
        match self {
            InstanceCommand::Show => 1,
            InstanceCommand::ToggleMute => 2,
            InstanceCommand::Mute => 3,
            InstanceCommand::Unmute => 4,
            InstanceCommand::ToggleLight => 5,
        }
    }

    #[cfg(target_os = "linux")]
    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(InstanceCommand::Show),
            2 => Some(InstanceCommand::ToggleMute),
            3 => Some(InstanceCommand::Mute),
            4 => Some(InstanceCommand::Unmute),
            5 => Some(InstanceCommand::ToggleLight),
            _ => None,
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::InstanceCommand;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, CreateMutexW, SetEvent, WaitForSingleObject,
    };

    const EVENT_NAMES: [(InstanceCommand, &str); 5] = [
        (InstanceCommand::Show, "Local\\fifine-lite-show"),
        (InstanceCommand::ToggleMute, "Local\\fifine-lite-toggle-mute"),
        (InstanceCommand::Mute, "Local\\fifine-lite-mute"),
        (InstanceCommand::Unmute, "Local\\fifine-lite-unmute"),
        (InstanceCommand::ToggleLight, "Local\\fifine-lite-toggle-light"),
    ];

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub struct Instance {
        mutex: HANDLE,
        events: [(InstanceCommand, HANDLE); 5],
    }

    // The handles are only used from the UI thread, but Windows handles are thread-agnostic.
    unsafe impl Send for Instance {}

    impl Instance {
        /// Sends a CLI command to an already-running instance without starting a new window.
        /// Returns `true` if a running instance existed and was signaled.
        pub fn send_to_running(command: InstanceCommand) -> bool {
            unsafe {
                let mutex =
                    CreateMutexW(std::ptr::null(), 0, wide("Local\\fifine-lite-instance").as_ptr());
                let already = GetLastError() == ERROR_ALREADY_EXISTS;
                if already {
                    if let Some((_, name)) = EVENT_NAMES.iter().find(|(cmd, _)| *cmd == command) {
                        let event =
                            CreateEventW(std::ptr::null(), 0, 0, wide(name).as_ptr());
                        if !event.is_null() {
                            SetEvent(event);
                            CloseHandle(event);
                        }
                    }
                }
                if !mutex.is_null() {
                    CloseHandle(mutex);
                }
                already
            }
        }

        /// Returns `None` when another copy is already running (after asking it to show itself).
        pub fn acquire() -> Option<Self> {
            unsafe {
                let mutex =
                    CreateMutexW(std::ptr::null(), 0, wide("Local\\fifine-lite-instance").as_ptr());
                let already = GetLastError() == ERROR_ALREADY_EXISTS;
                if already {
                    let show_event = CreateEventW(
                        std::ptr::null(),
                        0,
                        0,
                        wide("Local\\fifine-lite-show").as_ptr(),
                    );
                    if !show_event.is_null() {
                        SetEvent(show_event);
                        CloseHandle(show_event);
                    }
                    if !mutex.is_null() {
                        CloseHandle(mutex);
                    }
                    return None;
                }
                let events = EVENT_NAMES.map(|(cmd, name)| {
                    let handle = CreateEventW(std::ptr::null(), 0, 0, wide(name).as_ptr());
                    (cmd, handle)
                });
                Some(Self { mutex, events })
            }
        }

        /// Drains any pending commands signaled by a second launch or CLI invocation.
        pub fn poll_commands(&self) -> Vec<InstanceCommand> {
            let mut out = Vec::new();
            for &(cmd, handle) in &self.events {
                if !handle.is_null() && unsafe { WaitForSingleObject(handle, 0) } == WAIT_OBJECT_0 {
                    out.push(cmd);
                }
            }
            out
        }
    }

    impl Drop for Instance {
        fn drop(&mut self) {
            unsafe {
                for (_, handle) in self.events {
                    if !handle.is_null() {
                        CloseHandle(handle);
                    }
                }
                if !self.mutex.is_null() {
                    CloseHandle(self.mutex);
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::InstanceCommand;
    use std::{
        fs::{File, OpenOptions, TryLockError},
        os::unix::net::UnixDatagram,
        path::PathBuf,
        time::Duration,
    };

    pub struct Instance {
        _lock: Option<File>,
        socket: Option<UnixDatagram>,
    }

    fn send_datagram(socket: &std::path::Path, command: InstanceCommand) -> bool {
        let Ok(sender) = UnixDatagram::unbound() else {
            return false;
        };
        let _ = sender.set_nonblocking(true);
        let payload = [command.to_byte()];
        for _ in 0..5 {
            if sender.send_to(&payload, socket).is_ok() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        false
    }

    impl Instance {
        pub fn send_to_running(command: InstanceCommand) -> bool {
            let Some(directory) = std::env::var_os("XDG_RUNTIME_DIR")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
            else {
                return false;
            };
            send_datagram(&directory.join("fifine-lite.sock"), command)
        }

        pub fn acquire() -> Option<Self> {
            let Some(directory) = std::env::var_os("XDG_RUNTIME_DIR")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
            else {
                return Some(Self { _lock: None, socket: None });
            };
            let socket = directory.join("fifine-lite.sock");
            let lock = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(directory.join("fifine-lite.lock"));
            let lock = match lock {
                Ok(lock) => lock,
                Err(_) => return Some(Self { _lock: None, socket: None }),
            };
            match lock.try_lock() {
                Ok(()) => {
                    // The lock excludes a running copy, so a socket left by a crash is stale.
                    let _ = std::fs::remove_file(&socket);
                    let socket = UnixDatagram::bind(socket)
                        .and_then(|socket| {
                            socket.set_nonblocking(true)?;
                            Ok(socket)
                        })
                        .ok();
                    Some(Self { _lock: Some(lock), socket })
                }
                Err(TryLockError::WouldBlock) => {
                    send_datagram(&socket, InstanceCommand::Show);
                    None
                }
                Err(_) => Some(Self { _lock: None, socket: None }),
            }
        }

        pub fn poll_commands(&self) -> Vec<InstanceCommand> {
            let Some(socket) = &self.socket else {
                return Vec::new();
            };
            let mut request = [0u8; 1];
            let mut commands = Vec::new();
            while socket.recv(&mut request).is_ok() {
                if let Some(cmd) = InstanceCommand::from_byte(request[0]) {
                    commands.push(cmd);
                }
            }
            commands
        }
    }
}

pub use imp::Instance;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cli_control_flags() {
        assert_eq!(InstanceCommand::from_args(["fifine-lite".into()]), None);
        assert_eq!(
            InstanceCommand::from_args(["fifine-lite".into(), "--toggle-mute".into()]),
            Some(InstanceCommand::ToggleMute)
        );
        assert_eq!(
            InstanceCommand::from_args(["fifine-lite".into(), "--mute".into()]),
            Some(InstanceCommand::Mute)
        );
        assert_eq!(
            InstanceCommand::from_args(["fifine-lite".into(), "--unmute".into()]),
            Some(InstanceCommand::Unmute)
        );
        assert_eq!(
            InstanceCommand::from_args(["fifine-lite".into(), "--light-toggle".into()]),
            Some(InstanceCommand::ToggleLight)
        );
    }
}
