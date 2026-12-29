//! The daemon: hands out locks of each type in arrival order and takes them back.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::admission::{Holding, Waiting};
use crate::config::{Config, Lock};
use crate::log::log;
use crate::paths;
use crate::protocol::{Grant, Request, Response};

mod acquire;
mod persist;
mod reaper;
mod release;
mod status;
mod wait;

use acquire::acquire;
use reaper::spawn_reaper;
use release::{release_owned, signal_task, touch};
use status::status;
use wait::Wait;

/// A waiting request re-checks the Mac's load this often even when no lock was released.
const RECHECK_INTERVAL: Duration = Duration::from_secs(2);
/// How often held locks are checked for an owner that exited or a lock left idle.
const REAP_INTERVAL: Duration = Duration::from_secs(5);
/// Plugins look for untracked instances this often; a simulator boot alone takes ~30 s.
const RECONCILE_INTERVAL: Duration = Duration::from_secs(60);
/// An instance kept for a waiting request is stopped after this long. The request may be
/// held back by the Mac's load, and the running instance takes memory it waits for.
const HAND_OVER_TIMEOUT: Duration = Duration::from_secs(120);
/// The CPU's busy share needs two samples this far apart before the first request comes in.
const CPU_PRIMING: Duration = Duration::from_secs(1);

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
    wait: Wait,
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
    let state = persist::restore(&config);
    crate::cpu::sample();
    thread::sleep(CPU_PRIMING);
    let shared = Arc::new(Shared {
        config,
        state: Mutex::new(state),
        changed: Condvar::new(),
    });
    spawn_reaper(Arc::clone(&shared));
    log!("listening on {}", paths::socket_path().display());
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let shared = Arc::clone(&shared);
        thread::spawn(move || {
            if let Err(error) = handle_connection(stream, &shared) {
                log!("{error:#}");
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
            log!("stopping on request");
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

pub(super) fn send(writer: &mut UnixStream, response: &Response) -> Result<()> {
    let mut line = serde_json::to_string(response)?;
    line.push('\n');
    writer.write_all(line.as_bytes())?;
    Ok(())
}
