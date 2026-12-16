//! ffmpeg の CPU 配置と優先度。
//!
//! ffmpeg はすべて 1 つのジョブ オブジェクトに入れ、ジョブに CPU の割り当てを付ける
//! (このソフト自身は CPU セットで置く。`crate::cpu::place_self` を参照)。
//! 録画中にこのソフトが落ちても ffmpeg が標準入力の終わりを受けて動画を確定できるよう、
//! ジョブを閉じたときに中のプロセスを終わらせる設定 (KILL_ON_JOB_CLOSE) は付けない。

use std::os::windows::io::AsRawHandle;
use std::process::Child;
use std::sync::OnceLock;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectGroupInformationEx, SetInformationJobObject,
};
use windows::Win32::System::SystemInformation::GROUP_AFFINITY;
use windows::Win32::System::Threading::{
    GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling,
    SetProcessInformation,
};

/// ffmpeg の優先度 (ABOVE_NORMAL_PRIORITY_CLASS)。実時間で 60fps を受け取り続けるため、
/// 同じ CPU にいるほかのバックグラウンド処理より少しだけ優先する。
pub const FFMPEG_PRIORITY_CLASS: u32 = 0x0000_8000;

struct Job(HANDLE);
// ジョブのハンドルはどのスレッドから使ってもよい
unsafe impl Send for Job {}
unsafe impl Sync for Job {}

fn job() -> Option<&'static Job> {
    static JOB: OnceLock<Option<Job>> = OnceLock::new();
    JOB.get_or_init(|| unsafe { CreateJobObjectW(None, None).ok().map(Job) }).as_ref()
}

/// ジョブの中のプロセス (これから入れるものも) を、グループ `group` の `mask` の CPU だけで動かす。
pub fn set_affinity(group: u16, mask: u64) -> Result<(), String> {
    let job = job().ok_or("ジョブ オブジェクトを作れません")?;
    let affinity = GROUP_AFFINITY { Mask: mask as usize, Group: group, Reserved: [0; 3] };
    unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectGroupInformationEx,
            &affinity as *const _ as *const _,
            std::mem::size_of::<GROUP_AFFINITY>() as u32,
        )
    }
    .map_err(|e| e.to_string())
}

/// 起動した ffmpeg をジョブに入れ、省電力のための速度制限 (EcoQoS) を受けないようにする。
pub fn adopt(child: &Child) {
    let handle = HANDLE(child.as_raw_handle());
    if let Some(job) = job() {
        unsafe {
            let _ = AssignProcessToJobObject(job.0, handle);
        }
    }
    keep_full_speed(handle);
}

/// バックグラウンド扱いでも EcoQoS (E コアへの追いやり・クロック低下) やタイマーの間引きを受けないようにする。
pub fn keep_full_speed(handle: HANDLE) -> bool {
    let set = |control: u32| {
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: control,
            StateMask: 0,
        };
        unsafe {
            SetProcessInformation(
                handle,
                ProcessPowerThrottling,
                &state as *const _ as *const std::ffi::c_void,
                std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            )
            .is_ok()
        }
    };
    let speed = set(PROCESS_POWER_THROTTLING_EXECUTION_SPEED);
    let _ = set(PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION);
    speed
}

pub fn keep_self_full_speed() -> bool {
    keep_full_speed(unsafe { GetCurrentProcess() })
}
