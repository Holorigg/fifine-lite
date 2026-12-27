//! Windows system diagnostics adapter: OS version, SetupAPI/CfgMgr32 USB device tree
//! (independent of HID presence), and metadata-only HID capability inspection.
use crate::diagnostics::privacy::sanitize_usb_string;

/// Parsed VID, PID, USB release (`REV_xxxx`), and interface (`MI_xx`) from Windows PnP IDs.
/// Raw instance IDs and serial segments are never retained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WindowsPnpIds {
    pub vendor_id: Option<u16>,
    pub product_id: Option<u16>,
    pub bcd_device: Option<u16>,
    pub interface_number: Option<i32>,
}

/// Parses `VID_xxxx`, `PID_xxxx`, `REV_xxxx`, and `MI_xx` from a Windows PnP Hardware ID
/// or Device Instance ID string (case-insensitive).
pub fn parse_windows_pnp_ids(id: &str) -> WindowsPnpIds {
    let upper = id.to_ascii_uppercase();
    let parse_hex = |tag: &str, digits: usize| -> Option<u16> {
        let start = upper.find(tag)? + tag.len();
        let slice = upper.get(start..start + digits)?;
        u16::from_str_radix(slice, 16).ok()
    };
    let interface_number = parse_hex("MI_", 2).map(i32::from);
    WindowsPnpIds {
        vendor_id: parse_hex("VID_", 4),
        product_id: parse_hex("PID_", 4),
        bcd_device: parse_hex("REV_", 4),
        interface_number,
    }
}

/// Formats Windows OS version cleanly in English (corrects Windows 11 builds >= 22000
/// where the registry `ProductName` still says "Windows 10").
pub fn format_windows_os_name(
    product_name: Option<&str>,
    display_version: Option<&str>,
    build_number: Option<&str>,
) -> String {
    let build_num = build_number.and_then(|b| b.trim().parse::<u32>().ok());
    let base = match (product_name, build_num) {
        (Some(name), Some(build)) if build >= 22000 && name.contains("Windows 10") => {
            name.replacen("Windows 10", "Windows 11", 1)
        }
        (Some(name), _) if !name.trim().is_empty() => name.trim().to_owned(),
        (None, Some(build)) if build >= 22000 => "Windows 11".to_owned(),
        _ => "Windows".to_owned(),
    };
    let clean_base = sanitize_usb_string(Some(&base)).unwrap_or_else(|| "Windows".to_owned());
    let mut parts = vec![clean_base];
    if let Some(ver) = display_version.and_then(|v| sanitize_usb_string(Some(v))) {
        parts.push(ver);
    }
    if let Some(build) = build_num {
        parts.push(format!("(build {build})"));
    }
    parts.join(" ")
}

#[cfg(windows)]
mod live {
    use super::{format_windows_os_name, parse_windows_pnp_ids};
    use crate::device::OpenOutcome;
    use crate::diagnostics::devices::{SystemHidInterface, SystemUsbDevice};
    use crate::diagnostics::privacy::{
        classify_windows_error_code, opaque_path_token, sanitize_usb_string,
    };
    use crate::diagnostics::{
        DiagnosticsMode, LengthUnit, ReportIdInfo, ReportLengthInfo, SystemInfo,
        UsbInterfaceSummary,
    };
    use crate::profile::VENDOR_ID;
    use std::collections::{BTreeSet, HashMap};
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::ptr;
    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
        CM_Get_Child, CM_Get_Device_IDW, CM_Get_Parent, CM_Get_Sibling, CR_SUCCESS,
        DIGCF_ALLCLASSES, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, HDEVINFO, SP_DEVICE_INTERFACE_DATA,
        SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA, SPDRP_CLASS, SPDRP_DEVICEDESC,
        SPDRP_HARDWAREID, SPDRP_MFG, SPDRP_SERVICE, SetupDiDestroyDeviceInfoList,
        SetupDiEnumDeviceInfo, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
        SetupDiGetDeviceInstanceIdW, SetupDiGetDeviceInterfaceDetailW,
        SetupDiGetDeviceRegistryPropertyW,
    };
    use windows_sys::Win32::Devices::HumanInterfaceDevice::{
        HIDD_ATTRIBUTES, HIDP_BUTTON_CAPS, HIDP_CAPS, HIDP_STATUS_SUCCESS, HIDP_VALUE_CAPS,
        HidD_FreePreparsedData, HidD_GetAttributes, HidD_GetHidGuid, HidD_GetManufacturerString,
        HidD_GetPreparsedData, HidD_GetProductString, HidP_Feature, HidP_GetButtonCaps,
        HidP_GetCaps, HidP_GetValueCaps, HidP_Input, HidP_Output, PHIDP_PREPARSED_DATA,
    };
    use windows_sys::Win32::Foundation::{
        CloseHandle, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::core::GUID;
    use winreg::RegKey;
    use winreg::enums::HKEY_LOCAL_MACHINE;

    const INVALID_DEVINFO: HDEVINFO = -1;

    struct DevInfoSet(HDEVINFO);

    impl Drop for DevInfoSet {
        fn drop(&mut self) {
            if self.0 != INVALID_DEVINFO && self.0 != 0 {
                unsafe {
                    SetupDiDestroyDeviceInfoList(self.0);
                }
            }
        }
    }

    pub fn collect_system_info() -> SystemInfo {
        let (product_name, display_version, build_number) = read_windows_version_reg();
        let os_name = format_windows_os_name(
            product_name.as_deref(),
            display_version.as_deref(),
            build_number.as_deref(),
        );
        SystemInfo {
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            os_name,
            arch: std::env::consts::ARCH.to_owned(),
            linux_distro: None,
            linux_kernel: None,
            session_type: None,
            linux_install_kind: None,
        }
    }

    fn read_windows_version_reg() -> (Option<String>, Option<String>, Option<String>) {
        let Ok(hklm) = RegKey::predef(HKEY_LOCAL_MACHINE)
            .open_subkey("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion")
        else {
            return (None, None, None);
        };
        let product_name: Option<String> = hklm.get_value("ProductName").ok();
        let display_version: Option<String> = hklm
            .get_value("DisplayVersion")
            .ok()
            .or_else(|| hklm.get_value("ReleaseId").ok());
        let build_number: Option<String> = hklm.get_value("CurrentBuildNumber").ok();
        (product_name, display_version, build_number)
    }

    /// Enumerates all present VID 3142 USB devices and correlates their child USB interfaces
    /// (`MI_00`, `MI_01`, ...) and HID collections via SetupAPI + CfgMgr32 + HIDP_CAPS.
    pub fn enumerate_fifine_usb(mode: DiagnosticsMode) -> Vec<SystemUsbDevice> {
        let mut usb_devices: HashMap<u32, SystemUsbDevice> = HashMap::new();
        let mut child_to_parent: HashMap<u32, u32> = HashMap::new();

        // 1. Enumerate all present USB PnP devices with VID 3142 (even without any HID interfaces).
        let usb_enum: Vec<u16> = "USB\0".encode_utf16().collect();
        let set_handle = unsafe {
            SetupDiGetClassDevsW(
                ptr::null(),
                usb_enum.as_ptr(),
                ptr::null_mut(),
                DIGCF_PRESENT | DIGCF_ALLCLASSES,
            )
        };
        if set_handle != INVALID_DEVINFO && set_handle != 0 {
            let _guard = DevInfoSet(set_handle);
            let mut member = 0u32;
            loop {
                let mut dev_info: SP_DEVINFO_DATA = unsafe { std::mem::zeroed() };
                dev_info.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
                let ok = unsafe { SetupDiEnumDeviceInfo(set_handle, member, &mut dev_info) };
                if ok == 0 {
                    break;
                }
                member += 1;

                let Some(instance_id) = device_instance_id(set_handle, &dev_info) else {
                    continue;
                };
                let mut ids = parse_windows_pnp_ids(&instance_id);
                if ids.vendor_id != Some(VENDOR_ID) {
                    continue;
                }
                // Hardware IDs usually carry `REV_xxxx` even when the instance ID does not.
                if let Some(hw_ids) = registry_multi_string(set_handle, &dev_info, SPDRP_HARDWAREID) {
                    for hw in hw_ids {
                        let parsed = parse_windows_pnp_ids(&hw);
                        if ids.bcd_device.is_none() {
                            ids.bcd_device = parsed.bcd_device;
                        }
                        if ids.product_id.is_none() {
                            ids.product_id = parsed.product_id;
                        }
                        if ids.interface_number.is_none() {
                            ids.interface_number = parsed.interface_number;
                        }
                    }
                }
                let Some(product_id) = ids.product_id else {
                    continue;
                };

                let dev_inst = dev_info.DevInst;
                let class_label = registry_string(set_handle, &dev_info, SPDRP_CLASS)
                    .and_then(|s| sanitize_usb_string(Some(&s)))
                    .unwrap_or_else(|| "USB".to_owned());
                let service_label = registry_string(set_handle, &dev_info, SPDRP_SERVICE)
                    .and_then(|s| sanitize_usb_string(Some(&s)));
                let desc = registry_string(set_handle, &dev_info, SPDRP_DEVICEDESC)
                    .and_then(|s| sanitize_usb_string(Some(&s)));
                let mfg = registry_string(set_handle, &dev_info, SPDRP_MFG)
                    .and_then(|s| sanitize_usb_string(Some(&s)))
                    .filter(|s| !is_generic_windows_mfg(s));

                if ids.interface_number.is_none() {
                    // Top-level (composite or single-interface) USB device.
                    let entry = usb_devices.entry(dev_inst).or_insert_with(|| SystemUsbDevice {
                        group_token: opaque_path_token(&instance_id),
                        vendor_id: VENDOR_ID,
                        product_id,
                        bcd_device: ids.bcd_device,
                        manufacturer: mfg.clone(),
                        product: desc.clone(),
                        usb_interfaces: Vec::new(),
                        hid_interfaces: Vec::new(),
                    });
                    if entry.bcd_device.is_none() {
                        entry.bcd_device = ids.bcd_device;
                    }
                    if entry.manufacturer.is_none() {
                        entry.manufacturer = mfg;
                    }
                    if entry.product.is_none() {
                        entry.product = desc;
                    }
                } else {
                    // Child USB interface (`MI_xx`): attach to its USB parent devinst.
                    let parent_inst = find_usb_parent_devinst(dev_inst).unwrap_or(dev_inst);
                    child_to_parent.insert(dev_inst, parent_inst);
                    let parent_instance_id = cm_device_id(parent_inst).unwrap_or_else(|| instance_id.clone());
                    let entry = usb_devices.entry(parent_inst).or_insert_with(|| SystemUsbDevice {
                        group_token: opaque_path_token(&parent_instance_id),
                        vendor_id: VENDOR_ID,
                        product_id,
                        bcd_device: ids.bcd_device,
                        manufacturer: mfg.clone(),
                        product: desc.clone(),
                        usb_interfaces: Vec::new(),
                        hid_interfaces: Vec::new(),
                    });
                    if entry.bcd_device.is_none() {
                        entry.bcd_device = ids.bcd_device;
                    }
                    let has_hid_child = has_hid_descendant(dev_inst);
                    entry.usb_interfaces.push(UsbInterfaceSummary {
                        interface_number: ids.interface_number,
                        class_label,
                        driver_label: service_label,
                        has_hid_child,
                        endpoints: None,
                        usbfs: None,
                        usbfs_open: OpenOutcome::NotTested,
                    });
                }
            }
        }

        // 2. Enumerate present HID device interfaces and correlate them back to their USB parent.
        let mut hid_guid: GUID = unsafe { std::mem::zeroed() };
        unsafe { HidD_GetHidGuid(&mut hid_guid) };
        let hid_set = unsafe {
            SetupDiGetClassDevsW(
                &hid_guid,
                ptr::null(),
                ptr::null_mut(),
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            )
        };
        if hid_set != INVALID_DEVINFO && hid_set != 0 {
            let _guard = DevInfoSet(hid_set);
            let mut member = 0u32;
            loop {
                let mut iface_data: SP_DEVICE_INTERFACE_DATA = unsafe { std::mem::zeroed() };
                iface_data.cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;
                let ok = unsafe {
                    SetupDiEnumDeviceInterfaces(
                        hid_set,
                        ptr::null(),
                        &hid_guid,
                        member,
                        &mut iface_data,
                    )
                };
                if ok == 0 {
                    break;
                }
                member += 1;

                let Some((device_path, dev_info)) = device_interface_detail(hid_set, &iface_data)
                else {
                    continue;
                };
                let ids = parse_windows_pnp_ids(&device_path);
                if ids.vendor_id != Some(VENDOR_ID) {
                    continue;
                }

                // Walk parent chain to find the exact composite USB device `DevInst`.
                let parent_usb_inst = find_matching_usb_ancestor(dev_info.DevInst, &usb_devices, &child_to_parent);
                let (caps_info, hid_mfg, hid_prod, hid_attr_pid, hid_attr_bcd) =
                    inspect_hid_metadata(&device_path);

                let open = if mode == DiagnosticsMode::Extended {
                    test_hid_rw_open(&device_path)
                } else {
                    OpenOutcome::NotTested
                };

                let Some(product_id) = ids.product_id.or(hid_attr_pid) else {
                    continue;
                };

                let target_key = parent_usb_inst.unwrap_or(dev_info.DevInst);
                let target_device = usb_devices.entry(target_key).or_insert_with(|| {
                    let group_src = cm_device_id(target_key).unwrap_or_else(|| device_path.clone());
                    SystemUsbDevice {
                        group_token: opaque_path_token(&group_src),
                        vendor_id: VENDOR_ID,
                        product_id,
                        bcd_device: ids.bcd_device.or(hid_attr_bcd),
                        manufacturer: hid_mfg.clone(),
                        product: hid_prod.clone(),
                        usb_interfaces: Vec::new(),
                        hid_interfaces: Vec::new(),
                    }
                });
                if target_device.bcd_device.is_none() {
                    target_device.bcd_device = ids.bcd_device.or(hid_attr_bcd);
                }
                // SPDRP_MFG may be a localized driver label. Prefer the actual HID string.
                if let Some(m) = hid_mfg.filter(|m| !is_generic_windows_mfg(m)) {
                    target_device.manufacturer = Some(m);
                }
                if let Some(p) = hid_prod {
                    target_device.product = Some(p);
                }

                target_device.hid_interfaces.push(SystemHidInterface {
                    path_token: Some(opaque_path_token(&device_path)),
                    interface_number: ids.interface_number,
                    usage_page: caps_info.as_ref().map(|c| c.usage_page),
                    usage: caps_info.as_ref().map(|c| c.usage),
                    report_lengths: caps_info
                        .map(|c| c.report_lengths)
                        .unwrap_or_default(),
                    open,
                    linux_access: None,
                });
            }
        }

        let mut list: Vec<SystemUsbDevice> = usb_devices.into_values().collect();
        for dev in &mut list {
            dev.usb_interfaces.sort_by_key(|i| i.interface_number.unwrap_or(i32::MAX));
            dev.hid_interfaces.sort_by_key(|h| {
                (
                    h.interface_number.unwrap_or(i32::MAX),
                    h.usage_page.unwrap_or(u16::MAX),
                    h.usage.unwrap_or(u16::MAX),
                )
            });
        }
        list.sort_by_key(|d| (d.product_id, d.group_token));
        list
    }

    struct HidCapsSnapshot {
        usage_page: u16,
        usage: u16,
        report_lengths: ReportLengthInfo,
    }

    /// Queries HID attributes, preparsed capabilities, and report IDs with `dwDesiredAccess = 0`
    /// (metadata-only; sends no HID traffic and succeeds even when the device is held open).
    fn inspect_hid_metadata(
        device_path: &str,
    ) -> (
        Option<HidCapsSnapshot>,
        Option<String>,
        Option<String>,
        Option<u16>,
        Option<u16>,
    ) {
        let wide: Vec<u16> = device_path.encode_utf16().chain(std::iter::once(0)).collect();
        let handle: HANDLE = unsafe {
            CreateFileW(
                wide.as_ptr(),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                ptr::null(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return (None, None, None, None, None);
        }

        let mut attrs: HIDD_ATTRIBUTES = unsafe { std::mem::zeroed() };
        attrs.Size = std::mem::size_of::<HIDD_ATTRIBUTES>() as u32;
        let (attr_pid, attr_bcd) = if unsafe { HidD_GetAttributes(handle, &mut attrs) } != 0 {
            (Some(attrs.ProductID), Some(attrs.VersionNumber))
        } else {
            (None, None)
        };

        let mfg = read_hid_string(handle, HidD_GetManufacturerString);
        let prod = read_hid_string(handle, HidD_GetProductString);

        let mut preparsed: PHIDP_PREPARSED_DATA = 0;
        let caps_snapshot = if unsafe { HidD_GetPreparsedData(handle, &mut preparsed) } != 0 {
            let mut caps: HIDP_CAPS = unsafe { std::mem::zeroed() };
            let status = unsafe { HidP_GetCaps(preparsed, &mut caps) };
            let snapshot = if status == HIDP_STATUS_SUCCESS {
                let (report_ids, fields) = collect_windows_report_ids(preparsed, &caps);
                Some(HidCapsSnapshot {
                    usage_page: caps.UsagePage,
                    usage: caps.Usage,
                    report_lengths: ReportLengthInfo {
                        input: Some(caps.InputReportByteLength),
                        output: Some(caps.OutputReportByteLength),
                        feature: Some(caps.FeatureReportByteLength),
                        report_ids,
                        fields,
                        unit: LengthUnit::BytesIncludingReportId,
                    },
                })
            } else {
                None
            };
            unsafe {
                HidD_FreePreparsedData(preparsed);
            }
            snapshot
        } else {
            None
        };

        unsafe {
            CloseHandle(handle);
        }
        (caps_snapshot, mfg, prod, attr_pid, attr_bcd)
    }

    fn collect_windows_report_ids(preparsed: PHIDP_PREPARSED_DATA, caps: &HIDP_CAPS) -> (ReportIdInfo, Vec<String>) {
        let mut ids = BTreeSet::new();
        let mut queried_any = false;

        let mut fields = Vec::new();
        // These are Windows capability records, not reconstructed raw report bytes.
        macro_rules! field {
            ($kind:expr, $cap:expr, $type:expr, $details:expr) => {{
                let cap = $cap;
                if fields.len() < 128 {
                    let kind = if $kind == HidP_Input {
                        "Input"
                    } else if $kind == HidP_Output {
                        "Output"
                    } else {
                        "Feature"
                    };
                    // SAFETY: HidP_Get*Caps selected the union member via IsRange.
                    let usage = unsafe {
                        if cap.IsRange != 0 {
                            let range = cap.Anonymous.Range;
                            format!("{:04X}-{:04X}", range.UsageMin, range.UsageMax)
                        } else {
                            format!("{:04X}", cap.Anonymous.NotRange.Usage)
                        }
                    };
                    fields.push(format!(
                        "{kind} {} ID=0x{:02X} usage={:04X}:{usage} count={} flags=0x{:04X} link={} {}",
                        $type, cap.ReportID, cap.UsagePage, cap.ReportCount, cap.BitField, cap.LinkCollection, $details
                    ));
                } else if fields.len() == 128 {
                    fields.push("Further HID fields omitted (limit 128)".into());
                }
            }};
        }
        let mut inspect_type =
            |report_type: i32, btn_count: u16, val_count: u16, ids: &mut BTreeSet<u8>, queried_any: &mut bool| {
                if btn_count > 0 {
                    let mut len = btn_count;
                    let mut buf: Vec<HIDP_BUTTON_CAPS> = vec![unsafe { std::mem::zeroed() }; usize::from(len)];
                    if unsafe { HidP_GetButtonCaps(report_type, buf.as_mut_ptr(), &mut len, preparsed) }
                        == HIDP_STATUS_SUCCESS
                    {
                        *queried_any = true;
                        for cap in buf.iter().take(usize::from(len)) {
                            field!(report_type, cap, "button", "");
                            if cap.ReportID != 0 {
                                ids.insert(cap.ReportID);
                            }
                        }
                    }
                }
                if val_count > 0 {
                    let mut len = val_count;
                    let mut buf: Vec<HIDP_VALUE_CAPS> = vec![unsafe { std::mem::zeroed() }; usize::from(len)];
                    if unsafe { HidP_GetValueCaps(report_type, buf.as_mut_ptr(), &mut len, preparsed) }
                        == HIDP_STATUS_SUCCESS
                    {
                        *queried_any = true;
                        for cap in buf.iter().take(usize::from(len)) {
                            field!(
                                report_type,
                                cap,
                                "value",
                                format!(
                                    "bits={} logical={}..{} physical={}..{} units={:#X}",
                                    cap.BitSize,
                                    cap.LogicalMin,
                                    cap.LogicalMax,
                                    cap.PhysicalMin,
                                    cap.PhysicalMax,
                                    cap.Units
                                )
                            );
                            if cap.ReportID != 0 {
                                ids.insert(cap.ReportID);
                            }
                        }
                    }
                }
            };

        inspect_type(
            HidP_Input,
            caps.NumberInputButtonCaps,
            caps.NumberInputValueCaps,
            &mut ids,
            &mut queried_any,
        );
        inspect_type(
            HidP_Output,
            caps.NumberOutputButtonCaps,
            caps.NumberOutputValueCaps,
            &mut ids,
            &mut queried_any,
        );
        inspect_type(
            HidP_Feature,
            caps.NumberFeatureButtonCaps,
            caps.NumberFeatureValueCaps,
            &mut ids,
            &mut queried_any,
        );

        let info = if !queried_any {
            ReportIdInfo::Unknown
        } else if ids.is_empty() {
            ReportIdInfo::None
        } else {
            ReportIdInfo::Present(ids.into_iter().collect())
        };
        (info, fields)
    }

    fn read_hid_string(
        handle: HANDLE,
        getter: unsafe extern "system" fn(HANDLE, *mut core::ffi::c_void, u32) -> u8,
    ) -> Option<String> {
        let mut buf = [0u16; 128];
        let ok = unsafe {
            getter(
                handle,
                buf.as_mut_ptr().cast(),
                (buf.len() * std::mem::size_of::<u16>()) as u32,
            )
        };
        if ok == 0 {
            return None;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let text = OsString::from_wide(&buf[..len]).to_string_lossy().into_owned();
        sanitize_usb_string(Some(&text))
    }

    fn test_hid_rw_open(device_path: &str) -> OpenOutcome {
        let wide: Vec<u16> = device_path.encode_utf16().chain(std::iter::once(0)).collect();
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                ptr::null(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE && !handle.is_null() {
            unsafe {
                CloseHandle(handle);
            }
            OpenOutcome::Success
        } else {
            let code = unsafe { GetLastError() };
            OpenOutcome::Failed {
                category: classify_windows_error_code(code),
                os_code: Some(code as i32),
            }
        }
    }

    fn find_usb_parent_devinst(dev_inst: u32) -> Option<u32> {
        let mut parent = 0u32;
        if unsafe { CM_Get_Parent(&mut parent, dev_inst, 0) } != CR_SUCCESS {
            return None;
        }
        let id = cm_device_id(parent)?;
        let parsed = parse_windows_pnp_ids(&id);
        if parsed.vendor_id == Some(VENDOR_ID) && parsed.interface_number.is_none() {
            Some(parent)
        } else {
            None
        }
    }

    fn find_matching_usb_ancestor(
        mut current: u32,
        usb_devices: &HashMap<u32, SystemUsbDevice>,
        child_to_parent: &HashMap<u32, u32>,
    ) -> Option<u32> {
        for _ in 0..8 {
            if usb_devices.contains_key(&current) {
                return Some(current);
            }
            if let Some(&parent) = child_to_parent.get(&current) {
                return Some(parent);
            }
            let mut next = 0u32;
            if unsafe { CM_Get_Parent(&mut next, current, 0) } != CR_SUCCESS {
                break;
            }
            current = next;
        }
        None
    }

    fn has_hid_descendant(dev_inst: u32) -> bool {
        let mut child = 0u32;
        if unsafe { CM_Get_Child(&mut child, dev_inst, 0) } != CR_SUCCESS {
            return false;
        }
        loop {
            if let Some(id) = cm_device_id(child) {
                if id.to_ascii_uppercase().starts_with("HID\\") {
                    return true;
                }
            }
            let mut sibling = 0u32;
            if unsafe { CM_Get_Sibling(&mut sibling, child, 0) } != CR_SUCCESS {
                break;
            }
            child = sibling;
        }
        false
    }

    fn cm_device_id(dev_inst: u32) -> Option<String> {
        let mut buf = [0u16; 260];
        if unsafe { CM_Get_Device_IDW(dev_inst, buf.as_mut_ptr(), buf.len() as u32, 0) }
            != CR_SUCCESS
        {
            return None;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(OsString::from_wide(&buf[..len]).to_string_lossy().into_owned())
    }

    fn device_instance_id(set: HDEVINFO, dev_info: &SP_DEVINFO_DATA) -> Option<String> {
        let mut buf = [0u16; 260];
        let mut required = 0u32;
        let ok = unsafe {
            SetupDiGetDeviceInstanceIdW(
                set,
                dev_info,
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut required,
            )
        };
        if ok == 0 {
            return None;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(OsString::from_wide(&buf[..len]).to_string_lossy().into_owned())
    }

    fn registry_string(set: HDEVINFO, dev_info: &SP_DEVINFO_DATA, prop: u32) -> Option<String> {
        let mut required = 0u32;
        unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                set,
                dev_info,
                prop,
                ptr::null_mut(),
                ptr::null_mut(),
                0,
                &mut required,
            );
        }
        if required == 0 || required > 4096 {
            return None;
        }
        let mut buf = vec![0u8; required as usize];
        let ok = unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                set,
                dev_info,
                prop,
                ptr::null_mut(),
                buf.as_mut_ptr(),
                required,
                &mut required,
            )
        };
        if ok == 0 {
            return None;
        }
        let wide: Vec<u16> = buf
            .chunks_exact(2)
            .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
            .collect();
        let len = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
        Some(OsString::from_wide(&wide[..len]).to_string_lossy().into_owned())
    }

    fn registry_multi_string(
        set: HDEVINFO,
        dev_info: &SP_DEVINFO_DATA,
        prop: u32,
    ) -> Option<Vec<String>> {
        let mut required = 0u32;
        unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                set,
                dev_info,
                prop,
                ptr::null_mut(),
                ptr::null_mut(),
                0,
                &mut required,
            );
        }
        if required == 0 || required > 8192 {
            return None;
        }
        let mut buf = vec![0u8; required as usize];
        let ok = unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                set,
                dev_info,
                prop,
                ptr::null_mut(),
                buf.as_mut_ptr(),
                required,
                &mut required,
            )
        };
        if ok == 0 {
            return None;
        }
        let wide: Vec<u16> = buf
            .chunks_exact(2)
            .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
            .collect();
        let mut out = Vec::new();
        for slice in wide.split(|&c| c == 0) {
            if !slice.is_empty() {
                out.push(OsString::from_wide(slice).to_string_lossy().into_owned());
            }
        }
        Some(out)
    }

    fn is_generic_windows_mfg(value: &str) -> bool {
        let lower = value.to_ascii_lowercase();
        lower.trim_matches(|c: char| !c.is_ascii_alphanumeric()) == "usb"
            || lower.starts_with("(standard ")
            || lower == "generic"
            || lower == "microsoft"
    }

    fn device_interface_detail(
        set: HDEVINFO,
        iface_data: &SP_DEVICE_INTERFACE_DATA,
    ) -> Option<(String, SP_DEVINFO_DATA)> {
        let mut required = 0u32;
        unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                set,
                iface_data,
                ptr::null_mut(),
                0,
                &mut required,
                ptr::null_mut(),
            );
        }
        if required == 0 || required > 8192 {
            return None;
        }
        let mut buf = vec![0u8; required as usize];
        let detail = buf.as_mut_ptr().cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
        unsafe {
            (*detail).cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
        }
        let mut dev_info: SP_DEVINFO_DATA = unsafe { std::mem::zeroed() };
        dev_info.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
        let ok = unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                set,
                iface_data,
                detail,
                required,
                &mut required,
                &mut dev_info,
            )
        };
        if ok == 0 {
            return None;
        }
        let path_offset = std::mem::offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath);
        if path_offset >= buf.len() {
            return None;
        }
        let wide: Vec<u16> = buf[path_offset..]
            .chunks_exact(2)
            .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
            .collect();
        let len = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
        let path = OsString::from_wide(&wide[..len]).to_string_lossy().into_owned();
        Some((path, dev_info))
    }
}

#[cfg(windows)]
pub use live::{collect_system_info, enumerate_fifine_usb};
