//! How busy the CPU has been over the last few seconds. On macOS the load average counts
//! threads waiting on disk as well, so it climbed to 7 per core with a third of the CPU idle;
//! the kernel's tick counters say how much of the time the cores actually ran.

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The span the share is measured over: long enough to smooth out a compiler's bursts,
/// short enough to notice a build that just started.
const WINDOW: Duration = Duration::from_secs(10);
/// Ticks closer together than this are too few to measure a share from.
const MIN_SPAN: Duration = Duration::from_millis(500);

const PERCENT: f64 = 100.0;

/// Cumulative ticks of all cores in each state (user, system, idle, nice). The counters are
/// 32 bits and wrap after about a month on 18 cores, so only their differences count.
type Ticks = [u32; libc::CPU_STATE_MAX as usize];

const BUSY_STATES: [libc::c_int; 3] = [
    libc::CPU_STATE_USER,
    libc::CPU_STATE_SYSTEM,
    libc::CPU_STATE_NICE,
];

static SAMPLES: Mutex<VecDeque<(Instant, Ticks)>> = Mutex::new(VecDeque::new());

unsafe extern "C" {
    // In libc but deprecated there in favour of the mach2 crate; this one call is all we need.
    fn mach_host_self() -> libc::mach_port_t;
}

/// Records the current ticks. The daemon calls this every few seconds so that a window is
/// always at hand.
pub fn sample() {
    let Some(ticks) = read_ticks() else { return };
    let now = Instant::now();
    let mut samples = SAMPLES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    samples.push_back((now, ticks));
    // Keep one sample older than the window, as the start of the next measurement.
    while samples.len() > 2 && now - samples[1].0 > WINDOW {
        samples.pop_front();
    }
}

/// The share of CPU time that was busy over about the last [`WINDOW`], in percent.
/// `None` until two samples lie far enough apart.
pub fn busy_percent() -> Option<f64> {
    sample();
    let samples = SAMPLES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (newest_at, newest) = *samples.back()?;
    let in_window = samples.iter().find(|(at, _)| newest_at - *at <= WINDOW);
    let start = in_window.or(samples.front())?;
    if newest_at - start.0 < MIN_SPAN {
        return None;
    }
    share(start.1, newest)
}

fn share(start: Ticks, end: Ticks) -> Option<f64> {
    let spent = |state: libc::c_int| {
        let index = state as usize;
        u64::from(end[index].wrapping_sub(start[index]))
    };
    let busy: u64 = BUSY_STATES.into_iter().map(spent).sum();
    let total = busy + spent(libc::CPU_STATE_IDLE);
    (total > 0).then(|| busy as f64 / total as f64 * PERCENT)
}

fn read_ticks() -> Option<Ticks> {
    static HOST: OnceLock<libc::mach_port_t> = OnceLock::new();
    let host = *HOST.get_or_init(|| unsafe { mach_host_self() });
    let mut info = libc::host_cpu_load_info {
        cpu_ticks: [0; libc::CPU_STATE_MAX as usize],
    };
    let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
    let status = unsafe {
        libc::host_statistics(
            host,
            libc::HOST_CPU_LOAD_INFO,
            (&raw mut info).cast(),
            &mut count,
        )
    };
    if status != libc::KERN_SUCCESS {
        return None;
    }
    Some(info.cpu_ticks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_is_busy_ticks_over_all_ticks() {
        // user, system, idle, nice
        let start = [50, 50, 100, 0];
        let end = [100, 70, 125, 5];
        assert_eq!(share(start, end), Some(75.0));
        assert_eq!(share(start, start), None);
    }

    #[test]
    fn share_survives_a_counter_wrapping() {
        let start = [u32::MAX - 9, 0, u32::MAX - 9, 0];
        let end = [10, 0, 10, 0];
        assert_eq!(share(start, end), Some(50.0));
    }

    #[test]
    fn this_mac_reports_ticks() {
        let first = read_ticks().unwrap();
        let busy_loop = Instant::now();
        while busy_loop.elapsed() < Duration::from_millis(50) {}
        let second = read_ticks().unwrap();
        assert_ne!(first, second);
    }
}
