//! When this machine was started, and what it had written out by then.

use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

/// When this machine was started, by the clock as it is now. `None` where the system
/// doesn't say.
///
/// Waking up isn't a start. Neither is Windows' fast startup, which brings back what a
/// shutdown has saved.
pub fn machine_start() -> Option<SystemTime> {
    static START: OnceLock<Option<SystemTime>> = OnceLock::new();
    *START.get_or_init(ask)
}

/// Whether the content of a file from `time` is on the disk if its size is. NTFS stores the size
/// first, and a power cut in between leaves a file full of zeros. Only a shutdown says that
/// everything from before it is there. Other systems leave such a file empty, or without a name.
pub fn is_written_out(time: SystemTime) -> bool {
    #[cfg(windows)]
    {
        static SHUTDOWN: OnceLock<Option<SystemTime>> = OnceLock::new();
        let shutdown = SHUTDOWN.get_or_init(last_shutdown);
        shutdown.is_none_or(|shutdown| time <= shutdown)
    }
    #[cfg(not(windows))]
    {
        let _ = time;
        true
    }
}

/// After a power cut that is still the one before it.
#[cfg(windows)]
fn last_shutdown() -> Option<SystemTime> {
    #[link(name = "advapi32")]
    unsafe extern "system" {
        #[link_name = "RegGetValueW"]
        fn registry_value(
            root: isize,
            key: *const u16,
            name: *const u16,
            kinds: u32,
            kind: *mut u32,
            value: *mut u64,
            size: *mut u32,
        ) -> i32;
    }
    const LOCAL_MACHINE: isize = 0x8000_0002_u32 as i32 as isize;
    let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain([0]).collect() };
    let key = wide(r"SYSTEM\CurrentControlSet\Control\Windows");
    let name = wide("ShutdownTime");
    let (mut value, mut size) = (0, 8);
    let kind = std::ptr::null_mut();
    // SAFETY: both names end with a zero, and `size` is the room that `value` has. 8 is for
    // binary data.
    let failed = unsafe {
        registry_value(
            LOCAL_MACHINE,
            key.as_ptr(),
            name.as_ptr(),
            8,
            kind,
            &mut value,
            &mut size,
        )
    };
    // In steps of 100 ns since 1601.
    let since_1970 =
        Duration::from_micros(value / 10).checked_sub(Duration::from_secs(11_644_473_600))?;
    (failed == 0).then(|| SystemTime::UNIX_EPOCH + since_1970)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn ask() -> Option<SystemTime> {
    // SAFETY: `clock_gettime` fills the `timespec` it is given, and all zeros are one.
    let mut up: libc::timespec = unsafe { std::mem::zeroed() };
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut up) } != 0 {
        return None;
    }
    let up = Duration::new(up.tv_sec.try_into().ok()?, up.tv_nsec.try_into().ok()?);
    SystemTime::now().checked_sub(up)
}

#[cfg(target_os = "macos")]
fn ask() -> Option<SystemTime> {
    // SAFETY: all zeros are a `timeval`.
    let mut start: libc::timeval = unsafe { std::mem::zeroed() };
    let mut size = std::mem::size_of_val(&start);
    // SAFETY: the name ends with a zero, and `size` is the room that `start` has.
    let answer = unsafe {
        libc::sysctlbyname(
            c"kern.boottime".as_ptr(),
            (&raw mut start).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if answer != 0 || size != std::mem::size_of_val(&start) {
        return None;
    }
    let micros = Duration::from_micros(start.tv_usec.try_into().ok()?);
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(start.tv_sec.try_into().ok()?) + micros)
}

#[cfg(windows)]
fn ask() -> Option<SystemTime> {
    unsafe extern "system" {
        #[link_name = "GetTickCount64"]
        fn milliseconds_up() -> u64;
    }
    // SAFETY: it takes nothing and always answers.
    SystemTime::now().checked_sub(Duration::from_millis(unsafe { milliseconds_up() }))
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    windows
)))]
fn ask() -> Option<SystemTime> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `/proc/stat` has the start in seconds since 1970.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_start_is_the_one_that_the_kernel_tells() {
        let stat = std::fs::read_to_string("/proc/stat").unwrap();
        let told = stat
            .lines()
            .find_map(|line| line.strip_prefix("btime "))
            .unwrap()
            .parse()
            .unwrap();
        let start = machine_start().unwrap();
        let start = start.duration_since(SystemTime::UNIX_EPOCH).unwrap();
        assert!(start.as_secs().abs_diff(told) <= 1, "{start:?}, {told}");
    }

    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn the_start_is_in_the_past_and_does_not_move() {
        let start = machine_start().unwrap();
        assert!(start < SystemTime::now());
        let again = ask().unwrap();
        let moved = again
            .duration_since(start)
            .or_else(|_| start.duration_since(again));
        assert!(moved.unwrap() < Duration::from_secs(1));
    }

    #[cfg(windows)]
    #[test]
    fn a_shutdown_is_known_and_what_came_later_is_not_written_out() {
        let shutdown = last_shutdown().unwrap();
        assert!(shutdown < machine_start().unwrap(), "{shutdown:?}");
        assert!(is_written_out(shutdown));
        assert!(!is_written_out(SystemTime::now()));
    }
}
