//! Both transports expose HIDAPI's convention: byte 0 holds the report ID.
use hidapi::{HidDevice, HidResult};

pub(crate) enum Transport {
    Hid(HidDevice),
    #[cfg(target_os = "linux")]
    Usb(crate::am8_usb::Control),
}

impl Transport {
    pub fn send_output_report(&self, data: &[u8]) -> HidResult<()> {
        match self {
            Self::Hid(hid) => hid.send_output_report(data),
            #[cfg(target_os = "linux")]
            Self::Usb(control) => Ok(control.send(data)?),
        }
    }

    pub fn get_input_report(&self, data: &mut [u8]) -> HidResult<usize> {
        match self {
            Self::Hid(hid) => hid.get_input_report(data),
            #[cfg(target_os = "linux")]
            Self::Usb(control) => Ok(control.receive(data)?),
        }
    }

    pub fn write(&self, data: &[u8]) -> HidResult<usize> {
        match self {
            Self::Hid(hid) => hid.write(data),
            #[cfg(target_os = "linux")]
            Self::Usb(_) => Err(std::io::Error::from(std::io::ErrorKind::Unsupported).into()),
        }
    }

    pub fn read_timeout(&self, buf: &mut [u8], ms: i32) -> HidResult<usize> {
        match self {
            Self::Hid(hid) => hid.read_timeout(buf, ms),
            #[cfg(target_os = "linux")]
            Self::Usb(_) => Ok(0), // MI_04 has no interrupt endpoint.
        }
    }
}
