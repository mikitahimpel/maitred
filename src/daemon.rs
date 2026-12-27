//! The daemon: hands out slots of each resource in arrival order and takes them back.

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

use crate::config::{Config, Resource};
use crate::paths;
use crate::plugin;
use crate::protocol::{
    AcquireRequest, Grant, LeaseStatus, Request, ResourceStatus, Response, Status,
};
use crate::system;

/// A waiting request re-checks memory pressure this often even when no slot was released.
const RECHECK_INTERVAL: Duration = Duration::from_secs(2);
/// How often held leases are checked for an owner that exited or a lease left idle.
const REAP_INTERVAL: Duration = Duration::from_secs(5);
/// Plugins look for untracked instances this often; a simulator boot alone takes ~30 s.
const RECONCILE_INTERVAL: Duration = Duration::from_secs(60);

struct Lease {
    id: u64,
    resource: String,
    task: String,
    owner_pid: i32,
    hold: bool,
    slot: u32,
    /// Set while the plugin is still starting the instance.
    starting: bool,
    paused: bool,
    grant: Option<Grant>,
    last_used: Instant,
}

struct Waiter {
    ticket: u64,
    resource: String,
    task: String,
}

#[derive(Default)]
struct State {
    leases: Vec<Lease>,
    waiters: Vec<Waiter>,
    next_id: u64,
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
        Request::Release {
            resource,
            owner_pid,
        } => {
            let released = release_owned(shared, &resource, owner_pid);
            Response::Released { released }
        }
        Request::Touch {
            resource,
            owner_pid,
        } => {
            let holds = touch(shared, &resource, owner_pid).is_some();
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
    let Some(resource) = shared.config.resources.get(&request.resource) else {
        let message = format!("no resource named {}", request.resource);
        return send(&mut writer, &Response::Error { message });
    };
    if request.hold
        && let Some(grant) = touch(shared, &request.resource, request.owner_pid)
    {
        return send(&mut writer, &Response::Granted { grant });
    }
    let ticket = enqueue(shared, &request);
    let Some((lease_id, slot)) = wait_for_turn(shared, &stream, ticket, &request, resource)? else {
        return Ok(());
    };
    let grant = match start_lease(shared, lease_id, slot, &request, resource) {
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

fn enqueue(shared: &Shared, request: &AcquireRequest) -> u64 {
    let mut state = shared.lock();
    state.next_id += 1;
    let ticket = state.next_id;
    let waiter = Waiter {
        ticket,
        resource: request.resource.clone(),
        task: request.task.clone(),
    };
    state.waiters.push(waiter);
    ticket
}

/// Blocks until this ticket may take a slot, and reserves it. `None` if the client left.
fn wait_for_turn(
    shared: &Shared,
    stream: &UnixStream,
    ticket: u64,
    request: &AcquireRequest,
    resource: &Resource,
) -> Result<Option<(u64, u32)>> {
    let mut writer = stream.try_clone()?;
    let mut last_reason = String::new();
    let mut state = shared.lock();
    loop {
        let refusal = refusal_reason(shared, &state, ticket, &request.resource, resource);
        let Some(reason) = refusal else {
            return Ok(Some(reserve(&mut state, ticket, request)));
        };
        let client_left = if reason != last_reason {
            drop(state);
            let sent = send(
                &mut writer,
                &Response::Waiting {
                    reason: reason.clone(),
                },
            );
            last_reason = reason;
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

/// Why this ticket cannot take a slot now, or `None` when it can.
fn refusal_reason(
    shared: &Shared,
    state: &State,
    ticket: u64,
    name: &str,
    resource: &Resource,
) -> Option<String> {
    let ahead = state
        .waiters
        .iter()
        .filter(|w| w.resource == name && w.ticket < ticket)
        .count();
    if ahead > 0 {
        return Some(format!("{ahead} ahead in the queue for {name}"));
    }
    let holders: Vec<&str> = state
        .leases
        .iter()
        .filter(|l| l.resource == name)
        .map(|l| l.task.as_str())
        .collect();
    if holders.len() as u32 >= resource.capacity {
        let capacity = resource.capacity;
        return Some(format!(
            "all {capacity} {name} slots in use by {}",
            holders.join(", ")
        ));
    }
    memory_refusal(shared)
}

fn memory_refusal(shared: &Shared) -> Option<String> {
    let admission = &shared.config.admission;
    if let Some(pressure) = system::memory_pressure()
        && pressure >= admission.block_at
    {
        return Some(format!("memory pressure is {}", pressure.name()));
    }
    if let Some(minimum) = admission.min_free_percent
        && let Some(free) = system::free_memory_percent()
        && free < minimum
    {
        return Some(format!("only {free}% of memory is free, below {minimum}%"));
    }
    None
}

fn reserve(state: &mut State, ticket: u64, request: &AcquireRequest) -> (u64, u32) {
    let slot = lowest_free_slot(state, &request.resource);
    state.waiters.retain(|waiter| waiter.ticket != ticket);
    state.leases.push(Lease {
        id: ticket,
        resource: request.resource.clone(),
        task: request.task.clone(),
        owner_pid: request.owner_pid,
        hold: request.hold,
        slot,
        starting: true,
        paused: false,
        grant: None,
        last_used: Instant::now(),
    });
    (ticket, slot)
}

fn lowest_free_slot(state: &State, resource: &str) -> u32 {
    let used: Vec<u32> = state
        .leases
        .iter()
        .filter(|l| l.resource == resource)
        .map(|l| l.slot)
        .collect();
    (1..).find(|slot| !used.contains(slot)).unwrap_or(1)
}

/// Runs the plugin, if any, outside the lock: starting a simulator takes a while.
fn start_lease(
    shared: &Shared,
    lease_id: u64,
    slot: u32,
    request: &AcquireRequest,
    resource: &Resource,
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
    if let Some(path) = &resource.plugin {
        let env = plugin_env(resource, &request.resource, &request.task, slot);
        match plugin::acquire(path, &env) {
            Ok(acquired) => {
                grant.handle = acquired.handle;
                grant.env.extend(acquired.env);
                grant.message = acquired.message;
            }
            Err(error) => {
                remove_lease(shared, lease_id);
                return Err(error.context(format!("starting {}", request.resource)));
            }
        }
    }
    let mut state = shared.lock();
    if let Some(lease) = state.leases.iter_mut().find(|lease| lease.id == lease_id) {
        lease.starting = false;
        lease.grant = Some(grant.clone());
    }
    eprintln!(
        "maitred: {} slot {slot} to {}",
        request.resource, request.task
    );
    Ok(grant)
}

fn plugin_env(resource: &Resource, name: &str, task: &str, slot: u32) -> BTreeMap<String, String> {
    let mut env = resource.env.clone();
    env.insert("MAITRED_RESOURCE".into(), name.into());
    env.insert("MAITRED_TASK".into(), task.into());
    env.insert("MAITRED_SLOT".into(), slot.to_string());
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

/// Marks the owner's held lease of `resource` as used and returns its grant.
fn touch(shared: &Shared, resource: &str, owner_pid: i32) -> Option<Grant> {
    let mut state = shared.lock();
    let mut leases = state.leases.iter_mut();
    let lease = leases.find(|l| l.resource == resource && l.owner_pid == owner_pid && l.hold)?;
    lease.last_used = Instant::now();
    lease.grant.clone()
}

fn release_owned(shared: &Shared, resource: &str, owner_pid: i32) -> bool {
    let lease_id = {
        let state = shared.lock();
        let mut leases = state.leases.iter();
        leases
            .find(|l| l.resource == resource && l.owner_pid == owner_pid)
            .map(|l| l.id)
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
    let Some(lease) = remove_lease(shared, lease_id) else {
        return false;
    };
    stop_instance(shared, &lease);
    eprintln!(
        "maitred: {} slot {} from {}: {why}",
        lease.resource, lease.slot, lease.task
    );
    true
}

fn stop_instance(shared: &Shared, lease: &Lease) {
    let Some(resource) = shared.config.resources.get(&lease.resource) else {
        return;
    };
    let Some(path) = &resource.plugin else { return };
    let handle = lease.grant.as_ref().and_then(|grant| grant.handle.clone());
    let mut env = plugin_env(resource, &lease.resource, &lease.task, lease.slot);
    env.insert("MAITRED_HANDLE".into(), handle.unwrap_or_default());
    if let Err(error) = plugin::release(path, &env) {
        eprintln!("maitred: {error:#}");
    }
}

fn status(shared: &Shared) -> Status {
    let state = shared.lock();
    let resources = shared
        .config
        .resources
        .iter()
        .map(|(name, resource)| ResourceStatus {
            name: name.clone(),
            capacity: resource.capacity,
            in_use: state.leases.iter().filter(|l| l.resource == *name).count() as u32,
            waiting: state
                .waiters
                .iter()
                .filter(|w| w.resource == *name)
                .map(|w| w.task.clone())
                .collect(),
        });
    let leases = state.leases.iter().map(|lease| LeaseStatus {
        id: lease.id,
        resource: lease.resource.clone(),
        task: lease.task.clone(),
        owner_pid: lease.owner_pid,
        slot: lease.slot,
        handle: lease.grant.as_ref().and_then(|grant| grant.handle.clone()),
        hold: lease.hold,
        paused: lease.paused,
        starting: lease.starting,
        idle_seconds: lease.last_used.elapsed().as_secs(),
    });
    Status {
        pressure: system::memory_pressure().map(|p| p.name().to_string()),
        free_memory_percent: system::free_memory_percent(),
        resources: resources.collect(),
        leases: leases.collect(),
    }
}

/// Stops or continues every process of a task: the owners of its leases and their children.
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
            message: format!("no lease belongs to {target}"),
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
            for (lease, why) in take_expired(&shared) {
                stop_instance(&shared, &lease);
                eprintln!(
                    "maitred: {} slot {} from {}: {why}",
                    lease.resource, lease.slot, lease.task
                );
            }
            reconcile_due(&shared, &mut last_reconcile);
        }
    });
}

/// Removes held leases whose owner exited or that sat unused past the resource's limit.
fn take_expired(shared: &Shared) -> Vec<(Lease, &'static str)> {
    let mut state = shared.lock();
    let mut expired = Vec::new();
    let mut index = 0;
    while index < state.leases.len() {
        let why = expiry_reason(shared, &state.leases[index]);
        match why {
            Some(why) => expired.push((state.leases.remove(index), why)),
            None => index += 1,
        }
    }
    if !expired.is_empty() {
        shared.changed.notify_all();
    }
    expired
}

fn expiry_reason(shared: &Shared, lease: &Lease) -> Option<&'static str> {
    if !lease.hold || lease.starting {
        return None;
    }
    if !system::pid_alive(lease.owner_pid) {
        return Some("owner exited");
    }
    if lease.paused {
        return None;
    }
    let resource = shared.config.resources.get(&lease.resource)?;
    let limit = Duration::from_secs(resource.idle_release_minutes? * 60);
    (lease.last_used.elapsed() > limit).then_some("idle")
}

fn reconcile_due(shared: &Shared, last_reconcile: &mut HashMap<String, Instant>) {
    for (name, resource) in &shared.config.resources {
        let Some(path) = &resource.plugin else {
            continue;
        };
        if !resource.reconcile {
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
        let mut env = resource.env.clone();
        env.insert("MAITRED_RESOURCE".into(), name.clone());
        env.insert("MAITRED_HANDLES".into(), handles.join("\n"));
        if let Err(error) = plugin::reconcile(path, &env) {
            eprintln!("maitred: {error:#}");
        }
    }
}

fn settled_handles(shared: &Shared, resource: &str) -> Option<Vec<String>> {
    let state = shared.lock();
    let leases: Vec<&Lease> = state
        .leases
        .iter()
        .filter(|l| l.resource == resource)
        .collect();
    if leases.iter().any(|lease| lease.starting) {
        return None;
    }
    let handles = leases
        .iter()
        .filter_map(|l| l.grant.as_ref()?.handle.clone())
        .collect();
    Some(handles)
}
