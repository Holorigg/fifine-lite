//! Strict allowlist sanitization and English-only OS error classification.
//!
//! Diagnostic reports must never contain serial numbers, usernames, computer names,
//! full filesystem or device paths, unique hardware IDs, raw OS error messages, or raw dumps.
use crate::device::IoErrorCategory;

/// Non-reversible 64-bit FNV-1a token for in-memory correlation of OS device paths.
/// Never written into any diagnostic report.
pub fn opaque_path_token(path: &str) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in path.as_bytes() {
        hash ^= u64::from(byte.to_ascii_lowercase());
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Collects runtime environment identifiers (username, computer/host name) so they can
/// be stripped from any sanitized string.
fn host_sensitive_tokens() -> Vec<String> {
    let mut tokens = Vec::new();
    for var in ["USER", "USERNAME", "LOGNAME", "COMPUTERNAME", "HOSTNAME"] {
        if let Ok(value) = std::env::var(var) {
            let trimmed = value.trim();
            if trimmed.len() >= 2 && !tokens.iter().any(|existing: &String| existing.eq_ignore_ascii_case(trimmed)) {
                tokens.push(trimmed.to_owned());
            }
        }
    }
    tokens
}

/// Sanitizes a USB manufacturer or product descriptor string using a strict allowlist.
/// Returns `None` if empty or if the string appears to contain sensitive data.
pub fn sanitize_usb_string(raw: Option<&str>) -> Option<String> {
    let secrets = host_sensitive_tokens();
    let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    sanitize_usb_string_with_secrets(raw, &refs)
}

/// Deterministic variant of [`sanitize_usb_string`] accepting explicit sensitive tokens for tests.
pub fn sanitize_usb_string_with_secrets(raw: Option<&str>, sensitive_tokens: &[&str]) -> Option<String> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }

    // Reject outright if it looks like a device/filesystem path, email, or GUID.
    if contains_path_or_id_marker(raw) {
        return None;
    }

    // Keep only printable ASCII characters and collapse whitespace.
    let mut cleaned = String::with_capacity(raw.len().min(64));
    let mut prev_space = false;
    for ch in raw.chars() {
        if ch.is_ascii_control() || !ch.is_ascii() {
            continue;
        }
        if ch.is_ascii_whitespace() {
            if !prev_space && !cleaned.is_empty() {
                cleaned.push(' ');
                prev_space = true;
            }
        } else if is_allowed_usb_char(ch) {
            cleaned.push(ch);
            prev_space = false;
        }
    }
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        return None;
    }

    // Filter out tokens that match host username/hostname, GUIDs, or serial-like sequences.
    let mut kept_words = Vec::new();
    for word in cleaned.split_ascii_whitespace() {
        if matches_sensitive_token(word, sensitive_tokens) || looks_like_serial_or_uid(word) {
            continue;
        }
        kept_words.push(word);
    }

    let result = kept_words.join(" ");
    let result = result.trim();
    if result.is_empty() {
        return None;
    }
    Some(truncate_ascii(result, 64))
}

/// Sanitizes a Linux distribution name (e.g. from `/etc/os-release`).
pub fn sanitize_distro_name(raw: &str) -> String {
    let secrets = host_sensitive_tokens();
    let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    sanitize_distro_name_with_secrets(raw, &refs)
}

pub fn sanitize_distro_name_with_secrets(raw: &str, sensitive_tokens: &[&str]) -> String {
    let mut out = String::new();
    let mut prev_space = false;
    for ch in raw.trim().chars() {
        if !ch.is_ascii() || ch.is_ascii_control() || matches!(ch, '\\' | '/' | '@') {
            continue;
        }
        if ch.is_ascii_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | '(' | ')' | '+' | ':') {
            out.push(ch);
            prev_space = false;
        }
    }
    let filtered: Vec<&str> = out
        .split_ascii_whitespace()
        .filter(|word| !matches_sensitive_token(word, sensitive_tokens))
        .collect();
    let joined = filtered.join(" ");
    if joined.is_empty() {
        "Linux".to_owned()
    } else {
        truncate_ascii(&joined, 64)
    }
}

/// Sanitizes a kernel release string (e.g. `6.12.6-2-cachyos`).
pub fn sanitize_kernel_release(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | '+'))
        .take(64)
        .collect();
    if cleaned.is_empty() {
        "unknown".to_owned()
    } else {
        cleaned
    }
}

fn is_allowed_usb_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, ' ' | '-' | '_' | '.' | '+' | '(' | ')' | '&')
}

fn contains_path_or_id_marker(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    if value.contains('\\') || value.contains('/') || value.contains('@') {
        return true;
    }
    if lower.contains("vid_") || lower.contains("pid_") || lower.contains("hid#") || lower.contains("usb#") {
        return true;
    }
    if lower.contains("hidraw") || lower.contains("users:") || lower.contains("c:") || lower.contains("d:") {
        return true;
    }
    if looks_like_guid(value) {
        return true;
    }
    false
}

fn looks_like_guid(value: &str) -> bool {
    let trimmed = value.trim_matches(|c| c == '{' || c == '}');
    let parts: Vec<&str> = trimmed.split('-').collect();
    if parts.len() != 5 {
        return false;
    }
    let expected = [8, 4, 4, 4, 12];
    parts
        .iter()
        .zip(expected)
        .all(|(part, len)| part.len() == len && part.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn looks_like_serial_or_uid(word: &str) -> bool {
    let stripped = word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-');
    if looks_like_guid(stripped) {
        return true;
    }
    let alnum: String = stripped.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    if alnum.len() < 10 {
        return false;
    }
    let has_digit = alnum.bytes().any(|b| b.is_ascii_digit());
    let all_hex = alnum.bytes().all(|b| b.is_ascii_hexdigit());
    let has_alpha = alnum.bytes().any(|b| b.is_ascii_alphabetic());
    // Pure digits >= 10, pure hex >= 10 with digits, or mixed alnum >= 12 (serial/UID pattern).
    (has_digit && all_hex) || (has_digit && has_alpha && alnum.len() >= 12) || alnum.bytes().all(|b| b.is_ascii_digit())
}

fn matches_sensitive_token(word: &str, sensitive_tokens: &[&str]) -> bool {
    let trimmed = word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-');
    if trimmed.is_empty() {
        return false;
    }
    sensitive_tokens
        .iter()
        .any(|secret| !secret.is_empty() && trimmed.eq_ignore_ascii_case(secret))
}

fn truncate_ascii(value: &str, max_len: usize) -> String {
    if value.len() <= max_len {
        value.to_owned()
    } else {
        value[..max_len].trim_end().to_owned()
    }
}

/// Maps a Windows Win32 error code to an English-only [`IoErrorCategory`].
pub fn classify_windows_error_code(code: u32) -> IoErrorCategory {
    match code {
        5 => IoErrorCategory::AccessDenied,              // ERROR_ACCESS_DENIED
        32 | 33 | 170 => IoErrorCategory::Busy,          // ERROR_SHARING_VIOLATION / LOCK_VIOLATION / BUSY
        2 | 3 | 1167 | 433 => IoErrorCategory::NotFound, // FILE_NOT_FOUND / PATH_NOT_FOUND / DEVICE_NOT_CONNECTED
        121 | 1460 => IoErrorCategory::Timeout,          // ERROR_SEM_TIMEOUT / ERROR_TIMEOUT
        22 | 31 | 1117 => IoErrorCategory::Disconnected, // BAD_COMMAND / GEN_FAILURE / IO_DEVICE
        _ => IoErrorCategory::Other,
    }
}

/// Maps a Linux errno value to an English-only [`IoErrorCategory`].
pub fn classify_linux_errno(errno: i32) -> IoErrorCategory {
    match errno {
        1 | 13 => IoErrorCategory::AccessDenied,         // EPERM / EACCES
        16 | 11 => IoErrorCategory::Busy,                // EBUSY / EAGAIN
        2 | 6 | 19 => IoErrorCategory::NotFound,         // ENOENT / ENXIO / ENODEV
        110 => IoErrorCategory::Timeout,                 // ETIMEDOUT
        5 | 32 | 71 | 108 => IoErrorCategory::Disconnected, // EIO / EPIPE / EPROTO / ESHUTDOWN
        _ => IoErrorCategory::Other,
    }
}

/// Classifies an OS error code for the current target platform.
pub fn classify_os_error_code(code: i32) -> IoErrorCategory {
    #[cfg(windows)]
    {
        classify_windows_error_code(code as u32)
    }
    #[cfg(not(windows))]
    {
        classify_linux_errno(code)
    }
}

/// Classifies `std::io::Error` into an English-only category and numeric code without keeping raw text.
pub fn classify_io_error(error: &std::io::Error) -> (IoErrorCategory, Option<i32>) {
    let os_code = error.raw_os_error();
    if let Some(code) = os_code {
        let mapped = classify_os_error_code(code);
        if mapped != IoErrorCategory::Other {
            return (mapped, Some(code));
        }
    }
    let category = match error.kind() {
        std::io::ErrorKind::PermissionDenied => IoErrorCategory::AccessDenied,
        std::io::ErrorKind::NotFound => IoErrorCategory::NotFound,
        std::io::ErrorKind::TimedOut => IoErrorCategory::Timeout,
        std::io::ErrorKind::BrokenPipe
        | std::io::ErrorKind::ConnectionReset
        | std::io::ErrorKind::ConnectionAborted
        | std::io::ErrorKind::NotConnected => IoErrorCategory::Disconnected,
        std::io::ErrorKind::WouldBlock => IoErrorCategory::Busy,
        _ => IoErrorCategory::Other,
    };
    (category, os_code)
}

/// Classifies a `hidapi::HidError` into an English-only category and optional numeric code.
/// Raw error text (which may be localized or contain OS device paths) is never returned.
pub fn classify_hid_error(error: &hidapi::HidError) -> (IoErrorCategory, Option<i32>) {
    match error {
        hidapi::HidError::IoError { error } => classify_io_error(error),
        hidapi::HidError::HidApiError { message } => classify_raw_error_message(message),
        hidapi::HidError::OpenHidDeviceWithDeviceInfoError { .. } => (IoErrorCategory::NotFound, None),
        _ => classify_raw_error_message(&error.to_string()),
    }
}

/// Maps arbitrary (possibly localized or path-containing) OS/hidapi error text to a fixed
/// English [`IoErrorCategory`] and optional numeric code, discarding the raw text.
pub fn classify_raw_error_message(message: &str) -> (IoErrorCategory, Option<i32>) {
    let os_code = extract_numeric_error_code(message);
    if let Some(code) = os_code {
        let by_code = classify_os_error_code(code);
        if by_code != IoErrorCategory::Other {
            return (by_code, Some(code));
        }
    }

    let lower = message.to_lowercase();
    let category = if lower.contains("permission denied")
        || lower.contains("access is denied")
        || lower.contains("access denied")
        || lower.contains("operation not permitted")
        || lower.contains("eacces")
        || lower.contains("eperm")
        || lower.contains("отказано в доступе")
        || lower.contains("нет прав")
    {
        IoErrorCategory::AccessDenied
    } else if lower.contains("sharing violation")
        || lower.contains("used by another process")
        || lower.contains("resource busy")
        || lower.contains("device or resource busy")
        || lower.contains("ebusy")
        || lower.contains("занят другим процессом")
        || lower.contains("используется другим процессом")
    {
        IoErrorCategory::Busy
    } else if lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("etimedout")
        || lower.contains("превышен таймаут")
        || lower.contains("истекло время ожидания")
    {
        IoErrorCategory::Timeout
    } else if lower.contains("no such file")
        || lower.contains("no such device")
        || lower.contains("cannot find the file")
        || lower.contains("cannot find the path")
        || lower.contains("not connected")
        || lower.contains("enodev")
        || lower.contains("enoent")
        || lower.contains("не удается найти указанный файл")
        || lower.contains("устройство не подключено")
    {
        IoErrorCategory::NotFound
    } else if lower.contains("disconnected")
        || lower.contains("broken pipe")
        || lower.contains("device removed")
        || lower.contains("отключено")
    {
        IoErrorCategory::Disconnected
    } else {
        IoErrorCategory::Other
    };
    (category, os_code)
}

fn extract_numeric_error_code(message: &str) -> Option<i32> {
    let lower = message.to_ascii_lowercase();
    for marker in ["(0x", "0x"] {
        if let Some(index) = lower.find(marker) {
            let rest = &lower[index + marker.len()..];
            let hex: String = rest.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
            if (1..=8).contains(&hex.len()) {
                if let Ok(value) = u32::from_str_radix(&hex, 16) {
                    let low16 = (value & 0xffff) as i32;
                    if low16 > 0 {
                        return Some(low16);
                    }
                }
            }
        }
    }
    for marker in ["error ", "errno ", "code ", "os error "] {
        if let Some(index) = lower.find(marker) {
            let rest = &lower[index + marker.len()..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if (1..=6).contains(&digits.len()) {
                if let Ok(value) = digits.parse::<i32>() {
                    return Some(value);
                }
            }
        }
    }
    None
}
