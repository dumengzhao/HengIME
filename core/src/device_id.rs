//! 跨平台稳定硬件设备指纹（用于确定性派生 `installation_id`）。
//!
//! 设计目标：
//! - 同一台物理设备删除 `installation.yaml`、清空用户目录甚至卸载重装输入法后，
//!   只要设备本身不变，派生出的 `installation_id` 始终一致（`<platform>-<12位大写十六进制>`）。
//! - 不直接暴露原始硬件 UUID：通过域分离 SHA-256 单向派生，兼顾隐私与稳定性。
//! - 各平台标识源：
//!   - 优先环境变量 `HENG_DEVICE_ID`（Android 注入 `ANDROID_ID`，iOS 注入 Keychain UUID）
//!   - macOS：IOKit `IOPlatformExpertDevice` 的 `IOPlatformUUID`
//!   - Windows：优先 SMBIOS System UUID（`GetSystemFirmwareTable('RSMB')`），无效时回退
//!     注册表 `HKLM\SOFTWARE\Microsoft\Cryptography\MachineGuid`
//!   - Linux：`/etc/machine-id`（回退 `/var/lib/dbus/machine-id`）

use sha2::{Digest, Sha256};

const DEVICE_ID_DOMAIN: &str = "heng-device-id-v1";

/// 过滤已知占位/垃圾硬件 ID（例如全 0、全 F、Android 模拟器经典固定占位值）。
fn is_valid_raw_id(raw: &str) -> bool {
    let s = raw.trim();
    if s.len() < 8 {
        return false;
    }
    if s.eq_ignore_ascii_case("9774d56d682e549c") {
        return false;
    }
    let hex_only: String = s.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    if hex_only.len() < 8 {
        return false;
    }
    if hex_only.bytes().all(|b| b == b'0')
        || hex_only.bytes().all(|b| b == b'f' || b == b'F')
    {
        return false;
    }
    true
}

/// 将平台名与原始硬件标识单向派生为 `<platform>-<12位大写十六进制>`。
pub fn derive_hardware_id(platform: &str, raw_hw_id: &str) -> String {
    let mut h = Sha256::new();
    h.update(DEVICE_ID_DOMAIN.as_bytes());
    h.update(b":");
    h.update(platform.as_bytes());
    h.update(b":");
    h.update(raw_hw_id.trim().as_bytes());
    let d = h.finalize();
    format!(
        "{platform}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        d[0], d[1], d[2], d[3], d[4], d[5]
    )
}

/// 获取本机确定性硬件 `installation_id`（`<platform>-<12位大写十六进制>`）。
/// 取不到有效硬件标识时返回 `None`，由调用方回退到随机持久化方案。
pub fn hardware_installation_id(platform: &str) -> Option<String> {
    if let Ok(v) = std::env::var("HENG_DEVICE_ID") {
        let trimmed = v.trim();
        if is_valid_raw_id(trimmed) {
            return Some(derive_hardware_id(platform, trimmed));
        }
    }
    let raw = platform_raw_hardware_id()?;
    if !is_valid_raw_id(&raw) {
        return None;
    }
    Some(derive_hardware_id(platform, &raw))
}

/// 从 Windows `RawSMBIOSData` 二进制缓冲解析 Type 1（System Information）的 16 字节硬件 UUID。
/// 放在通用代码里便于在所有平台跑单测验证二进制偏移解析。
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn parse_smbios_system_uuid(raw: &[u8]) -> Option<String> {
    if raw.len() < 8 {
        return None;
    }
    let declared_len = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]) as usize;
    let table_end = raw.len().min(8usize.saturating_add(declared_len));
    let table = &raw[8..table_end];
    let mut off = 0usize;
    while off + 4 <= table.len() {
        let struct_type = table[off];
        let struct_len = table[off + 1] as usize;
        if struct_len < 4 || off + struct_len > table.len() {
            break;
        }
        if struct_type == 127 {
            break; // End-of-Table
        }
        if struct_type == 1 && struct_len >= 24 {
            let uuid = &table[off + 8..off + 24];
            if !uuid.iter().all(|&b| b == 0x00) && !uuid.iter().all(|&b| b == 0xFF) {
                let mut hex = String::with_capacity(32);
                for b in uuid {
                    use std::fmt::Write;
                    let _ = write!(&mut hex, "{b:02X}");
                }
                return Some(hex);
            }
        }
        // 跳过格式化段后的双 NUL 结尾字符串表
        let mut pos = off + struct_len;
        let mut found_end = false;
        while pos + 1 < table.len() {
            if table[pos] == 0 && table[pos + 1] == 0 {
                off = pos + 2;
                found_end = true;
                break;
            }
            pos += 1;
        }
        if !found_end {
            break;
        }
    }
    None
}

// ---- macOS：XNU gethostuuid(2)（直接返回内核 IOPlatformUUID，沙盒与 IMK 进程均可用） ----

#[cfg(target_os = "macos")]
fn platform_raw_hardware_id() -> Option<String> {
    #[repr(C)]
    struct Timespec {
        tv_sec: isize,
        tv_nsec: isize,
    }
    extern "C" {
        fn gethostuuid(id: *mut u8, wait: *const Timespec) -> std::ffi::c_int;
    }
    let mut uuid = [0u8; 16];
    let wait = Timespec {
        tv_sec: 1,
        tv_nsec: 0,
    };
    let rc = unsafe { gethostuuid(uuid.as_mut_ptr(), &wait) };
    if rc != 0 {
        return None;
    }
    if uuid.iter().all(|&b| b == 0x00) || uuid.iter().all(|&b| b == 0xFF) {
        return None;
    }
    Some(format!(
        "{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        uuid[0], uuid[1], uuid[2], uuid[3],
        uuid[4], uuid[5],
        uuid[6], uuid[7],
        uuid[8], uuid[9],
        uuid[10], uuid[11], uuid[12], uuid[13], uuid[14], uuid[15],
    ))
}

// ---- Windows：SMBIOS System UUID → 回退 Registry MachineGuid ----

#[cfg(target_os = "windows")]
fn platform_raw_hardware_id() -> Option<String> {
    if let Some(uuid) = windows_smbios_uuid() {
        return Some(uuid);
    }
    windows_machine_guid()
}

#[cfg(target_os = "windows")]
fn windows_smbios_uuid() -> Option<String> {
    const PROVIDER_RSMB: u32 = u32::from_be_bytes(*b"RSMB");
    extern "system" {
        fn GetSystemFirmwareTable(
            firmware_table_provider_signature: u32,
            firmware_table_id: u32,
            p_firmware_table_buffer: *mut u8,
            buffer_size: u32,
        ) -> u32;
    }
    unsafe {
        let needed = GetSystemFirmwareTable(PROVIDER_RSMB, 0, std::ptr::null_mut(), 0);
        if needed < 8 || needed > 4 * 1024 * 1024 {
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        let written = GetSystemFirmwareTable(PROVIDER_RSMB, 0, buf.as_mut_ptr(), needed);
        if written < 8 {
            return None;
        }
        buf.truncate(written as usize);
        parse_smbios_system_uuid(&buf)
    }
}

#[cfg(target_os = "windows")]
fn windows_machine_guid() -> Option<String> {
    use std::ffi::c_void;
    use windows_sys::Win32::System::Registry::{
        RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY,
    };

    let subkey: Vec<u16> = "SOFTWARE\\Microsoft\\Cryptography\0"
        .encode_utf16()
        .collect();
    let value: Vec<u16> = "MachineGuid\0".encode_utf16().collect();
    let mut buf = [0u16; 128];
    let mut bytes = (buf.len() * std::mem::size_of::<u16>()) as u32;
    let flags = RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY;
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            value.as_ptr(),
            flags,
            std::ptr::null_mut(),
            buf.as_mut_ptr() as *mut c_void,
            &mut bytes,
        )
    };
    if rc != 0 || bytes < 2 {
        return None;
    }
    let units = (bytes as usize) / 2;
    let slice = &buf[..units.min(buf.len())];
    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    let s = String::from_utf16_lossy(&slice[..end]).trim().to_string();
    (!s.is_empty()).then_some(s)
}

// ---- Linux：/etc/machine-id → 回退 /var/lib/dbus/machine-id ----

#[cfg(all(target_os = "linux", not(target_os = "android")))]
fn platform_raw_hardware_id() -> Option<String> {
    for path in ["/etc/machine-id", "/var/lib/dbus/machine-id"] {
        if let Ok(s) = std::fs::read_to_string(path) {
            let trimmed = s.trim();
            if is_valid_raw_id(trimmed) {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

// ---- Android / iOS / 其他平台：由宿主通过 HENG_DEVICE_ID 环境变量注入 ----

#[cfg(not(any(
    target_os = "macos",
    target_os = "windows",
    all(target_os = "linux", not(target_os = "android"))
)))]
fn platform_raw_hardware_id() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derive_is_deterministic_and_formatted() {
        let a = derive_hardware_id("macos", "12345678-ABCD-EF01-2345-6789ABCDEF01");
        let b = derive_hardware_id("macos", " 12345678-ABCD-EF01-2345-6789ABCDEF01 \n");
        let c = derive_hardware_id("windows", "12345678-ABCD-EF01-2345-6789ABCDEF01");
        assert_eq!(a, b);
        assert_ne!(a, c, "跨平台域分离必须区分平台");
        assert!(a.starts_with("macos-"));
        let suffix = a.strip_prefix("macos-").unwrap();
        assert_eq!(suffix.len(), 12);
        assert!(suffix
            .bytes()
            .all(|x| x.is_ascii_digit() || (b'A'..=b'F').contains(&x)));
    }

    #[test]
    fn rejects_placeholder_raw_ids() {
        assert!(!is_valid_raw_id(""));
        assert!(!is_valid_raw_id("1234"));
        assert!(!is_valid_raw_id("00000000-0000-0000-0000-000000000000"));
        assert!(!is_valid_raw_id("FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF"));
        assert!(!is_valid_raw_id("9774d56d682e549c"));
        assert!(is_valid_raw_id("A1B2C3D4-E5F6-1234-5678-90ABCDEF1234"));
    }

    #[test]
    fn parses_smbios_type1_uuid_and_skips_bogus() {
        // 构造合法 RawSMBIOSData：Type 0 (BIOS) + Type 1 (System Info, 含 UUID) + Type 127
        let mut table = Vec::new();
        // Type 0: len=4 + string "BIOS\0\0"
        table.extend_from_slice(&[0, 4, 0, 0]);
        table.extend_from_slice(b"BIOS\0\0");
        // Type 1: len=27, offset 8..24 为 16 字节 UUID
        let mut t1 = vec![0u8; 27];
        t1[0] = 1;
        t1[1] = 27;
        for (i, slot) in t1[8..24].iter_mut().enumerate() {
            *slot = (i as u8) + 1;
        }
        table.extend_from_slice(&t1);
        table.extend_from_slice(&[0, 0]); // 空字符串表
        table.extend_from_slice(&[127, 4, 0, 0, 0, 0]);

        let mut raw = vec![0u8; 8];
        raw[4..8].copy_from_slice(&(table.len() as u32).to_le_bytes());
        raw.extend_from_slice(&table);

        assert_eq!(
            parse_smbios_system_uuid(&raw).as_deref(),
            Some("0102030405060708090A0B0C0D0E0F10")
        );

        // 全 FF 占位 UUID 必须拒绝
        let mut bogus = raw.clone();
        for b in &mut bogus[8 + 10 + 8..8 + 10 + 24] {
            *b = 0xFF;
        }
        assert!(parse_smbios_system_uuid(&bogus).is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_reads_stable_ioplatform_uuid() {
        let id1 = hardware_installation_id("macos").expect("macOS 必须能读到 IOPlatformUUID");
        let id2 = hardware_installation_id("macos").unwrap();
        assert_eq!(id1, id2);
        assert!(id1.starts_with("macos-"));
        assert_eq!(id1.len(), "macos-".len() + 12);
    }
}
