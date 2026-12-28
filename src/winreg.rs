//! Tiny HKCU string value helpers.

use anyhow::anyhow;
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows::Win32::System::Registry::*;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Set a REG_SZ under HKCU, creating the key if needed. `name` of "" sets the default value.
pub fn set_string(subkey: &str, name: &str, value: &str) -> anyhow::Result<()> {
    unsafe {
        let mut key = HKEY::default();
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            &HSTRING::from(subkey),
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut key,
            None,
        )
        .ok()
        .map_err(|e| anyhow!("creating {subkey}: {e}"))?;
        let data = wide(value);
        let bytes = std::slice::from_raw_parts(data.as_ptr() as *const u8, data.len() * 2);
        let r = RegSetValueExW(key, &HSTRING::from(name), 0, REG_SZ, Some(bytes));
        let _ = RegCloseKey(key);
        r.ok().map_err(|e| anyhow!("writing {subkey}/{name}: {e}"))
    }
}

/// Read a REG_SZ from HKCU. None if missing or not readable.
pub fn get_string(subkey: &str, name: &str) -> Option<String> {
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, &HSTRING::from(subkey), 0, KEY_QUERY_VALUE, &mut key).is_err() {
            return None;
        }
        let mut buf = vec![0u16; 1024];
        let mut len = (buf.len() * 2) as u32;
        let mut ty = REG_VALUE_TYPE::default();
        let r = RegQueryValueExW(key, &HSTRING::from(name), None, Some(&mut ty), Some(buf.as_mut_ptr() as *mut u8), Some(&mut len));
        let _ = RegCloseKey(key);
        if r.is_err() || ty != REG_SZ {
            return None;
        }
        let n = (len as usize / 2).min(buf.len());
        let s = String::from_utf16_lossy(&buf[..n]);
        Some(s.trim_end_matches('\0').to_string())
    }
}

/// Remove a value. Missing key or value counts as success.
pub fn delete_value(subkey: &str, name: &str) -> anyhow::Result<()> {
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, &HSTRING::from(subkey), 0, KEY_SET_VALUE, &mut key).is_err() {
            return Ok(());
        }
        let r = RegDeleteValueW(key, &HSTRING::from(name));
        let _ = RegCloseKey(key);
        if r == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        r.ok().map_err(|e| anyhow!("deleting {subkey}/{name}: {e}"))
    }
}
