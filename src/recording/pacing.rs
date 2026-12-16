//! 60fps 周期で受信ループを回すための高分解能タイマー。
//!
//! v1 は PeriodicTimer を使っていた。遅れた周期はまとめて 1 回だけ発火する (取りこぼしを
//! 連続発火で取り戻さない) 点も同じにしている。

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CREATE_WAITABLE_TIMER_MANUAL_RESET, CreateWaitableTimerExW,
    SetWaitableTimer, TIMER_ALL_ACCESS, WaitForSingleObject,
};

pub struct FrameTimer {
    period: Duration,
    next: Instant,
    timer: Option<HANDLE>,
}

impl FrameTimer {
    pub fn new(period: Duration) -> Self {
        let timer = unsafe {
            CreateWaitableTimerExW(
                None,
                None,
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION | CREATE_WAITABLE_TIMER_MANUAL_RESET,
                TIMER_ALL_ACCESS.0,
            )
        }
        .ok();
        Self { period, next: Instant::now() + period, timer }
    }

    /// 次の周期まで待つ。
    pub fn wait_next_tick(&mut self) {
        let now = Instant::now();
        if self.next > now {
            self.sleep(self.next - now);
        }
        let now = Instant::now();
        self.next += self.period;
        if self.next <= now {
            // 1 周期以上遅れた場合は、取りこぼした周期を飛ばす。
            self.next = now + self.period;
        }
    }

    fn sleep(&self, duration: Duration) {
        match self.timer {
            Some(timer) => unsafe {
                // 負の値は相対時間 (100ns 単位)。
                let due = -((duration.as_nanos() / 100).max(1) as i64);
                if SetWaitableTimer(timer, &due, 0, None, None, false).is_ok() {
                    WaitForSingleObject(timer, (duration.as_millis() as u32).saturating_add(50));
                } else {
                    std::thread::sleep(duration);
                }
            },
            None => std::thread::sleep(duration),
        }
    }
}

impl Drop for FrameTimer {
    fn drop(&mut self) {
        if let Some(timer) = self.timer.take() {
            unsafe {
                let _ = CloseHandle(timer);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticks_at_roughly_sixty_hertz() {
        let mut timer = FrameTimer::new(Duration::from_secs_f64(1.0 / 60.0));
        let started = Instant::now();
        for _ in 0..30 {
            timer.wait_next_tick();
        }
        let elapsed = started.elapsed().as_secs_f64();
        assert!((0.4..0.75).contains(&elapsed), "30 ticks took {elapsed:.3}s");
    }

    #[test]
    fn skips_missed_ticks() {
        let mut timer = FrameTimer::new(Duration::from_millis(10));
        std::thread::sleep(Duration::from_millis(80));
        let started = Instant::now();
        timer.wait_next_tick(); // 遅れているので即座に返る
        timer.wait_next_tick(); // 次は 1 周期待つ
        assert!(started.elapsed() >= Duration::from_millis(8));
    }
}
