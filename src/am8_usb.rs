//! AM8 A010 on Linux. A zero-endpoint HID interface may have no hidraw node.
//! Claim only MI_04, never detach a kernel driver. Close releases the claim.
use std::{
    fs, io,
    path::{Path, PathBuf},
};

#[cfg(test)]
const REPORT: [u8; 36] = [
    0x06, 0x00, 0xff, 0x0a, 0xaa, 0x55, 0xa1, 0x01, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x96, 0x00, 0x01, 0x09,
    0x01, 0x81, 0x02, 0x96, 0x00, 0x01, 0x09, 0x01, 0x91, 0x02, 0x95, 0x08, 0x09, 0x01, 0xb1, 0x02, 0xc0,
];

#[derive(Debug, PartialEq)]
pub(crate) struct Candidate {
    pub name: String,
    pub node: PathBuf,
    dev: String,
}

fn number(dir: &Path, key: &str, radix: u32) -> Option<u16> {
    u16::from_str_radix(fs::read_to_string(dir.join(key)).ok()?.trim(), radix).ok()
}

#[cfg(target_os = "linux")]
fn inspect(root: &Path, iface: &Path, dev_root: &Path) -> Option<Candidate> {
    let name = iface.file_name()?.to_str()?.split_once(':')?.0;
    inspect_named(root, iface, dev_root, name)
}
fn inspect_named(root: &Path, iface: &Path, dev_root: &Path, name: &str) -> Option<Candidate> {
    let device = root.join(name);
    if number(iface, "bInterfaceNumber", 16) != Some(4)
        || number(iface, "bInterfaceClass", 16) != Some(3)
        || number(iface, "bNumEndpoints", 16) != Some(0)
        || number(&device, "idVendor", 16) != Some(0x3142)
        || number(&device, "idProduct", 16) != Some(0xa010)
    {
        return None;
    }
    match fs::read_link(iface.join("driver")) {
        Ok(path) if path.file_name()?.to_str()? == "usbfs" => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        _ => return None,
    }
    let bus = number(&device, "busnum", 10)?;
    let address = number(&device, "devnum", 10)?;
    let dev = fs::read_to_string(device.join("dev")).ok()?.trim().to_owned();
    if !dev.starts_with("189:") || bus == 0 || !(1..=127).contains(&address) {
        return None;
    }
    Some(Candidate {
        name: name.into(),
        node: dev_root.join(format!("{bus:03}/{address:03}")),
        dev,
    })
}

fn payload(report: &[u8]) -> io::Result<[u8; 256]> {
    if report.len() != 257 || report[0] != 0 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(report[1..].try_into().unwrap())
}

fn check_report(actual: &[u8]) -> io::Result<()> {
    // Compare the HID contract, not vendor-specific padding or logical limits.
    let collections = crate::diagnostics::devices::parse_hid_report_descriptor(actual);
    if collections.len() == 1 {
        let c = &collections[0];
        let r = &c.report_lengths;
        if (c.usage_page, c.usage) == (0xff00, 0x55aa)
            && r.input == Some(256)
            && r.output == Some(256)
            && r.report_ids == crate::diagnostics::ReportIdInfo::None
        {
            return Ok(());
        }
    }
    Err(io::ErrorKind::InvalidData.into())
}

#[cfg(target_os = "linux")]
pub(crate) use native::{Control, discover};

#[cfg(target_os = "linux")]
mod native {
    use super::*;
    use std::{
        fs::{File, OpenOptions},
        os::{
            fd::AsRawFd,
            unix::fs::{FileExt, FileTypeExt, MetadataExt, OpenOptionsExt},
        },
    };
    pub(crate) fn discover() -> Vec<Candidate> {
        let root = Path::new("/sys/bus/usb/devices");
        let mut found: Vec<_> = fs::read_dir(root)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| inspect(root, &entry.path(), Path::new("/dev/bus/usb")))
            .collect();
        found.sort_by(|x, y| x.name.cmp(&y.name));
        found
    }

    // linux/usbdevice_fs.h. Use the architecture-specific ioctl encoding.
    #[repr(C)]
    struct Transfer {
        kind: u8,
        request: u8,
        value: u16,
        index: u16,
        len: u16,
        timeout_ms: u32,
        data: *mut libc::c_void,
    }
    const CLAIM: libc::Ioctl = libc::_IOR::<u32>(b'U' as u32, 15);
    const CONTROL: libc::Ioctl = libc::_IOWR::<Transfer>(b'U' as u32, 0);
    pub(crate) struct Control(File);
    impl Control {
        pub fn open(unit: &Candidate) -> io::Result<Self> {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&unit.node)?;
            let meta = file.metadata()?;
            if !meta.file_type().is_char_device()
                || format!("{}:{}", libc::major(meta.rdev()), libc::minor(meta.rdev())) != unit.dev
                || !discover().contains(unit)
            {
                return Err(io::ErrorKind::NotFound.into());
            }
            let mut desc = [0u8; 18];
            file.read_exact_at(&mut desc, 0)?;
            if desc[..2] != [18, 1] || desc[8..12] != [0x42, 0x31, 0x10, 0xa0] {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let mut iface = 4u32;
            // SAFETY: fd owns a live usbfs file and the kernel reads one u32 synchronously.
            if unsafe { libc::ioctl(file.as_raw_fd(), CLAIM, &mut iface) } < 0 {
                return Err(io::Error::last_os_error());
            }
            let control = Self(file);
            let mut report = [0; 4096];
            let n = control.transfer(0x81, 6, 0x2200, &mut report)?;
            check_report(&report[..n])?;
            Ok(control)
        }

        fn transfer(&self, kind: u8, request: u8, value: u16, data: &mut [u8]) -> io::Result<usize> {
            let mut t = Transfer {
                kind,
                request,
                value,
                index: 4,
                len: data.len() as u16,
                timeout_ms: 500,
                data: data.as_mut_ptr().cast(),
            };
            // SAFETY: Transfer has the kernel ABI. The buffer is uniquely borrowed for this
            // synchronous ioctl, has exactly len bytes, and never exceeds 4096 bytes.
            let n = unsafe { libc::ioctl(self.0.as_raw_fd(), CONTROL, &mut t) };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            if n as usize > data.len() || (kind == 0x21 && n as usize != data.len()) {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            Ok(n as usize)
        }

        pub fn send(&self, report: &[u8]) -> io::Result<()> {
            self.transfer(0x21, 9, 0x0200, &mut payload(report)?).map(|_| ())
        }
        pub fn receive(&self, report: &mut [u8]) -> io::Result<usize> {
            if report.len() != 257 || report[0] != 0 {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            self.transfer(0xa1, 1, 0x0100, &mut report[1..]).map(|n| n + 1)
        }
    }

    #[cfg(target_arch = "x86_64")]
    const _: () = {
        assert!(CONTROL == 0xC0185500);
        assert!(CLAIM == 0x8004550F);
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn usbfs_only_accepts_the_unbound_am8_control_layout() {
        let root = std::env::temp_dir().join(format!(
            "fifine-sysfs-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let dev = root.join("1-4");
        fs::create_dir_all(&dev).unwrap();
        for (f, v) in [
            ("idVendor", "3142"),
            ("idProduct", "A010"),
            ("busnum", "1"),
            ("devnum", "17"),
            ("dev", "189:16"),
        ] {
            fs::write(dev.join(f), v).unwrap();
        }
        let iface = root.join("1-4_1.4");
        fs::create_dir_all(&iface).unwrap();
        for (f, v) in [
            ("bInterfaceNumber", "04"),
            ("bInterfaceClass", "03"),
            ("bNumEndpoints", "00"),
        ] {
            fs::write(iface.join(f), v).unwrap();
        }
        let get = || inspect_named(&root, &iface, &root, "1-4");
        assert_eq!(get().unwrap().node, root.join("001/017"));
        for (file, value, orig) in [
            (dev.join("idProduct"), "01a9", "a010"),
            (iface.join("bNumEndpoints"), "01", "00"),
            (iface.join("bInterfaceNumber"), "03", "04"),
            (iface.join("bInterfaceClass"), "01", "03"),
        ] {
            fs::write(&file, value).unwrap();
            assert!(get().is_none());
            fs::write(file, orig).unwrap();
        }
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn usbfs_rejects_nonstandard_reports_and_strips_only_implicit_id() {
        let mut raw = [0; 257];
        raw[1] = 0xa5;
        assert_eq!(payload(&raw).unwrap()[0], 0xa5);
        assert!(payload(&raw[..256]).is_err());
        raw[0] = 1;
        assert!(payload(&raw).is_err());
        assert!(check_report(&REPORT).is_ok());
        let mut other = REPORT;
        other[11] = 127;
        assert!(check_report(&other).is_ok());
        other[4] ^= 1;
        assert!(check_report(&other).is_err());
    }
}
