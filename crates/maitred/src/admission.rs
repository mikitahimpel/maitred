//! Whether a waiting request may take its lock now: queue order, capacity, groups, priority
//! and the Mac's load. A pure function of a snapshot, so it can be tested without a daemon.

use std::collections::BTreeMap;

use crate::config::{GroupTable, Lock};
use crate::system::Load;

const BYTES_PER_GB: f64 = 1024.0 * 1024.0 * 1024.0;
const PERCENT: f64 = 100.0;

/// A lock someone holds, as admission sees it.
pub struct Holding<'a> {
    pub lock: &'a str,
    pub group: Option<&'a str>,
    pub memory_bytes: u64,
    pub cpu_cores: f64,
    /// Started too recently for its load to show in the measurements yet.
    pub warming: bool,
}

/// A request waiting for its lock, as admission sees it.
pub struct Waiting<'a> {
    pub ticket: u64,
    pub lock: &'a str,
    pub priority: i32,
    /// Its last refusal was the Mac's load, not a queue or capacity.
    pub blocked_by_load: bool,
}

#[derive(Debug, PartialEq)]
pub enum Refusal {
    Queue(String),
    Capacity(String),
    Load(String),
}

impl Refusal {
    pub fn reason(&self) -> &str {
        match self {
            Refusal::Queue(reason) | Refusal::Capacity(reason) | Refusal::Load(reason) => reason,
        }
    }

    pub fn is_load(&self) -> bool {
        matches!(self, Refusal::Load(_))
    }
}

pub struct Snapshot<'a> {
    pub holdings: &'a [Holding<'a>],
    pub waiters: &'a [Waiting<'a>],
    pub groups: &'a BTreeMap<String, GroupTable>,
    pub load: Load,
}

/// Memory and cores taken by work that started too recently to show in the load.
pub fn reserved(holdings: &[Holding]) -> (u64, f64) {
    let warming = holdings.iter().filter(|holding| holding.warming);
    warming.fold((0, 0.0), |(memory, cores), holding| {
        (memory + holding.memory_bytes, cores + holding.cpu_cores)
    })
}

/// Why `ticket` may not take lock `name` now, or `None` when it may.
pub fn refusal(snapshot: &Snapshot, ticket: u64, name: &str, lock: &Lock) -> Option<Refusal> {
    queue_refusal(snapshot, ticket, name)
        .or_else(|| capacity_refusal(snapshot, name, lock))
        .or_else(|| group_refusal(snapshot, lock))
        .or_else(|| starting_refusal(snapshot, name, lock))
        .or_else(|| priority_refusal(snapshot, ticket, lock))
        .or_else(|| pressure_refusal(snapshot, lock))
        .or_else(|| memory_refusal(snapshot, lock))
        .or_else(|| cpu_refusal(snapshot, lock))
}

fn queue_refusal(snapshot: &Snapshot, ticket: u64, name: &str) -> Option<Refusal> {
    let waiters = snapshot.waiters.iter();
    let ahead = waiters
        .filter(|w| w.lock == name && w.ticket < ticket)
        .count();
    (ahead > 0).then(|| Refusal::Queue(format!("{ahead} ahead in the queue for {name}")))
}

fn capacity_refusal(snapshot: &Snapshot, name: &str, lock: &Lock) -> Option<Refusal> {
    let in_use = snapshot
        .holdings
        .iter()
        .filter(|holding| holding.lock == name)
        .count();
    let full = in_use as u32 >= lock.capacity;
    let capacity = lock.capacity;
    full.then(|| Refusal::Capacity(format!("all {capacity} {name} locks are taken")))
}

fn group_refusal(snapshot: &Snapshot, lock: &Lock) -> Option<Refusal> {
    let group = lock.group.as_deref()?;
    let capacity = snapshot.groups.get(group)?.capacity;
    let in_use = snapshot
        .holdings
        .iter()
        .filter(|h| h.group == Some(group))
        .count();
    let full = in_use as u32 >= capacity;
    full.then(|| Refusal::Capacity(format!("all {capacity} locks of group {group} are taken")))
}

/// Lets work of a higher priority that waits for the Mac's load go first.
/// Refuses while `starts_at_once` instances of this lock are still in their warmup: a
/// simulator boot alone keeps several cores busy for a minute.
fn starting_refusal(snapshot: &Snapshot, name: &str, lock: &Lock) -> Option<Refusal> {
    let limit = lock.starts_at_once?;
    let holdings = snapshot.holdings.iter();
    let starting = holdings.filter(|h| h.lock == name && h.warming).count();
    let full = starting as u32 >= limit;
    full.then(|| Refusal::Capacity(format!("{starting} {name} still starting")))
}

fn priority_refusal(snapshot: &Snapshot, ticket: u64, lock: &Lock) -> Option<Refusal> {
    let mut others = snapshot.waiters.iter().filter(|w| w.ticket != ticket);
    let first = others.find(|w| w.blocked_by_load && w.priority > lock.priority)?;
    let reason = format!("{} (priority {}) goes first", first.lock, first.priority);
    Some(Refusal::Load(reason))
}

fn pressure_refusal(snapshot: &Snapshot, lock: &Lock) -> Option<Refusal> {
    let pressure = snapshot.load.pressure?;
    let high = pressure >= lock.block_at;
    high.then(|| Refusal::Load(format!("memory pressure is {}", pressure.name())))
}

/// Refuses when this lock's expected memory would leave less than the minimum free. With
/// nothing of maitred's running, only the minimum itself counts, so one big job never
/// waits forever on its own estimate.
fn memory_refusal(snapshot: &Snapshot, lock: &Lock) -> Option<Refusal> {
    let available = snapshot.load.available_bytes?;
    let (reserved_bytes, _) = reserved(snapshot.holdings);
    let left_now = available.saturating_sub(reserved_bytes);
    let cost = if snapshot.holdings.is_empty() {
        0
    } else {
        lock.memory_bytes
    };
    let left_after = left_now.saturating_sub(cost);
    if left_after >= lock.min_free_memory_bytes {
        return None;
    }
    let reason = format!(
        "{:.1} GB of memory free, {:.1} GB held for work just started, \
         this needs {:.1} GB and keeps {:.1} GB free",
        gigabytes(available),
        gigabytes(reserved_bytes),
        gigabytes(cost),
        gigabytes(lock.min_free_memory_bytes),
    );
    Some(Refusal::Load(reason))
}

/// Refuses when the CPU, with the cores of work just started and of this lock, would be
/// busier than the limit. A lone job always may go: one build at a time is never the
/// trouble, and other programs must not keep everything waiting.
fn cpu_refusal(snapshot: &Snapshot, lock: &Lock) -> Option<Refusal> {
    if snapshot.holdings.is_empty() {
        return None;
    }
    let busy = snapshot.load.cpu_busy_percent?;
    let (_, reserved_cores) = reserved(snapshot.holdings);
    let added = (reserved_cores + lock.cpu_cores) / snapshot.load.cores * PERCENT;
    let would_be = busy + added;
    if would_be <= lock.max_cpu_percent {
        return None;
    }
    let reason = format!(
        "the CPU would be {would_be:.0}% busy (now {busy:.0}%), the limit is {:.0}%",
        lock.max_cpu_percent,
    );
    Some(Refusal::Load(reason))
}

pub fn gigabytes(bytes: u64) -> f64 {
    bytes as f64 / BYTES_PER_GB
}

#[cfg(test)]
mod tests;
