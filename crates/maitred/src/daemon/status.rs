//! What `maitred status` shows.

use crate::admission;
use crate::protocol::{GroupStatus, LeaseStatus, LockStatus, Status, WaiterStatus};
use crate::system::Load;

use super::{Lease, Shared, State};

pub(super) fn status(shared: &Shared) -> Status {
    let state = shared.lock();
    let load = Load::measure();
    let (reserved_bytes, reserved_cores) = admission::reserved(&state.holdings());
    Status {
        pressure: load.pressure.map(|pressure| pressure.name().to_string()),
        available_memory_gb: load.available_bytes.map(admission::gigabytes),
        load_per_core: load.load_average.map(|average| average / load.cores),
        reserved_memory_gb: admission::gigabytes(reserved_bytes),
        reserved_cores,
        locks: lock_statuses(shared, &state),
        groups: group_statuses(shared, &state),
        leases: state.leases.iter().map(lease_status).collect(),
    }
}

/// Every configured lock type, and any other type that is in use or waited for.
pub(super) fn lock_statuses(shared: &Shared, state: &State) -> Vec<LockStatus> {
    let mut names: Vec<String> = shared.config.locks.keys().cloned().collect();
    let active = state.leases.iter().map(|l| &l.lock_name);
    let waited = state.waiters.iter().map(|w| &w.lock_name);
    names.extend(active.chain(waited).cloned());
    names.sort();
    names.dedup();
    let statuses = names.into_iter().filter_map(|name| {
        let lock = shared.config.lock(&name)?;
        let in_use = state.leases.iter().filter(|l| l.lock_name == name).count() as u32;
        let waiters = state.waiters.iter().filter(|w| w.lock_name == name);
        let waiting = waiters.map(|w| WaiterStatus {
            task: w.task.clone(),
            reason: w.reason.clone(),
        });
        Some(LockStatus {
            capacity: lock.capacity,
            in_use,
            waiting: waiting.collect(),
            name,
        })
    });
    statuses.collect()
}

pub(super) fn group_statuses(shared: &Shared, state: &State) -> Vec<GroupStatus> {
    let groups = shared.config.groups.iter();
    let statuses = groups.map(|(name, group)| {
        let members = state
            .leases
            .iter()
            .filter(|l| l.lock.group.as_ref() == Some(name));
        GroupStatus {
            name: name.clone(),
            capacity: group.capacity,
            in_use: members.count() as u32,
        }
    });
    statuses.collect()
}

pub(super) fn lease_status(lease: &Lease) -> LeaseStatus {
    LeaseStatus {
        id: lease.id,
        lock: lease.lock_name.clone(),
        task: lease.task.clone(),
        owner_pid: lease.owner_pid,
        slot: lease.slot,
        handle: lease.handle(),
        hold: lease.hold,
        paused: lease.paused,
        starting: lease.starting,
        idle_seconds: lease.last_used.elapsed().as_secs(),
    }
}
