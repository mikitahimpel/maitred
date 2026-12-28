//! Whether a waiting request may take its lock now: queue order, capacity, groups, priority
//! and the Mac's load. A pure function of a snapshot, so it can be tested without a daemon.

use std::collections::BTreeMap;

use crate::config::{GroupTable, Lock};
use crate::system::Load;

const BYTES_PER_GB: f64 = 1024.0 * 1024.0 * 1024.0;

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

/// Refuses when this lock's expected cores would push the load per core past the limit,
/// with the same exception as memory when nothing of maitred's runs.
fn cpu_refusal(snapshot: &Snapshot, lock: &Lock) -> Option<Refusal> {
    let load = snapshot.load.load_average?;
    let (_, reserved_cores) = reserved(snapshot.holdings);
    let cost = if snapshot.holdings.is_empty() {
        0.0
    } else {
        lock.cpu_cores
    };
    let per_core = (load + reserved_cores + cost) / snapshot.load.cores;
    if per_core <= lock.max_load_per_core {
        return None;
    }
    let reason = format!(
        "load would be {per_core:.1} per core (now {:.1}), the limit is {:.1}",
        load / snapshot.load.cores,
        lock.max_load_per_core,
    );
    Some(Refusal::Load(reason))
}

pub fn gigabytes(bytes: u64) -> f64 {
    bytes as f64 / BYTES_PER_GB
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::Pressure;

    const GB: u64 = 1024 * 1024 * 1024;

    fn lock(capacity: u32) -> Lock {
        Lock {
            capacity,
            block_at: Pressure::Warn,
            min_free_memory_bytes: 2 * GB,
            max_load_per_core: 1.5,
            memory_bytes: 6 * GB,
            cpu_cores: 4.0,
            warmup_seconds: 90,
            priority: 0,
            idle_release_minutes: None,
            group: None,
            plugin: None,
            env: BTreeMap::new(),
            shims: Vec::new(),
            reconcile: false,
            hand_over: false,
        }
    }

    fn calm() -> Load {
        Load {
            pressure: Some(Pressure::Normal),
            available_bytes: Some(32 * GB),
            load_average: Some(2.0),
            cores: 10.0,
        }
    }

    fn holding(lock: &str, warming: bool) -> Holding<'_> {
        Holding {
            lock,
            group: None,
            memory_bytes: 6 * GB,
            cpu_cores: 4.0,
            warming,
        }
    }

    fn decide(
        holdings: &[Holding],
        waiters: &[Waiting],
        load: Load,
        lock: &Lock,
    ) -> Option<Refusal> {
        let groups = BTreeMap::new();
        let snapshot = Snapshot {
            holdings,
            waiters,
            groups: &groups,
            load,
        };
        refusal(&snapshot, 10, "build", lock)
    }

    #[test]
    fn calm_mac_with_room_admits() {
        assert_eq!(decide(&[], &[], calm(), &lock(2)), None);
    }

    #[test]
    fn capacity_is_a_hard_limit() {
        let holdings = [holding("build", false), holding("build", false)];
        let refusal = decide(&holdings, &[], calm(), &lock(2)).unwrap();
        assert!(matches!(refusal, Refusal::Capacity(_)));
    }

    #[test]
    fn earlier_tickets_go_first() {
        let waiters = [Waiting {
            ticket: 3,
            lock: "build",
            priority: 0,
            blocked_by_load: false,
        }];
        let refusal = decide(&[], &waiters, calm(), &lock(2)).unwrap();
        assert!(matches!(refusal, Refusal::Queue(_)));
    }

    #[test]
    fn high_pressure_refuses() {
        let load = Load {
            pressure: Some(Pressure::Warn),
            ..calm()
        };
        assert!(decide(&[], &[], load, &lock(2)).unwrap().is_load());
    }

    #[test]
    fn work_still_warming_up_counts_against_memory() {
        // 12 GB free, 6 GB held for a build that just started, 6 more asked: 0 left < 2.
        let load = Load {
            available_bytes: Some(12 * GB),
            ..calm()
        };
        let holdings = [holding("build", true)];
        assert!(decide(&holdings, &[], load, &lock(3)).unwrap().is_load());
        let settled = [holding("build", false)];
        assert_eq!(decide(&settled, &[], load, &lock(3)), None);
    }

    #[test]
    fn cores_count_against_the_load_limit() {
        // 10 cores, load 8, one warming build of 4 cores, 4 more asked: 1.6 per core > 1.5.
        let load = Load {
            load_average: Some(8.0),
            ..calm()
        };
        let holdings = [holding("build", true)];
        assert!(decide(&holdings, &[], load, &lock(3)).unwrap().is_load());
    }

    #[test]
    fn a_lone_job_is_not_refused_for_its_own_estimate() {
        let load = Load {
            available_bytes: Some(5 * GB),
            load_average: Some(12.0),
            ..calm()
        };
        assert_eq!(decide(&[], &[], load, &lock(2)), None);
    }

    #[test]
    fn higher_priority_waiting_on_load_goes_first() {
        let waiters = [Waiting {
            ticket: 4,
            lock: "sim",
            priority: 5,
            blocked_by_load: true,
        }];
        assert!(decide(&[], &waiters, calm(), &lock(2)).unwrap().is_load());
    }

    #[test]
    fn groups_share_one_capacity() {
        let mut build = lock(5);
        build.group = Some("heavy".into());
        let mut groups = BTreeMap::new();
        groups.insert("heavy".to_string(), GroupTable { capacity: 1 });
        let sim = Holding {
            group: Some("heavy"),
            ..holding("sim", false)
        };
        let holdings = [sim];
        let snapshot = Snapshot {
            holdings: &holdings,
            waiters: &[],
            groups: &groups,
            load: calm(),
        };
        let refusal = refusal(&snapshot, 10, "build", &build).unwrap();
        assert!(matches!(refusal, Refusal::Capacity(_)));
    }
}
