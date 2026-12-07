//! Timing of the soundboard's mixing thread: the QPC clock (the stamps of
//! the recorder's tap), MMCSS ("Pro Audio") so the thread is scheduled
//! ahead of ordinary work, and a high-resolution waitable timer for its
//! short sleeps (a plain sleep rounds up to the 15.6 ms system tick).
#![allow(unsafe_code)]

use std::time::Duration;

use windows::core::w;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateWaitableTimerExW,
    SetWaitableTimer, WaitForSingleObject, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, INFINITE,
    TIMER_ALL_ACCESS,
};

/// QPC ticks now.
pub fn qpc_now() -> u64 {
    let mut ticks = 0i64;
    // SAFETY: plain call into a local; never fails on Windows XP and later.
    drop(unsafe { QueryPerformanceCounter(&mut ticks) });
    u64::try_from(ticks).unwrap_or(0)
}

/// QPC ticks per second (fixed at boot).
pub fn qpc_frequency() -> u64 {
    let mut frequency = 0i64;
    // SAFETY: as above.
    drop(unsafe { QueryPerformanceFrequency(&mut frequency) });
    u64::try_from(frequency).unwrap_or(0).max(1)
}

/// The calling thread in the MMCSS "Pro Audio" task until dropped. Not
/// `Send`: it must be reverted on the thread it was set on.
pub struct MmcssScope {
    handle: HANDLE,
    _thread: std::marker::PhantomData<*const ()>,
}

impl MmcssScope {
    /// `Err` when MMCSS refuses (the service is off): the thread then runs
    /// at its normal priority.
    pub fn enter() -> Result<MmcssScope, String> {
        let mut task = 0u32;
        // SAFETY: a constant task name and a local index.
        let handle = unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task) }
            .map_err(|error| error.message())?;
        Ok(MmcssScope {
            handle,
            _thread: std::marker::PhantomData,
        })
    }
}

impl Drop for MmcssScope {
    fn drop(&mut self) {
        // SAFETY: the handle `enter` got, on the same thread (not `Send`).
        drop(unsafe { AvRevertMmThreadCharacteristics(self.handle) });
    }
}

/// A high-resolution waitable timer (Windows 10 1803 and later).
pub struct HiResTimer {
    handle: HANDLE,
}

// SAFETY: a timer handle may be waited on and closed from any thread.
unsafe impl Send for HiResTimer {}

impl HiResTimer {
    pub fn new() -> Result<HiResTimer, String> {
        // SAFETY: an unnamed timer, default security.
        let handle = unsafe {
            CreateWaitableTimerExW(
                None,
                None,
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
        }
        .map_err(|error| error.message())?;
        Ok(HiResTimer { handle })
    }

    /// Sleeps for about `duration` (to within a fraction of a millisecond).
    pub fn sleep(&self, duration: Duration) -> Result<(), String> {
        // Relative due time, in 100 ns units, negative.
        let units = i64::try_from(duration.as_nanos() / 100).unwrap_or(i64::MAX);
        let due = -units.max(1);
        // SAFETY: a live timer handle, a local due time, no completion routine.
        unsafe { SetWaitableTimer(self.handle, &due, 0, None, None, false) }
            .map_err(|error| error.message())?;
        // SAFETY: waits on the live handle.
        let waited = unsafe { WaitForSingleObject(self.handle, INFINITE) };
        if waited == WAIT_OBJECT_0 {
            Ok(())
        } else {
            Err(windows::core::Error::from_thread().message())
        }
    }
}

impl Drop for HiResTimer {
    fn drop(&mut self) {
        // SAFETY: closes the handle `new` created, once.
        drop(unsafe { CloseHandle(self.handle) });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn the_qpc_clock_runs_forward_at_its_frequency() {
        let frequency = qpc_frequency();
        assert!(frequency >= 1_000_000, "{frequency} Hz");
        let start = (qpc_now(), Instant::now());
        std::thread::sleep(Duration::from_millis(30));
        let ticks = qpc_now() - start.0;
        let elapsed = start.1.elapsed().as_secs_f64();
        let measured = ticks as f64 / frequency as f64;
        assert!(
            (measured - elapsed).abs() < 0.005,
            "{measured} s vs {elapsed} s"
        );
    }

    #[test]
    fn the_timer_sleeps_finer_than_the_system_tick() {
        let timer = HiResTimer::new().unwrap();
        let start = Instant::now();
        for _ in 0..20 {
            timer.sleep(Duration::from_millis(2)).unwrap();
        }
        let each = start.elapsed().as_secs_f64() / 20.0;
        // A plain sleep would round each up to about 15.6 ms.
        assert!(each > 0.0019 && each < 0.010, "{each} s per 2 ms sleep");
    }

    #[test]
    fn a_dropped_timer_gives_its_handle_back() {
        use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
        let handles = || {
            let mut count = 0;
            // SAFETY: the pseudo-handle of this process, a local count.
            unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) }.unwrap();
            count
        };
        drop(HiResTimer::new().unwrap());
        let before = handles();
        for _ in 0..100 {
            drop(HiResTimer::new().unwrap());
        }
        let after = handles();
        assert!(after < before + 10, "{before} handles, then {after}");
    }

    #[test]
    fn mmcss_is_entered_and_left_on_its_thread() {
        std::thread::spawn(|| {
            // MMCSS may be off on a server (the CI runner): not an error.
            if let Ok(scope) = MmcssScope::enter() {
                drop(scope);
                // Entered again after leaving: the first scope was reverted.
                assert!(MmcssScope::enter().is_ok());
            }
        })
        .join()
        .unwrap();
    }
}
