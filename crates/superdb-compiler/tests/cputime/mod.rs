//! The CPU time of the calling thread, for the tests that check that time
//! grows linearly: unlike the time elapsed, other threads and processes
//! don't add to it, so a loaded machine doesn't fail them.

use std::time::Duration;

/// The CPU time the calling thread has used, from its cycle count, taken
/// as 3 GHz: Windows counts a thread's CPU time (GetThreadTimes) only in
/// clock ticks of about 15.6 ms, too coarse for these tests, which compare
/// times with each other.
#[cfg(windows)]
pub fn thread_cpu_time() -> Duration {
    use windows_sys::Win32::System::Threading::GetCurrentThread;
    use windows_sys::Win32::System::WindowsProgramming::QueryThreadCycleTime;
    let mut cycles = 0u64;
    // SAFETY: QueryThreadCycleTime writes the count, which outlives the
    // call, for the pseudo-handle of the calling thread.
    let ok = unsafe { QueryThreadCycleTime(GetCurrentThread(), &mut cycles) };
    assert_ne!(ok, 0, "QueryThreadCycleTime failed");
    Duration::from_nanos(cycles / 3)
}

/// The CPU time the calling thread has used.
#[cfg(unix)]
pub fn thread_cpu_time() -> Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes the time to ts, which outlives the call.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    assert_eq!(rc, 0, "clock_gettime failed");
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}
