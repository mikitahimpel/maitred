//! Granting a lock: the queue, the wait for a turn, the slot and the plugin.

use std::collections::BTreeMap;
use std::io::{ErrorKind, Read};
use std::os::unix::net::UnixStream;
use std::time::Instant;

use anyhow::Result;
use maitred_plugin::env as plugin_env;

use crate::admission::{self, Refusal, Snapshot};
use crate::config::Lock;
use crate::log::log;
use crate::plugin;
use crate::protocol::{AcquireRequest, Grant, Response};
use crate::system::Load;

use super::release::{release_lease, remove_lease, touch};
use super::{Lease, RECHECK_INTERVAL, Shared, State, Wait, Waiter, send};

/// A lock granted to a request: its lease, its slot and how long it waited, for the log.
pub(super) struct Turn {
    lease_id: u64,
    slot: u32,
    waited: Option<String>,
}

pub(super) fn acquire(stream: UnixStream, shared: &Shared, request: AcquireRequest) -> Result<()> {
    let mut writer = stream.try_clone()?;
    let Some(lock) = shared.config.lock(&request.lock) else {
        let message = format!("no lock type named {} in the config", request.lock);
        return send(&mut writer, &Response::Error { message });
    };
    if request.hold
        && let Some(grant) = touch(shared, &request.lock, request.owner_pid)
    {
        return send(&mut writer, &Response::Granted { grant });
    }
    let ticket = enqueue(shared, &request, &lock);
    let Some(turn) = wait_for_turn(shared, &stream, ticket, &request, &lock)? else {
        return Ok(());
    };
    let lease_id = turn.lease_id;
    let grant = match start_lease(shared, &turn, &request, &lock) {
        Ok(grant) => grant,
        Err(error) => {
            let message = format!("{error:#}");
            return send(&mut writer, &Response::Error { message });
        }
    };
    let delivered = send(&mut writer, &Response::Granted { grant });
    if delivered.is_err() || !request.hold {
        wait_for_disconnect(&stream);
        release_lease(shared, lease_id, "connection closed");
    }
    Ok(())
}

pub(super) fn enqueue(shared: &Shared, request: &AcquireRequest, lock: &Lock) -> u64 {
    let mut state = shared.lock();
    state.next_id += 1;
    let ticket = state.next_id;
    state.waiters.push(Waiter {
        ticket,
        lock_name: request.lock.clone(),
        task: request.task.clone(),
        priority: lock.priority,
        reason: String::new(),
        blocked_by_load: false,
        wait: Wait::new(),
    });
    ticket
}

/// Blocks until this ticket may take its lock, and reserves it. `None` if the client left.
pub(super) fn wait_for_turn(
    shared: &Shared,
    stream: &UnixStream,
    ticket: u64,
    request: &AcquireRequest,
    lock: &Lock,
) -> Result<Option<Turn>> {
    let mut writer = stream.try_clone()?;
    let mut state = shared.lock();
    loop {
        let Some(refusal) = check(shared, &state, ticket, &request.lock, lock) else {
            return Ok(Some(reserve(&mut state, ticket, request, lock)));
        };
        let changed = note_refusal(&mut state, ticket, &refusal);
        if changed {
            // Another waiter may have been yielding to this one only while it waited on load.
            shared.changed.notify_all();
        }
        let client_left = if changed {
            drop(state);
            let reason = refusal.reason().to_string();
            let sent = send(&mut writer, &Response::Waiting { reason });
            state = shared.lock();
            sent.is_err()
        } else {
            peer_closed(stream)
        };
        if client_left {
            state.waiters.retain(|waiter| waiter.ticket != ticket);
            shared.changed.notify_all();
            return Ok(None);
        }
        let waited = shared.changed.wait_timeout(state, RECHECK_INTERVAL);
        state = waited.unwrap_or_else(|poisoned| poisoned.into_inner()).0;
    }
}

pub(super) fn check(
    shared: &Shared,
    state: &State,
    ticket: u64,
    name: &str,
    lock: &Lock,
) -> Option<Refusal> {
    let holdings = state.holdings();
    let waiters = state.waitings();
    let snapshot = Snapshot {
        holdings: &holdings,
        waiters: &waiters,
        groups: &shared.config.groups,
        load: Load::measure(),
    };
    admission::refusal(&snapshot, ticket, name, lock)
}

/// Records why the waiter waits; true when the reason changed.
pub(super) fn note_refusal(state: &mut State, ticket: u64, refusal: &Refusal) -> bool {
    let Some(waiter) = state
        .waiters
        .iter_mut()
        .find(|waiter| waiter.ticket == ticket)
    else {
        return false;
    };
    waiter.wait.note(Some(refusal));
    let reason = refusal.reason();
    let changed = waiter.reason != reason;
    waiter.reason = reason.to_string();
    waiter.blocked_by_load = refusal.is_load();
    changed
}

pub(super) fn reserve(
    state: &mut State,
    ticket: u64,
    request: &AcquireRequest,
    lock: &Lock,
) -> Turn {
    let slot = match take_kept_slot(state, &request.lock) {
        Some(slot) => slot,
        None => lowest_free_slot(state, &request.lock),
    };
    let index = state.waiters.iter().position(|w| w.ticket == ticket);
    let mut waiter = index.map(|index| state.waiters.remove(index));
    let waited = waiter.as_mut().and_then(|waiter| {
        waiter.wait.note(None);
        waiter.wait.summary()
    });
    let now = Instant::now();
    state.leases.push(Lease {
        id: ticket,
        lock_name: request.lock.clone(),
        lock: lock.clone(),
        task: request.task.clone(),
        owner_pid: request.owner_pid,
        hold: request.hold,
        slot,
        starting: true,
        stopping: false,
        paused: false,
        grant: None,
        started: now,
        last_used: now,
    });
    Turn {
        lease_id: ticket,
        slot,
        waited,
    }
}

/// The slot of an instance kept running for this lock type, taken off the kept list.
pub(super) fn take_kept_slot(state: &mut State, lock_name: &str) -> Option<u32> {
    let index = state
        .kept
        .iter()
        .position(|kept| kept.lease.lock_name == lock_name)?;
    let kept = state.kept.remove(index);
    log!(
        "{} slot {} handed over still running",
        lock_name,
        kept.lease.slot
    );
    Some(kept.lease.slot)
}

pub(super) fn lowest_free_slot(state: &State, lock_name: &str) -> u32 {
    let leases = state.leases.iter();
    let kept = state.kept.iter().map(|kept| &kept.lease);
    let used: Vec<u32> = leases
        .chain(kept)
        .filter(|l| l.lock_name == lock_name)
        .map(|l| l.slot)
        .collect();
    (1..).find(|slot| !used.contains(slot)).unwrap_or(1)
}

/// Runs the plugin, if any, outside the mutex: starting a simulator takes a while.
pub(super) fn start_lease(
    shared: &Shared,
    turn: &Turn,
    request: &AcquireRequest,
    lock: &Lock,
) -> Result<Grant> {
    let (lease_id, slot) = (turn.lease_id, turn.slot);
    let mut grant = Grant {
        lease_id,
        slot,
        handle: None,
        env: BTreeMap::new(),
        message: None,
    };
    grant
        .env
        .insert("MAITRED_LEASE".into(), lease_id.to_string());
    grant.env.insert("MAITRED_SLOT".into(), slot.to_string());
    if let Some(plugin_ref) = &lock.plugin {
        let env = lease_plugin_env(lock, &request.lock, &request.task, slot);
        match plugin::acquire(plugin_ref, &env) {
            Ok(acquired) => {
                grant.handle = acquired.handle;
                grant.env.extend(acquired.env);
                grant.message = acquired.message;
            }
            Err(error) => {
                remove_lease(shared, lease_id);
                return Err(error.context(format!("starting {}", request.lock)));
            }
        }
    }
    let mut state = shared.lock();
    if let Some(lease) = state.leases.iter_mut().find(|lease| lease.id == lease_id) {
        lease.starting = false;
        lease.grant = Some(grant.clone());
    }
    match &turn.waited {
        Some(waited) => log!("{} slot {slot} to {} {waited}", request.lock, request.task),
        None => log!("{} slot {slot} to {}", request.lock, request.task),
    }
    Ok(grant)
}

pub(super) fn lease_plugin_env(
    lock: &Lock,
    name: &str,
    task: &str,
    slot: u32,
) -> BTreeMap<String, String> {
    let mut env = lock.env.clone();
    env.insert(plugin_env::LOCK.into(), name.into());
    env.insert(plugin_env::TASK.into(), task.into());
    env.insert(plugin_env::SLOT.into(), slot.to_string());
    env
}

pub(super) fn peer_closed(stream: &UnixStream) -> bool {
    if stream.set_nonblocking(true).is_err() {
        return true;
    }
    let mut byte = [0u8; 1];
    let closed = match (&*stream).read(&mut byte) {
        Ok(0) => true,
        Ok(_) => false,
        Err(error) => error.kind() != ErrorKind::WouldBlock,
    };
    stream.set_nonblocking(false).ok();
    closed
}

pub(super) fn wait_for_disconnect(stream: &UnixStream) {
    let mut sink = [0u8; 64];
    loop {
        match (&*stream).read(&mut sink) {
            Ok(0) | Err(_) => return,
            Ok(_) => continue,
        }
    }
}
