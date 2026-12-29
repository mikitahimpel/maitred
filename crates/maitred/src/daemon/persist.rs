//! The held locks on disk. A daemon restarted by a config change or an upgrade reads them
//! back, so it still knows which places are taken instead of letting every waiting task start
//! at once.

use std::fs;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::log::log;
use crate::paths;
use crate::protocol::Grant;
use crate::system;

use super::{Kept, Lease, State};

#[derive(Debug, Serialize, Deserialize)]
struct Saved {
    id: u64,
    lock: String,
    task: String,
    owner_pid: i32,
    slot: u32,
    paused: bool,
    grant: Option<Grant>,
    /// Running for the next request, with no holder.
    kept: bool,
    /// Seconds since 1970, as `Instant` has no meaning across processes.
    started_at: u64,
    last_used_at: u64,
}

/// What would be written now: every lease whose instance is up, and the kept instances.
pub(super) fn snapshot(state: &State) -> String {
    let leases = state.leases.iter().filter(|l| !l.starting && !l.stopping);
    let held = leases.map(|lease| saved(lease, false));
    let kept = state.kept.iter().map(|kept| saved(&kept.lease, true));
    let all: Vec<Saved> = held.chain(kept).collect();
    serde_json::to_string_pretty(&all).unwrap_or_default()
}

/// Writes `snapshot` in place of the file, whole or not at all.
pub(super) fn save(snapshot: &str) -> Result<()> {
    let path = paths::leases_path();
    let partial = path.with_extension("json.partial");
    fs::write(&partial, snapshot).with_context(|| format!("writing {}", partial.display()))?;
    fs::rename(&partial, &path).with_context(|| format!("replacing {}", path.display()))
}

/// The leases a previous daemon left, minus those of lock types gone from the config and of
/// owners that exited since. Each is followed by its owner from now on, as the connection
/// that held a `maitred run` lock closed with the old daemon.
pub(super) fn restore(config: &Config) -> State {
    let mut state = State::default();
    let Ok(text) = fs::read_to_string(paths::leases_path()) else {
        return state;
    };
    let saved: Vec<Saved> = serde_json::from_str(&text).unwrap_or_default();
    for entry in saved {
        let Some(lock) = config.lock(&entry.lock) else {
            continue;
        };
        if !entry.kept && !system::pid_alive(entry.owner_pid) {
            continue;
        }
        state.next_id = state.next_id.max(entry.id);
        let lease = Lease {
            id: entry.id,
            lock_name: entry.lock,
            lock,
            task: entry.task,
            owner_pid: entry.owner_pid,
            hold: true,
            slot: entry.slot,
            starting: false,
            stopping: false,
            paused: entry.paused,
            grant: entry.grant,
            started: instant_at(entry.started_at),
            last_used: instant_at(entry.last_used_at),
        };
        if entry.kept {
            let since = Instant::now();
            state.kept.push(Kept { lease, since });
        } else {
            state.leases.push(lease);
        }
    }
    let count = state.leases.len() + state.kept.len();
    if count > 0 {
        log!("took back {count} lock(s) from the previous daemon");
    }
    state
}

fn saved(lease: &Lease, kept: bool) -> Saved {
    Saved {
        id: lease.id,
        lock: lease.lock_name.clone(),
        task: lease.task.clone(),
        owner_pid: lease.owner_pid,
        slot: lease.slot,
        paused: lease.paused,
        grant: lease.grant.clone(),
        kept,
        started_at: seconds_at(lease.started),
        last_used_at: seconds_at(lease.last_used),
    }
}

fn now_seconds() -> u64 {
    let since_epoch = SystemTime::now().duration_since(UNIX_EPOCH);
    since_epoch.map(|elapsed| elapsed.as_secs()).unwrap_or(0)
}

fn seconds_at(instant: Instant) -> u64 {
    now_seconds().saturating_sub(instant.elapsed().as_secs())
}

/// The moment `seconds` after 1970 was, or now when that is out of `Instant`'s range.
fn instant_at(seconds: u64) -> Instant {
    let ago = Duration::from_secs(now_seconds().saturating_sub(seconds));
    Instant::now().checked_sub(ago).unwrap_or_else(Instant::now)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_survive_the_round_trip() {
        let started = Instant::now() - Duration::from_secs(300);
        let back = instant_at(seconds_at(started));
        let drift = back.elapsed().as_secs().abs_diff(300);
        assert!(drift <= 1, "drift {drift}");
    }
}
