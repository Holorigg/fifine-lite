//! One running copy per user session. A second launch signals the first one to show
//! its window and then exits.
#[cfg(windows)]
mod imp {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{CreateEventW, CreateMutexW, SetEvent, WaitForSingleObject};

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub struct Instance {
        mutex: HANDLE,
        show_event: HANDLE,
    }

    // The handles are only used from the UI thread, but Windows handles are thread-agnostic.
    unsafe impl Send for Instance {}

    impl Instance {
        /// Returns `None` when another copy is already running (after asking it to show itself).
        pub fn acquire() -> Option<Self> {
            unsafe {
                let mutex = CreateMutexW(std::ptr::null(), 0, wide("Local\\fifine-lite-instance").as_ptr());
                let already = GetLastError() == ERROR_ALREADY_EXISTS;
                // Auto-reset event the running copy polls.
                let show_event = CreateEventW(std::ptr::null(), 0, 0, wide("Local\\fifine-lite-show").as_ptr());
                if already {
                    if !show_event.is_null() {
                        SetEvent(show_event);
                        CloseHandle(show_event);
                    }
                    if !mutex.is_null() {
                        CloseHandle(mutex);
                    }
                    return None;
                }
                Some(Self { mutex, show_event })
            }
        }

        /// True once per request from a second launch.
        pub fn show_requested(&self) -> bool {
            !self.show_event.is_null() && unsafe { WaitForSingleObject(self.show_event, 0) } == WAIT_OBJECT_0
        }
    }

    impl Drop for Instance {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.show_event);
                CloseHandle(self.mutex);
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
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

    impl Instance {
        pub fn acquire() -> Option<Self> {
            let Some(directory) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|path| path.is_absolute())
            else {
                return Some(Self { _lock: None, socket: None });
            };
            let socket = directory.join("fifine-lite.sock");
            let lock = OpenOptions::new().write(true).create(true).truncate(false)
                .open(directory.join("fifine-lite.lock"));
            let lock = match lock {
                Ok(lock) => lock,
                Err(_) => return Some(Self { _lock: None, socket: None }),
            };
            match lock.try_lock() {
                Ok(()) => {
                    // The lock excludes a running copy, so a socket left by a crash is stale.
                    let _ = std::fs::remove_file(&socket);
                    let socket = UnixDatagram::bind(socket).and_then(|socket| {
                        socket.set_nonblocking(true)?;
                        Ok(socket)
                    }).ok();
                    Some(Self { _lock: Some(lock), socket })
                }
                Err(TryLockError::WouldBlock) => {
                    if let Ok(sender) = UnixDatagram::unbound() {
                        let _ = sender.set_nonblocking(true);
                        for _ in 0..5 {
                            if sender.send_to(&[1], &socket).is_ok() { break; }
                            std::thread::sleep(Duration::from_millis(40));
                        }
                    }
                    None
                }
                Err(_) => Some(Self { _lock: None, socket: None }),
            }
        }

        pub fn show_requested(&self) -> bool {
            let Some(socket) = &self.socket else { return false };
            let mut request = [0];
            let mut received = false;
            while socket.recv(&mut request).is_ok() {
                received = true;
            }
            received
        }
    }
}

pub use imp::Instance;
