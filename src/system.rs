//! Facts about this Mac that admission depends on: memory pressure and the process tree.

use std::collections::HashMap;
use std::ffi::CString;
use std::mem::{size_of, zeroed};
use std::ptr;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Pressure {
    Normal,
    Warn,
    Critical,
}

impl Pressure {
    pub fn name(self) -> &'static str {
        match self {
            Pressure::Normal => "normal",
            Pressure::Warn => "warn",
            Pressure::Critical => "critical",
        }
    }
}

// Values of kern.memorystatus_vm_pressure_level, from xnu's sys/kern_memorystatus.h.
const PRESSURE_LEVEL_WARN: i32 = 2;
const PRESSURE_LEVEL_CRITICAL: i32 = 4;

/// Processes started between the two `proc_listallpids` calls still fit in the buffer.
const PID_SLACK: usize = 256;

/// Guards the walk up the process tree against a cycle from a reused pid.
const MAX_ANCESTOR_DEPTH: usize = 64;

pub fn memory_pressure() -> Option<Pressure> {
    let level = sysctl_i32("kern.memorystatus_vm_pressure_level")?;
    let pressure = match level {
        PRESSURE_LEVEL_CRITICAL => Pressure::Critical,
        PRESSURE_LEVEL_WARN => Pressure::Warn,
        _ => Pressure::Normal,
    };
    Some(pressure)
}

/// The share of memory the kernel counts as available, as `memory_pressure` prints it.
pub fn free_memory_percent() -> Option<u32> {
    let level = sysctl_i32("kern.memorystatus_level")?;
    Some(level.max(0) as u32)
}

/// What admission looks at, measured at one moment.
#[derive(Clone, Copy, Debug)]
pub struct Load {
    pub pressure: Option<Pressure>,
    /// Memory the kernel counts as available: free, inactive and purgeable pages.
    pub available_bytes: Option<u64>,
    pub load_average: Option<f64>,
    pub cores: f64,
}

impl Load {
    pub fn measure() -> Load {
        Load {
            pressure: memory_pressure(),
            available_bytes: available_memory_bytes(),
            load_average: load_average(),
            cores: logical_cores(),
        }
    }
}

fn available_memory_bytes() -> Option<u64> {
    const PERCENT: u64 = 100;
    let total = sysctl_u64("hw.memsize")?;
    let percent = u64::from(free_memory_percent()?);
    Some(total / PERCENT * percent)
}

/// The 1-minute load average: threads running or waiting to run.
fn load_average() -> Option<f64> {
    let mut averages = [0f64; 3];
    let filled = unsafe { libc::getloadavg(averages.as_mut_ptr(), 3) };
    (filled >= 1).then_some(averages[0])
}

fn logical_cores() -> f64 {
    let cores = sysctl_i32("hw.logicalcpu").unwrap_or(1);
    f64::from(cores.max(1))
}

fn sysctl_u64(name: &str) -> Option<u64> {
    let name = CString::new(name).ok()?;
    let mut value: u64 = 0;
    let mut size = size_of::<u64>();
    let status = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut value).cast(),
            &mut size,
            ptr::null_mut(),
            0,
        )
    };
    (status == 0).then_some(value)
}

fn sysctl_i32(name: &str) -> Option<i32> {
    let name = CString::new(name).ok()?;
    let mut value: i32 = 0;
    let mut size = size_of::<i32>();
    let status = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut value).cast(),
            &mut size,
            ptr::null_mut(),
            0,
        )
    };
    (status == 0).then_some(value)
}

pub fn pid_alive(pid: i32) -> bool {
    let status = unsafe { libc::kill(pid, 0) };
    if status == 0 {
        return true;
    }
    // EPERM: the process exists but belongs to another user.
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

pub fn send_signal(pid: i32, signal: i32) -> bool {
    unsafe { libc::kill(pid, signal) == 0 }
}

pub fn session_leader() -> i32 {
    unsafe { libc::getsid(0) }
}

struct ProcInfo {
    ppid: i32,
    name: String,
}

fn proc_info(pid: i32) -> Option<ProcInfo> {
    let mut info: libc::proc_bsdinfo = unsafe { zeroed() };
    let size = size_of::<libc::proc_bsdinfo>() as i32;
    let written =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    if written != size {
        return None;
    }
    let mut name = c_chars_to_string(&info.pbi_name);
    if name.is_empty() {
        name = c_chars_to_string(&info.pbi_comm);
    }
    Some(ProcInfo {
        ppid: info.pbi_ppid as i32,
        name,
    })
}

fn c_chars_to_string(chars: &[libc::c_char]) -> String {
    let bytes: Vec<u8> = chars
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn all_pids() -> Vec<i32> {
    let count = unsafe { libc::proc_listallpids(ptr::null_mut(), 0) };
    if count <= 0 {
        return Vec::new();
    }
    let capacity = count as usize + PID_SLACK;
    let mut pids = vec![0i32; capacity];
    let bytes = (capacity * size_of::<i32>()) as i32;
    let found = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    pids.truncate(found.max(0) as usize);
    pids
}

/// The nearest ancestor of this process whose name is one of `names`.
pub fn find_ancestor(names: &[String]) -> Option<i32> {
    let mut pid = unsafe { libc::getppid() };
    for _ in 0..MAX_ANCESTOR_DEPTH {
        let info = proc_info(pid)?;
        let name = unwrapped_name(&info.name);
        if names.iter().any(|wanted| wanted == name) {
            return Some(pid);
        }
        if info.ppid <= 1 {
            return None;
        }
        pid = info.ppid;
    }
    None
}

/// Nix's `wrapProgram` renames the real binary `.<name>-wrapped`; match it by `<name>`.
fn unwrapped_name(name: &str) -> &str {
    let name = name.strip_prefix('.').unwrap_or(name);
    name.strip_suffix("-wrapped").unwrap_or(name)
}

/// `root` followed by all of its descendants, never this process or launchd.
pub fn process_tree(root: i32) -> Vec<i32> {
    let children = children_by_parent();
    let own_pid = std::process::id() as i32;
    let mut tree = vec![root];
    let mut next = 0;
    while next < tree.len() {
        let parent = tree[next];
        next += 1;
        if let Some(kids) = children.get(&parent) {
            tree.extend(kids.iter().copied());
        }
    }
    tree.retain(|&pid| pid > 1 && pid != own_pid);
    tree
}

fn children_by_parent() -> HashMap<i32, Vec<i32>> {
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    for pid in all_pids() {
        if let Some(info) = proc_info(pid) {
            children.entry(info.ppid).or_default().push(pid);
        }
    }
    children
}
