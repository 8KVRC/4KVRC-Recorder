//! VRChat と同じ高性能 GPU で Spout を受信できるよう、Windows のグラフィックス設定
//! (`HKCU\Software\Microsoft\DirectX\UserGpuPreferences`) に高パフォーマンスを登録する。

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE, RegCloseKey,
    RegCreateKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::core::PCWSTR;

use crate::logger::FileLogger;
use crate::win::wide;

const REGISTRY_PATH: &str = r"Software\Microsoft\DirectX\UserGpuPreferences";

/// 新しく登録した場合は `true` (設定を反映させるために再起動が必要)。
pub fn ensure_high_performance(logger: &FileLogger) -> bool {
    match try_ensure() {
        Ok(Some(path)) => {
            logger.info(format!("Registered high-performance GPU preference: {path}"));
            true
        }
        Ok(None) => false,
        Err(message) => {
            logger.warn(format!("GPU優先設定を登録できませんでした: {message}"));
            false
        }
    }
}

fn try_ensure() -> Result<Option<String>, String> {
    let executable = std::env::current_exe().map_err(|e| e.to_string())?;
    let executable = executable.to_string_lossy().into_owned();
    if executable.trim().is_empty() {
        return Ok(None);
    }

    let key = RegistryKey::create(REGISTRY_PATH)?;
    let current = key.read_string(&executable)?.unwrap_or_default();
    if current.to_ascii_lowercase().contains("gpupreference=2;") {
        return Ok(None);
    }
    let updated = format!("{}GpuPreference=2;", remove_gpu_preference(&current));
    key.write_string(&executable, &updated)?;
    Ok(Some(executable))
}

/// `GpuPreference=<数字>;` を (大文字小文字を区別せず) 取り除き、ほかの設定は残す。
fn remove_gpu_preference(value: &str) -> String {
    const NAME: &str = "gpupreference=";
    let lower = value.to_ascii_lowercase();
    let mut result = String::new();
    let mut index = 0;
    while index < value.len() {
        if lower[index..].starts_with(NAME) {
            let digits_start = index + NAME.len();
            let digits = lower[digits_start..].bytes().take_while(|b| b.is_ascii_digit()).count();
            let end = digits_start + digits;
            if digits > 0 && lower[end..].starts_with(';') {
                index = end + 1;
                continue;
            }
        }
        let ch = value[index..].chars().next().unwrap();
        result.push(ch);
        index += ch.len_utf8();
    }
    result
}

struct RegistryKey(HKEY);

impl RegistryKey {
    fn create(path: &str) -> Result<Self, String> {
        let path = wide(path);
        let mut key = HKEY::default();
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(path.as_ptr()),
                None,
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_READ | KEY_WRITE,
                None,
                &mut key,
                None,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(format!("RegCreateKeyEx failed: {}", status.0));
        }
        Ok(Self(key))
    }

    fn read_string(&self, name: &str) -> Result<Option<String>, String> {
        let name = wide(name);
        let mut kind = REG_VALUE_TYPE::default();
        let mut size = 0u32;
        let status = unsafe {
            RegQueryValueExW(self.0, PCWSTR(name.as_ptr()), None, Some(&mut kind), None, Some(&mut size))
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if status != ERROR_SUCCESS {
            return Err(format!("RegQueryValueEx failed: {}", status.0));
        }
        if kind != REG_SZ {
            return Ok(None);
        }
        let mut buffer = vec![0u16; (size as usize).div_ceil(2) + 1];
        let mut size = (buffer.len() * 2) as u32;
        let status = unsafe {
            RegQueryValueExW(
                self.0,
                PCWSTR(name.as_ptr()),
                None,
                None,
                Some(buffer.as_mut_ptr().cast()),
                Some(&mut size),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(format!("RegQueryValueEx failed: {}", status.0));
        }
        let length = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
        Ok(Some(String::from_utf16_lossy(&buffer[..length])))
    }

    fn write_string(&self, name: &str, value: &str) -> Result<(), String> {
        let name = wide(name);
        let value = wide(value);
        let bytes = unsafe { std::slice::from_raw_parts(value.as_ptr().cast::<u8>(), value.len() * 2) };
        let status = unsafe { RegSetValueExW(self.0, PCWSTR(name.as_ptr()), None, REG_SZ, Some(bytes)) };
        if status != ERROR_SUCCESS {
            return Err(format!("RegSetValueEx failed: {}", status.0));
        }
        Ok(())
    }
}

impl Drop for RegistryKey {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::remove_gpu_preference;

    #[test]
    fn keeps_other_preferences() {
        assert_eq!(remove_gpu_preference("SwapEffectUpgradeEnable=1;GpuPreference=1;"), "SwapEffectUpgradeEnable=1;");
        assert_eq!(remove_gpu_preference("gpupreference=0;VRROptimizeEnable=0;"), "VRROptimizeEnable=0;");
        assert_eq!(remove_gpu_preference(""), "");
        assert_eq!(remove_gpu_preference("GpuPreference=;"), "GpuPreference=;");
    }
}
