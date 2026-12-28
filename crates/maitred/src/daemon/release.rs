//! Giving a lock back, handing its instance on, and pausing or resuming a task.

use std::time::Instant;

use maitred_plugin::env as plugin_env;

use crate::log::log;
use crate::plugin;
use crate::protocol::{Grant, Response};
use crate::system;

use super::acquire::lease_plugin_env;
use super::wait::duration;
use super::{Kept, Lease, Shared, State};

/// Marks the owner's held lock of type `lock_name` as used and returns its grant.
pub(super) fn touch(shared: &Shared, lock_name: &str, owner_pid: i32) -> Option<Grant> {
    let mut state = shared.lock();
    let mut leases = state.leases.iter_mut();
    let lease = leases
        .find(|l| l.lock_name == lock_name && l.owner_pid == owner_pid && l.hold && !l.stopping)?;
    lease.last_used = Instant::now();
    lease.grant.clone()
}

pub(super) fn release_owned(shared: &Shared, lock_name: &str, owner_pid: i32) -> bool {
    let lease_id = {
        let state = shared.lock();
        let mut leases = state.leases.iter();
        let lease =
            leases.find(|l| l.lock_name == lock_name && l.owner_pid == owner_pid && !l.stopping);
        lease.map(|lease| lease.id)
    };
    match lease_id {
        Some(id) => release_lease(shared, id, "released"),
        None => false,
    }
}

pub(super) fn remove_lease(shared: &Shared, lease_id: u64) -> Option<Lease> {
    let mut state = shared.lock();
    let index = state.leases.iter().position(|lease| lease.id == lease_id)?;
    let lease = state.leases.remove(index);
    shared.changed.notify_all();
    Some(lease)
}

pub(super) fn release_lease(shared: &Shared, lease_id: u64, why: &str) -> bool {
    let to_stop = {
        let mut state = shared.lock();
        let mut leases = state.leases.iter();
        let Some(index) = leases.position(|l| l.id == lease_id && !l.stopping) else {
            return false;
        };
        log_release(&state.leases[index], why);
        let to_stop = retire(&mut state, index);
        shared.changed.notify_all();
        to_stop
    };
    if let Some(lease) = to_stop {
        stop_and_remove(shared, &lease);
    }
    true
}

/// Hands the lease's instance on to a request already waiting for the same lock type, or
/// marks the lease as stopping and returns a copy of it to stop. Deciding both under one
/// mutex keeps a new lease from getting the slot of an instance that is shutting down.
pub(super) fn retire(state: &mut State, index: usize) -> Option<Lease> {
    let lease = &state.leases[index];
    // A request held back by the Mac's load would not take the instance soon.
    let mut waiters = state.waiters.iter();
    let waited = waiters.any(|w| w.lock_name == lease.lock_name && !w.blocked_by_load);
    let running = lease.handle().is_some();
    if lease.lock.hand_over && running && waited {
        let lease = state.leases.remove(index);
        log!(
            "{} slot {} kept running for the next waiting task",
            lease.lock_name,
            lease.slot
        );
        let since = Instant::now();
        state.kept.push(Kept { lease, since });
        return None;
    }
    state.leases[index].stopping = true;
    Some(state.leases[index].clone())
}

pub(super) fn stop_and_remove(shared: &Shared, lease: &Lease) {
    stop_instance(lease);
    remove_lease(shared, lease.id);
}

pub(super) fn log_release(lease: &Lease, why: &str) {
    let held = duration(lease.started.elapsed());
    log!(
        "{} slot {} from {} after {held}: {why}",
        lease.lock_name,
        lease.slot,
        lease.task
    );
}

pub(super) fn stop_instance(lease: &Lease) {
    let Some(plugin_ref) = &lease.lock.plugin else {
        return;
    };
    let mut env = lease_plugin_env(&lease.lock, &lease.lock_name, &lease.task, lease.slot);
    env.insert(
        plugin_env::HANDLE.into(),
        lease.handle().unwrap_or_default(),
    );
    if let Err(error) = plugin::release(plugin_ref, &env) {
        log!("{error:#}");
    }
}

/// Stops or continues every process of a task: the owners of its locks and their children.
pub(super) fn signal_task(shared: &Shared, target: &str, signal: i32) -> Response {
    let paused = signal == libc::SIGSTOP;
    let mut owners: Vec<i32> = Vec::new();
    {
        let mut state = shared.lock();
        let matching = state
            .leases
            .iter_mut()
            .filter(|lease| lease_matches(lease, target));
        for lease in matching {
            lease.paused = paused;
            lease.last_used = Instant::now();
            owners.push(lease.owner_pid);
        }
    }
    if owners.is_empty()
        && let Ok(pid) = target.parse::<i32>()
    {
        owners.push(pid);
    }
    if owners.is_empty() {
        return Response::Error {
            message: format!("no lock belongs to {target}"),
        };
    }
    owners.sort_unstable();
    owners.dedup();
    let mut processes = 0;
    for owner in owners {
        for pid in system::process_tree(owner) {
            if system::send_signal(pid, signal) {
                processes += 1;
            }
        }
    }
    Response::Signalled { processes }
}

pub(super) fn lease_matches(lease: &Lease, target: &str) -> bool {
    lease.task == target || lease.owner_pid.to_string() == target
}
