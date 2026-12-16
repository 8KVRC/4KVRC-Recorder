//! VRChat.exe の検出。

use windows::Win32::Foundation::{CloseHandle, FILETIME};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

/// 名前が `VRChat.exe` のプロセスの (PID, 開始時刻) 一覧。
fn vrchat_processes() -> Vec<(u32, u64)> {
    let mut found = Vec::new();
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return found;
        };
        let mut entry = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut ok = Process32FirstW(snapshot, &mut entry).is_ok();
        while ok {
            let length = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..length]);
            if name.eq_ignore_ascii_case("VRChat.exe") {
                found.push((entry.th32ProcessID, process_start_time(entry.th32ProcessID)));
            }
            ok = Process32NextW(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
    }
    found
}

fn process_start_time(process_id: u32) -> u64 {
    unsafe {
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id) else {
            return 0;
        };
        let (mut creation, mut exit, mut kernel, mut user) =
            (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        let time = if GetProcessTimes(process, &mut creation, &mut exit, &mut kernel, &mut user).is_ok() {
            ((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64
        } else {
            0
        };
        let _ = CloseHandle(process);
        time
    }
}

pub fn is_vrchat_running() -> bool {
    !vrchat_processes().is_empty()
}

/// 最も新しく起動した VRChat.exe の PID。
pub fn latest_vrchat_process_id() -> Option<u32> {
    vrchat_processes().into_iter().max_by_key(|&(_, started)| started).map(|(pid, _)| pid)
}
