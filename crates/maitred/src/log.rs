//! The daemon's log lines: each starts with the local time, so waits can be measured later.

/// Writes one line to the daemon's log (its stderr) with the time in front.
macro_rules! log {
    ($($arg:tt)*) => {
        eprintln!("{} maitred: {}", $crate::log::now(), format_args!($($arg)*))
    };
}

pub(crate) use log;

const TIME_FORMAT: &std::ffi::CStr = c"%Y-%m-%d %H:%M:%S";

/// The local time as `2026-12-28 23:40:01`, or an empty string if the clock can't be read.
pub fn now() -> String {
    let seconds = unsafe { libc::time(std::ptr::null_mut()) };
    let mut parts: libc::tm = unsafe { std::mem::zeroed() };
    let converted = unsafe { libc::localtime_r(&seconds, &mut parts) };
    if converted.is_null() {
        return String::new();
    }
    let mut buffer = [0u8; 32];
    let length = unsafe {
        libc::strftime(
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            TIME_FORMAT.as_ptr(),
            &parts,
        )
    };
    String::from_utf8_lossy(&buffer[..length]).into_owned()
}
