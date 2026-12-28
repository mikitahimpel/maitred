//! The daemon: hands out locks of each type in arrival order and takes them back.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use maitred_plugin::env as plugin_env;

use crate::admission::{self, Holding, Refusal, Snapshot, Waiting};
use crate::config::{Config, Lock};
use crate::paths;
use crate::plugin;
use crate::protocol::{
    AcquireRequest, Grant, GroupStatus, LeaseStatus, LockStatus, Request, Response, Status,
    WaiterStatus,
};
use crate::system::{self, Load};

/// A waiting request re-checks the Mac's load this often even when no lock was released.
const RECHECK_INTERVAL: Duration = Duration::from_secs(2);
/// How often held locks are checked for an owner that exited or a lock left idle.
const REAP_INTERVAL: Duration = Duration::from_secs(5);
/// Plugins look for untracked instances this often; a simulator boot alone takes ~30 s.
const RECONCILE_INTERVAL: Duration = Duration::from_secs(60);
/// An instance kept for a waiting request is stopped after this long. The request may be
/// held back by the Mac's load, and the running instance takes memory it waits for.
const HAND_OVER_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone)]
struct Lease {
    id: u64,
    lock_name: String,
    lock: Lock,
    task: String,
    owner_pid: i32,
    hold: bool,
    slot: u32,
    /// Set while the plugin is still starting the instance.
    starting: bool,
    /// Set while the plugin stops the instance; the place stays taken until it is down.
    stopping: bool,
    paused: bool,
    grant: Option<Grant>,
    started: Instant,
    last_used: Instant,
}

impl Lease {
    fn holding(&self) -> Holding<'_> {
        let warmup = Duration::from_secs(self.lock.warmup_seconds);
        Holding {
            lock: &self.lock_name,
            group: self.lock.group.as_deref(),
            memory_bytes: self.lock.memory_bytes,
            cpu_cores: self.lock.cpu_cores,
            warming: self.started.elapsed() < warmup,
        }
    }

    fn handle(&self) -> Option<String> {
        self.grant.as_ref().and_then(|grant| grant.handle.clone())
    }
}

struct Waiter {
    ticket: u64,
    lock_name: String,
    task: String,
    priority: i32,
    reason: String,
    blocked_by_load: bool,
}

/// A released instance left running for the next request of its lock type.
struct Kept {
    lease: Lease,
    since: Instant,
}

#[derive(Default)]
struct State {
    leases: Vec<Lease>,
    waiters: Vec<Waiter>,
    kept: Vec<Kept>,
    next_id: u64,
}

impl State {
    fn holdings(&self) -> Vec<Holding<'_>> {
        self.leases.iter().map(Lease::holding).collect()
    }

    fn waitings(&self) -> Vec<Waiting<'_>> {
        let waiters = self.waiters.iter();
        let waiting = waiters.map(|waiter| Waiting {
            ticket: waiter.ticket,
            lock: &waiter.lock_name,
            priority: waiter.priority,
            blocked_by_load: waiter.blocked_by_load,
        });
        waiting.collect()
    }
}

struct Shared {
    config: Config,
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

pub fn run(config: Config) -> Result<()> {
    let _lock = take_daemon_lock()?;
    let listener = bind_socket()?;
    let shared = Arc::new(Shared {
        config,
        state: Mutex::default(),
        changed: Condvar::new(),
    });
    spawn_reaper(Arc::clone(&shared));
    eprintln!("maitred: listening on {}", paths::socket_path().display());
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let shared = Arc::clone(&shared);
        thread::spawn(move || {
            if let Err(error) = handle_connection(stream, &shared) {
                eprintln!("maitred: {error:#}");
            }
        });
    }
    Ok(())
}

/// Held for the daemon's lifetime, so a second daemon started in a race exits at once.
fn take_daemon_lock() -> Result<File> {
    fs::create_dir_all(paths::state_dir())?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(paths::lock_path())?;
    let status = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if status != 0 {
        bail!("another maitred daemon is running");
    }
    Ok(file)
}

fn bind_socket() -> Result<UnixListener> {
    let path = paths::socket_path();
    // Only a daemon holding the lock gets here, so a socket file left over is stale.
    if path.exists() {
        fs::remove_file(&path)?;
    }
    let listener =
        UnixListener::bind(&path).with_context(|| format!("binding {}", path.display()))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

fn handle_connection(stream: UnixStream, shared: &Shared) -> Result<()> {
    let request = read_request(&stream)?;
    let mut writer = stream.try_clone()?;
    let response = match request {
        Request::Acquire(request) => return acquire(stream, shared, request),
        Request::Release { lock, owner_pid } => {
            let released = release_owned(shared, &lock, owner_pid);
            Response::Released { released }
        }
        Request::Touch { lock, owner_pid } => {
            let holds = touch(shared, &lock, owner_pid).is_some();
            Response::Touched { holds }
        }
        Request::Status => Response::Status {
            status: status(shared),
        },
        Request::Pause { target } => signal_task(shared, &target, libc::SIGSTOP),
        Request::Resume { target } => signal_task(shared, &target, libc::SIGCONT),
        Request::Stop => {
            send(&mut writer, &Response::Stopping)?;
            eprintln!("maitred: stopping on request");
            std::process::exit(0);
        }
    };
    send(&mut writer, &response)
}

fn read_request(stream: &UnixStream) -> Result<Request> {
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    serde_json::from_str(&line).context("reading request")
}

fn send(writer: &mut UnixStream, response: &Response) -> Result<()> {
    let mut line = serde_json::to_string(response)?;
    line.push('\n');
    writer.write_all(line.as_bytes())?;
    Ok(())
}

fn acquire(stream: UnixStream, shared: &Shared, request: AcquireRequest) -> Result<()> {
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
    let Some((lease_id, slot)) = wait_for_turn(shared, &stream, ticket, &request, &lock)? else {
        return Ok(());
    };
    let grant = match start_lease(shared, lease_id, slot, &request, &lock) {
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

fn enqueue(shared: &Shared, request: &AcquireRequest, lock: &Lock) -> u64 {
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
    });
    ticket
}

/// Blocks until this ticket may take its lock, and reserves it. `None` if the client left.
fn wait_for_turn(
    shared: &Shared,
    stream: &UnixStream,
    ticket: u64,
    request: &AcquireRequest,
    lock: &Lock,
) -> Result<Option<(u64, u32)>> {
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

fn check(shared: &Shared, state: &State, ticket: u64, name: &str, lock: &Lock) -> Option<Refusal> {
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
fn note_refusal(state: &mut State, ticket: u64, refusal: &Refusal) -> bool {
    let Some(waiter) = state
        .waiters
        .iter_mut()
        .find(|waiter| waiter.ticket == ticket)
    else {
        return false;
    };
    let reason = refusal.reason();
    let changed = waiter.reason != reason;
    waiter.reason = reason.to_string();
    waiter.blocked_by_load = refusal.is_load();
    changed
}

fn reserve(state: &mut State, ticket: u64, request: &AcquireRequest, lock: &Lock) -> (u64, u32) {
    let slot = match take_kept_slot(state, &request.lock) {
        Some(slot) => slot,
        None => lowest_free_slot(state, &request.lock),
    };
    state.waiters.retain(|waiter| waiter.ticket != ticket);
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
    (ticket, slot)
}

/// The slot of an instance kept running for this lock type, taken off the kept list.
fn take_kept_slot(state: &mut State, lock_name: &str) -> Option<u32> {
    let index = state
        .kept
        .iter()
        .position(|kept| kept.lease.lock_name == lock_name)?;
    let kept = state.kept.remove(index);
    eprintln!(
        "maitred: {} slot {} handed over still running",
        lock_name, kept.lease.slot
    );
    Some(kept.lease.slot)
}

fn lowest_free_slot(state: &State, lock_name: &str) -> u32 {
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
fn start_lease(
    shared: &Shared,
    lease_id: u64,
    slot: u32,
    request: &AcquireRequest,
    lock: &Lock,
) -> Result<Grant> {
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
        let env = plugin_env(lock, &request.lock, &request.task, slot);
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
    eprintln!("maitred: {} slot {slot} to {}", request.lock, request.task);
    Ok(grant)
}

fn plugin_env(lock: &Lock, name: &str, task: &str, slot: u32) -> BTreeMap<String, String> {
    let mut env = lock.env.clone();
    env.insert(plugin_env::LOCK.into(), name.into());
    env.insert(plugin_env::TASK.into(), task.into());
    env.insert(plugin_env::SLOT.into(), slot.to_string());
    env
}

fn peer_closed(stream: &UnixStream) -> bool {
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

fn wait_for_disconnect(stream: &UnixStream) {
    let mut sink = [0u8; 64];
    loop {
        match (&*stream).read(&mut sink) {
            Ok(0) | Err(_) => return,
            Ok(_) => continue,
        }
    }
}

/// Marks the owner's held lock of type `lock_name` as used and returns its grant.
fn touch(shared: &Shared, lock_name: &str, owner_pid: i32) -> Option<Grant> {
    let mut state = shared.lock();
    let mut leases = state.leases.iter_mut();
    let lease = leases
        .find(|l| l.lock_name == lock_name && l.owner_pid == owner_pid && l.hold && !l.stopping)?;
    lease.last_used = Instant::now();
    lease.grant.clone()
}

fn release_owned(shared: &Shared, lock_name: &str, owner_pid: i32) -> bool {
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

fn remove_lease(shared: &Shared, lease_id: u64) -> Option<Lease> {
    let mut state = shared.lock();
    let index = state.leases.iter().position(|lease| lease.id == lease_id)?;
    let lease = state.leases.remove(index);
    shared.changed.notify_all();
    Some(lease)
}

fn release_lease(shared: &Shared, lease_id: u64, why: &str) -> bool {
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
fn retire(state: &mut State, index: usize) -> Option<Lease> {
    let lease = &state.leases[index];
    // A request held back by the Mac's load would not take the instance soon.
    let mut waiters = state.waiters.iter();
    let waited = waiters.any(|w| w.lock_name == lease.lock_name && !w.blocked_by_load);
    let running = lease.handle().is_some();
    if lease.lock.hand_over && running && waited {
        let lease = state.leases.remove(index);
        eprintln!(
            "maitred: {} slot {} kept running for the next waiting task",
            lease.lock_name, lease.slot
        );
        let since = Instant::now();
        state.kept.push(Kept { lease, since });
        return None;
    }
    state.leases[index].stopping = true;
    Some(state.leases[index].clone())
}

fn stop_and_remove(shared: &Shared, lease: &Lease) {
    stop_instance(lease);
    remove_lease(shared, lease.id);
}

fn log_release(lease: &Lease, why: &str) {
    eprintln!(
        "maitred: {} slot {} from {}: {why}",
        lease.lock_name, lease.slot, lease.task
    );
}

fn stop_instance(lease: &Lease) {
    let Some(plugin_ref) = &lease.lock.plugin else {
        return;
    };
    let mut env = plugin_env(&lease.lock, &lease.lock_name, &lease.task, lease.slot);
    env.insert(
        plugin_env::HANDLE.into(),
        lease.handle().unwrap_or_default(),
    );
    if let Err(error) = plugin::release(plugin_ref, &env) {
        eprintln!("maitred: {error:#}");
    }
}

fn status(shared: &Shared) -> Status {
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
fn lock_statuses(shared: &Shared, state: &State) -> Vec<LockStatus> {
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

fn group_statuses(shared: &Shared, state: &State) -> Vec<GroupStatus> {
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

fn lease_status(lease: &Lease) -> LeaseStatus {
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

/// Stops or continues every process of a task: the owners of its locks and their children.
fn signal_task(shared: &Shared, target: &str, signal: i32) -> Response {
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

fn lease_matches(lease: &Lease, target: &str) -> bool {
    lease.task == target || lease.owner_pid.to_string() == target
}

fn spawn_reaper(shared: Arc<Shared>) {
    thread::spawn(move || {
        let mut last_reconcile: HashMap<String, Instant> = HashMap::new();
        loop {
            thread::sleep(REAP_INTERVAL);
            for (lease_id, why) in expired_leases(&shared) {
                release_lease(&shared, lease_id, why);
            }
            for lease in take_unclaimed_kept(&shared) {
                stop_and_remove(&shared, &lease);
            }
            reconcile_due(&shared, &mut last_reconcile);
            // Waiters re-check on their own timer too; this wakes them after a release.
            shared.changed.notify_all();
        }
    });
}

/// Held locks whose owner exited or that sat unused past their type's limit.
fn expired_leases(shared: &Shared) -> Vec<(u64, &'static str)> {
    let state = shared.lock();
    let leases = state.leases.iter();
    let expired = leases.filter_map(|lease| Some((lease.id, expiry_reason(lease)?)));
    expired.collect()
}

/// Kept instances that no request waits for any more, or that waited too long. They go back
/// on the lease list as stopping, so their slot stays taken while they shut down.
fn take_unclaimed_kept(shared: &Shared) -> Vec<Lease> {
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
        eprintln!(
            "maitred: {} slot {} was not taken over",
            lease.lock_name, lease.slot
        );
        lease.stopping = true;
        unclaimed.push(lease.clone());
        state.leases.push(lease);
    }
    unclaimed
}

fn expiry_reason(lease: &Lease) -> Option<&'static str> {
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

fn reconcile_due(shared: &Shared, last_reconcile: &mut HashMap<String, Instant>) {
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
            eprintln!("maitred: {error:#}");
        }
    }
}

fn settled_handles(shared: &Shared, lock_name: &str) -> Option<Vec<String>> {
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
