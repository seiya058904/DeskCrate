//! An animation clock that leaves the STA available for input and sent messages.

use std::time::Duration;

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::Graphics::Dwm::{DWM_TIMING_INFO, DwmGetCompositionTimingInfo};
use windows::Win32::System::Threading::{
    CreateWaitableTimerExW, SYNCHRONIZATION_SYNCHRONIZE, SetWaitableTimer, TIMER_MODIFY_STATE,
};
use windows::core::PCWSTR;

pub fn period() -> Duration {
    let mut timing = DWM_TIMING_INFO { cbSize: size_of::<DWM_TIMING_INFO>() as u32, ..Default::default() };
    if unsafe { DwmGetCompositionTimingInfo(HWND::default(), &mut timing) }.is_ok() {
        let refresh = timing.rateRefresh;
        let hz = refresh.uiNumerator as f64 / refresh.uiDenominator as f64;
        if (24.0..=1000.0).contains(&hz) {
            return Duration::from_secs_f64(1.0 / hz);
        }
    }
    Duration::from_secs_f64(1.0 / 60.0)
}

pub struct Timer(HANDLE);

impl Timer {
    pub fn new() -> Option<Self> {
        // CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, available since Windows 10 1803.
        // Older systems use the message wait's deadline timeout instead.
        const HIGH_RESOLUTION: u32 = 2;
        let access = SYNCHRONIZATION_SYNCHRONIZE | TIMER_MODIFY_STATE;
        unsafe { CreateWaitableTimerExW(None, PCWSTR::null(), HIGH_RESOLUTION, access.0).ok().map(Self) }
    }

    pub fn arm(&self, delay: Duration) -> Option<HANDLE> {
        let relative = -(delay.as_nanos().div_ceil(100).max(1) as i64);
        unsafe { SetWaitableTimer(self.0, &relative, 0, None, None, false).ok().map(|_| self.0) }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
