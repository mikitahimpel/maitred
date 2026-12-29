//! Talking to the daemon, starting it when it is not running yet.

use std::env;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::config::Config;
use crate::paths;
use crate::protocol::{AcquireRequest, Grant, Request, Response};
use crate::system;

/// A daemon started on demand binds its socket in milliseconds; a swapping Mac needs longer.
const DAEMON_START_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_RETRY: Duration = Duration::from_millis(100);
/// A daemon that goes away while a request waits (launchd restarts it after a config change)
/// is asked again this many times before giving up.
const MAX_RECONNECTS: u32 = 5;

pub fn connect() -> Result<UnixStream> {
    let socket = paths::socket_path();
    if let Ok(stream) = UnixStream::connect(&socket) {
        return Ok(stream);
    }
    start_daemon()?;
    let deadline = Instant::now() + DAEMON_START_TIMEOUT;
    loop {
        match UnixStream::connect(&socket) {
            Ok(stream) => return Ok(stream),
            Err(error) if Instant::now() > deadline => {
                return Err(error).context("the maitred daemon did not start");
            }
            Err(_) => thread::sleep(CONNECT_RETRY),
        }
    }
}

/// Starts `maitred daemon` in its own process group, so it outlives the command that started it.
fn start_daemon() -> Result<()> {
    std::fs::create_dir_all(paths::state_dir())?;
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths::log_path())?;
    let exe = env::current_exe()?;
    Command::new(exe)
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .process_group(0)
        .spawn()
        .context("starting the maitred daemon")?;
    Ok(())
}

pub fn send(stream: &mut UnixStream, request: &Request) -> Result<()> {
    let mut line = serde_json::to_string(request)?;
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    Ok(())
}

pub fn read_response(reader: &mut BufReader<UnixStream>) -> Result<Response> {
    let mut line = String::new();
    let read = reader.read_line(&mut line)?;
    if read == 0 {
        bail!("the daemon closed the connection");
    }
    serde_json::from_str(&line).context("reading the daemon's answer")
}

/// Sends a request that has a single answer.
pub fn call(request: &Request) -> Result<Response> {
    let mut stream = connect()?;
    send(&mut stream, request)?;
    read_response(&mut BufReader::new(stream))
}

/// Waits for a slot, telling the user why it waits. The returned stream keeps a
/// connection-bound lease alive until it is dropped. If the daemon goes away first, the
/// request waits again with the next one, so a restart doesn't let everyone start at once.
pub fn acquire(stream: UnixStream, request: AcquireRequest) -> Result<(Grant, UnixStream)> {
    let mut stream = stream;
    let mut reconnects = 0;
    loop {
        if let Some(granted) = wait_for_grant(stream, &request)? {
            return Ok(granted);
        }
        reconnects += 1;
        if reconnects > MAX_RECONNECTS {
            bail!("the daemon kept closing the connection");
        }
        eprintln!(
            "maitred: the daemon restarted; waiting for {} again",
            request.lock
        );
        stream = connect()?;
    }
}

/// The grant, or `None` when the daemon closed the connection before giving one.
fn wait_for_grant(
    mut stream: UnixStream,
    request: &AcquireRequest,
) -> Result<Option<(Grant, UnixStream)>> {
    send(&mut stream, &Request::Acquire(request.clone()))?;
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line);
        if matches!(read, Ok(0) | Err(_)) {
            return Ok(None);
        }
        let response = serde_json::from_str(&line).context("reading the daemon's answer")?;
        match response {
            Response::Waiting { reason } => {
                eprintln!("maitred: waiting for {}: {reason}", request.lock);
            }
            Response::Granted { grant } => return Ok(Some((grant, reader.into_inner()))),
            Response::Error { message } => bail!(message),
            other => bail!("unexpected answer: {other:?}"),
        }
    }
}

/// Asks a running daemon to exit; does nothing when none runs.
pub fn stop_daemon() -> Result<()> {
    let Ok(mut stream) = UnixStream::connect(paths::socket_path()) else {
        return Ok(());
    };
    send(&mut stream, &Request::Stop)?;
    let _ = read_response(&mut BufReader::new(stream));
    println!("stopped the running daemon");
    Ok(())
}

/// The process whose life a held lock follows: the agent, or else this terminal session.
pub fn resolve_owner(config: &Config) -> i32 {
    if let Ok(value) = env::var("MAITRED_OWNER_PID")
        && let Ok(pid) = value.parse()
    {
        return pid;
    }
    if let Some(pid) = system::find_ancestor(&config.owner_names) {
        return pid;
    }
    system::session_leader()
}

/// `MAITRED_TASK`, else the name of the checkout (a worktree's folder is named after its task).
pub fn task_label(explicit: Option<String>) -> String {
    if let Some(task) = explicit.or_else(|| env::var("MAITRED_TASK").ok()) {
        return task;
    }
    let Ok(cwd) = env::current_dir() else {
        return "unknown".into();
    };
    let checkout = cwd.ancestors().find(|dir| dir.join(".git").exists());
    let folder = checkout.unwrap_or(&cwd);
    folder_name(folder)
}

fn folder_name(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    name.unwrap_or_else(|| "unknown".into())
}
