//! The background thread: locks whose owner exited or sat idle, kept instances nobody took,
//! and plugins' reconcile.

use std::collections::HashMap;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use maitred_plugin::env as plugin_env;

use crate::log::log;
use crate::plugin;
use crate::system;

use super::persist;
use super::release::{release_lease, stop_and_remove};
use super::{HAND_OVER_TIMEOUT, Lease, REAP_INTERVAL, RECONCILE_INTERVAL, Shared};

pub(super) fn spawn_reaper(shared: Arc<Shared>) {
    thread::spawn(move || {
        let mut last_reconcile: HashMap<String, Instant> = HashMap::new();
        let mut last_saved = String::new();
        loop {
            thread::sleep(REAP_INTERVAL);
            crate::cpu::sample();
            for (lease_id, why) in expired_leases(&shared) {
                release_lease(&shared, lease_id, why);
            }
            for lease in take_unclaimed_kept(&shared) {
                stop_and_remove(&shared, &lease);
            }
            reconcile_due(&shared, &mut last_reconcile);
            save_if_changed(&shared, &mut last_saved);
            // Waiters re-check on their own timer too; this wakes them after a release.
            shared.changed.notify_all();
        }
    });
}

/// Writes the held locks to disk when they changed since the last write.
fn save_if_changed(shared: &Shared, last_saved: &mut String) {
    let snapshot = persist::snapshot(&shared.lock());
    if snapshot == *last_saved {
        return;
    }
    match persist::save(&snapshot) {
        Ok(()) => *last_saved = snapshot,
        Err(error) => log!("{error:#}"),
    }
}

/// Held locks whose owner exited or that sat unused past their type's limit.
pub(super) fn expired_leases(shared: &Shared) -> Vec<(u64, &'static str)> {
    let state = shared.lock();
    let leases = state.leases.iter();
    let expired = leases.filter_map(|lease| Some((lease.id, expiry_reason(lease)?)));
    expired.collect()
}

/// Kept instances that no request waits for any more, or that waited too long. They go back
/// on the lease list as stopping, so their slot stays taken while they shut down.
pub(super) fn take_unclaimed_kept(shared: &Shared) -> Vec<Lease> {
    let mut state = shared.lock();
    let mut unclaimed = Vec::new();
    let mut index = 0;
    while index < state.kept.len() {
        let kept = &state.kept[index];
        let lock_name = &kept.lease.lock_name;
        let waited = state.waiters.iter().any(|w| &w.lock_name == lock_name);
        if waited && kept.since.elapsed() < HAND_OVER_TIMEOUT {
            index += 1;
            continue;
        }
        let mut lease = state.kept.remove(index).lease;
        log!("{} slot {} was not taken over", lease.lock_name, lease.slot);
        lease.stopping = true;
        unclaimed.push(lease.clone());
        state.leases.push(lease);
    }
    unclaimed
}

pub(super) fn expiry_reason(lease: &Lease) -> Option<&'static str> {
    if !lease.hold || lease.starting || lease.stopping {
        return None;
    }
    if !system::pid_alive(lease.owner_pid) {
        return Some("owner exited");
    }
    if lease.paused {
        return None;
    }
    let limit = Duration::from_secs(lease.lock.idle_release_minutes? * 60);
    (lease.last_used.elapsed() > limit).then_some("idle")
}

pub(super) fn reconcile_due(shared: &Shared, last_reconcile: &mut HashMap<String, Instant>) {
    for (name, lock) in &shared.config.locks {
        let Some(plugin_ref) = &lock.plugin else {
            continue;
        };
        if !lock.reconcile {
            continue;
        }
        let due = last_reconcile
            .get(name)
            .is_none_or(|at| at.elapsed() > RECONCILE_INTERVAL);
        if !due {
            continue;
        }
        // An instance that is still starting has no handle yet and would be stopped.
        let Some(handles) = settled_handles(shared, name) else {
            continue;
        };
        last_reconcile.insert(name.clone(), Instant::now());
        let mut env = lock.env.clone();
        env.insert(plugin_env::LOCK.into(), name.clone());
        env.insert(plugin_env::HANDLES.into(), handles.join("\n"));
        if let Err(error) = plugin::reconcile(plugin_ref, &env) {
            log!("{error:#}");
        }
    }
}

pub(super) fn settled_handles(shared: &Shared, lock_name: &str) -> Option<Vec<String>> {
    let state = shared.lock();
    let leases: Vec<&Lease> = state
        .leases
        .iter()
        .filter(|l| l.lock_name == lock_name)
        .collect();
    if leases.iter().any(|lease| lease.starting) {
        return None;
    }
    let kept = state.kept.iter().map(|kept| &kept.lease);
    let kept = kept.filter(|lease| lease.lock_name == lock_name);
    let all = leases.into_iter().chain(kept);
    Some(all.filter_map(|lease| lease.handle()).collect())
}
