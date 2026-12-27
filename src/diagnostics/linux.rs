//! Linux system diagnostics adapter: distro/kernel/session detection, sysfs USB + interface
//! + dynamic hidraw correlation, HID report descriptor parsing, udev rule inspection
//! (`/etc/udev/rules.d` vs `/usr/lib/udev/rules.d`), and non-root access hints.
//!
//! All pure parsing and sysfs/udev inspection routines compile and run under unit tests
//! on every operating system; only the thin OS syscall wrappers are `#[cfg(target_os = "linux")]`.
use crate::device::OpenOutcome;
use crate::diagnostics::devices::{
    SystemHidInterface, SystemUsbDevice, parse_hid_report_descriptor,
};
use crate::diagnostics::privacy::{
    opaque_path_token, sanitize_distro_name, sanitize_kernel_release, sanitize_usb_string,
};
use crate::diagnostics::{
    LinuxInstallKind, LinuxNodeAccess, LinuxUdevRuleEntry, LinuxUdevSummary, ReportLengthInfo,
    UdevRuleScope, UsbInterfaceSummary,
};
use crate::profile::VENDOR_ID;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

pub const PACKAGE_UDEV_RULE_NAME: &str = "70-fifine-lite.rules";

/// Parsed `/etc/os-release` fields used for distro display and packaging hints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxDistroInfo {
    pub display_name: String,
    pub id: Option<String>,
    pub id_like: Vec<String>,
}

/// Parses `/etc/os-release` content into a sanitized display name and distro IDs.
pub fn parse_os_release(content: &str) -> LinuxDistroInfo {
    let mut pretty = None;
    let mut name = None;
    let mut version_id = None;
    let mut id = None;
    let mut id_like = Vec::new();

    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, raw_val)) = line.split_once('=') else {
            continue;
        };
        let val = raw_val.trim().trim_matches('"').trim_matches('\'');
        match key.trim() {
            "PRETTY_NAME" if !val.is_empty() => pretty = Some(val.to_owned()),
            "NAME" if !val.is_empty() => name = Some(val.to_owned()),
            "VERSION_ID" if !val.is_empty() => version_id = Some(val.to_owned()),
            "ID" if !val.is_empty() => id = Some(val.to_ascii_lowercase()),
            "ID_LIKE" if !val.is_empty() => {
                id_like = val
                    .split_ascii_whitespace()
                    .map(|part| part.to_ascii_lowercase())
                    .collect();
            }
            _ => {}
        }
    }

    let raw_display = pretty.unwrap_or_else(|| match (name, version_id) {
        (Some(n), Some(v)) => format!("{n} {v}"),
        (Some(n), None) => n,
        _ => "Linux".to_owned(),
    });

    LinuxDistroInfo {
        display_name: sanitize_distro_name(&raw_display),
        id,
        id_like,
    }
}

/// Classifies the Linux graphical/terminal session type without exposing socket or instance IDs.
pub fn detect_session_type_from_env(
    xdg_session_type: Option<&str>,
    wayland_display: Option<&str>,
    display: Option<&str>,
    hyprland_signature: Option<&str>,
) -> String {
    if let Some(session) = xdg_session_type.map(str::trim).filter(|s| !s.is_empty()) {
        match session.to_ascii_lowercase().as_str() {
            "wayland" => return "Wayland".to_owned(),
            "x11" => return "X11".to_owned(),
            "tty" => return "TTY".to_owned(),
            _ => {}
        }
    }
    if wayland_display.is_some_and(|v| !v.trim().is_empty())
        || hyprland_signature.is_some_and(|v| !v.trim().is_empty())
    {
        return "Wayland".to_owned();
    }
    if display.is_some_and(|v| !v.trim().is_empty()) {
        return "X11".to_owned();
    }
    "unknown".to_owned()
}

/// Infers whether Lite is installed as an Arch/CachyOS package, DEB package, or portable binary.
pub fn detect_install_kind(
    distro: &LinuxDistroInfo,
    exe_in_usr_bin: bool,
    package_rule_present: bool,
) -> LinuxInstallKind {
    if !exe_in_usr_bin && !package_rule_present {
        return LinuxInstallKind::Portable;
    }
    let is_arch = distro.id.as_deref().is_some_and(|id| {
        matches!(id, "arch" | "cachyos" | "endeavouros" | "manjaro" | "garuda")
    }) || distro.id_like.iter().any(|part| part == "arch");
    let is_deb = distro
        .id
        .as_deref()
        .is_some_and(|id| matches!(id, "debian" | "ubuntu" | "linuxmint" | "pop"))
        || distro
            .id_like
            .iter()
            .any(|part| part == "debian" || part == "ubuntu");
    if is_arch {
        LinuxInstallKind::ArchPackage
    } else if is_deb {
        LinuxInstallKind::DebPackage
    } else if !exe_in_usr_bin {
        LinuxInstallKind::Portable
    } else {
        LinuxInstallKind::Unknown
    }
}

/// Enumerates VID 3142 USB devices, child USB interfaces, HID report descriptors, and dynamic
/// `hidraw` nodes from a sysfs root (production: `/sys/bus/usb/devices`, tests: synthetic tree).
pub fn inspect_sysfs_usb_tree(
    sysfs_usb_root: &Path,
    dev_root: &Path,
    access_checker: &dyn Fn(&Path) -> LinuxNodeAccess,
) -> Vec<SystemUsbDevice> {
    let Ok(entries) = fs::read_dir(sysfs_usb_root) else {
        return Vec::new();
    };

    let mut dir_names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    dir_names.sort();

    let mut devices = Vec::new();
    for dev_name in &dir_names {
        // Skip interface directories (`1-4:1.0`) when searching for top-level USB devices.
        if dev_name.contains(':') {
            continue;
        }
        let dev_dir = sysfs_usb_root.join(dev_name);
        let Some(vid) = read_hex_u16(&dev_dir.join("idVendor")) else {
            continue;
        };
        if vid != VENDOR_ID {
            continue;
        }
        let Some(product_id) = read_hex_u16(&dev_dir.join("idProduct")) else {
            continue;
        };
        let bcd_device = read_hex_u16(&dev_dir.join("bcdDevice"));
        let manufacturer = read_trimmed(&dev_dir.join("manufacturer"))
            .and_then(|s| sanitize_usb_string(Some(&s)));
        let product =
            read_trimmed(&dev_dir.join("product")).and_then(|s| sanitize_usb_string(Some(&s)));
        // Never read `serial` from sysfs.

        let iface_prefix = format!("{dev_name}:");
        let mut usb_interfaces = Vec::new();
        let mut hid_interfaces = Vec::new();

        let mut iface_dirs: Vec<std::path::PathBuf> = dir_names
            .iter()
            .filter(|name| name.starts_with(&iface_prefix))
            .map(|name| sysfs_usb_root.join(name))
            .collect();

        // Fallback for sysfs layouts (and cross-platform fixtures on filesystems without `:`)
        // where interface directories live directly underneath the USB device directory.
        if iface_dirs.is_empty() {
            if let Ok(children) = fs::read_dir(&dev_dir) {
                let mut child_ifaces: Vec<_> = children
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .filter(|path| path.is_dir() && path.join("bInterfaceNumber").exists())
                    .collect();
                child_ifaces.sort();
                iface_dirs = child_ifaces;
            }
        }

        for iface_dir in iface_dirs {
            let iface_num = read_hex_u16(&iface_dir.join("bInterfaceNumber")).map(i32::from);
            let class_code = read_hex_u16(&iface_dir.join("bInterfaceClass"));
            let class_label = usb_interface_class_label(class_code).to_owned();
            let driver_label = iface_dir
                .join("driver")
                .read_link()
                .ok()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .and_then(|s| sanitize_usb_string(Some(&s)));

            let found_hids = inspect_sysfs_interface_hids(
                &iface_dir,
                iface_num,
                dev_root,
                access_checker,
            );
            let has_hid_child = !found_hids.is_empty();
            let endpoints = read_hex_u16(&iface_dir.join("bNumEndpoints"));
            let usbfs = if product_id == 0xa010 && iface_num == Some(4) && class_code == Some(3) {
                let read_num = |key: &str| read_trimmed(&dev_dir.join(key))?.parse::<u16>().ok();
                read_num("busnum")
                    .zip(read_num("devnum"))
                    .map(|(bus, addr)| access_checker(&dev_root.join(format!("bus/usb/{bus:03}/{addr:03}"))))
            } else {
                None
            };
            usb_interfaces.push(UsbInterfaceSummary {
                interface_number: iface_num,
                class_label,
                driver_label,
                has_hid_child,
                endpoints,
                usbfs,
                usbfs_open: crate::device::OpenOutcome::NotTested,
            });
            hid_interfaces.extend(found_hids);
        }

        usb_interfaces.sort_by_key(|i| i.interface_number.unwrap_or(i32::MAX));
        hid_interfaces.sort_by_key(|h| {
            (
                h.interface_number.unwrap_or(i32::MAX),
                h.usage_page.unwrap_or(u16::MAX),
                h.usage.unwrap_or(u16::MAX),
            )
        });

        devices.push(SystemUsbDevice {
            group_token: opaque_path_token(dev_name),
            vendor_id: vid,
            product_id,
            bcd_device,
            manufacturer,
            product,
            usb_interfaces,
            hid_interfaces,
        });
    }

    devices
}

fn inspect_sysfs_interface_hids(
    iface_dir: &Path,
    iface_num: Option<i32>,
    dev_root: &Path,
    access_checker: &dyn Fn(&Path) -> LinuxNodeAccess,
) -> Vec<SystemHidInterface> {
    let Ok(children) = fs::read_dir(iface_dir) else {
        return Vec::new();
    };
    let mut results = Vec::new();
    let mut child_paths: Vec<_> = children.filter_map(Result::ok).map(|e| e.path()).collect();
    child_paths.sort();

    for child in child_paths {
        if !child.is_dir() {
            continue;
        }
        let descriptor_path = child.join("report_descriptor");
        let hidraw_dir = child.join("hidraw");
        if !descriptor_path.exists() && !hidraw_dir.exists() {
            continue;
        }

        // Discover the dynamic `hidrawN` name without hardcoding any index.
        let hidraw_name = fs::read_dir(&hidraw_dir).ok().and_then(|entries| {
            entries
                .filter_map(Result::ok)
                .filter_map(|e| e.file_name().into_string().ok())
                .find(|name| name.starts_with("hidraw"))
        });

        let (path_token, linux_access) = match hidraw_name {
            Some(node_name) => {
                let dev_path = dev_root.join(&node_name);
                // Linux hidapi uses `/dev/hidrawN` as its path string.
                let canonical_hidapi_path = format!("/dev/{node_name}");
                let access = access_checker(&dev_path);
                (Some(opaque_path_token(&canonical_hidapi_path)), Some(access))
            }
            None => (
                None,
                Some(LinuxNodeAccess {
                    node_present: false,
                    mode_octal: None,
                    has_acl: None,
                    user_rw: crate::diagnostics::AccessCheckResult::NotFound,
                }),
            ),
        };

        let parsed_collections = fs::read(&descriptor_path)
            .ok()
            .map(|raw| parse_hid_report_descriptor(&raw))
            .unwrap_or_default();

        if parsed_collections.is_empty() {
            results.push(SystemHidInterface {
                path_token,
                interface_number: iface_num,
                usage_page: None,
                usage: None,
                report_lengths: ReportLengthInfo::default(),
                open: OpenOutcome::NotTested,
                linux_access,
            });
        } else {
            for col in parsed_collections {
                results.push(SystemHidInterface {
                    path_token,
                    interface_number: iface_num,
                    usage_page: Some(col.usage_page),
                    usage: Some(col.usage),
                    report_lengths: col.report_lengths,
                    open: OpenOutcome::NotTested,
                    linux_access,
                });
            }
        }
    }

    results
}

/// Inspects `/etc/udev/rules.d` and `/usr/lib/udev/rules.d` for FIFINE rules,
/// detecting manual `/etc` overrides that shadow the packaged rule.
pub fn inspect_udev_rules(
    etc_rules_dir: &Path,
    usr_lib_rules_dir: &Path,
    detected_pids: &[u16],
    install_kind: LinuxInstallKind,
) -> LinuxUdevSummary {
    let etc_dir_checked = etc_rules_dir.is_dir();
    let usr_lib_dir_checked = usr_lib_rules_dir.is_dir();

    let usr_lib_files = collect_rule_files(usr_lib_rules_dir);
    let etc_files = collect_rule_files(etc_rules_dir);

    let usr_lib_names: BTreeSet<&str> = usr_lib_files.iter().map(|(n, _)| n.as_str()).collect();
    let package_rule_present = usr_lib_names.contains(PACKAGE_UDEV_RULE_NAME);

    let mut rules = Vec::new();
    let mut shadowed_by_etc_rule = false;

    for (scope, files) in [
        (UdevRuleScope::EtcRulesD, &etc_files),
        (UdevRuleScope::UsrLibRulesD, &usr_lib_files),
    ] {
        for (file_name, content) in files {
            let lower = content.to_ascii_lowercase();
            let is_known_pkg = file_name == PACKAGE_UDEV_RULE_NAME;
            let mentions_fifine = lower.contains("3142") || lower.contains("fifine");
            if !is_known_pkg && !mentions_fifine {
                continue;
            }
            let shadows =
                scope == UdevRuleScope::EtcRulesD && usr_lib_names.contains(file_name.as_str());
            if shadows && is_known_pkg {
                shadowed_by_etc_rule = true;
            }
            let analysis = analyze_udev_rule_content(content, detected_pids);
            rules.push(LinuxUdevRuleEntry {
                scope,
                known_rule_name: is_known_pkg.then_some(PACKAGE_UDEV_RULE_NAME),
                matches_vendor: analysis.matches_vendor,
                covers_detected_pids: analysis.covers_detected_pids,
                am8_usb_uaccess: analysis.am8_usb_uaccess,
                grants_uaccess: analysis.grants_uaccess,
                grants_mode_or_group: analysis.grants_mode_or_group,
                shadows_package_rule: shadows,
            });
        }
    }

    let effective_rule_ok = rules.iter().any(|r| {
        let overridden_pkg = r.scope == UdevRuleScope::UsrLibRulesD
            && r.known_rule_name == Some(PACKAGE_UDEV_RULE_NAME)
            && shadowed_by_etc_rule;
        !overridden_pkg
            && r.matches_vendor
            && r.covers_detected_pids
            && (r.grants_uaccess || r.grants_mode_or_group)
    });

    let hint = if shadowed_by_etc_rule {
        Some(default_linux_access_hint(install_kind, true))
    } else if !effective_rule_ok {
        Some(default_linux_access_hint(install_kind, false))
    } else {
        None
    };

    LinuxUdevSummary {
        etc_dir_checked,
        usr_lib_dir_checked,
        package_rule_present,
        shadowed_by_etc_rule,
        rules,
        hint,
    }
}

/// Returns an actionable, strictly-English, non-root Linux access hint tailored to the install method.
pub fn default_linux_access_hint(install_kind: LinuxInstallKind, shadowed_by_etc: bool) -> String {
    if shadowed_by_etc {
        return "A manual /etc/udev/rules.d/70-fifine-lite.rules file overrides the packaged rule in /usr/lib/udev/rules.d. Remove or update the /etc copy, reload udev rules (udevadm control --reload-rules && udevadm trigger), and reconnect the USB device. Do not run FIFINE Lite as root.".to_owned();
    }
    match install_kind {
        LinuxInstallKind::ArchPackage => {
            "For Arch/CachyOS: verify the fifine-lite package rule in /usr/lib/udev/rules.d/70-fifine-lite.rules, reload udev rules (udevadm control --reload-rules && udevadm trigger), reconnect the USB device, and confirm an active systemd-logind seat (loginctl) for uaccess. Do not run FIFINE Lite as root.".to_owned()
        }
        LinuxInstallKind::DebPackage => {
            "For DEB installs: verify /usr/lib/udev/rules.d/70-fifine-lite.rules is present, reload udev rules (udevadm control --reload-rules && udevadm trigger), and reconnect the USB device. Do not run FIFINE Lite as root.".to_owned()
        }
        LinuxInstallKind::Portable | LinuxInstallKind::Unknown => {
            "For portable installs: install 70-fifine-lite.rules into /etc/udev/rules.d/, reload udev rules (udevadm control --reload-rules && udevadm trigger), and reconnect the USB device. Do not run FIFINE Lite as root.".to_owned()
        }
    }
}

struct RuleAnalysis {
    matches_vendor: bool,
    covers_detected_pids: bool,
    am8_usb_uaccess: bool,
    grants_uaccess: bool,
    grants_mode_or_group: bool,
}

fn analyze_udev_rule_content(content: &str, detected_pids: &[u16]) -> RuleAnalysis {
    let mut am8_usb_uaccess = false;
    let mut matches_vendor = false;
    let mut grants_uaccess = false;
    let mut grants_mode_or_group = false;
    let mut covered_pids: BTreeSet<u16> = BTreeSet::new();
    let mut has_wildcard_pid = false;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        let line_has_vendor =
            lower.contains("3142") && (lower.contains("idvendor") || lower.contains("id_vendor_id"));
        if !line_has_vendor {
            continue;
        }
        matches_vendor = true;
        if lower.contains("tag+=\"uaccess\"") || lower.contains("tag+='uaccess'") {
            grants_uaccess = true;
            if lower.contains("subsystem==\"usb\"")
                && lower.contains("usb_device")
                && extract_attr_value(&lower, "idproduct").is_some_and(|p| p.split('|').any(|v| v == "a010"))
            {
                am8_usb_uaccess = true;
            }
        }
        if lower.contains("mode=\"0666\"")
            || lower.contains("mode:=\"0666\"")
            || lower.contains("mode=\"666\"")
            || lower.contains("mode=\"0660\"")
            || lower.contains("mode:=\"0660\"")
            || lower.contains("mode=\"660\"")
            || lower.contains("group=")
        {
            grants_mode_or_group = true;
        }
        if let Some(pid_pattern) = extract_attr_value(&lower, "idproduct")
            .or_else(|| extract_attr_value(&lower, "id_model_id"))
        {
            for part in pid_pattern.split('|') {
                let token = part.trim();
                if token == "*" || token.is_empty() {
                    has_wildcard_pid = true;
                } else if let Ok(pid) = u16::from_str_radix(token, 16) {
                    covered_pids.insert(pid);
                }
            }
        } else {
            // Rule filters only by idVendor==3142 without restricting idProduct.
            has_wildcard_pid = true;
        }
    }

    let covers_detected_pids = if detected_pids.is_empty() {
        matches_vendor
    } else if has_wildcard_pid {
        true
    } else {
        detected_pids.iter().all(|pid| covered_pids.contains(pid))
    };

    RuleAnalysis {
        am8_usb_uaccess,
        matches_vendor,
        covers_detected_pids,
        grants_uaccess,
        grants_mode_or_group,
    }
}

fn extract_attr_value<'a>(line_lower: &'a str, attr: &str) -> Option<&'a str> {
    let marker = format!("{{{attr}}}==");
    let pos = line_lower.find(&marker)?;
    let after = line_lower[pos + marker.len()..].trim_start();
    let quote = after.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let rest = &after[1..];
    let end = rest.find(quote)?;
    Some(&rest[..end])
}

fn collect_rule_files(dir: &Path) -> Vec<(String, String)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("rules") {
            continue;
        }
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if let Ok(content) = fs::read_to_string(&path) {
            files.push((name, content));
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
}

fn read_trimmed(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn read_hex_u16(path: &Path) -> Option<u16> {
    let text = read_trimmed(path)?;
    let clean = text.trim_start_matches("0x").trim_start_matches("0X");
    u16::from_str_radix(clean, 16).ok()
}

fn usb_interface_class_label(code: Option<u16>) -> &'static str {
    match code {
        Some(0x01) => "Audio",
        Some(0x02) => "CDC",
        Some(0x03) => "HID",
        Some(0x08) => "Mass Storage",
        Some(0x0e) => "Video",
        Some(0xfe) => "App-Specific",
        Some(0xff) => "Vendor-Specific",
        Some(_) => "USB",
        None => "unknown",
    }
}

/// Sanitizes a Linux kernel release read from `/proc/sys/kernel/osrelease`.
pub fn format_linux_kernel(raw: Option<&str>) -> String {
    raw.map(sanitize_kernel_release)
        .unwrap_or_else(|| "unknown".to_owned())
}

#[cfg(target_os = "linux")]
mod live {
    use super::{
        PACKAGE_UDEV_RULE_NAME, detect_install_kind, detect_session_type_from_env,
        format_linux_kernel, inspect_sysfs_usb_tree, inspect_udev_rules, parse_os_release,
    };
    use crate::diagnostics::devices::SystemUsbDevice;
    use crate::diagnostics::{
        AccessCheckResult, LinuxInstallKind, LinuxNodeAccess, LinuxUdevSummary, SystemInfo,
    };
    use std::ffi::CString;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;
    use std::ptr;

    pub fn collect_system_info() -> SystemInfo {
        let os_release = fs::read_to_string("/etc/os-release").unwrap_or_default();
        let distro = parse_os_release(&os_release);
        let kernel_raw = fs::read_to_string("/proc/sys/kernel/osrelease").ok();
        let kernel = format_linux_kernel(kernel_raw.as_deref());
        let session = detect_session_type_from_env(
            std::env::var("XDG_SESSION_TYPE").ok().as_deref(),
            std::env::var("WAYLAND_DISPLAY").ok().as_deref(),
            std::env::var("DISPLAY").ok().as_deref(),
            std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok().as_deref(),
        );
        let exe_in_usr_bin = std::env::current_exe()
            .ok()
            .is_some_and(|path| path.starts_with("/usr/bin") || path.starts_with("/usr/local/bin"));
        let package_rule_present =
            Path::new("/usr/lib/udev/rules.d").join(PACKAGE_UDEV_RULE_NAME).exists();
        let install_kind = detect_install_kind(&distro, exe_in_usr_bin, package_rule_present);

        SystemInfo {
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            os_name: "Linux".to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            linux_distro: Some(distro.display_name),
            linux_kernel: Some(kernel),
            session_type: Some(session),
            linux_install_kind: Some(install_kind),
        }
    }

    pub fn enumerate_fifine_usb() -> Vec<SystemUsbDevice> {
        inspect_sysfs_usb_tree(
            Path::new("/sys/bus/usb/devices"),
            Path::new("/dev"),
            &check_live_hidraw_access,
        )
    }

    pub fn inspect_live_udev(
        detected_pids: &[u16],
        install_kind: LinuxInstallKind,
    ) -> LinuxUdevSummary {
        inspect_udev_rules(
            Path::new("/etc/udev/rules.d"),
            Path::new("/usr/lib/udev/rules.d"),
            detected_pids,
            install_kind,
        )
    }

    /// Checks node existence, permissions, POSIX ACL (`uaccess`), and effective R/W access
    /// for the current user via `access(2)` without opening the HID stream.
    fn check_live_hidraw_access(dev_path: &Path) -> LinuxNodeAccess {
        let Ok(meta) = fs::metadata(dev_path) else {
            return LinuxNodeAccess {
                node_present: false,
                mode_octal: None,
                has_acl: None,
                user_rw: AccessCheckResult::NotFound,
            };
        };
        let mode_octal = Some((meta.mode() & 0o7777) as u16);

        let Ok(c_path) = CString::new(dev_path.as_os_str().as_bytes()) else {
            return LinuxNodeAccess {
                node_present: true,
                mode_octal,
                has_acl: None,
                user_rw: AccessCheckResult::Unknown,
            };
        };

        let acl_attr = c"system.posix_acl_access";
        let acl_res = unsafe { libc::getxattr(c_path.as_ptr(), acl_attr.as_ptr(), ptr::null_mut(), 0) };
        let has_acl = if acl_res >= 0 {
            Some(true)
        } else {
            let err = std::io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::ENODATA) => Some(false),
                _ => None,
            }
        };

        let access_res = unsafe { libc::access(c_path.as_ptr(), libc::R_OK | libc::W_OK) };
        let user_rw = if access_res == 0 {
            AccessCheckResult::Allowed
        } else {
            let code = std::io::Error::last_os_error().raw_os_error();
            match code {
                Some(libc::ENOENT) => AccessCheckResult::NotFound,
                Some(c) => AccessCheckResult::Denied { os_code: Some(c) },
                None => AccessCheckResult::Denied { os_code: None },
            }
        };

        LinuxNodeAccess {
            node_present: true,
            mode_octal,
            has_acl,
            user_rw,
        }
    }
}

#[cfg(target_os = "linux")]
pub use live::{collect_system_info, enumerate_fifine_usb, inspect_live_udev};
